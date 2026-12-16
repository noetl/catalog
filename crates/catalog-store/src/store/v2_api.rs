//! **The generic (API-facing) v2 writes** (design/unified-catalog.md §4.3, §6;
//! roadmap PR 20a): what the `/api/catalog/v2` write routes call.
//!
//! * [`CatalogStore::publish_generic`] / [`CatalogStore::import_generic`]: the PR 12
//!   publish / import, plus the two PR 20a refusals **enforced here, in the store**
//!   (so a second caller of these methods cannot skip them), each before any read
//!   and before any append:
//!   * a path in the reserved **`system` namespace** ([`V2WriteError::SystemNamespace`];
//!     builtin seeding is a separate owner path, ADR-5);
//!   * a **managed resource type** ([`MANAGED_RESOURCE_TYPES`]: `lock`, the pointer
//!     types, `credential`, `publisher_key`, `trust_policy`, `bundle`) or a managed
//!     media type ([`MANAGED_MEDIA_TYPES`]) — each has its own writer (or none yet),
//!     so a generic publish of one would bypass its invariants
//!     ([`V2WriteError::TypeNotPublishable`]);
//!
//!   and the import conflicts **typed** ([`ImportConflict`], with the expected
//!   revision of a gap as a number), so the API never parses message text.
//!   `publish_generic` refuses a `server:` source (server provenance comes only
//!   through import); `import_generic` requires a valid one (`server:<catalog_id>`,
//!   checked whole with [`catalog_model::lifecycle::is_valid_source`]).
//! * [`CatalogStore::record_observed_lineage_batch`]: up to [`MAX_LINEAGE_BATCH`]
//!   edges, **every item checked before any is appended** (all-or-nothing
//!   validation, under the single writer).
//!
//! The raw [`CatalogStore::publish`] / [`CatalogStore::import`] are unchanged: they
//! stay the internal entry points (typed writers, seeding, test fixtures) and do not
//! apply these two refusals. The raw tag, lifecycle and lineage writes
//! ([`CatalogStore::move_tag`], [`CatalogStore::remove_tag`],
//! [`CatalogStore::transition_lifecycle`], [`CatalogStore::record_observed_lineage`])
//! refuse the `system` namespace themselves from PR 20a on, as
//! [`CatalogStore::register_pointer`] and `record_lock` already did.
//!
//! **No persisted change**: every row is written by the existing methods.

use catalog_model::ids::SYSTEM_NAMESPACE;
use catalog_model::lifecycle::{MEDIA_TYPE_BUNDLE, MEDIA_TYPE_LOCK, MEDIA_TYPE_POINTER};
use catalog_model::{
    CatalogError, CatalogPath, LineageRecorded, PublishRequest, Published, RelationKind,
};

use super::{v2_write_refused, CatalogStore, PointerTypes, PublishFailure, Result};

/// Resource types the generic publish / import refuse: each is written by its own
/// method (`lock` by `record_lock`, `dataset`/`artifact`/`model` by
/// `register_pointer`) or by a later, dedicated path (`bundle`, `publisher_key`,
/// `trust_policy`: PR 20b; `credential`: never registered with content, §6.5).
/// Compared ASCII case-insensitively.
pub const MANAGED_RESOURCE_TYPES: [&str; 8] = [
    "lock",
    "dataset",
    "artifact",
    "model",
    "credential",
    "publisher_key",
    "trust_policy",
    "bundle",
];

/// Media types the generic publish / import refuse, whatever the resource type:
/// the bundle, lock and pointer encodings belong to their own writers.
pub const MANAGED_MEDIA_TYPES: [&str; 3] = [MEDIA_TYPE_BUNDLE, MEDIA_TYPE_LOCK, MEDIA_TYPE_POINTER];

/// Most items one [`CatalogStore::record_observed_lineage_batch`] takes.
pub const MAX_LINEAGE_BATCH: usize = 100;

/// Whether the generic publish / import refuse `resource_type`.
pub fn is_managed_resource_type(resource_type: &str) -> bool {
    let t = resource_type.trim();
    MANAGED_RESOURCE_TYPES
        .iter()
        .any(|m| t.eq_ignore_ascii_case(m))
}

/// Whether the generic publish / import refuse `media_type`.
pub fn is_managed_media_type(media_type: &str) -> bool {
    let m = media_type.trim();
    MANAGED_MEDIA_TYPES
        .iter()
        .any(|x| m.eq_ignore_ascii_case(x))
}

/// Whether `path` is in the reserved `system` namespace: its first segment is
/// `system` (ASCII case-insensitively, so a non-canonical spelling is caught too),
/// or it parses as a [`CatalogPath`] that [`CatalogPath::is_system`].
pub fn is_system_path(path: &str) -> bool {
    let p = path.trim();
    let first = p.split('/').next().unwrap_or_default();
    first.eq_ignore_ascii_case(SYSTEM_NAMESPACE)
        || CatalogPath::parse(p).is_ok_and(|c| c.is_system())
}

/// The raw writes' `system` refusal (`invalid identifier:`).
pub(super) fn refuse_system_path(path: &str, what: &str) -> Result<()> {
    if !is_system_path(path) {
        return Ok(());
    }
    Err(CatalogError::InvalidIdentifier(format!(
        "{what}: {path:?} is in the reserved `system` namespace, which is written only by \
         internal seeding (design/unified-catalog.md §2.2, ADR-5)"
    )))
}

/// Why an import was refused because of the path's recorded history (the API's
/// 409 class). Carries numbers only, never text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportConflict {
    /// `(path, revision)` is already recorded with different content.
    Collision,
    /// The revision is past the next expected one; back-fill from `expected`.
    Gap { expected: u32 },
    /// The revision was never recorded and lies below the next expected one.
    Hole { expected: u32 },
    /// The revision is the next one but already carries orphan archive/restore ops.
    Orphan,
}

/// A refusal of a generic v2 write, **typed** so a caller never parses message
/// text. `Display` renders the same prefixes as [`CatalogError`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum V2WriteError {
    /// A row would land under the reserved `system` namespace.
    #[error(
        "invalid identifier: {what}: the path is in the reserved `system` namespace, which is \
         written only by internal seeding"
    )]
    SystemNamespace { what: &'static str },
    /// The resource type or media type is managed by its own writer.
    #[error(
        "invalid identifier: {what}: the resource type or media type is managed by its own \
         writer and is never published or imported generically"
    )]
    TypeNotPublishable { what: &'static str },
    /// An import conflicting with the path's history; `error` is exactly what the
    /// raw [`CatalogStore::import`] returns for it.
    #[error("{error}")]
    Import {
        conflict: ImportConflict,
        error: CatalogError,
    },
    /// Anything else, exactly as the raw method reports it.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
}

impl V2WriteError {
    fn from_failure(f: PublishFailure) -> Self {
        match f {
            PublishFailure::Catalog(e) => V2WriteError::Catalog(e),
            PublishFailure::Import(conflict, error) => V2WriteError::Import { conflict, error },
        }
    }
}

/// One observed lineage edge of a batch: `playbook` (path, revision) `kind`
/// (`Produces` / `Consumes`) `pointer` (path, revision) in `execution_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedLineage {
    pub execution_id: i64,
    pub playbook: (String, u32),
    pub pointer: (String, u32),
    pub kind: RelationKind,
}

/// A refused or failed lineage batch: `index` is the first refused item (`None`
/// for a refusal of the batch as a whole: the gate, an empty or oversized batch, the
/// actor).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct LineageBatchError {
    pub index: Option<usize>,
    pub error: V2WriteError,
}

impl LineageBatchError {
    fn whole(error: impl Into<V2WriteError>) -> Self {
        LineageBatchError {
            index: None,
            error: error.into(),
        }
    }

    fn at(index: usize, error: impl Into<V2WriteError>) -> Self {
        LineageBatchError {
            index: Some(index),
            error: error.into(),
        }
    }
}

impl CatalogStore {
    /// The checks every generic publish / import runs first, in this order, before
    /// any read: 1. the v2 gate (the same refusal as [`Self::publish`]); 2. the
    /// `system` namespace; 3. a managed resource type or media type.
    fn check_generic(
        &self,
        req: &PublishRequest,
        what: &'static str,
    ) -> std::result::Result<(), V2WriteError> {
        if !self.v2_writes {
            return Err(v2_write_refused(&format!(
                "{what} (a registration carrying `Entity.meta` and an envelope `actor`)"
            ))
            .into());
        }
        if is_system_path(&req.path) {
            return Err(V2WriteError::SystemNamespace { what });
        }
        if is_managed_resource_type(&req.resource_type)
            || is_managed_media_type(&req.meta.media_type)
        {
            return Err(V2WriteError::TypeNotPublishable { what });
        }
        Ok(())
    }

    /// **The generic publish** (PR 20a): [`Self::publish`] after
    /// [`Self::check_generic`]'s refusals, and refusing a `server:` source (server
    /// provenance is import-only). Everything else — validation, one type per path,
    /// dedup, semver rules, allocation, the rows — is exactly [`Self::publish`].
    pub fn publish_generic(
        &mut self,
        req: PublishRequest,
    ) -> std::result::Result<Published, V2WriteError> {
        const WHAT: &str = "a publish";
        self.check_generic(&req, WHAT)?;
        if req
            .meta
            .source
            .as_deref()
            .is_some_and(|s| s.starts_with("server:"))
        {
            return Err(CatalogError::InvalidIdentifier(format!(
                "{WHAT} of {:?}: a `server:` source is recorded only by an import",
                req.path
            ))
            .into());
        }
        self.publish_or_import_typed(req, None, PointerTypes::Refused)
            .map_err(V2WriteError::from_failure)
    }

    /// **The generic import** (PR 20a): [`Self::import`] after
    /// [`Self::check_generic`]'s refusals, requiring a `server:<catalog_id>` source
    /// (the ADR-2 internal scope: import replays the server's history), with the
    /// history conflicts typed ([`V2WriteError::Import`]).
    pub fn import_generic(
        &mut self,
        req: PublishRequest,
        revision: u32,
    ) -> std::result::Result<Published, V2WriteError> {
        const WHAT: &str = "an import";
        self.check_generic(&req, WHAT)?;
        // The whole source, not just its prefix: `server:` + a canonical positive
        // catalog id (a bare `server:` or `server:0` is refused here too, so the
        // rule holds for every caller, not only the API).
        let server_source = req.meta.source.as_deref().is_some_and(|s| {
            s.starts_with("server:") && catalog_model::lifecycle::is_valid_source(s)
        });
        if !server_source {
            return Err(CatalogError::InvalidIdentifier(format!(
                "{WHAT} of {:?}: an import records `server:<catalog_id>` provenance (§3.6)",
                req.path
            ))
            .into());
        }
        self.publish_or_import_typed(req, Some(revision), PointerTypes::Refused)
            .map_err(V2WriteError::from_failure)
    }

    /// **Record a batch of observed lineage edges** (PR 20a): 1 to
    /// [`MAX_LINEAGE_BATCH`] items, under the single writer.
    ///
    /// 1. The v2 gate, then the batch size (`index: None`).
    /// 2. **Preflight, all items, nothing appended:** each item's `system` refusal
    ///    ([`V2WriteError::SystemNamespace`]) and every check of
    ///    [`Self::record_observed_lineage`] (actor, inputs, both ends registered, a
    ///    playbook source, a pointer-revision target). The first refusal is
    ///    returned with its `index` and **nothing is appended**.
    /// 3. Append each, in order, exactly as [`Self::record_observed_lineage`] does
    ///    (replay-idempotent: an edge already recorded appends nothing and reports
    ///    `changed: false`; an item repeated inside the batch is such a replay).
    ///
    /// ⚠ Validation is all-or-nothing; durability is per edge. A **storage** failure
    /// in step 3 (the disk, not the request) leaves the edges before it recorded
    /// and is reported with its `index`; a replay of the whole batch then appends
    /// only what is missing.
    pub fn record_observed_lineage_batch(
        &mut self,
        items: &[ObservedLineage],
        actor: &str,
    ) -> std::result::Result<Vec<LineageRecorded>, LineageBatchError> {
        const WHAT: &str = "a lineage record";
        self.check_lineage_gate()
            .map_err(LineageBatchError::whole)?;
        if items.is_empty() || items.len() > MAX_LINEAGE_BATCH {
            return Err(LineageBatchError::whole(CatalogError::InvalidIdentifier(
                format!(
                    "a lineage batch holds 1 to {MAX_LINEAGE_BATCH} items, not {}",
                    items.len()
                ),
            )));
        }
        let mut checked = Vec::with_capacity(items.len());
        for (i, item) in items.iter().enumerate() {
            if is_system_path(&item.playbook.0) || is_system_path(&item.pointer.0) {
                return Err(LineageBatchError::at(
                    i,
                    V2WriteError::SystemNamespace { what: WHAT },
                ));
            }
            let one = self.check_observed_lineage(
                item.execution_id,
                (item.playbook.0.as_str(), item.playbook.1),
                (item.pointer.0.as_str(), item.pointer.1),
                item.kind.clone(),
                actor,
            );
            checked.push(one.map_err(|e| LineageBatchError::at(i, e))?);
        }
        let mut out = Vec::with_capacity(checked.len());
        for (i, one) in checked.into_iter().enumerate() {
            let recorded = self.append_observed_lineage(one);
            out.push(recorded.map_err(|e| LineageBatchError::at(i, e))?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_types_and_media_types_are_closed_lists() {
        for t in MANAGED_RESOURCE_TYPES {
            assert!(is_managed_resource_type(t), "{t}");
            assert!(is_managed_resource_type(&t.to_uppercase()), "{t}");
        }
        for t in ["playbook", "tool", "wasm_module", "memory", "agent", ""] {
            assert!(!is_managed_resource_type(t), "{t}");
        }
        for m in MANAGED_MEDIA_TYPES {
            assert!(is_managed_media_type(m), "{m}");
        }
        for m in [
            catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK,
            catalog_model::lifecycle::MEDIA_TYPE_TOOL,
        ] {
            assert!(!is_managed_media_type(m), "{m}");
        }
    }

    #[test]
    fn the_system_namespace_is_recognised_however_it_is_spelled() {
        for p in [
            "system",
            "system/x",
            "system/tools/http",
            "SYSTEM/x",
            " system/x",
        ] {
            assert!(is_system_path(p), "{p}");
            assert!(refuse_system_path(p, "a test").is_err(), "{p}");
        }
        for p in ["ns/system", "systems/x", "ns/app", "sys/x"] {
            assert!(!is_system_path(p), "{p}");
            assert!(refuse_system_path(p, "a test").is_ok(), "{p}");
        }
    }

    #[test]
    fn typed_errors_render_with_catalog_prefixes() {
        let e = V2WriteError::SystemNamespace { what: "a publish" };
        assert!(e.to_string().starts_with("invalid identifier: "), "{e}");
        let e = V2WriteError::TypeNotPublishable { what: "an import" };
        assert!(e.to_string().starts_with("invalid identifier: "), "{e}");
        let inner = CatalogError::InvalidState("import gap: x".into());
        let e = V2WriteError::Import {
            conflict: ImportConflict::Gap { expected: 3 },
            error: inner.clone(),
        };
        assert_eq!(e.to_string(), inner.to_string());
    }
}
