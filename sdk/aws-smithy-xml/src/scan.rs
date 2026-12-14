/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Byte scanner for the XML fast path in `tokenizer.rs`.
//!
//! [`scan`] reads one token of element content from a byte position and reports it as positions
//! into the input. It never allocates and never panics.
//!
//! # Style
//!
//! The scanner is written as plain `while` loops over indices, without closures, iterators,
//! `Option`-returning std helpers (`get`, `find`, `windows`, ...) or arithmetic that could
//! overflow, so that it can be extracted and formally verified. It has been verified against a
//! Lean specification of the fast path (itself checked against `xmlparser`), out of tree. Keep it
//! in this style.

// Extraction tools cannot handle range `contains` or `is_empty`-style helpers from std, so these
// lints would push the code out of the plain-loop subset.
#![allow(clippy::manual_range_contains, clippy::len_zero)]

/// One token of element content, as positions into the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// Character data from the scan position up to `end`.
    Text { end: usize },
    /// `</name>`. The token ends before `next`.
    Close {
        name_start: usize,
        name_end: usize,
        next: usize,
    },
    /// `<name>`.
    Open {
        name_start: usize,
        name_end: usize,
        next: usize,
    },
    /// `<name/>`.
    Empty {
        name_start: usize,
        name_end: usize,
        next: usize,
    },
    /// Nothing but whitespace (possibly nothing) remains after the root element.
    End,
    /// Outside the fast path's subset.
    Unsupported,
}

/// [`CLASS`] bit: ordinary character data. Every byte except `<`, `]`, `0xEF` and the control
/// characters other than tab, line feed and carriage return.
const TEXT: u8 = 1;
/// [`CLASS`] bit: an ASCII XML name byte other than `:`, i.e. `[A-Za-z0-9_.-]`.
const NAME: u8 = 2;
/// [`CLASS`] bit: a byte that may start such a name, i.e. `[A-Za-z_]`.
const NAME_START: u8 = 4;

/// Byte classes, so that the scanning loops test one table entry per byte instead of a chain of
/// comparisons.
static CLASS: [u8; 256] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 1, 0, 0, // 0x00
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x10
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 3, 3, 1, // 0x20
    3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 1, 1, 0, 1, 1, 1, // 0x30
    1, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, // 0x40
    7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 1, 1, 0, 1, 7, // 0x50
    1, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, // 0x60
    7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7, 1, 1, 1, 1, 1, // 0x70
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0x80
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0x90
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0xA0
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0xB0
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0xC0
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0xD0
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, // 0xE0
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0xF0
];

pub(crate) fn is_name_start(b: u8) -> bool {
    CLASS[b as usize] & NAME_START != 0
}

/// ASCII XML name bytes, without `:`.
pub(crate) fn is_name_byte(b: u8) -> bool {
    CLASS[b as usize] & NAME != 0
}

pub(crate) fn is_xml_space(b: u8) -> bool {
    b == b' ' || b == b'\t' || b == b'\n' || b == b'\r'
}

/// The first index at or after `i` that does not hold a name byte (or `b.len()`).
pub(crate) fn skip_name_bytes(b: &[u8], i: usize) -> usize {
    let mut j = i;
    while j < b.len() && is_name_byte(b[j]) {
        j += 1;
    }
    j
}

/// The first index at or after `i` that does not hold whitespace (or `b.len()`).
pub(crate) fn skip_spaces(b: &[u8], i: usize) -> usize {
    let mut j = i;
    while j < b.len() && is_xml_space(b[j]) {
        j += 1;
    }
    j
}

/// Reads character data from `pos` up to the next `<` (or the end of the input) in one pass.
///
/// Returns [`Step::Text`] when the data has no character `xmlparser` rejects (a control
/// character other than whitespace, U+FFFE or U+FFFF) and no `]]>`, and [`Step::Unsupported`]
/// otherwise. The look-ahead for `]]>` and for U+FFFE/U+FFFF (UTF-8 `EF BF BE`/`EF BF BF`) may
/// read past the end of the data, but only bytes that cannot be `<`, so it sees the same bytes as
/// a look-ahead limited to the data would.
pub(crate) fn scan_text(b: &[u8], pos: usize) -> Step {
    let n = b.len();
    let mut i = pos;
    while i < n {
        let c = b[i];
        if CLASS[c as usize] & TEXT == 0 {
            if c == b'<' {
                break;
            }
            if c < 0x20 {
                // Tab, line feed and carriage return are `TEXT`, so this is a rejected control.
                return Step::Unsupported;
            }
            // `n - i > 2` is `i + 2 < n` without the overflow.
            if c == 0xEF {
                if n - i > 2 && b[i + 1] == 0xBF && b[i + 2] >= 0xBE {
                    return Step::Unsupported;
                }
            } else if n - i > 2 && b[i + 1] == b']' && b[i + 2] == b'>' {
                // `c` is `]`, the only other byte without `TEXT`.
                return Step::Unsupported;
            }
        }
        i += 1;
    }
    Step::Text { end: i }
}

/// Reads the token at `pos`, with `depth` elements open. `pos` must be at most `b.len()`.
pub(crate) fn scan(b: &[u8], pos: usize, depth: usize) -> Step {
    let n = b.len();
    if depth == 0 {
        // After the root element only whitespace is accepted.
        if skip_spaces(b, pos) >= n {
            return Step::End;
        }
        return Step::Unsupported;
    }
    if pos >= n {
        return Step::End;
    }
    if b[pos] != b'<' {
        return scan_text(b, pos);
    }
    // `n - pos < 2` is `pos + 1 >= n` without the overflow.
    if n - pos < 2 {
        return Step::Unsupported;
    }
    if b[pos + 1] == b'/' {
        let name_start = pos + 2;
        if name_start >= n || !is_name_start(b[name_start]) {
            return Step::Unsupported;
        }
        let name_end = skip_name_bytes(b, name_start + 1);
        if name_end >= n || b[name_end] != b'>' {
            return Step::Unsupported;
        }
        return Step::Close {
            name_start,
            name_end,
            next: name_end + 1,
        };
    }
    let name_start = pos + 1;
    if !is_name_start(b[name_start]) {
        return Step::Unsupported;
    }
    let name_end = skip_name_bytes(b, name_start + 1);
    if name_end < n && b[name_end] == b'>' {
        return Step::Open {
            name_start,
            name_end,
            next: name_end + 1,
        };
    }
    if name_end < n && b[name_end] == b'/' && n - name_end > 1 && b[name_end + 1] == b'>' {
        return Step::Empty {
            name_start,
            name_end,
            next: name_end + 2,
        };
    }
    Step::Unsupported
}

#[cfg(test)]
mod tests {
    use super::*;

    // `CLASS` is a table of literals; check every entry against the definitions it encodes.
    #[test]
    fn class_table_matches_definitions() {
        for b in 0..=255u8 {
            let text = (b >= 0x20 && b != b'<' && b != b']' && b != 0xEF)
                || b == b'\t'
                || b == b'\n'
                || b == b'\r';
            let name_start = b.is_ascii_alphabetic() || b == b'_';
            let name = name_start || b.is_ascii_digit() || b == b'-' || b == b'.';
            assert_eq!(CLASS[b as usize] & TEXT != 0, text, "TEXT for {b:#04x}");
            assert_eq!(is_name_start(b), name_start, "NAME_START for {b:#04x}");
            assert_eq!(is_name_byte(b), name, "NAME for {b:#04x}");
        }
    }

    #[test]
    fn scan_text_examples() {
        assert_eq!(scan_text(b"abc<d", 0), Step::Text { end: 3 });
        assert_eq!(scan_text(b"abc", 0), Step::Text { end: 3 });
        assert_eq!(scan_text(b"a]]b<", 0), Step::Text { end: 4 });
        assert_eq!(scan_text(b"a]]><", 0), Step::Unsupported);
        // `]]` then `<`: the look-ahead past the data sees `<`, not `>`.
        assert_eq!(scan_text(b"a]]<>", 0), Step::Text { end: 3 });
        assert_eq!(scan_text(b"\xEF\xBF\xBD<", 0), Step::Text { end: 3 });
        assert_eq!(scan_text(b"\xEF\xBF\xBE", 0), Step::Unsupported);
        assert_eq!(scan_text(b"tab\tok\r\n<", 0), Step::Text { end: 8 });
        assert_eq!(scan_text(b"bell\x07<", 0), Step::Unsupported);
    }
}
