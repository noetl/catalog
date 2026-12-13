//! The storage-neutral catalog repository: what a consumer of the catalog may ask of
//! it, with no backend named.
//!
//! `catalog-api` and `catalog-ingest` are written against [`CatalogRepository`];
//! `catalog_store::CatalogStore` is the EHDB-backed implementation. Keeping the trait,
//! its result types and [`CatalogError`] in this crate is what lets a consumer depend
//! on the catalog without linking EHDB.

use std::collections::BTreeMap;

use crate::{Attribute, Entity, EntityRef, Relation, ResourceType};

/// A catalog operation's failure, with no backend type in it.
///
/// ⚠⚠ The `Display` text is a **contract**, not decoration. `catalog-api` classifies
/// an error as 4xx or 5xx by its rendered message (`starts_with("invalid
/// identifier")`, …) and returns that message as the response body, so every variant
/// renders exactly what the EHDB error it replaced rendered — the variants mirror the
/// EHDB core error enum one for one, prefix for prefix (pinned by a test in
/// `catalog-store`). Changing a prefix here changes an HTTP status code.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    /// The caller sent something the catalog refuses: a path in a synthetic key
    /// space, an attribute value a constraint rejects, an unknown relation kind.
    #[error("invalid identifier: {0}")]
    InvalidIdentifier(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error("already exists: {0}")]
    AlreadyExists(String),
    #[error("not found: {0}")]
    NotFound(String),
    /// The backend failed. Retryable from the caller's point of view.
    #[error("storage error: {0}")]
    Storage(String),
}

/// The result of a catalog operation.
pub type CatalogResult<T> = Result<T, CatalogError>;

/// What one [`CatalogRepository::register_from_source`] recorded.
///
/// The counts are returned separately rather than summed, because they answer different
/// questions and a single total would hide a zero. A subscription with 2 edges and 0
/// attributes and one with 0 edges and 2 attributes are very different situations, and
/// "2" would describe both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Registered {
    /// The entity op's sequence number — the original one on an idempotent replay.
    pub op_seq: u64,
    /// Relations appended to `c2` **by this call** (0 on an idempotent replay).
    pub relations: usize,
    /// Attributes appended to `c3` **by this call** (0 on an idempotent replay).
    pub attributes: usize,
}

/// What one [`CatalogRepository::tick`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticked {
    /// Parts sealed because they exceeded the backend's maximum unsealed age
    /// (`catalog_store::SEAL_MAX_AGE` for EHDB).
    pub sealed: usize,
    /// Merges performed. Zero is the normal reading until a partition has roughly
    /// `4 × seal_max_records` ops; see `CatalogStore::tick`.
    pub merged: usize,
    /// Part files and substrate objects the manifest no longer references, deleted.
    ///
    /// ⚠ This is reported separately from `merged` on purpose. A merge that cuts the
    /// part count while raising bytes on disk is a merge that costs storage instead of
    /// saving it, and a single combined number cannot show that. It is exactly what was
    /// measured before reclaim was wired in: 25 parts → 4, and disk **+42%**.
    pub reclaimed: usize,
}

/// Sealed-part counts per dataset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartCounts {
    pub entities: usize,
    pub attributes: usize,
    pub relations: usize,
    pub types: usize,
}

impl PartCounts {
    pub fn total(&self) -> usize {
        self.entities + self.attributes + self.relations + self.types
    }
}

/// Every catalog operation `catalog-api` and `catalog-ingest` perform.
///
/// Writes take `&mut self`: the catalog has a **single writer** (see `catalog-api`'s
/// note on its mutex), and the signature says so rather than hiding it behind interior
/// mutability. The trait is object-safe, so a caller may hold `dyn CatalogRepository`.
///
/// Every read returns the **full** answer its query names, folded latest-op-wins; an
/// implementation that returned one of many (the `.last()` hazard measured at 1 of 49)
/// would satisfy these signatures and be wrong. The semantics are documented on
/// `catalog_store::CatalogStore`, the reference implementation.
pub trait CatalogRepository {
    // --- entities -----------------------------------------------------------

    /// Register one entity version. Returns the op's sequence number.
    ///
    /// A `(path, version)` is **immutable** once written (roadmap PR 9): the same
    /// `content_sha256` again is a no-op that appends nothing and returns the
    /// **original** sequence; a different hash is [`CatalogError::AlreadyExists`]. An
    /// archived version still counts as written.
    fn register(&mut self, entity: Entity) -> CatalogResult<u64>;

    /// Register an entity from its source document, recording the relations and
    /// attributes extraction finds. Extraction never gates the registration; `Err` is a
    /// storage (or identifier) failure, never an extraction failure.
    ///
    /// Same immutability rule as [`Self::register`], checked before extraction: a
    /// same-hash replay appends nothing and returns the original `op_seq` with zero
    /// counts; a different hash is `already exists:` and appends nothing.
    fn register_from_source(
        &mut self,
        entity: Entity,
        source: &str,
        extracted_at: i64,
    ) -> CatalogResult<Registered>;

    /// Soft-delete one version. `at` is the archive timestamp.
    fn archive(&mut self, path: &str, version: u32, at: i64) -> CatalogResult<u64>;

    /// Undo an archive of one version.
    fn restore(&mut self, path: &str, version: u32) -> CatalogResult<u64>;

    /// Every live version at `path`, newest version last.
    fn versions(&self, path: &str) -> CatalogResult<Vec<Entity>>;

    /// The newest non-archived version at `path`.
    fn latest(&self, path: &str) -> CatalogResult<Option<Entity>>;

    /// Every live path of one resource type, sorted.
    fn resources_of_type(&self, resource_type: &str) -> CatalogResult<Vec<String>>;

    // --- attributes ---------------------------------------------------------

    /// Set an attribute, validated against the constraints noetl enforces.
    fn set_attribute(&mut self, path: &str, attr: Attribute) -> CatalogResult<u64>;

    /// Unset the language-neutral value of an attribute.
    fn unset_attribute(&mut self, path: &str, name: &str) -> CatalogResult<u64>;

    /// Remove one translation, leaving the other languages and the neutral value.
    fn unset_localized_attribute(
        &mut self,
        path: &str,
        name: &str,
        lang: &str,
    ) -> CatalogResult<u64>;

    /// Every live language-neutral attribute on `path`, keyed by name.
    fn attributes(&self, path: &str) -> CatalogResult<BTreeMap<String, Attribute>>;

    /// Every live attribute on `path`, including every translation, keyed by
    /// `(name, lang)`.
    fn attributes_all_langs(
        &self,
        path: &str,
    ) -> CatalogResult<BTreeMap<(String, Option<String>), Attribute>>;

    /// `path`'s attributes in one language, falling back to the neutral value.
    fn attributes_in(&self, path: &str, lang: &str) -> CatalogResult<BTreeMap<String, Attribute>>;

    /// Which languages `path` has translations in, sorted.
    fn languages_of(&self, path: &str) -> CatalogResult<Vec<String>>;

    /// Every live path carrying the attribute `name`, sorted.
    fn resources_with_attribute(&self, name: &str) -> CatalogResult<Vec<String>>;

    // --- relations ----------------------------------------------------------

    /// Assert an edge.
    fn assert_relation(&mut self, rel: Relation) -> CatalogResult<u64>;

    /// Retract an edge. `kind` is the discriminant label (`"invokes"`); an unknown
    /// label is refused rather than written as a tombstone that matches nothing.
    fn retract_relation(
        &mut self,
        from_path: &str,
        to: EntityRef,
        kind: &str,
    ) -> CatalogResult<u64>;

    /// Every live outgoing edge from `from_path`.
    fn relations_from(&self, from_path: &str) -> CatalogResult<Vec<Relation>>;

    /// Every live `(from_path, kind)` pointing at `to_path`, sorted.
    fn relations_to(&self, to_path: &str) -> CatalogResult<Vec<(String, String)>>;

    // --- resource types -----------------------------------------------------

    /// Declare (or re-declare) a resource type.
    fn declare_type(&mut self, t: ResourceType) -> CatalogResult<u64>;

    /// Every declared type, in name order.
    fn resource_types(&self) -> CatalogResult<Vec<ResourceType>>;

    /// The current declaration for one type.
    fn resource_type(&self, name: &str) -> CatalogResult<Option<ResourceType>>;

    // --- lifecycle ----------------------------------------------------------

    /// Drive the backend's maintenance: for EHDB, seal aged parts, run pending merges
    /// and reclaim what they superseded. ⚠ Must be called on a timer; see
    /// `CatalogStore::tick`.
    ///
    /// In the trait because `POST /api/catalog/tick` and the CLI drive it through the
    /// repository; a backend with no such lifecycle returns all zeros.
    fn tick(&mut self) -> CatalogResult<Ticked>;

    /// Sealed parts per dataset, for `/api/catalog/health`. A backend without parts
    /// reports zeros.
    fn part_counts(&self) -> PartCounts;
}
