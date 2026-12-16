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

/// A refusal to register a path under a resource type other than the one recorded for
/// it (roadmap PR 10, "one resource type per path").
///
/// Carried as [`CatalogError::AlreadyExists`] — no new variant — so it renders
/// `already exists: resource type conflict: …` and `catalog-api` maps it to **409**
/// with no change. [`Self::from_error`] recovers the structured fields from that error
/// so a caller (ingest's `TypeConflict` skip) can account for it without matching on
/// prose. The message names the path and the types and **never** carries content.
///
/// The quoted values are JSON string literals (and `recorded` a JSON array), which is
/// what makes the round trip exact for any path or type name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeConflict {
    /// The path being registered.
    pub path: String,
    /// The resource type the refused registration asked for, as sent.
    pub requested: String,
    /// Every resource type ever recorded for the path, in the store's canonical
    /// (lowercase) form, sorted. More than one only on a legacy pre-PR-10 store.
    pub recorded: Vec<String>,
}

impl TypeConflict {
    /// What follows `already exists: ` in the rendered error.
    pub const MARKER: &'static str = "resource type conflict: path ";
    const RECORDED: &'static str = " is recorded as resource type(s) ";
    const REQUESTED: &'static str = "; refusing to register it as ";
    const TAIL: &'static str = " — a path has exactly one resource type for its whole \
                                history, and archiving its versions does not free it";

    /// The error a store returns for this conflict.
    pub fn into_error(self) -> CatalogError {
        let q = |s: &str| serde_json::to_string(s).unwrap_or_else(|_| format!("{s:?}"));
        let recorded = serde_json::to_string(&self.recorded).unwrap_or_default();
        CatalogError::AlreadyExists(format!(
            "{}{}{}{recorded}{}{}{}",
            Self::MARKER,
            q(&self.path),
            Self::RECORDED,
            Self::REQUESTED,
            q(&self.requested),
            Self::TAIL
        ))
    }

    /// The conflict an error describes, if it is one built by [`Self::into_error`].
    pub fn from_error(e: &CatalogError) -> Option<Self> {
        let CatalogError::AlreadyExists(msg) = e else {
            return None;
        };
        let rest = msg.strip_prefix(Self::MARKER)?;
        let (path, rest) = json_value::<String>(rest)?;
        let rest = rest.strip_prefix(Self::RECORDED)?;
        let (recorded, rest) = json_value::<Vec<String>>(rest)?;
        let rest = rest.strip_prefix(Self::REQUESTED)?;
        let (requested, rest) = json_value::<String>(rest)?;
        (rest == Self::TAIL).then_some(Self {
            path,
            requested,
            recorded,
        })
    }
}

/// One JSON value at the start of `s`, and what follows it.
fn json_value<T: serde::de::DeserializeOwned>(s: &str) -> Option<(T, &str)> {
    let mut it = serde_json::Deserializer::from_str(s).into_iter::<T>();
    let v = it.next()?.ok()?;
    Some((v, &s[it.byte_offset()..]))
}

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

/// The informational attribute ingest records a non-semver `metadata.version` under
/// (roadmap PR 16, design §4.2). Attributes are per path, latest wins, so
/// [`CatalogRepository::register_next_from_source`] **unsets** it when a new
/// revision's attributes no longer carry it — otherwise the label of an older
/// revision would read as the current one's.
pub const METADATA_VERSION_ATTRIBUTE: &str = "labels.metadata_version";

/// What one [`CatalogRepository::register_next_from_source`] did (roadmap PR 16).
///
/// The revision is **allocated by the store**, never taken from the document
/// (`metadata.version` is at most a semver candidate, ADR-2). Nothing here is
/// persisted; the rows written are the same v1 rows [`Registered`] describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisteredRevision {
    /// The revision now holding the content: the newly allocated one, or — when
    /// `deduplicated` — the path's latest recorded revision, which already held it.
    pub revision: u32,
    /// The forward op's sequence number — the latest revision's original one when
    /// `deduplicated`.
    pub op_seq: u64,
    /// The latest recorded revision already held the same `content_sha256`, so nothing
    /// at all was appended (no entity, type-index, relation or attribute row).
    pub deduplicated: bool,
    /// Relations appended to `c2` **by this call** (0 when `deduplicated`).
    pub relations: usize,
    /// Attributes **set** in `c3` by this call (0 when `deduplicated`). A stale
    /// [`METADATA_VERSION_ATTRIBUTE`] unset is not counted here.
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
    /// v2 synthetic index rows (`\u{1}digest`, `\u{1}semver`, and the type-index row
    /// of a published path) the **repair pass** re-derived from forward rows and
    /// appended (design §3.4 crash ordering; roadmap PR 12). Zero on a healthy
    /// store, and zero on a second tick right after a repair.
    pub repaired: usize,
    /// Missing v2 index rows the repair pass **found but did not write**, because v2
    /// writes are off (a repair row is a v2 record). Nonzero only on a store written
    /// with the gate on, crashed mid-publish, and reopened with it off.
    pub repair_pending: usize,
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
    ///
    /// A path has **one resource type** for its whole history (roadmap PR 10): a
    /// registration under any other type — even a same-hash replay — is refused with a
    /// [`TypeConflict`] (`already exists: resource type conflict: …`), checked before
    /// immutability, appending nothing. Archiving every version does not free the path.
    fn register(&mut self, entity: Entity) -> CatalogResult<u64>;

    /// Register an entity from its source document, recording the relations and
    /// attributes extraction finds. Extraction never gates the registration; `Err` is a
    /// storage (or identifier) failure, never an extraction failure.
    ///
    /// Same type and immutability rules as [`Self::register`], checked before
    /// extraction: a same-hash replay appends nothing and returns the original `op_seq`
    /// with zero counts; a different hash or a different resource type is
    /// `already exists:` and appends nothing (no entity, edge or attribute row).
    fn register_from_source(
        &mut self,
        entity: Entity,
        source: &str,
        extracted_at: i64,
    ) -> CatalogResult<Registered>;

    /// Register `source` at the path's **next revision**, allocated by the store, and
    /// record what extraction finds — the ingest write path (roadmap PR 16). The
    /// entity's `version` field is **ignored**.
    ///
    /// One `&mut self` call (single writer), v1 rows only, no v2 gate involved: it
    /// writes exactly what [`Self::register_from_source`] writes, at the allocated
    /// revision.
    ///
    /// * An entity carrying `meta` is refused unconditionally (`invalid identifier:`,
    ///   nothing appended), whether or not v2 writes are enabled: `meta` is written
    ///   only by the gated publish path.
    /// * The one-type-per-path rule (PR 10) first: another recorded type is a
    ///   [`TypeConflict`] and nothing is appended.
    /// * If the path's **latest** recorded revision (the highest number, archived or
    ///   not) has the same `content_sha256`: a no-op that appends nothing and returns
    ///   that revision with `deduplicated: true` (an archived one stays archived).
    ///   Dedup is against the latest revision **only**, so content reverted to an
    ///   older revision's (A → B → A) gets a new revision.
    /// * Otherwise the next revision is `max + 1` over every recorded revision,
    ///   skipping any number already carrying orphan archive/restore ops (the same
    ///   allocation rule as publish), and the registration and extraction rows are
    ///   appended; relations pin that revision.
    ///
    /// `informational` attributes are recorded with the extracted ones; an extracted
    /// attribute of the same name wins. When a **new** revision is appended and its
    /// attributes (extracted plus informational) lack an ingest label the path
    /// currently has — [`METADATA_VERSION_ATTRIBUTE`], or (PR 18) any bundle
    /// provenance attribute named `ingest.bundle.*` — that attribute is unset (a v1
    /// `Unset` row and a reverse tombstone), so a label never outlives the revision it
    /// described. A deduplicated call appends nothing, unset included.
    fn register_next_from_source(
        &mut self,
        entity: Entity,
        source: &str,
        extracted_at: i64,
        informational: &[Attribute],
    ) -> CatalogResult<RegisteredRevision>;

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

    /// Drive the backend's maintenance: for EHDB, seal aged parts, run pending merges,
    /// reclaim what they superseded, then re-derive missing v2 index rows (PR 12).
    /// ⚠ Must be called on a timer; see `CatalogStore::tick`.
    ///
    /// In the trait because `POST /api/catalog/tick` and the CLI drive it through the
    /// repository; a backend with no such lifecycle returns all zeros.
    fn tick(&mut self) -> CatalogResult<Ticked>;

    /// Sealed parts per dataset, for `/api/catalog/health`. A backend without parts
    /// reports zeros.
    fn part_counts(&self) -> PartCounts;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_type_conflict_renders_as_already_exists_and_round_trips() {
        let c = TypeConflict {
            path: "odd \"path\"; is recorded as resource type(s) x".into(),
            requested: "Credential".into(),
            recorded: vec!["mcp".into(), "playbook".into()],
        };
        let e = c.clone().into_error();
        assert!(matches!(e, CatalogError::AlreadyExists(_)));
        let msg = e.to_string();
        assert!(
            msg.starts_with("already exists: resource type conflict: path "),
            "{msg}"
        );
        assert_eq!(TypeConflict::from_error(&e), Some(c));
    }

    #[test]
    fn other_errors_are_not_type_conflicts() {
        for e in [
            CatalogError::AlreadyExists("\"p\" version 1 is already registered".into()),
            CatalogError::InvalidIdentifier("resource type conflict: path \"p\"".into()),
            CatalogError::AlreadyExists("resource type conflict: path \"p\" garbage".into()),
        ] {
            assert_eq!(TypeConflict::from_error(&e), None, "{e}");
        }
    }
}
