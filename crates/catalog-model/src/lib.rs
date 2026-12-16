//! Generalized entity/relation model for the NoETL catalog.
//!
//! # What this crate is, and is not
//!
//! **It is the model and API layer. It is not a datastore.** The NoETL catalog
//! is persisted through [EHDB](https://github.com/noetl/ehdb): a catalog write
//! becomes an EHDB event on the chain, and every catalog read is served from an
//! EHDB-derived projection. There is no second database, no embedded engine of
//! our own, and no external datastore — EHDB *is* the database, and this crate
//! inherits its invariants (single-root chain, append-only log,
//! self-sufficiency).
//!
//! That boundary is load-bearing rather than stylistic. A catalog that owned its
//! own storage would be a second source of truth for facts the event log already
//! holds, and the two would disagree — the failure mode NoETL has paid for
//! repeatedly (see `agents/rules/representation-drift.md` in `noetl/ai-meta`).
//!
//! # Design reference
//!
//! The design specification lives at [`design/catalog-model.md`][spec] in this
//! repository. Read it before adding a resource type: the point of the model is
//! that adding one is *data*, not a schema change, and that property is easy to
//! break by accident.
//!
//! [spec]: https://github.com/noetl/catalog/blob/main/design/catalog-model.md
//!
//! # Identity
//!
//! [`ids`] holds the catalog's identity vocabulary from
//! [`design/unified-catalog.md`][unified] §2.2: canonical paths, revisions,
//! digests, version selectors, the reference grammar, and `canonical_digest`
//! (byte-identical to noetl/server's `playbook_digest`). It is pure: nothing in it
//! is persisted yet.
//!
//! [unified]: https://github.com/noetl/catalog/blob/main/design/unified-catalog.md
//!
//! # Lifecycle, version metadata and typed facades
//!
//! [`lifecycle`] holds [`Lifecycle`] (its transition rules) and [`VersionMeta`]
//! (§2.3). [`typed`] holds the typed facades — [`PlaybookVersion`], [`ToolDef`],
//! [`WasmModule`], [`Bundle`], [`PublisherKey`], [`TrustPolicy`] — each convertible
//! to and from the generic [`Parts`] (§2.1, §2.4, §2.5, §2.8). Both are pure and
//! in-memory, and nothing verifies a signature or loads trust configuration (PR 18).
//!
//! # `Entity.meta` and the lifecycle op (reader release, PR 11)
//!
//! [`Entity::meta`], [`ops::EntityOpKind::Lifecycle`] and the optional
//! `EntityOp.actor` / `AttributeOp.actor` envelope fields are **deserializable**
//! from this release on (release N of §3.5); the store refuses to write them unless
//! `CATALOG_V2_WRITES=on`. [`RevisionView`] ([`revision`]) is the pure, read-time
//! v2 view of one revision: folded lifecycle (no lifecycle op upcasts to
//! `Published`), a distinct `archived` flag, and the canonical digest with its
//! [`DigestStatus`]. [`Parts`] still carries `meta` and `lifecycle` next to the
//! entity; the store's PR 12 `publish()` / `import()` ([`PublishRequest`],
//! [`Published`]) is what writes a `meta` into the entity.
//!
//! # Dependencies and the v2 relation variants (reader-only)
//!
//! [`deps`] holds [`DependencySpec`], [`Constraint`] and [`DepRole`], the payload
//! of [`RelationKind::DependsOn`] (§2.6). `DependsOn`, `Produces`, `Consumes`,
//! [`Provenance::Resolved`] and the optional `RelationOp.actor` envelope field are
//! **deserializable** from this release on (the reader step of §3.5); the store
//! refuses to write them unless `CATALOG_V2_WRITES=on`.
//!
//! # Resolution and locks
//!
//! [`deps::resolve()`] / [`Resolver`] resolve a root [`CatalogRef`] and its
//! `DependsOn` closure over a [`CandidateSource`] (e.g. [`CandidateSet`]) by the
//! fixed selection rules of §2.2, refuse `DependsOn` cycles with the cycle path,
//! report `Invokes` cycles, and produce a [`Lock`]: canonical JSON whose sha256 is
//! its digest, entries in canonical topological order with the root last, and
//! templated / optional-missing / remote-peer dependencies listed in
//! `unresolvable` (§2.6). [`LockVersion`] is its typed facade. Pure and
//! deterministic: nothing here records a lock or writes a `Resolved` edge; the
//! store does (`CatalogStore::record_lock`, PR 14). The [`graph`] DTOs
//! ([`DependencyClosure`], [`ReverseDependencies`], [`LockRecorded`], …) are the
//! store's non-persisted answers to the closure, reverse-impact and lock-record
//! calls.
//!
//! # Pointers and locators
//!
//! [`pointer`] holds [`DatasetPointer`] and its parts, the checked [`Locator`]
//! (scheme allowlist, normalization, SSRF-style host rules), [`CredentialRef`] /
//! [`SecretRef`] and [`refuse_inline_credentials`] (§2.7, ADR-1, §6). Pure: nothing
//! dereferences a locator or resolves a credential. The store registers pointers,
//! indexes them by URI (`sys.at_uri.*`) and records observed lineage
//! (`CatalogStore::register_pointer`, `record_observed_lineage`, PR 15); [`lineage`]
//! holds that PR's non-persisted DTOs ([`PointerRegistered`], [`PointersAtUri`],
//! [`LineageRecorded`], [`LineageEdges`]) and pure helpers.

#![forbid(unsafe_code)]

mod attribute;
mod entity;
mod relation;
mod resource_type;

pub mod constraints;
pub mod deps;
pub mod graph;
pub mod ids;
pub mod lifecycle;
pub mod lineage;
pub mod noetl_types;
pub mod ops;
pub mod pointer;
pub mod publish;
pub mod repository;
pub mod revision;
pub mod tag;
pub mod typed;

pub use attribute::{Attribute, AttributeValue};
pub use constraints::{validate_attribute, ConstraintViolation};
pub use deps::{
    lock_path, Candidate, CandidateSet, CandidateSource, Constraint, DeclaredDep, DepRole,
    DepTarget, DependencySpec, Lock, LockEntry, Pinned, Resolution, ResolveError, ResolveLimits,
    Resolver, SelectError, UnresolvedDep, UnresolvedReason,
};
pub use entity::{Entity, EntityRef};
pub use graph::{
    DependencyClosure, GraphEdge, GraphMode, GraphNode, GraphNodeId, GraphUnresolved,
    GraphUnresolvedReason, LockRecorded, ReverseDependencies,
};
pub use ids::{
    canonical_digest, parse_ref, CatalogPath, CatalogRef, Digest, DigestAlg, IdError, ParsedRef,
    Revision, SourceRef, VersionSelector,
};
pub use lifecycle::{Lifecycle, LifecycleError, VersionMeta};
pub use lineage::{
    LineageEdge, LineageEdges, LineageRecorded, PointerAtUri, PointerRegistered, PointersAtUri,
};
pub use noetl_types::{is_known_noetl_type, noetl_resource_types, noetl_type_description};
pub use pointer::{
    refuse_inline_credentials, CredentialRef, DatasetPointer, Freshness, InlineCredential, Locator,
    LocatorScheme, PointerScope, SchemaFingerprint, SchemaFormat, SecretRef,
};
pub use publish::{PublishRequest, Published};
pub use relation::{
    Cardinality, ForeignKey, Provenance, ReferentialAction, Relation, RelationKind,
};
pub use repository::{
    CatalogError, CatalogRepository, CatalogResult, PartCounts, Registered, Ticked, TypeConflict,
};
pub use resource_type::ResourceType;
pub use revision::{DigestStatus, RevisionView};
pub use tag::{TagChange, TagHistoryEntry, TaggedPath, TaggedPaths};
pub use typed::{
    Bundle, LockVersion, ModelError, Parts, PlaybookVersion, PublisherId, PublisherKey, ToolDef,
    TrustPolicy, WasmModule,
};

/// The crate's own version, surfaced so a running binary can report which
/// catalog model it was built against.
///
/// This exists because NoETL has twice diagnosed a problem against the wrong
/// build: a version a process reports about *itself* is evidence, whereas a
/// version read from a manifest or a note is a representation that drifts.
pub const MODEL_VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_version_is_a_real_semver_triple() {
        let parts: Vec<&str> = MODEL_VERSION.split('.').collect();
        assert_eq!(
            parts.len(),
            3,
            "MODEL_VERSION must be a three-part semver, got {MODEL_VERSION:?}"
        );
        for p in &parts {
            assert!(
                !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()),
                "each MODEL_VERSION component must be numeric, got {MODEL_VERSION:?}"
            );
        }
    }
}
