/*
 * Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use crate::{DocumentTrait, ShapeId, StringTrait, Trait};
use aws_smithy_types::Document;
use std::borrow::Borrow;
use std::sync::Arc;

/// The static entries of a [`TraitMap`], each under the ID of its trait.
type StaticTraits = Box<[(&'static str, Box<dyn Trait>)]>;

/// The runtime entries of a [`TraitMap`], each under the ID of its trait.
type RuntimeDocuments = Box<[(Arc<str>, Document)]>;

/// A map's static or runtime entries, taken out of it to be changed.
///
/// Dropping this stores them back, including while a panic unwinds, so a panic in a caller's
/// iterator or a trait's `Drop` can't drop entries the map already had.
struct TakenEntries<'a, T> {
    slot: &'a mut Option<Box<[T]>>,
    entries: Vec<T>,
}

impl<'a, T> TakenEntries<'a, T> {
    fn take(slot: &'a mut Option<Box<[T]>>) -> Self {
        // Converting the boxed slice to a `Vec` does not reallocate.
        let entries = slot.take().map_or_else(Vec::new, Vec::from);
        Self { slot, entries }
    }
}

impl<T> Drop for TakenEntries<'_, T> {
    fn drop(&mut self) {
        let entries = std::mem::take(&mut self.entries);
        // Shrinks only when an entry was removed or replaced another, or the size hint was
        // low.
        *self.slot = (!entries.is_empty()).then(|| entries.into_boxed_slice());
    }
}

/// Removes the entry with ID `fqn` from `slot`, the map's `traits` or `documents`, if there
/// is one. It takes a field rather than the map so that it can run while a
/// [`TakenEntries`] holds the other field.
fn remove_entry<K: Borrow<str>, V>(slot: &mut Option<Box<[(K, V)]>>, fqn: &str) {
    // `retain` keeps the vector valid if dropping the removed value panics, and the guard
    // stores the rest back. Neither conversion reallocates unless an entry is removed.
    TakenEntries::take(slot)
        .entries
        .retain(|(id, _)| Borrow::<str>::borrow(id) != fqn);
}

/// A map of traits keyed by their Shape ID.
///
/// This provides efficient lookup of traits during serialization and deserialization.
///
/// # Static and runtime entries
///
/// A map holds at most one entry per trait, of two possible kinds:
///
/// - A **static entry** is a typed `Box<dyn Trait>`, inserted with
///   [`insert`](Self::insert), [`extend`](Extend::extend), or
///   [`from_iter`](FromIterator::from_iter) under its [`Trait::trait_id`], which is
///   `'static`. Generated code inserts these.
/// - A **runtime entry** is a [`Document`] value, inserted with
///   [`insert_runtime_document`](Self::insert_runtime_document) or
///   [`extend_runtime_documents`](Self::extend_runtime_documents) under a shape ID the
///   map holds as an `Arc<str>`. A map built from a model loaded at runtime uses these,
///   because its trait IDs are not `'static`.
///
/// Inserting either kind replaces an entry of either kind with the same ID.
/// [`get`](Self::get) and [`get_as`](Self::get_as) return only static entries.
/// [`resolve`](Self::resolve) returns either kind.
/// [`contains`](Self::contains), [`len`](Self::len), and [`is_empty`](Self::is_empty)
/// count both.
///
/// # Reading a trait from either kind
///
/// Generated code stores a trait as an [`AnnotationTrait`](crate::AnnotationTrait), a
/// [`StringTrait`], or a [`DocumentTrait`], and a map built at runtime stores the same
/// trait as a document. Three lookups read both the same way:
///
/// - [`contains`](Self::contains) for whether a trait, such as an annotation trait, is
///   present;
/// - [`string`](Self::string) for a trait whose value is a string; and
/// - [`document`](Self::document) for a trait whose value is structured.
///
/// ```
/// use aws_smithy_schema::{shape_id, AnnotationTrait, StringTrait, Trait, TraitMap};
/// use aws_smithy_types::Document;
///
/// // As generated code stores `@required` and `@error("server")`...
/// let generated: TraitMap = [
///     Box::new(AnnotationTrait::new(shape_id!("smithy.api", "required"))) as Box<dyn Trait>,
///     Box::new(StringTrait::new(shape_id!("smithy.api", "error"), "server")),
/// ]
/// .into_iter()
/// .collect();
///
/// // ...and as a map built from a model loaded at runtime stores them.
/// let mut runtime = TraitMap::new();
/// runtime.extend_runtime_documents([
///     ("smithy.api#required", Document::Object(Default::default())),
///     ("smithy.api#error", Document::String("server".into())),
/// ]);
///
/// for traits in [&generated, &runtime] {
///     assert!(traits.contains_fqn("smithy.api#required"));
///     assert_eq!(traits.string_fqn("smithy.api#error"), Some("server"));
/// }
/// ```
///
/// # Cross-lifetime lookup
///
/// Every lookup is by fully qualified name. The accessors that take a shape ID accept
/// `&ShapeId<'_>` of any lifetime, so runtime-built shape IDs (e.g. parsed from a
/// wire-format `__type` field) find entries stored under `'static` IDs, and each has an
/// `_fqn` companion that takes the name as a `&str`.
#[derive(Debug)]
pub struct TraitMap {
    // Static entries, each under the ID its trait reports. A shape has few traits (one or
    // two in generated code, at most four per schema in the EC2, S3, and SQS models), so
    // an exact-size slice is smaller than a `HashMap`, which needs a header and at least
    // four buckets, and a scan is faster than hashing the ID. Its `Option` lets `EMPTY`
    // and `new` be `const`.
    traits: Option<StaticTraits>,
    // Runtime entries, laid out like `traits`. The IDs are `Arc`s so that maps built from
    // one model can share one allocation per distinct trait ID.
    //
    // The two slices never hold the same ID, and each holds an ID at most once.
    //
    // Either field could be a `Vec`, which would let inserts grow it in place: repeated
    // single inserts would reallocate amortized rather than every time, and changing it would
    // not need to take the entries out of the map, as `TakenEntries` does. Each `Vec`
    // costs 8 more bytes per map (24 rather than 16), plus any spare capacity, which is why
    // these are boxed slices. The fields are private, so switching in either direction is
    // not a breaking change; update `trait_map_size_stays_within_its_budget` and the
    // "allocate once" docs with it.
    documents: Option<RuntimeDocuments>,
}

impl Default for TraitMap {
    fn default() -> Self {
        Self::new()
    }
}

impl TraitMap {
    /// An empty trait map for use in const contexts (e.g. prelude schemas).
    pub const EMPTY: Self = Self {
        traits: None,
        documents: None,
    };

    /// Creates a new empty TraitMap. It allocates nothing until a trait is inserted.
    pub const fn new() -> Self {
        Self::EMPTY
    }

    /// Inserts a typed trait, replacing any entry with the same ID.
    ///
    /// Each call reallocates the map's static entries, so to add several, prefer
    /// [`extend`](Extend::extend) or [`collect`](Iterator::collect), which allocate once.
    pub fn insert(&mut self, trait_obj: Box<dyn Trait>) {
        self.extend([trait_obj]);
    }

    /// Inserts a runtime entry: a trait whose value is a document, under a shape ID the
    /// map holds, replacing any entry with the same ID.
    ///
    /// `id` is the trait's absolute shape ID, such as `"smithy.api#required"`. It is
    /// not validated. Use this for traits whose IDs are not `'static`, such as those of
    /// a model loaded at runtime; [`insert`](Self::insert) requires a `'static` ID.
    ///
    /// Passing an `Arc<str>` stores it without allocating, so many maps can share one
    /// allocation per distinct trait ID; a `&str` or `String` is copied into a new one.
    /// Each call reallocates the map's documents, so to add several prefer
    /// [`extend_runtime_documents`](Self::extend_runtime_documents), which allocates once.
    ///
    /// ```
    /// use aws_smithy_schema::{ResolvedTrait, TraitMap};
    /// use aws_smithy_types::Document;
    ///
    /// // A trait ID that only exists at runtime.
    /// let id = String::from("example#owner");
    /// let mut traits = TraitMap::new();
    /// traits.insert_runtime_document(id.as_str(), Document::String("team".into()));
    /// drop(id);
    ///
    /// let resolved = traits.resolve_fqn("example#owner");
    /// assert!(matches!(resolved, Some(ResolvedTrait::Document(Document::String(owner))) if owner == "team"));
    /// // `get` returns only static entries.
    /// assert!(traits.get_fqn("example#owner").is_none());
    /// ```
    pub fn insert_runtime_document(&mut self, id: impl Into<Arc<str>>, value: Document) {
        self.extend_runtime_documents([(id, value)]);
    }

    /// Inserts several runtime entries, as
    /// [`insert_runtime_document`](Self::insert_runtime_document) does for one, in order:
    /// a later entry replaces an earlier one with the same ID.
    ///
    /// When `documents` reports its exact length, as an array or a `Vec` does, and every
    /// ID is new to the map, this allocates the map's documents once. If `documents`
    /// panics, the map keeps its entries and those inserted before the panic.
    ///
    /// ```
    /// use aws_smithy_schema::TraitMap;
    /// use aws_smithy_types::Document;
    /// use std::sync::Arc;
    ///
    /// // One allocation for an ID shared by many maps.
    /// let required: Arc<str> = Arc::from("smithy.api#required");
    /// let maps: Vec<TraitMap> = (0..3)
    ///     .map(|_| {
    ///         let mut traits = TraitMap::new();
    ///         traits.extend_runtime_documents([
    ///             (required.clone(), Document::Object(Default::default())),
    ///             (Arc::from("example#owner"), Document::String("team".into())),
    ///         ]);
    ///         traits
    ///     })
    ///     .collect();
    /// assert_eq!(Arc::strong_count(&required), 4);
    /// assert!(maps.iter().all(|traits| traits.len() == 2));
    /// ```
    pub fn extend_runtime_documents<K: Into<Arc<str>>>(
        &mut self,
        documents: impl IntoIterator<Item = (K, Document)>,
    ) {
        let documents = documents.into_iter();
        let mut taken = TakenEntries::take(&mut self.documents);
        taken.entries.reserve_exact(documents.size_hint().0);
        for (id, value) in documents {
            let id = id.into();
            remove_entry(&mut self.traits, &id);
            match taken.entries.iter_mut().find(|entry| entry.0 == id) {
                Some(entry) => entry.1 = value,
                None => taken.entries.push((id, value)),
            }
        }
        // Dropping `taken` stores the entries back in the map.
    }

    /// Gets a static entry by its Shape ID.
    ///
    /// Accepts a [`ShapeId`] of any lifetime — lookup is by fully
    /// qualified name. A `ShapeId<'static>` constructed via the
    /// `shape_id!` macro and a runtime-built `ShapeId<'_>` with the
    /// same FQN resolve to the same entry.
    ///
    /// Returns `None` for a runtime entry; use [`resolve`](Self::resolve) to
    /// find an entry of either kind.
    pub fn get(&self, id: &ShapeId<'_>) -> Option<&dyn Trait> {
        self.get_fqn(id.as_str())
    }

    /// Looks up a static entry by its fully qualified name (e.g.
    /// `"smithy.api#sensitive"`).
    ///
    /// Equivalent to [`Self::get`] when the caller already has the FQN
    /// as a string slice — for example, after extracting the
    /// `__type` field from a JSON document.
    ///
    /// # Example
    ///
    /// ```
    /// use aws_smithy_schema::traits::JsonNameTrait;
    /// use aws_smithy_schema::{shape_id, ShapeId, TraitMap};
    ///
    /// let mut traits = TraitMap::new();
    /// traits.insert(Box::new(JsonNameTrait::new("custom_name")));
    ///
    /// // Cross-lifetime: a static-lifetime ShapeId from `shape_id!` and a
    /// // runtime-built ShapeId<'_> with the same FQN resolve to the same
    /// // entry. The companion `_fqn` accessor takes `&str` directly.
    /// assert!(traits.get(&shape_id!("smithy.api", "jsonName")).is_some());
    /// assert!(traits.get_fqn("smithy.api#jsonName").is_some());
    /// ```
    pub fn get_fqn(&self, fqn: &str) -> Option<&dyn Trait> {
        self.traits
            .as_deref()?
            .iter()
            .find(|(id, _)| *id == fqn)
            .map(|(_, value)| value.as_ref())
    }

    /// The static entry with shape ID `id`, if it is a `T`.
    ///
    /// Returns `None` if there is no static entry with that ID or it is a different type.
    /// One type, such as [`AnnotationTrait`](crate::AnnotationTrait) or [`StringTrait`], can
    /// hold many traits, each found by its own ID:
    ///
    /// ```
    /// use aws_smithy_schema::{shape_id, StringTrait, TraitMap};
    ///
    /// let owner = shape_id!("example", "owner");
    /// let mut traits = TraitMap::new();
    /// traits.insert(Box::new(StringTrait::new(owner.clone(), "team")));
    ///
    /// assert_eq!(traits.get_as::<StringTrait>(&owner).unwrap().value(), "team");
    /// assert!(traits.get_as::<StringTrait>(&shape_id!("example", "other")).is_none());
    /// ```
    pub fn get_as<T: Trait>(&self, id: &ShapeId<'_>) -> Option<&T> {
        self.get_as_fqn(id.as_str())
    }

    /// The static entry with fully qualified name `fqn`, if it is a `T`. See
    /// [`get_as`](Self::get_as).
    pub fn get_as_fqn<T: Trait>(&self, fqn: &str) -> Option<&T> {
        self.get_fqn(fqn)?.as_any().downcast_ref()
    }

    /// The entry with shape ID `id`, of either kind.
    ///
    /// Accepts a [`ShapeId`] of any lifetime; see [`Self::get`].
    pub fn resolve(&self, id: &ShapeId<'_>) -> Option<ResolvedTrait<'_>> {
        self.resolve_fqn(id.as_str())
    }

    /// The entry with fully qualified name `fqn`, of either kind. See
    /// [`resolve`](Self::resolve).
    pub fn resolve_fqn(&self, fqn: &str) -> Option<ResolvedTrait<'_>> {
        if let Some(value) = self.get_fqn(fqn) {
            return Some(ResolvedTrait::Typed(value));
        }
        self.documents
            .as_deref()?
            .iter()
            .find(|(id, _)| &**id == fqn)
            .map(|(_, document)| ResolvedTrait::Document(document))
    }

    /// The value of the trait with shape ID `id`, if it is stored as a document: a runtime
    /// entry, or a static [`DocumentTrait`].
    ///
    /// This reads a trait the same way from a map built by generated code, which stores
    /// structured trait values as `DocumentTrait`s, and from one built at runtime with
    /// [`insert_runtime_document`](Self::insert_runtime_document). Other static entries,
    /// such as an [`AnnotationTrait`](crate::AnnotationTrait), are `None`; see
    /// [Reading a trait from either kind](Self#reading-a-trait-from-either-kind).
    ///
    /// Accepts a [`ShapeId`] of any lifetime; see [`Self::get`].
    pub fn document(&self, id: &ShapeId<'_>) -> Option<&Document> {
        self.document_fqn(id.as_str())
    }

    /// The value of the trait with fully qualified name `fqn`, if it is stored as a
    /// document. See [`document`](Self::document).
    pub fn document_fqn(&self, fqn: &str) -> Option<&Document> {
        match self.resolve_fqn(fqn)? {
            ResolvedTrait::Typed(value) => value
                .as_any()
                .downcast_ref::<DocumentTrait>()
                .map(DocumentTrait::value),
            ResolvedTrait::Document(document) => Some(document),
        }
    }

    /// The value of the trait with shape ID `id`, if it is a string: a static
    /// [`StringTrait`], or a string [document](Self::document) of either kind.
    ///
    /// This reads a string trait, such as `@error`, the same way from a map built by
    /// generated code, which stores it as a `StringTrait`, and from one built at runtime,
    /// which stores it as a [`Document::String`]. Other static entries, such as
    /// [`JsonNameTrait`](crate::traits::JsonNameTrait), are `None`.
    ///
    /// Accepts a [`ShapeId`] of any lifetime; see [`Self::get`].
    pub fn string(&self, id: &ShapeId<'_>) -> Option<&str> {
        self.string_fqn(id.as_str())
    }

    /// The value of the trait with fully qualified name `fqn`, if it is a string. See
    /// [`string`](Self::string).
    pub fn string_fqn(&self, fqn: &str) -> Option<&str> {
        match self.resolve_fqn(fqn)? {
            ResolvedTrait::Typed(value) => {
                let value = value.as_any();
                match value.downcast_ref::<StringTrait>() {
                    Some(string) => Some(string.value()),
                    None => value.downcast_ref::<DocumentTrait>()?.value().as_string(),
                }
            }
            ResolvedTrait::Document(document) => document.as_string(),
        }
    }

    /// Returns true if the map contains a trait with the given Shape ID, of either kind.
    ///
    /// Accepts a [`ShapeId`] of any lifetime; see [`Self::get`].
    pub fn contains(&self, id: &ShapeId<'_>) -> bool {
        self.contains_fqn(id.as_str())
    }

    /// Returns true if the map contains a trait with the given fully
    /// qualified name, of either kind. See [`Self::get_fqn`].
    pub fn contains_fqn(&self, fqn: &str) -> bool {
        self.get_fqn(fqn).is_some()
            || self
                .documents
                .as_deref()
                .is_some_and(|documents| documents.iter().any(|(id, _)| &**id == fqn))
    }

    /// Returns the number of traits in the map, of either kind.
    pub fn len(&self) -> usize {
        self.traits.as_deref().map_or(0, <[_]>::len)
            + self.documents.as_deref().map_or(0, <[_]>::len)
    }

    /// Returns true if the map is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Inserts static entries, as [`TraitMap::insert`] does for one, in order: a later trait
/// replaces an earlier one with the same ID.
///
/// When the iterator reports its exact length, as an array or a `Vec` does, and every ID is
/// new to the map, this allocates the map's static entries once. If the iterator panics, the
/// map keeps its entries and those inserted before the panic.
impl Extend<Box<dyn Trait>> for TraitMap {
    fn extend<I: IntoIterator<Item = Box<dyn Trait>>>(&mut self, traits: I) {
        let traits = traits.into_iter();
        let mut taken = TakenEntries::take(&mut self.traits);
        taken.entries.reserve_exact(traits.size_hint().0);
        for value in traits {
            // `as_str` returns the ID's own `'static` string, not a borrow of `value`.
            let id = value.trait_id().as_str();
            remove_entry(&mut self.documents, id);
            match taken.entries.iter_mut().find(|entry| entry.0 == id) {
                Some(entry) => entry.1 = value,
                None => taken.entries.push((id, value)),
            }
        }
        // Dropping `taken` stores the entries back in the map.
    }
}

/// Builds a map of static entries in one allocation, as generated code does:
///
/// ```
/// use aws_smithy_schema::{shape_id, AnnotationTrait, StringTrait, Trait, TraitMap};
///
/// let traits: [Box<dyn Trait>; 2] = [
///     Box::new(AnnotationTrait::new(shape_id!("smithy.api", "required"))),
///     Box::new(StringTrait::new(shape_id!("smithy.api", "error"), "client")),
/// ];
/// let traits = TraitMap::from_iter(traits);
/// assert_eq!(traits.len(), 2);
/// assert!(traits.contains_fqn("smithy.api#required"));
/// assert_eq!(traits.string_fqn("smithy.api#error"), Some("client"));
/// ```
///
/// See [`Extend`](#impl-Extend<Box<dyn+Trait>>-for-TraitMap) for duplicate IDs.
impl FromIterator<Box<dyn Trait>> for TraitMap {
    fn from_iter<I: IntoIterator<Item = Box<dyn Trait>>>(traits: I) -> Self {
        let mut map = Self::new();
        map.extend(traits);
        map
    }
}

/// An entry of a [`TraitMap`], of either kind, returned by [`TraitMap::resolve`].
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum ResolvedTrait<'a> {
    /// A static entry: a typed value, inserted with [`TraitMap::insert`].
    Typed(&'a dyn Trait),
    /// A runtime entry: a document, inserted with [`TraitMap::insert_runtime_document`]
    /// or [`TraitMap::extend_runtime_documents`].
    Document(&'a Document),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::traits::{JsonNameTrait, SensitiveTrait};
    use crate::{shape_id, AnnotationTrait, StringTrait};
    use aws_smithy_types::Number;

    /// A shape ID borrowing strings that only exist at runtime.
    fn runtime_id(fqn: &str) -> ShapeId<'_> {
        let (namespace, name) = fqn.split_once('#').unwrap();
        ShapeId::from_parts(fqn, namespace, name)
    }

    #[test]
    fn typed_lookups_check_the_id_and_the_type() {
        let (a, b, s) = (
            shape_id!("ex", "a"),
            shape_id!("ex", "b"),
            shape_id!("ex", "s"),
        );
        let mut traits = TraitMap::new();
        traits.insert(Box::new(AnnotationTrait::new(a.clone())));
        traits.insert(Box::new(AnnotationTrait::new(b.clone())));
        traits.insert(Box::new(StringTrait::new(s.clone(), "v")));

        // One generic wrapper type holds several traits, each found by its own ID.
        let found_a = traits.get_as::<AnnotationTrait>(&a).unwrap();
        let found_b = traits.get_as::<AnnotationTrait>(&b).unwrap();
        assert_eq!(found_a.trait_id(), &a);
        assert_eq!(found_b.trait_id(), &b);
        assert!(traits.get_as::<StringTrait>(&a).is_none());
        assert!(traits
            .get_as::<AnnotationTrait>(&shape_id!("ex", "missing"))
            .is_none());

        let owned = String::from("ex#s");
        let value = |t: &StringTrait| t.value().to_owned();
        assert_eq!(
            traits.get_as::<StringTrait>(&runtime_id(&owned)).map(value),
            Some("v".into())
        );
        assert_eq!(
            traits.get_as_fqn::<StringTrait>("ex#s").map(value),
            Some("v".into())
        );
        assert!(traits.get_as_fqn::<AnnotationTrait>("ex#s").is_none());
    }

    #[test]
    fn get_as_requires_the_stored_type() {
        // `@sensitive` stored as a generic annotation, as generated code stores annotation
        // traits, is present, but is not a `SensitiveTrait`.
        let mut traits = TraitMap::new();
        traits.insert(Box::new(AnnotationTrait::new(SensitiveTrait::TRAIT_ID)));
        assert!(traits.contains(&SensitiveTrait::TRAIT_ID));
        assert!(traits
            .get_as::<SensitiveTrait>(&SensitiveTrait::TRAIT_ID)
            .is_none());
        assert!(traits
            .get_as::<AnnotationTrait>(&SensitiveTrait::TRAIT_ID)
            .is_some());
    }

    /// Every `Document` variant, including nested values.
    fn documents() -> Vec<(&'static str, Document)> {
        let object = Document::Object(
            [
                ("list".to_owned(), Document::Array(vec![Document::Null])),
                ("flag".to_owned(), Document::Bool(false)),
            ]
            .into(),
        );
        vec![
            ("ex#object", object),
            (
                "ex#array",
                Document::Array(vec![Document::String("a".into())]),
            ),
            ("ex#pos", Document::Number(Number::PosInt(u64::MAX))),
            ("ex#neg", Document::Number(Number::NegInt(i64::MIN))),
            ("ex#float", Document::Number(Number::Float(1.5))),
            ("ex#string", Document::String("value".into())),
            ("ex#bool", Document::Bool(true)),
            ("ex#null", Document::Null),
        ]
    }

    #[test]
    fn runtime_entries_are_found_by_runtime_ids() {
        let mut traits = TraitMap::new();
        for (id, value) in documents() {
            // The map owns its copy of the ID.
            traits.insert_runtime_document(String::from(id), value);
        }
        assert_eq!(traits.len(), documents().len());
        for (id, expected) in documents() {
            let owned = String::from(id);
            let id = runtime_id(&owned);
            assert_eq!(traits.document(&id), Some(&expected), "{owned}");
            assert_eq!(traits.document_fqn(&owned), Some(&expected), "{owned}");
            assert!(
                matches!(traits.resolve(&id), Some(ResolvedTrait::Document(d)) if *d == expected),
                "{owned}"
            );
            assert!(matches!(
                traits.resolve_fqn(&owned),
                Some(ResolvedTrait::Document(_))
            ));
            assert!(traits.contains(&id) && traits.contains_fqn(&owned));
            // Typed lookups see only static entries.
            assert!(traits.get(&id).is_none() && traits.get_fqn(&owned).is_none());
            assert!(traits.get_as::<DocumentTrait>(&id).is_none());
        }
        assert!(traits.resolve_fqn("ex#missing").is_none());
        assert!(traits.document(&shape_id!("ex", "missing")).is_none());
        assert!(traits.document_fqn("ex#missing").is_none());
    }

    #[test]
    fn document_reads_document_traits_too() {
        let (doc, string, annotation) = (
            shape_id!("ex", "doc"),
            shape_id!("ex", "string"),
            shape_id!("ex", "annotation"),
        );
        let mut traits = TraitMap::new();
        traits.insert(Box::new(DocumentTrait::new(
            doc.clone(),
            Document::Bool(true),
        )));
        traits.insert(Box::new(StringTrait::new(string.clone(), "v")));
        traits.insert(Box::new(AnnotationTrait::new(annotation.clone())));
        assert_eq!(traits.document(&doc), Some(&Document::Bool(true)));
        assert_eq!(traits.document_fqn("ex#doc"), Some(&Document::Bool(true)));
        assert!(matches!(
            traits.resolve(&doc),
            Some(ResolvedTrait::Typed(_))
        ));
        // Other static entries are not converted.
        assert!(traits.document(&string).is_none());
        assert!(traits.document_fqn("ex#string").is_none());
        assert!(traits.document(&annotation).is_none());
    }

    #[test]
    fn the_last_insertion_wins_across_kinds() {
        let id = shape_id!("ex", "t");
        let mut traits = TraitMap::new();
        traits.insert(Box::new(AnnotationTrait::new(id.clone())));
        traits.insert_runtime_document("ex#t", Document::Bool(true));
        assert_eq!(traits.len(), 1);
        assert!(traits.get(&id).is_none());
        assert_eq!(traits.document(&id), Some(&Document::Bool(true)));

        traits.insert(Box::new(DocumentTrait::new(id.clone(), Document::Null)));
        assert_eq!(traits.len(), 1);
        assert!(matches!(traits.resolve(&id), Some(ResolvedTrait::Typed(_))));
        assert_eq!(traits.document(&id), Some(&Document::Null));

        traits.insert_runtime_document("ex#t", Document::Bool(false));
        assert_eq!(traits.len(), 1);
        assert_eq!(traits.document(&id), Some(&Document::Bool(false)));

        // Same-kind replacement keeps one entry too.
        traits.insert_runtime_document("ex#t", Document::Null);
        assert_eq!(traits.len(), 1);
        assert_eq!(traits.document(&id), Some(&Document::Null));
    }

    #[test]
    fn extend_shares_ids_and_keeps_the_last_value() {
        let required: Arc<str> = Arc::from("smithy.api#required");
        let mut traits = TraitMap::new();
        traits.extend_runtime_documents([
            (required.clone(), Document::Null),
            (Arc::from("ex#owner"), Document::String("a".into())),
            (required.clone(), Document::Bool(true)),
        ]);
        assert_eq!(traits.len(), 2);
        assert_eq!(
            traits.document(&shape_id!("smithy.api", "required")),
            Some(&Document::Bool(true))
        );
        // The map keeps one of the shared IDs and allocated none of its own.
        assert_eq!(Arc::strong_count(&required), 2);
        let stored = &traits.documents.as_deref().unwrap()[0].0;
        assert!(Arc::ptr_eq(stored, &required));

        // A later call replaces earlier runtime and static entries with the same IDs.
        traits.insert(Box::new(AnnotationTrait::new(shape_id!("ex", "typed"))));
        traits.extend_runtime_documents(vec![
            ("ex#owner", Document::String("b".into())),
            ("ex#typed", Document::Null),
        ]);
        assert_eq!(traits.len(), 3);
        assert_eq!(
            traits.document(&shape_id!("ex", "owner")),
            Some(&Document::String("b".into()))
        );
        assert!(traits.get_fqn("ex#typed").is_none());

        drop(traits);
        assert_eq!(Arc::strong_count(&required), 1);

        // Replacing the last runtime entry with a static one leaves no empty slice.
        let mut traits = TraitMap::new();
        traits.insert_runtime_document("ex#t", Document::Null);
        traits.insert(Box::new(AnnotationTrait::new(shape_id!("ex", "t"))));
        assert!(traits.documents.is_none());
        assert_eq!(traits.len(), 1);
    }

    #[test]
    fn extend_runtime_documents_keeps_existing_entries_on_panic() {
        let mut traits = TraitMap::new();
        traits.insert_runtime_document("ex#kept", Document::Bool(true));
        traits.insert(Box::new(AnnotationTrait::new(shape_id!("ex", "typed"))));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            traits.extend_runtime_documents((0..2).map(|i| {
                if i == 1 {
                    panic!("iterator panics");
                }
                ("ex#typed", Document::Null)
            }));
        }));
        assert!(result.is_err());
        // The existing entry is kept, and the one inserted before the panic replaced the
        // static entry with its ID.
        assert_eq!(traits.len(), 2);
        assert_eq!(traits.document_fqn("ex#kept"), Some(&Document::Bool(true)));
        assert_eq!(traits.document_fqn("ex#typed"), Some(&Document::Null));
        assert!(traits.get_fqn("ex#typed").is_none());
    }

    #[test]
    fn existing_traits_survive_a_panicking_extend() {
        let mut map = TraitMap::new();
        map.insert(Box::new(StringTrait::new(shape_id!("ex", "a"), "keep")));
        map.insert_runtime_document("ex#b", Document::Null);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.extend((0..2).map(|i| -> Box<dyn Trait> {
                match i {
                    0 => Box::new(StringTrait::new(shape_id!("ex", "b"), "new")),
                    _ => panic!("boom"),
                }
            }));
        }));
        assert!(result.is_err());
        // The existing entry is kept, and the one inserted before the panic replaced the
        // runtime entry with its ID.
        assert_eq!(map.len(), 2);
        assert_eq!(map.string_fqn("ex#a"), Some("keep"));
        assert!(map.get_as_fqn::<StringTrait>("ex#b").is_some());
    }

    /// A trait whose `Drop` panics.
    #[derive(Debug)]
    struct PanicOnDrop;

    impl Trait for PanicOnDrop {
        fn trait_id(&self) -> &ShapeId<'static> {
            static ID: ShapeId<'static> = ShapeId::from_parts("ex#panic", "ex", "panic");
            &ID
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("drop panicked");
        }
    }

    #[test]
    fn replacing_a_trait_whose_drop_panics_keeps_the_other_entries() {
        let mut map = TraitMap::new();
        map.extend([
            Box::new(StringTrait::new(shape_id!("ex", "a"), "keep")) as Box<dyn Trait>,
            Box::new(PanicOnDrop),
        ]);
        map.insert_runtime_document("ex#b", Document::Null);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            map.insert_runtime_document("ex#panic", Document::Bool(true));
        }));
        assert!(result.is_err());
        // The replaced trait was dropped, and its replacement was not stored.
        assert_eq!(map.len(), 2);
        assert_eq!(map.string_fqn("ex#a"), Some("keep"));
        assert_eq!(map.document_fqn("ex#b"), Some(&Document::Null));
        assert!(!map.contains_fqn("ex#panic"));
    }

    #[test]
    fn empty_maps() {
        for traits in [TraitMap::EMPTY, TraitMap::new(), TraitMap::default()] {
            assert!(traits.is_empty());
            assert_eq!(traits.len(), 0);
            assert!(traits.resolve_fqn("ex#t").is_none());
            assert!(traits.document(&shape_id!("ex", "t")).is_none());
            assert!(!traits.contains_fqn("ex#t"));
        }
        // A const-initialized map accepts either kind.
        let mut traits = TraitMap::EMPTY;
        traits.insert_runtime_document("ex#t", Document::Null);
        assert!(!traits.is_empty());
        let mut traits = TraitMap::EMPTY;
        traits.insert(Box::new(SensitiveTrait));
        assert!(!traits.is_empty());
    }

    #[test]
    fn string_reads_string_traits_and_string_documents() {
        let mut traits = TraitMap::new();
        traits.insert(Box::new(StringTrait::new(shape_id!("ex", "string"), "a")));
        traits.insert(Box::new(DocumentTrait::new(
            shape_id!("ex", "doc"),
            Document::String("b".into()),
        )));
        traits.insert(Box::new(DocumentTrait::new(
            shape_id!("ex", "number"),
            Document::Number(Number::PosInt(1)),
        )));
        traits.insert(Box::new(AnnotationTrait::new(shape_id!(
            "ex",
            "annotation"
        ))));
        traits.insert(Box::new(JsonNameTrait::new("c")));
        traits.extend_runtime_documents([
            ("ex#runtime", Document::String("d".into())),
            ("ex#object", Document::Object(Default::default())),
        ]);
        assert_eq!(traits.string(&shape_id!("ex", "string")), Some("a"));
        let owned = String::from("ex#doc");
        assert_eq!(traits.string(&runtime_id(&owned)), Some("b"));
        assert_eq!(traits.string_fqn("ex#runtime"), Some("d"));
        for fqn in [
            "ex#number",
            "ex#annotation",
            "ex#object",
            "smithy.api#jsonName",
            "ex#missing",
        ] {
            assert!(traits.string_fqn(fqn).is_none(), "{fqn}");
        }
    }

    #[test]
    fn extend_and_collect_keep_the_last_static_value() {
        let id = shape_id!("ex", "t");
        let traits: [Box<dyn Trait>; 3] = [
            Box::new(StringTrait::new(id.clone(), "first")),
            Box::new(SensitiveTrait),
            Box::new(StringTrait::new(id.clone(), "last")),
        ];
        let mut traits = TraitMap::from_iter(traits);
        assert_eq!(traits.len(), 2);
        assert_eq!(traits.string(&id), Some("last"));
        // Entries keep their first position.
        let ids: Vec<_> = traits
            .traits
            .as_deref()
            .unwrap()
            .iter()
            .map(|e| e.0)
            .collect();
        assert_eq!(ids, ["ex#t", "smithy.api#sensitive"]);

        // A later batch replaces runtime entries with the same IDs, and allocates exactly.
        traits.insert_runtime_document("ex#runtime", Document::Null);
        traits.extend(vec![
            Box::new(AnnotationTrait::new(shape_id!("ex", "runtime"))) as Box<dyn Trait>,
            Box::new(AnnotationTrait::new(shape_id!("ex", "other"))),
        ]);
        assert_eq!(traits.len(), 4);
        assert!(traits.documents.is_none());
        assert!(traits.get_fqn("ex#runtime").is_some());

        // An empty batch leaves an empty map unallocated.
        let empty = TraitMap::from_iter(Vec::new());
        assert!(empty.traits.is_none() && empty.is_empty());
    }

    /// Generated code declares a `LazyLock<TraitMap>` static for every schema with
    /// fallback traits, and a runtime-built schema set allocates one for every schema with
    /// retained traits, so the map is two boxed slices: two words each.
    #[test]
    #[cfg(target_pointer_width = "64")]
    fn trait_map_size_stays_within_its_budget() {
        assert_eq!(std::mem::size_of::<TraitMap>(), 32);
        assert_eq!(std::mem::size_of::<std::sync::LazyLock<TraitMap>>(), 40);
    }
}
