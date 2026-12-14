/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Tokenizer for the decoder.
//!
//! `xmlparser` is the reference. Each of its tokens costs a large `Result<Token>` to produce and
//! pass through the layers above, and it validates every character with a general routine. For
//! the common shape of API responses (plain elements without attributes, text, no comments or
//! CDATA below the root) [`Tokenizer`] produces the same token stream by scanning the bytes
//! directly with the byte scanner in `scan.rs`. Anything else makes it fall back to `xmlparser`, so
//! malformed or unusual documents are tokenized, and errors reported, exactly as before.
//!
//! Specification: after the root start tag has been read by `xmlparser`, the fast path handles
//! * text up to the next `<`, when every character is a valid XML character and the text does not
//!   contain `]]>`;
//! * `<name>`, `<name/>` and `</name>` where `name` is an ASCII XML name without `:` that starts
//!   with a letter or `_`;
//! * whitespace after the root element has been closed.
//!
//! Inside the root element, anything else is handed to `xmlparser` in fragment mode, started at the
//! current position, for just that construct (a start tag with attributes, a comment, a CDATA
//! section, ...), and then the fast path continues. Fragment mode tokenizes element content exactly
//! as `xmlparser`'s document mode does; the two differ only after the root element has closed.
//! After the root element, where fragment mode doesn't apply, anything but whitespace makes the
//! tokenizer re-run `xmlparser` from the start of the input, skipping the tokens it has already
//! returned. `xmlparser` is deterministic, so in both cases the stream continues exactly where it
//! would have been. `tests::agrees_with_xmlparser` checks this on generated and mutated documents.

use crate::scan::{self, Step};
use xmlparser::{ElementEnd, Token};

/// The end of an element tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End<'a> {
    Open,
    Empty,
    Close { prefix: &'a str, local: &'a str },
}

/// A token, reduced to what the decoder uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tok<'a> {
    ElementStart {
        prefix: &'a str,
        local: &'a str,
    },
    Attribute {
        prefix: &'a str,
        local: &'a str,
        value: &'a str,
    },
    ElementEnd(End<'a>),
    Text(&'a str),
    /// Declaration, comment, CDATA, processing instruction or DTD token. The decoder skips these.
    Other,
}

impl<'a> From<Token<'a>> for Tok<'a> {
    fn from(t: Token<'a>) -> Self {
        match t {
            Token::ElementStart { prefix, local, .. } => Tok::ElementStart {
                prefix: prefix.as_str(),
                local: local.as_str(),
            },
            Token::Attribute {
                prefix,
                local,
                value,
                ..
            } => Tok::Attribute {
                prefix: prefix.as_str(),
                local: local.as_str(),
                value: value.as_str(),
            },
            Token::ElementEnd { end, .. } => Tok::ElementEnd(match end {
                ElementEnd::Open => End::Open,
                ElementEnd::Empty => End::Empty,
                ElementEnd::Close(prefix, local) => End::Close {
                    prefix: prefix.as_str(),
                    local: local.as_str(),
                },
            }),
            Token::Text { text } => Tok::Text(text.as_str()),
            _ => Tok::Other,
        }
    }
}

enum Mode<'a> {
    /// `xmlparser` reads the prolog and the root start tag. Once the root element has been
    /// opened the tokenizer continues in `Fast` mode from where `xmlparser` stopped.
    Prolog {
        slow: xmlparser::Tokenizer<'a>,
        seen_root_start: bool,
    },
    /// Scanning bytes directly. `depth` is the number of open elements.
    Fast {
        pos: usize,
        depth: usize,
        /// The second token of `<name>` or `<name/>`.
        pending: Option<Tok<'a>>,
    },
    /// `xmlparser` in fragment mode, started where the fast path stopped inside the root element,
    /// for one construct the fast path doesn't handle. As soon as it is back at a token boundary
    /// in element content the tokenizer returns to `Fast`. `depth` is the number of open elements.
    Fragment {
        slow: xmlparser::Tokenizer<'a>,
        depth: usize,
    },
    /// `xmlparser` for the content after the root element, replayed from the start of the input.
    Slow(xmlparser::Tokenizer<'a>),
}

pub(crate) struct Tokenizer<'a> {
    text: &'a str,
    mode: Mode<'a>,
    /// Number of tokens returned so far, to replay `xmlparser` to the right place.
    emitted: usize,
    /// Whether `xmlparser` has read anything after the root start tag.
    #[cfg(test)]
    fell_back: bool,
}

impl<'a> Tokenizer<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        Tokenizer {
            text,
            mode: Mode::Prolog {
                slow: xmlparser::Tokenizer::from(text),
                seen_root_start: false,
            },
            emitted: 0,
            #[cfg(test)]
            fell_back: false,
        }
    }

    /// Switches to `xmlparser` in document mode, replayed past the tokens returned so far. Used
    /// after the root element has closed, where fragment mode doesn't apply.
    fn fall_back(&mut self) {
        let mut slow = xmlparser::Tokenizer::from(self.text);
        for _ in 0..self.emitted {
            slow.next();
        }
        self.mode = Mode::Slow(slow);
        #[cfg(test)]
        {
            self.fell_back = true;
        }
    }

    /// Hands the construct at `pos`, a token boundary inside the root element with `depth`
    /// elements open, to `xmlparser`.
    fn fall_back_for_fragment(&mut self, pos: usize, depth: usize) {
        let slow = xmlparser::Tokenizer::from_fragment(self.text, pos..self.text.len());
        self.mode = Mode::Fragment { slow, depth };
        #[cfg(test)]
        {
            self.fell_back = true;
        }
    }
}

impl<'a> Iterator for Tokenizer<'a> {
    type Item = Result<Tok<'a>, xmlparser::Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.mode {
            Mode::Fast {
                pos,
                depth,
                pending,
            } => {
                if let Some(t) = pending.take() {
                    self.emitted += 1;
                    return Some(Ok(t));
                }
                let text = self.text;
                let (tok, next) = match scan::scan(text.as_bytes(), *pos, *depth) {
                    Step::Text { end } => (Tok::Text(&text[*pos..end]), end),
                    Step::Close {
                        name_start,
                        name_end,
                        next,
                    } => {
                        *depth -= 1;
                        let local = &text[name_start..name_end];
                        (Tok::ElementEnd(End::Close { prefix: "", local }), next)
                    }
                    Step::Open {
                        name_start,
                        name_end,
                        next,
                    } => {
                        *depth += 1;
                        *pending = Some(Tok::ElementEnd(End::Open));
                        let local = &text[name_start..name_end];
                        (Tok::ElementStart { prefix: "", local }, next)
                    }
                    Step::Empty {
                        name_start,
                        name_end,
                        next,
                    } => {
                        *pending = Some(Tok::ElementEnd(End::Empty));
                        let local = &text[name_start..name_end];
                        (Tok::ElementStart { prefix: "", local }, next)
                    }
                    Step::End => {
                        // Like `xmlparser`, which skips trailing whitespace before stopping.
                        *pos = text.len();
                        return None;
                    }
                    Step::Unsupported if *depth > 0 => {
                        let (pos, depth) = (*pos, *depth);
                        self.fall_back_for_fragment(pos, depth);
                        return self.next();
                    }
                    Step::Unsupported => {
                        self.fall_back();
                        return self.next();
                    }
                };
                *pos = next;
                self.emitted += 1;
                Some(Ok(tok))
            }
            Mode::Fragment { slow, depth } => {
                let t = slow.next()?.map(Tok::from);
                self.emitted += 1;
                match t {
                    // Still inside a start tag.
                    Ok(Tok::ElementStart { .. } | Tok::Attribute { .. }) => {}
                    // Back at a token boundary in element content, where the fast path can
                    // continue.
                    Ok(tok) => {
                        let depth = match tok {
                            Tok::ElementEnd(End::Open) => *depth + 1,
                            Tok::ElementEnd(End::Close { .. }) => *depth - 1,
                            _ => *depth,
                        };
                        self.mode = Mode::Fast {
                            pos: slow.stream().pos(),
                            depth,
                            pending: None,
                        };
                    }
                    // `xmlparser` has stopped; it keeps returning `None`.
                    Err(_) => {}
                }
                Some(t)
            }
            Mode::Prolog {
                slow,
                seen_root_start,
            } => {
                let t = match slow.next()? {
                    Ok(t) => t,
                    Err(e) => {
                        self.emitted += 1;
                        // `xmlparser` has stopped; it keeps returning `None`.
                        return Some(Err(e));
                    }
                };
                self.emitted += 1;
                match &t {
                    Token::ElementStart { .. } => *seen_root_start = true,
                    Token::ElementEnd {
                        end: ElementEnd::Open,
                        ..
                    } if *seen_root_start => {
                        let pos = slow.stream().pos();
                        self.mode = Mode::Fast {
                            pos,
                            depth: 1,
                            pending: None,
                        };
                    }
                    _ => {}
                }
                Some(Ok(t.into()))
            }
            Mode::Slow(slow) => slow.next().map(|t| t.map(Tok::from)),
        }
    }
}

impl Tokenizer<'_> {
    /// Byte offset of the first byte not yet consumed, as `xmlparser`'s stream position reports it.
    pub(crate) fn offset(&self) -> usize {
        match &self.mode {
            Mode::Slow(slow) | Mode::Prolog { slow, .. } | Mode::Fragment { slow, .. } => {
                slow.stream().pos()
            }
            Mode::Fast { pos, pending, .. } => match pending {
                // `xmlparser` has read the name of `<name>` or `<name/>` but not the tag end.
                Some(Tok::ElementEnd(End::Open)) => *pos - 1,
                Some(Tok::ElementEnd(End::Empty)) => *pos - 2,
                _ => *pos,
            },
        }
    }
}

#[cfg(test)]
impl Tokenizer<'_> {
    /// Whether this tokenizer has handed anything after the root start tag to `xmlparser`.
    fn fell_back(&self) -> bool {
        self.fell_back
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn reference(doc: &str) -> Vec<Result<Tok<'_>, xmlparser::Error>> {
        xmlparser::Tokenizer::from(doc)
            .map(|t| t.map(Tok::from))
            .collect()
    }

    fn fast(doc: &str) -> (Vec<Result<Tok<'_>, xmlparser::Error>>, bool) {
        let mut t = Tokenizer::new(doc);
        let mut out = vec![];
        for x in t.by_ref() {
            out.push(x);
            assert!(out.len() < 1_000_000, "tokenizer does not terminate");
        }
        // A finished tokenizer stays finished.
        assert!(t.next().is_none());
        (out, t.fell_back())
    }

    /// Byte positions of the non-empty strings in a token, relative to the document.
    fn positions(doc: &str, t: &Tok<'_>) -> Vec<(usize, usize)> {
        let base = doc.as_ptr() as usize;
        let strs: Vec<&str> = match *t {
            Tok::ElementStart { prefix, local } => vec![prefix, local],
            Tok::Attribute {
                prefix,
                local,
                value,
            } => vec![prefix, local, value],
            Tok::ElementEnd(End::Close { prefix, local }) => vec![prefix, local],
            Tok::Text(s) => vec![s],
            _ => vec![],
        };
        strs.into_iter()
            .filter(|s| !s.is_empty())
            .map(|s| (s.as_ptr() as usize - base, s.len()))
            .collect()
    }

    /// After every token, including the final `None`, `offset()` equals `xmlparser`'s stream
    /// position and every token's strings point at the same bytes. The XML codec relies on both:
    /// it finds an element's `<` from the address of its name and slices sub-documents with
    /// `ScopedDecoder::end_offset`.
    fn assert_offsets_agree(doc: &str) {
        let mut fast = Tokenizer::new(doc);
        let mut slow = xmlparser::Tokenizer::from(doc);
        let mut i = 0;
        loop {
            let (f, s) = (fast.next(), slow.next().map(|t| t.map(Tok::from)));
            assert_eq!(f.is_some(), s.is_some(), "token {i} of {doc:?}");
            if let (Some(Ok(f)), Some(Ok(s))) = (&f, &s) {
                assert_eq!(positions(doc, f), positions(doc, s), "token {i} of {doc:?}");
            }
            assert_eq!(
                fast.offset(),
                slow.stream().pos(),
                "offset after token {i} of {doc:?}"
            );
            if f.is_none() {
                break;
            }
            i += 1;
        }
    }

    #[test]
    fn offset_agrees_with_xmlparser() {
        for doc in [
            "<?xml version=\"1.0\"?><r><a>t</a><b/><c><d>1</d></c>\n</r>\n",
            "<r><a x=\"1\">t</a><!-- c --></r>",
            "<r>\u{0}</r>",
            "<r></r>  \r\n\t",
            "<r><a>t</a>",
            "<r/>\n",
        ] {
            assert_offsets_agree(doc);
        }
    }

    proptest! {
        // The default 256 cases often miss documents that end with whitespace after the root element.
        #![proptest_config(ProptestConfig::with_cases(5_000))]

        #[test]
        fn offsets_agree_with_xmlparser_on_generated_documents(
            pro in prolog(),
            body in proptest::collection::vec(piece(), 0..24),
            epi in epilog(),
        ) {
            assert_offsets_agree(&format!("{pro}{}{epi}", body.concat()));
        }
    }

    fn assert_same(doc: &str) {
        assert_eq!(fast(doc).0, reference(doc), "document: {doc:?}");
    }

    // Pieces that build documents ranging from ordinary to hostile.
    fn piece() -> impl Strategy<Value = String> {
        prop_oneof![
            6 => prop::sample::select(vec!["<a>", "<b>", "<Item>", "<x-y.z>", "<_k>", "<a1>"]).prop_map(String::from),
            6 => prop::sample::select(vec!["</a>", "</b>", "</Item>", "</x-y.z>", "</_k>", "</a1>"]).prop_map(String::from),
            3 => prop::sample::select(vec!["<e/>", "<Empty/>", "<a />", "<a/ >"]).prop_map(String::from),
            6 => "[ -~]{0,8}",
            2 => prop::sample::select(vec![" ", "\n", "\t", "\r\n", "  \n  "]).prop_map(String::from),
            2 => prop::sample::select(vec!["&amp;", "&lt;", "&#x41;", "&bogus;", "&"]).prop_map(String::from),
            1 => prop::sample::select(vec!["é", "日本語", "\u{1F600}", "\u{FFFE}", "\u{FFFF}", "\u{FFFD}", "\u{7F}", "\u{85}"]).prop_map(String::from),
            1 => prop::sample::select(vec!["\u{0}", "\u{1}", "\u{8}", "\u{B}", "\u{1F}"]).prop_map(String::from),
            1 => prop::sample::select(vec!["]]>", "]]", ">", "]", "<", "<<", "/", ":", "\"", "'"]).prop_map(String::from),
            1 => prop::sample::select(vec!["<!-- c -->", "<!--", "<![CDATA[x]]>", "<![CDATA[", "<?pi x?>", "<?xml version=\"1.0\"?>", "<!DOCTYPE a>", "<!x>"]).prop_map(String::from),
            1 => prop::sample::select(vec!["<a x=\"1\">", "<a x='1'/>", "<p:a>", "</p:a>", "<p:a q:r=\"s\"/>", "<:a>", "<a:b:c>", "<1>", "<-a>", "<é>", "</é>", "<a\u{0}>"]).prop_map(String::from),
        ]
    }

    fn element() -> impl Strategy<Value = String> {
        let name = prop::sample::select(vec!["Key", "a", "Item", "x-y.z", "_k", "N1", "e"]);
        let text = "[a-zA-Z0-9 .,;/&:\n\t\"'=>é日-]{0,10}";
        let leaf = prop_oneof![
            text.prop_map(|t| t),
            name.clone().prop_map(|n| format!("<{n}/>")),
            (name.clone(), text).prop_map(|(n, t)| format!("<{n}>{t}</{n}>")),
        ];
        leaf.prop_recursive(4, 40, 5, move |inner| {
            (name.clone(), proptest::collection::vec(inner, 0..5))
                .prop_map(|(n, kids)| format!("<{n}>{}</{n}>", kids.concat()))
        })
    }

    fn prolog() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec![
            "",
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>",
            "<?xml version=\"1.0\"?>\n",
            "\u{FEFF}",
            "<!-- lead --><r>",
            "<!DOCTYPE r><r>",
            "<r xmlns=\"urn:x\">",
            "<?xml version=\"1.0\"?><r xmlns=\"urn:x\" a='b'>",
            "<r>",
            "<r/>",
            "<r",
            "<r a>",
            "<r a=\"1\"",
            "text<r>",
        ])
    }

    fn epilog() -> impl Strategy<Value = &'static str> {
        prop::sample::select(vec![
            "</r>",
            "</r>\n",
            "</r>  \r\n\t",
            "</r><!-- t -->",
            "</r><?p x?>",
            "</r>junk",
            "</r></r>",
            "</r",
            "",
            "</r>\u{0}",
            "</r><r/>",
        ])
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(30_000))]

        #[test]
        fn agrees_with_xmlparser(
            pro in prolog(),
            body in proptest::collection::vec(piece(), 0..24),
            epi in epilog(),
        ) {
            let doc = format!("{pro}{}{epi}", body.concat());
            prop_assert_eq!(fast(&doc).0, reference(&doc), "document: {:?}", doc);
        }

        // Well-formed documents of the shape API responses have, mostly inside the fast subset.
        #[test]
        fn agrees_with_xmlparser_on_wellformed_documents(
            body in element(),
            tail in prop::sample::select(vec!["", "\n", " \r\n\t", "<!-- t -->"]),
        ) {
            let doc = format!("<?xml version=\"1.0\"?><r xmlns=\"urn:x\">{body}</r>{tail}");
            prop_assert_eq!(fast(&doc).0, reference(&doc), "document: {:?}", doc);
        }

        // Single-character edits of a valid document: every prefix and every damaged position.
        #[test]
        fn agrees_with_xmlparser_on_mutations(
            seed in 0usize..1000,
            edit in prop::sample::select(vec!['<', '>', '/', '&', ']', ':', '"', ' ', '\u{0}', 'é', '\u{FFFE}', 'a']),
            op in 0u8..3,
        ) {
            let doc = r#"<?xml version="1.0"?><R xmlns="u"><A>x &amp; y</A><B/><C><D>1</D><D>2</D></C> </R>
    "#;
            let chars: Vec<char> = doc.chars().collect();
            let i = seed % (chars.len() + 1);
            let mut m = chars.clone();
            match op {
                0 => { if i < m.len() { m[i] = edit } }
                1 => m.insert(i, edit),
                _ => { if i < m.len() { m.remove(i); } else { m.truncate(i.saturating_sub(1)) } }
            }
            let doc: String = m.into_iter().collect();
            prop_assert_eq!(fast(&doc).0, reference(&doc), "document: {:?}", doc);
        }
    }

    #[test]
    fn every_prefix_agrees() {
        let doc =
            "<?xml version=\"1.0\"?><R xmlns=\"u\"><A>x &amp; é</A><B/><C><D>1</D></C>\n</R>\n";
        for end in 0..=doc.len() {
            if doc.is_char_boundary(end) {
                assert_same(&doc[..end]);
            }
        }
    }

    #[test]
    fn ordinary_documents_stay_on_the_fast_path() {
        let doc = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Name>b</Name><Prefix></Prefix><Contents><Key>a/é.dat</Key><ETag>&quot;d41d&quot;</ETag><Size>1</Size></Contents><Empty/></ListBucketResult>
"#;
        let (tokens, fell_back) = fast(doc);
        assert!(!fell_back, "fell back to xmlparser");
        assert_eq!(tokens, reference(doc));
    }

    #[test]
    fn unusual_documents_fall_back_and_still_agree() {
        for doc in [
            "<r><a x=\"1\">t</a></r>",
            "<r><!-- c --><a/></r>",
            "<r><![CDATA[x]]></r>",
            "<r><a:b>t</a:b></r>",
            "<r>a]]>b</r>",
            "<r>\u{0}</r>",
            "<r></r><!-- trailing -->",
        ] {
            let (tokens, fell_back) = fast(doc);
            assert!(fell_back, "expected fallback for {doc:?}");
            assert_eq!(tokens, reference(doc), "document: {doc:?}");
        }
    }
}
