//! The store: four `L0Engine`s and the folds over them.

use crate::datasets::{
    assert_forward_path_is_not_a_reverse_key, assert_forward_path_is_not_a_synthetic_key,
    assert_relation_endpoints_are_not_reverse_keys, digest_key, is_revision_index_key,
    revision_index_op, semver_identity, semver_key, AttributeDataset, AttributeOp, AttributeOpKind,
    EntityDataset, EntityOp, EntityOpKind, RelationDataset, RelationOp, RelationOpKind,
    TypeDataset, TypeOp,
};
use crate::fold_latest_by;
use catalog_model::ids::{is_valid_tag_name, validate_tag_name};
use catalog_model::lineage::uri_hash_of_attribute_name;
use catalog_model::revision::digest_of;
use catalog_model::tag::{is_reserved_attribute_name, tag_attribute_name, tag_of_attribute_name};
use catalog_model::{
    canonical_digest, Attribute, AttributeValue, CatalogError, CatalogPath, CatalogRef,
    CatalogRepository, Digest, Entity, EntityRef, Lifecycle, PublishRequest, Published, Relation,
    ResourceType, RevisionView, TagChange, TagHistoryEntry, TaggedPath, TaggedPaths,
    VersionSelector,
};
use ehdb_l0::{Dataset, FlushPolicy, L0Config, L0Engine, LocalFsSubstrate};

// Moved to `catalog_model::repository` with the trait that returns them; re-exported at
// their old path so `catalog_store::store::Registered` and friends keep compiling.
pub use catalog_model::{PartCounts, Registered, Ticked};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How long an unsealed part may sit before the sealer must take it.
///
/// ⚠⚠ `L0Config::seal_max_age` defaults to `None`, and `ehdb-l0`'s own comment says
/// what that means: *"today's behavior leaves the durability window **unbounded in
/// time**: a shard that appends a few records and goes quiet never seals, so those
/// records never reach the substrate."* EHDB's durability spec requires 5 s.
///
/// **The catalog is the worst case for this, not a mild one.** It holds ~1,600
/// records and registration is a human-paced act, so the shard is almost always
/// quiet — which is exactly the condition under which the window is unbounded. A
/// registered playbook could sit unsealed indefinitely and be lost on pod
/// replacement.
pub const SEAL_MAX_AGE: Duration = Duration::from_secs(5);

/// The environment variable that enables **v2 writes** (design/unified-catalog.md §3.5).
///
/// Accepted values: exactly `on` (surrounding ASCII whitespace ignored) enables v2
/// writes. **Anything else — unset, empty, `off`, `ON`, `true`, `1` — leaves them
/// off.** Matching is deliberately strict: the safe reading of a typo is "off".
///
/// It is read once, at [`CatalogStore::open`], and only when the [`StoreConfig`]
/// carries no explicit [`StoreConfig::with_v2_writes`] override.
///
/// ⚠⚠ Turning it on is a **one-way storage step**. A v1.0.x binary cannot read a
/// v2 relation record (`deny_unknown_fields`, tagged enums), so once one is written
/// every binary that shares the store root must already be a v2 reader. That is why
/// the reader ships first (PR 6 / release N) and the default flips only in the
/// writer release (§3.5, ADR-4).
pub const V2_WRITES_ENV: &str = "CATALOG_V2_WRITES";

/// The longest `actor` a lifecycle op accepts, in bytes (after trimming).
///
/// `actor` is an audit label (`X-NoETL-Actor`, default `token:<scope>`, §6), not a
/// document; bounding it keeps one op from carrying an arbitrarily large header.
pub const MAX_ACTOR_BYTES: usize = 256;

/// The longest lifecycle-op `reason` accepted, in bytes.
pub const MAX_LIFECYCLE_REASON_BYTES: usize = 1024;

/// The envelope `actor` of every row the `tick()` **repair pass** appends (PR 12).
///
/// A repaired row is written by the store itself, not by a caller, so it is never
/// attributed to the publisher of the forward row it was derived from: the audit log
/// shows honestly that the row was re-derived later. The `system:` prefix matches
/// the design's other store-originated actor (`system:ttl-reaper`, §3.2).
pub const REPAIR_ACTOR: &str = "system:repair";

/// Records per `read_partition_after_limited` batch in the `tick()` repair scan:
/// bounds the scan's peak memory (EHDB warns an unbounded partition read is an OOM
/// hazard, noetl/ai-meta#298). Tiny in unit tests, so every repair test drains
/// several batches per shard.
const REPAIR_SCAN_BATCH: usize = if cfg!(test) { 3 } else { 1024 };

/// Whether a value of [`V2_WRITES_ENV`] enables v2 writes. `None` is "unset".
///
/// Pure, so the accepted spellings are tested without mutating the process
/// environment (tests run in parallel).
pub fn v2_writes_from_env_value(value: Option<&str>) -> bool {
    value.map(str::trim) == Some("on")
}

/// Where the catalog's datasets live, and the knobs that are not safe to default.
#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub root: PathBuf,
    /// ⚠ One. `L0Engine` takes `&mut self` for appends and has **no built-in mutual
    /// exclusion** — "the caller is the shard owner". The only election/fencing code
    /// in EHDB is the shadow-mode, non-authoritative pair in `ehdb-reference`, which
    /// this crate deliberately does not depend on. Multi-writer is out of scope and
    /// would need work EHDB has not finished.
    pub shard_count: u32,

    /// Records per sealed part. `None` keeps EHDB's default of 1024.
    ///
    /// Exposed because it sets when a **merge** becomes eligible, and that interacts
    /// with [`CatalogStore::tick`]: EHDB's `MergePolicy::d1` has `trigger_run_len: 4`
    /// and only counts parts that are already durable, so a partition needs roughly
    /// `4 × seal_max_records` ops before any merge is planned. At the default that is
    /// ~**4,096**, which a test cannot reach quickly — and an untested merge driver is
    /// one nobody can show works.
    pub seal_max_records: Option<u64>,

    /// Whether this store may **write** v2 records (§3.5). `None`, the default,
    /// means "read [`V2_WRITES_ENV`] at open"; `Some` overrides the environment.
    ///
    /// Reads are unaffected either way: a store always reads v2 records.
    pub v2_writes: Option<bool>,
}

impl StoreConfig {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            shard_count: 1,
            seal_max_records: None,
            v2_writes: None,
        }
    }

    /// Enable or disable v2 writes explicitly, ignoring [`V2_WRITES_ENV`].
    ///
    /// The programmatic switch, so tests and embedders do not have to mutate the
    /// process environment.
    pub fn with_v2_writes(mut self, on: bool) -> Self {
        self.v2_writes = Some(on);
        self
    }

    /// The effective v2-writes setting: the override, else the environment.
    fn resolve_v2_writes(&self) -> bool {
        self.v2_writes.unwrap_or_else(|| {
            v2_writes_from_env_value(std::env::var(V2_WRITES_ENV).ok().as_deref())
        })
    }

    /// Override the records-per-part threshold. See [`StoreConfig::seal_max_records`].
    pub fn with_seal_max_records(mut self, n: u64) -> Self {
        self.seal_max_records = Some(n);
        self
    }

    fn l0(&self, dataset: &str) -> L0Config {
        let cfg = L0Config::for_dataset(dataset, self.root.join(dataset))
            .with_shard_count(self.shard_count)
            // ⚠ Set explicitly. See SEAL_MAX_AGE — and note this flag is
            // NECESSARY BUT NOT SUFFICIENT: an idle shard takes no appends, so
            // something must call `seal_aged_parts` on a timer. `CatalogStore::tick`
            // is that something, and a guard asserts it exists.
            .with_seal_max_age(Some(SEAL_MAX_AGE))
            // ⚠ `EveryAppend`, not `CallerDriven`. `CallerDriven` is only for a
            // writer that owns its commit points (`FeedWriter` does; a bare
            // `L0Engine` caller does not). Catalog writes are rare and each one
            // matters, so the fsync cost is irrelevant and the failure mode of being
            // wrong is losing a registration.
            .with_flush(FlushPolicy::EveryAppend);
        // `manifest_retain` is deliberately left at its default of 32. `0` means
        // unbounded, which on prod produced 6,770 snapshots and 19.4 GB behind
        // 71.8 MB of data and stopped every append.
        match self.seal_max_records {
            Some(n) => cfg.with_seal_max_records(n),
            None => cfg,
        }
    }
}

/// The catalog's four logs and the folds over them.
///
/// The EHDB-backed [`CatalogRepository`]. Every catalog method returns
/// [`CatalogError`]; `ehdb_core::EhdbError` is converted at this boundary by
/// `from_ehdb` and never escapes it.
pub struct CatalogStore {
    entities: L0Engine<EntityDataset>,
    attributes: L0Engine<AttributeDataset>,
    relations: L0Engine<RelationDataset>,
    types: L0Engine<TypeDataset>,
    shard_count: u32,
    /// Resolved once at open; see [`V2_WRITES_ENV`].
    v2_writes: bool,
    /// The c1 `op_seq` through which the `tick()` repair pass has verified every
    /// v2 forward row's index rows (PR 12). In memory only: `0` at open, so the
    /// first tick after every open scans the whole c1 log once, and later ticks scan
    /// only what was appended since. See [`CatalogStore::tick`].
    repair_watermark: u64,
    /// The in-memory candidate set of [`Self::paths_with_tag`] (PR 13): every
    /// `(tag, path)` that has an actor-carrying forward `sys.tag.*` row in the c3
    /// log, up to `watermark`. Empty at open; the first `paths_with_tag` after open
    /// scans the c3 log once, later calls only what was appended since. Interior
    /// mutability because it is a read-side cache filled by a read (`&self`).
    tag_scan: Mutex<TagScan>,
    /// The in-memory candidate set of [`Self::rdeps`] (PR 14): target path → every
    /// source path with a forward `Asserted` `depends_on` / `invokes` row naming it in
    /// the c2 log, up to `watermark`. Empty at open; filled by the first `rdeps` after
    /// open (one c2 scan in bounded batches), then incrementally. Nothing persisted.
    /// PR 15: the same pass keeps the observed-lineage index
    /// (`pointers::LineageIndex`) for `record_observed_lineage` and the lineage reads.
    edge_scan: Mutex<graph::EdgeScan>,
}

/// See [`CatalogStore::tag_scan`]. PR 15 generalises it: the same c3 pass also
/// indexes the actor-carrying forward `sys.at_uri.<hash>` rows (the candidates of
/// [`CatalogStore::pointers_at_uri`]), so one watermark serves both reads.
#[derive(Debug, Default)]
struct TagScan {
    /// The c3 `op_seq` through which the log has been scanned.
    watermark: u64,
    /// tag → paths with at least one actor-carrying forward row for it.
    candidates: BTreeMap<String, BTreeSet<String>>,
    /// uri hash → paths with at least one actor-carrying forward
    /// `sys.at_uri.<hash>` row (PR 15).
    at_uri: BTreeMap<String, BTreeSet<String>>,
    /// `(uri hash, path)` → `live` of the LATEST **actor-carrying** reverse row
    /// `\u{1}attr/sys.at_uri.<hash>` → `path` (PR 15, round 2): the self-heal
    /// decision of a `register_pointer` replay, answered in O(log n) instead of
    /// re-reading every reverse row under the hash (all paths at that URI) on each
    /// replay. Actor-less (forgeable) reverse rows are ignored, as before. All rows
    /// of one reverse key live in one shard and shards are read in `op_seq` order,
    /// so per-key order is the log order; this store's own appends are folded in by
    /// the next refresh (the watermark).
    at_uri_reverse: BTreeMap<(String, String), bool>,
}

/// tag → (current revision or `None` when removed, the `op_seq` of the deciding
/// forward row). See `CatalogStore::tag_state`.
type TagState = BTreeMap<String, (Option<u32>, Option<u64>)>;

/// One valid tag change read from a path's c3 forward rows (PR 13).
struct TagEvent {
    tag: String,
    /// `Some(revision)` for a `Set`, `None` for an `Unset`.
    to: Option<u32>,
    actor: String,
    op_seq: u64,
}

type Result<T> = std::result::Result<T, CatalogError>;

// PR 14: dependency graph queries and lock recording. A child module so it can use
// the private append points (and their gates) and folds of this one.
mod graph;
// PR 15: pointer registration, the `sys.at_uri.*` URI index and observed lineage. A
// child module for the same reason.
mod pointers;
// PR 19: read-only projections for the v2 read API (resolve one reference or a batch
// sharing one digest scan, blob and lock lookup by digest, the complete `search`
// type/attribute sets). A child module so it can use `StoreCandidates`.
mod reads;
pub use reads::{DigestScan, RefResolution};
// PR 21b: the history of one path (three exact indexed reads of c1, c2 and c3, forward
// rows only) behind the v2 `audit` route. A child module for the same reason.
mod history;
pub use history::PathHistory;
// PR 20a: the generic (API-facing) v2 writes — publish/import with the `system`
// namespace and managed types refused and the import conflicts typed, and the
// all-or-nothing observed-lineage batch. A child module for the same reason.
mod v2_api;
pub use v2_api::{
    is_managed_media_type, is_managed_resource_type, is_system_path, ImportConflict,
    LineageBatchError, ObservedLineage, V2WriteError, MANAGED_MEDIA_TYPES, MANAGED_RESOURCE_TYPES,
    MAX_LINEAGE_BATCH,
};

/// Convert EHDB's error into the catalog's, **variant for variant**.
///
/// ⚠⚠ Each arm keeps the same variant and the same payload, so the rendered text is
/// identical to what `EhdbError`'s `Display` produced (`"invalid identifier: …"`,
/// `"storage error: …"`, …). `catalog-api` maps errors to HTTP statuses by that text,
/// so collapsing everything into `Storage` here would turn every 400 into a 500.
pub(crate) fn from_ehdb(e: ehdb_core::EhdbError) -> CatalogError {
    use ehdb_core::EhdbError as E;
    match e {
        E::InvalidIdentifier(m) => CatalogError::InvalidIdentifier(m),
        E::InvalidState(m) => CatalogError::InvalidState(m),
        E::AlreadyExists(m) => CatalogError::AlreadyExists(m),
        E::NotFound(m) => CatalogError::NotFound(m),
        E::Storage(m) => CatalogError::Storage(m),
    }
}

/// The one rendering of a v2-gate refusal, shared by the c1, c2 and c3 gates so the
/// three cannot drift. `InvalidIdentifier`, so `catalog-api` answers 400 (PR 6).
fn v2_write_refused(what: &str) -> CatalogError {
    CatalogError::InvalidIdentifier(format!(
        "v2 write refused: {what} is a v2 record that v1.0.x readers cannot read; \
         v2 writes are off ({V2_WRITES_ENV} is not \"on\"). Enable them only after \
         every binary sharing this store root is a v2 reader \
         (design/unified-catalog.md §3.5)"
    ))
}

/// Whether `op` is a v2 revision-index row (`\u{1}digest/…` or `\u{1}semver/…`).
fn is_revision_index_row(op: &EntityOp) -> bool {
    match &op.op {
        EntityOpKind::TypeIndex { index, .. } => is_revision_index_key(index),
        EntityOpKind::Registered(_)
        | EntityOpKind::Archived { .. }
        | EntityOpKind::Restored
        | EntityOpKind::Lifecycle { .. } => false,
    }
}

/// The audit-actor rules shared by every v2 write (`transition_lifecycle`,
/// `publish`, `import`): trimmed, non-empty, at most [`MAX_ACTOR_BYTES`], no control
/// characters. Returns the trimmed actor, which is what gets stored. `what` names
/// the operation in the message ("a lifecycle op", "a publish", …).
fn validate_actor(actor: &str, what: &str) -> Result<String> {
    let actor = actor.trim();
    if actor.is_empty() {
        return Err(CatalogError::InvalidIdentifier(format!(
            "{what} needs a non-empty actor"
        )));
    }
    if actor.len() > MAX_ACTOR_BYTES || actor.chars().any(char::is_control) {
        return Err(CatalogError::InvalidIdentifier(format!(
            "{what} actor must be at most {MAX_ACTOR_BYTES} bytes without control characters"
        )));
    }
    Ok(actor.to_string())
}

/// A semver label must be selectable: the exact reference `<path>@<semver>` must
/// parse back ([`CatalogRef::parse`], including its [`catalog_model::ids::MAX_REF_BYTES`]
/// limit) as `path` with a [`VersionSelector::Semver`] equal to the label (build
/// metadata included). Otherwise a published label could never be resolved by
/// `path@semver`. Returns the reason on refusal.
fn check_semver_reference(path: &str, v: &semver::Version) -> std::result::Result<(), String> {
    let reference = format!("{path}@{v}");
    let parsed = CatalogRef::parse(&reference).map_err(|e| {
        format!("semver {v} of {path:?} is not selectable as a catalog reference: {e}")
    })?;
    let same_path = parsed.path.as_ref().map(|p| p.as_str()) == Some(path);
    let same_label = matches!(&parsed.selector, VersionSelector::Semver(s) if s == v);
    if !same_path || !same_label || parsed.expect.is_some() || parsed.resource_type.is_some() {
        return Err(format!(
            "semver {v} of {path:?}: the reference does not parse back as that path at \
             semver {v}"
        ));
    }
    Ok(())
}

/// **The reserved `sys.` namespace** (design §2.1, PR 13): a generic attribute write
/// (`set_attribute`, `unset_attribute`, `unset_localized_attribute`, and the v1 HTTP
/// attribute routes that call them) naming a `sys.*` attribute is refused with
/// `invalid identifier:` (HTTP 400) **whatever the v2 gate says**, before anything is
/// appended. Those names are written only by typed store operations — a tag
/// (`sys.tag.*`) by [`CatalogStore::move_tag`] / [`CatalogStore::remove_tag`]
/// (PR 13), a URI-index row (`sys.at_uri.*`) by [`CatalogStore::register_pointer`]
/// (PR 15) — so a generic write can neither forge nor erase one. v1 **reads** are unchanged: they keep showing every
/// `sys.*` row.
fn refuse_reserved_attribute_name(name: &str, what: &str) -> Result<()> {
    if is_reserved_attribute_name(name) {
        return Err(CatalogError::InvalidIdentifier(format!(
            "attribute {name:?} is in the reserved `sys.` namespace (design/unified-catalog.md \
             §2.1): it is written only by typed store operations (a sys.tag.* tag by \
             move_tag / remove_tag, a sys.at_uri.* URI-index row by register_pointer), \
             never by a generic {what}"
        )));
    }
    Ok(())
}

/// **Extraction never writes a `sys.*` row** (§2.1, PR 13): drop every extracted
/// attribute in the reserved namespace (silently — extraction never gates a
/// registration). Today's extractor prefixes every label with `labels.`, so this is
/// a backstop against a future extractor; it is unit-tested directly.
fn drop_reserved_extracted_attributes(attrs: Vec<Attribute>) -> Vec<Attribute> {
    attrs
        .into_iter()
        .filter(|a| !is_reserved_attribute_name(&a.name))
        .collect()
}

/// A tag must be selectable (§2.2, as PR 12's [`check_semver_reference`]): the exact
/// reference `<path>@<tag>` must parse back ([`CatalogRef::parse`], including its
/// 2048-byte limit) as `path` with a [`VersionSelector::Tag`] equal to `tag`.
fn check_tag_reference(path: &str, tag: &str) -> std::result::Result<(), String> {
    let reference = format!("{path}@{tag}");
    let parsed = CatalogRef::parse(&reference).map_err(|e| {
        format!("tag {tag:?} of {path:?} is not selectable as a catalog reference: {e}")
    })?;
    let same_path = parsed.path.as_ref().map(|p| p.as_str()) == Some(path);
    let same_tag = matches!(&parsed.selector, VersionSelector::Tag(t) if t == tag);
    if !same_path || !same_tag || parsed.expect.is_some() || parsed.resource_type.is_some() {
        return Err(format!(
            "tag {tag:?} of {path:?}: the reference does not parse back as that path at that tag"
        ));
    }
    Ok(())
}

/// How a tag's state reads in messages: `absent` or `revision <n>`.
fn tag_state_text(state: Option<u32>) -> String {
    match state {
        Some(r) => format!("revision {r}"),
        None => "absent".to_string(),
    }
}

/// The tag change one c3 forward row of `path` records, or `None` when the row is
/// not a **trusted** tag row (PR 13, design §2.1):
///
/// * it carries the envelope `actor` — an actor-less `sys.tag.*` row can only have
///   been written by a generic v1 write (older binaries did not refuse the reserved
///   namespace), so it is forgeable and ignored;
/// * its name is `sys.tag.<tag>` with a tag that passes [`validate_tag_name`];
/// * it is language-neutral (`lang: None`);
/// * a `Set` holds a **pinned** [`AttributeValue::Ref`] (revision > 0) to this same
///   `path` — tags never cross paths. Any other `Set` is ignored (never treated as a
///   removal).
fn tag_event(path: &str, op: &AttributeOp) -> Option<TagEvent> {
    let actor = op.actor.as_ref()?;
    if op.path != path {
        return None;
    }
    let (name, to) = match &op.op {
        AttributeOpKind::Set(a) if a.lang.is_none() => match &a.value {
            AttributeValue::Ref(r) if r.path == path => match r.version {
                Some(v) if v > 0 => (a.name.as_str(), Some(v)),
                _ => return None,
            },
            _ => return None,
        },
        AttributeOpKind::Unset { name, lang: None } => (name.as_str(), None),
        AttributeOpKind::Set(_)
        | AttributeOpKind::Unset { .. }
        | AttributeOpKind::Reverse { .. } => return None,
    };
    let tag = tag_of_attribute_name(name).filter(|t| is_valid_tag_name(t))?;
    Some(TagEvent {
        tag: tag.to_string(),
        to,
        actor: actor.clone(),
        op_seq: op.op_seq,
    })
}

/// The semver label recorded on an entity, if any.
fn recorded_semver(e: &Entity) -> Option<&semver::Version> {
    e.meta.as_ref().and_then(|m| m.semver.as_ref())
}

/// Whether a recorded revision holds the same content as a publish/import with
/// canonical digest `digest` and raw hash `sha`.
///
/// ⚠ When the body is present its digest is **computed from the body** and
/// `meta.canonical_digest` is never trusted (a raw gate-on `register` stores meta
/// unverified, so it may disagree with the body). A body `canonical_digest`
/// refuses is identified by `content_sha256`. Only when the body is absent is
/// `meta.canonical_digest` used ([`digest_of`]), else `content_sha256`.
fn holds_content(e: &Entity, digest: &Digest, sha: &str) -> bool {
    match e.content.as_deref() {
        Some(body) => match canonical_digest(body) {
            Ok(d) => &d == digest,
            Err(_) => e.content_sha256 == sha,
        },
        None => match digest_of(e).0 {
            Some(d) => &d == digest,
            None => e.content_sha256 == sha,
        },
    }
}

/// Whether a publish/import may write a pointer type (`dataset` / `artifact` /
/// `model`). Only `register_pointer` passes [`PointerTypes::Allowed`]: the public
/// `publish` / `import` refuse them (PR 15, D3), so every v2 pointer revision gets
/// the path mapping and the URI index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerTypes {
    Refused,
    Allowed,
}

/// What the publish/import decision concluded, before any append.
enum PublishPlan {
    /// The path already holds the content: append nothing, return this revision and
    /// the original forward op's sequence.
    Dedup { revision: u32, op_seq: u64 },
    /// Append a new revision.
    Append { revision: u32 },
}

/// A publish/import refusal with the **import conflicts typed** (PR 20a), so the
/// generic import ([`CatalogStore::import_generic`]) reports them without anyone
/// parsing message text. The raw [`CatalogStore::publish`] / [`CatalogStore::import`]
/// flatten it back to the [`CatalogError`] they always returned (same variant, same
/// text): [`PublishFailure::into_catalog`].
#[derive(Debug)]
enum PublishFailure {
    Catalog(CatalogError),
    Import(v2_api::ImportConflict, CatalogError),
}

impl From<CatalogError> for PublishFailure {
    fn from(e: CatalogError) -> Self {
        PublishFailure::Catalog(e)
    }
}

impl PublishFailure {
    fn into_catalog(self) -> CatalogError {
        match self {
            PublishFailure::Catalog(e) | PublishFailure::Import(_, e) => e,
        }
    }
}

impl CatalogStore {
    /// Open all four datasets under one root.
    pub fn open(cfg: &StoreConfig) -> Result<Self> {
        let sub = |name: &str| -> Result<Arc<dyn ehdb_l0::DurableSubstrate>> {
            Ok(Arc::new(
                LocalFsSubstrate::new(cfg.root.join(name).join("substrate")).map_err(from_ehdb)?,
            ))
        };
        Ok(Self {
            entities: L0Engine::open(cfg.l0(EntityDataset::NAME), sub(EntityDataset::NAME)?)
                .map_err(from_ehdb)?,
            attributes: L0Engine::open(
                cfg.l0(AttributeDataset::NAME),
                sub(AttributeDataset::NAME)?,
            )
            .map_err(from_ehdb)?,
            relations: L0Engine::open(cfg.l0(RelationDataset::NAME), sub(RelationDataset::NAME)?)
                .map_err(from_ehdb)?,
            types: L0Engine::open(cfg.l0(TypeDataset::NAME), sub(TypeDataset::NAME)?)
                .map_err(from_ehdb)?,
            shard_count: cfg.shard_count,
            v2_writes: cfg.resolve_v2_writes(),
            repair_watermark: 0,
            tag_scan: Mutex::new(TagScan::default()),
            edge_scan: Mutex::new(graph::EdgeScan::default()),
        })
    }

    /// Whether this store writes v2 records (resolved at open; see [`V2_WRITES_ENV`]).
    pub fn v2_writes_enabled(&self) -> bool {
        self.v2_writes
    }

    /// **The v2 write gate** (§3.5). Refuses a relation op a v1.0.x reader cannot
    /// read — a v2 kind (`depends_on`, `produces`, `consumes`), `Provenance::Resolved`,
    /// or an envelope `actor` — unless v2 writes are on.
    ///
    /// ⚠ Called before ANY append of a logical write, so a refusal leaves nothing
    /// behind: no forward row, no reverse row.
    ///
    /// `InvalidIdentifier` ("the caller sent something the catalog refuses") rather
    /// than `InvalidState`, because the refusal is about the record the caller sent,
    /// and `catalog-api` classifies the `invalid identifier` prefix as 400, never 500.
    fn check_v2_relation_write(&self, op: &RelationOp) -> Result<()> {
        if self.v2_writes || !op.is_v2() {
            return Ok(());
        }
        let what = match &op.op {
            RelationOpKind::Asserted(r) if r.kind.is_v2() => {
                format!("relation kind {:?}", r.kind.discriminant())
            }
            RelationOpKind::Asserted(r) if r.discovered_by.is_v2() => {
                "provenance \"resolved\"".to_string()
            }
            _ => "an op envelope `actor`".to_string(),
        };
        Err(v2_write_refused(&what))
    }

    /// The one place a c2 record is appended. Every relation write goes through it,
    /// so the v2 gate cannot be bypassed by a new write path.
    fn append_relation(&mut self, op: RelationOp) -> Result<u64> {
        self.check_v2_relation_write(&op)?;
        self.relations.append_writer_assigned(op).map_err(from_ehdb)
    }

    /// **The c1 v2 write gate** (§3.5, PR 11): the PR 6 rule extended to entity ops.
    /// Refuses, unless v2 writes are on, any op a v1.0.x reader cannot read
    /// ([`EntityOp::is_v2`]): a `Lifecycle` op, a `Registered` entity carrying
    /// `meta`, or any envelope `actor`. Same error and status as the c2 gate.
    ///
    /// PR 12: a row under a revision-index key (`\u{1}digest/`, `\u{1}semver/`) is
    /// v2 **whatever its envelope says** ([`is_revision_index_row`]); it is refused
    /// with the gate off even if it somehow lacked the actor.
    fn check_v2_entity_write(&self, op: &EntityOp) -> Result<()> {
        if self.v2_writes || !(op.is_v2() || is_revision_index_row(op)) {
            return Ok(());
        }
        let what = match &op.op {
            EntityOpKind::Lifecycle { .. } => "a lifecycle op",
            EntityOpKind::Registered(e) if e.is_v2() => "`Entity.meta` on a registration",
            EntityOpKind::TypeIndex { index, .. } if is_revision_index_key(index) => {
                "a digest/semver index row"
            }
            // Only the envelope is left: a v1 payload with `actor: Some`.
            EntityOpKind::Registered(_)
            | EntityOpKind::Archived { .. }
            | EntityOpKind::Restored
            | EntityOpKind::TypeIndex { .. } => "an op envelope `actor`",
        };
        Err(v2_write_refused(what))
    }

    /// **The one place a c1 record is appended.** Every entity write — registration
    /// forward rows, type-index rows, archive, restore and lifecycle ops — goes
    /// through it, so the v2 gate cannot be bypassed by a new write path.
    ///
    /// ⚠ A logical write that appends several c1/c3/c2 rows must still check the gate
    /// **before its first row** (see [`Self::register`]); this choke point is the
    /// backstop that guarantees no v2 record is ever written with the gate off.
    fn append_entity(&mut self, op: EntityOp) -> Result<u64> {
        // §2.1: actor in exactly one place — refused whatever the gate says, since
        // such a record would not deserialize back.
        op.check_actor_placement()
            .map_err(|e| CatalogError::InvalidIdentifier(format!("{:?}: {e}", op.path)))?;
        // §2.1 again, PR 12: a revision-index row is written only by a v2 operation,
        // so its actor must be in the envelope. Refused whatever the gate says.
        if is_revision_index_row(&op) && op.actor.is_none() {
            return Err(CatalogError::InvalidIdentifier(format!(
                "{:?}: a digest/semver index row must carry the envelope `actor`",
                op.path
            )));
        }
        self.check_v2_entity_write(&op)?;
        self.entities.append_writer_assigned(op).map_err(from_ehdb)
    }

    /// **The c3 v2 write gate** (§3.5, PR 11). `AttributeOpKind` has no v2 variant,
    /// so only an envelope `actor` makes a c3 record v2.
    fn check_v2_attribute_write(&self, op: &AttributeOp) -> Result<()> {
        if self.v2_writes || !op.is_v2() {
            return Ok(());
        }
        Err(v2_write_refused("an op envelope `actor`"))
    }

    /// **The one place a c3 record is appended** (forward `Set`/`Unset` rows and
    /// reverse-index rows), so the v2 gate cannot be bypassed by a new write path.
    fn append_attribute(&mut self, op: AttributeOp) -> Result<u64> {
        self.check_v2_attribute_write(&op)?;
        self.attributes
            .append_writer_assigned(op)
            .map_err(from_ehdb)
    }

    /// The registration half of the v2 gate, run **before any row of a
    /// registration is appended and before the PR 9 / PR 10 checks**, so a
    /// meta-carrying entity is refused with the gate off even when it would
    /// otherwise be a same-hash no-op, and nothing at all is written.
    ///
    /// With the gate on, `meta` must pass [`catalog_model::VersionMeta::validate`]
    /// (its fields are public, so an invalid one can be built without serde); an
    /// invalid one is refused as `invalid identifier:` and nothing is appended.
    ///
    /// ⚠ **Not checked here (PR 12):** that `meta.canonical_digest` matches the
    /// content, semver uniqueness, and the `\u{1}digest`/`\u{1}semver` rows. A
    /// registration with `meta` is stored as given; no revision is allocated.
    fn check_registration_meta(&self, entity: &Entity) -> Result<()> {
        let Some(meta) = &entity.meta else {
            return Ok(());
        };
        if !self.v2_writes {
            return Err(v2_write_refused("`Entity.meta` on a registration"));
        }
        meta.validate().map_err(|e| {
            CatalogError::InvalidIdentifier(format!(
                "{:?} version {}: {e}",
                entity.path, entity.version
            ))
        })
    }

    // --- writes -------------------------------------------------------------

    /// Register one entity version. **A `(path, version)` is immutable once written**
    /// (design/unified-catalog.md §7 row 9, §6 "Immutability").
    ///
    /// * No record at `(path, version)`: appended (forward row, then type-index row);
    ///   returns the new forward op's sequence.
    /// * A record with the **same** `content_sha256`: an idempotent **no-op**. Nothing
    ///   is appended — no forward row, no type-index row — and the **original** forward
    ///   op's sequence is returned, so a replay is indistinguishable from the first call.
    /// * A record with a **different** `content_sha256`: refused with
    ///   [`CatalogError::AlreadyExists`] (`already exists: …`, HTTP 409 via
    ///   `catalog-api`). The message names the path and version and never echoes
    ///   content. Nothing is appended.
    ///
    /// What "existing" means is defined on [`Self::recorded_version`]: archived versions
    /// count, so archiving never frees a `(path, version)` for different content.
    ///
    /// ⚠ The check-then-append is atomic only under the **single writer** (`&mut self`,
    /// and `catalog-api`'s mutex, §3.4). `ehdb-l0` has no expected-version append.
    ///
    /// ⚠ **A replay does not heal a half-written registration.** The no-op is decided
    /// from the forward row alone, so if a previous call crashed after the forward row
    /// but before the type-index row, a same-hash replay appends nothing and the
    /// type-index row stays missing. [`Self::archive`] + [`Self::restore`] re-append it
    /// (both call `refresh_type_index`), but that is a side effect, not a repair path.
    /// Re-deriving missing synthetic rows from forward rows is deferred to the `tick()`
    /// repair pass (design §3.4).
    ///
    /// # One resource type per path (§7 row 10)
    ///
    /// Checked **before** the immutability rule: a path is refused under any
    /// `resource_type` other than the one recorded for it, with
    /// [`catalog_model::TypeConflict`] (`already exists: resource type conflict: …`,
    /// HTTP 409), and nothing is appended. So a same-`(path, version)`, same-hash replay
    /// under a *different* type is refused, not a no-op. See [`Self::check_single_type`]
    /// for what "recorded" means (every `Registered` op ever written for the path —
    /// archiving every version never frees it).
    ///
    /// # `Entity.meta` (PR 11)
    ///
    /// An entity carrying `meta` is a v2 record: refused with `invalid identifier:
    /// v2 write refused: …` unless v2 writes are on, **before** the type and
    /// immutability checks and before any append (see
    /// [`Self::check_registration_meta`]). With the gate on it is validated and
    /// stored as given. **ASSUMPTION:** the PR 9 identity stays `content_sha256`, so
    /// a same-hash replay whose `meta` differs from the recorded one is the same
    /// silent no-op as any other same-hash replay — the recorded entity (and its
    /// `meta`, or lack of one) wins and the original `op_seq` is returned.
    pub fn register(&mut self, entity: Entity) -> Result<u64> {
        assert_forward_path_is_not_a_synthetic_key(&entity.path)
            .map_err(CatalogError::InvalidIdentifier)?;
        self.check_registration_meta(&entity)?;
        if let Some(original) = self.check_registration(&entity)? {
            return Ok(original);
        }
        self.append_registration(entity)
    }

    /// Every check a registration must pass before any append, over **one** read of
    /// the path's forward history: the type rule (PR 10) first, then immutability
    /// (PR 9). `Ok(Some(seq))` is an idempotent replay (append nothing, return `seq`);
    /// `Ok(None)` means append.
    ///
    /// ⚠ O(path history) under the single writer (§7 risks); deliberately uncached, so
    /// it can never disagree with the log.
    fn check_registration(&self, entity: &Entity) -> Result<Option<u64>> {
        let ops = self
            .entities
            .read_index_after(&entity.path, 0)
            .map_err(from_ehdb)?;
        Self::check_single_type(entity, &ops)?;
        Self::check_registration_semver(entity, &ops)?;
        Self::check_version_immutable(entity, ops)
    }

    /// **PR 12: semver uniqueness for a raw meta-carrying registration** (gate on;
    /// PR 11 lets `register` store a `meta` as given). A semver label bound to any
    /// *other* version of the path (compared by [`semver_identity`], i.e. ignoring
    /// build metadata, ADR-2) is refused with `already exists:`, so the label stays
    /// unique per path whichever write path recorded it. The same version is left to
    /// the immutability rule (a same-hash replay is still a no-op).
    ///
    /// ⚠ This is the only PR 12 invariant a raw `register` enforces: it still writes
    /// no `\u{1}digest`/`\u{1}semver` row, allocates no revision and does not check
    /// `meta.canonical_digest` against the body. `publish` / `import` are the v2
    /// write paths.
    fn check_registration_semver(entity: &Entity, ops: &[EntityOp]) -> Result<()> {
        let Some(wanted) = recorded_semver(entity) else {
            return Ok(());
        };
        let id = semver_identity(wanted);
        for (version, (_, e)) in Self::recorded_by_version(ops) {
            if version == entity.version {
                continue;
            }
            if let Some(v) = recorded_semver(&e).filter(|v| semver_identity(v) == id) {
                return Err(CatalogError::AlreadyExists(format!(
                    "{:?}: semver {wanted} is already bound to version {version} (as {v}); \
                     a semver label is unique per path and never re-pointed",
                    entity.path
                )));
            }
        }
        Ok(())
    }

    /// The latest `Registered` op of **every** version of a path, from its forward
    /// `ops`: `version → (op_seq, entity)`. Folded per version with
    /// [`fold_latest_by`] (never `.last()`); archived and restored versions included
    /// (an archive never erases a registration), lifecycle and type-index rows
    /// excluded. The shared definition of "recorded" for PR 9-style checks and for
    /// publish/import.
    fn recorded_by_version(ops: &[EntityOp]) -> BTreeMap<u32, (u64, Entity)> {
        let registered: Vec<&EntityOp> = ops
            .iter()
            .filter(|o| match &o.op {
                EntityOpKind::Registered(_) => true,
                EntityOpKind::Archived { .. }
                | EntityOpKind::Restored
                | EntityOpKind::Lifecycle { .. }
                | EntityOpKind::TypeIndex { .. } => false,
            })
            .collect();
        fold_latest_by(registered, |o| o.version)
            .into_iter()
            .filter_map(|(v, o)| match &o.op {
                EntityOpKind::Registered(e) => Some((v, (o.op_seq, (**e).clone()))),
                EntityOpKind::Archived { .. }
                | EntityOpKind::Restored
                | EntityOpKind::Lifecycle { .. }
                | EntityOpKind::TypeIndex { .. } => None,
            })
            .collect()
    }

    /// **One resource type per path** (design/unified-catalog.md §7 row 10).
    ///
    /// The recorded types are folded from **every `Registered` forward op ever written
    /// for the path** — every version, archived or restored, and every historical
    /// `Registered` op of a version (including a pre-PR-9 overwrite). Never from
    /// [`Self::versions`]/[`Self::latest`] (live views: archiving would free the path)
    /// and never from the `\u{1}type/<kind>` index rows (derived, tombstoned on
    /// archive). Lifecycle ops (`Archived`, `Restored`, and any later lifecycle state
    /// such as PR 11's yank) are not `Registered` records, so no lifecycle state can
    /// ever free a path for another type.
    ///
    /// Types compare in the store's canonical form, **lowercase** (`str::to_lowercase`,
    /// not trimmed), the same normalisation [`crate::datasets::type_key`]
    /// files the type listing under — so `Playbook` and `playbook` are one type, as
    /// they already share one listing. The store never trimmed a type (`catalog-api`
    /// trims and lowercases before calling; ingest lowercases `kind`).
    ///
    /// ⚠ **ASSUMPTION (spec-literal, legacy stores):** the requested type must equal
    /// **every** type ever recorded. A pre-PR-10 path already recorded under two types
    /// therefore accepts no further registration of any type (it is frozen); its reads,
    /// archive and restore are unchanged and nothing is rewritten.
    fn check_single_type(entity: &Entity, ops: &[EntityOp]) -> Result<()> {
        let recorded: std::collections::BTreeSet<String> = ops
            .iter()
            .filter_map(|o| match &o.op {
                EntityOpKind::Registered(e) => Some(e.resource_type.to_lowercase()),
                // Not registrations: none of them records a type, so none (a yank
                // included) can add or free one.
                EntityOpKind::Archived { .. }
                | EntityOpKind::Restored
                | EntityOpKind::Lifecycle { .. }
                | EntityOpKind::TypeIndex { .. } => None,
            })
            .collect();
        let requested = entity.resource_type.to_lowercase();
        if recorded.iter().all(|t| *t == requested) {
            return Ok(());
        }
        Err(catalog_model::TypeConflict {
            path: entity.path.clone(),
            requested: entity.resource_type.clone(),
            recorded: recorded.into_iter().collect(),
        }
        .into_error())
    }

    /// The **recorded** registration of `(path, version)`, if any: the forward op's
    /// sequence and the entity it carries, from the path's forward `ops`.
    ///
    /// This is the immutability check's definition of "existing":
    ///
    /// * Folded **per version** with [`fold_latest_by`] over the path's `Registered`
    ///   ops only — never `.last()` (one path key carries every version) and never
    ///   [`Self::versions`], which drops a version whose latest op is an archive *or a
    ///   restore* and so would let either free the slot.
    /// * **Archived versions count.** An `Archived` op does not erase the record; the
    ///   version is still resolvable by `entity_id` and its content is still the
    ///   content of `path@version`. So archive never frees a `(path, version)`.
    /// * Type-index rows are excluded (they carry `version: 0`), and so are lifecycle
    ///   ops (PR 11): a yank never frees a `(path, version)`.
    /// * Pre-PR-9 stores may hold several `Registered` ops for one version (the old
    ///   overwrite). The **latest** is what `latest()`/`versions()` serve, so it is the
    ///   record compared against and its sequence is the one a no-op returns.
    fn recorded_version(ops: Vec<EntityOp>, version: u32) -> Option<(u64, Entity)> {
        let registered: Vec<_> = ops
            .into_iter()
            .filter(|o| o.version == version && matches!(o.op, EntityOpKind::Registered(_)))
            .collect();
        let mut folded = fold_latest_by(registered, |o| o.version);
        folded.remove(&version).and_then(|o| match o.op {
            EntityOpKind::Registered(e) => Some((o.op_seq, *e)),
            _ => None,
        })
    }

    /// The immutability rule, before any append. `Ok(Some(seq))` is an idempotent
    /// replay (return `seq`, append nothing); `Ok(None)` means "not yet recorded,
    /// append"; `Err(AlreadyExists)` is a different-content collision.
    ///
    /// ⚠ **ASSUMPTION (spec-literal, §7 row 9):** `content_sha256` equality alone is
    /// the identity. A replay whose `entity_id` or `content` projection differs but
    /// whose hash matches is still a **silent** no-op: the recorded entity wins and
    /// nothing about the replay is written. A replay under a different
    /// `resource_type` never reaches this check: [`Self::check_single_type`] runs first
    /// and refuses it (PR 10 superseded PR 9's no-op for the cross-type case only).
    fn check_version_immutable(entity: &Entity, ops: Vec<EntityOp>) -> Result<Option<u64>> {
        match Self::recorded_version(ops, entity.version) {
            None => Ok(None),
            Some((seq, recorded)) if recorded.content_sha256 == entity.content_sha256 => {
                Ok(Some(seq))
            }
            Some(_) => Err(CatalogError::AlreadyExists(format!(
                "{:?} version {} is already registered with different content \
                 (content_sha256 differs); a (path, version) is immutable once written \
                 — register a new version instead",
                entity.path, entity.version
            ))),
        }
    }

    /// The append half of [`Self::register`], after every check has passed.
    fn append_registration(&mut self, entity: Entity) -> Result<u64> {
        let type_name = entity.resource_type.clone();
        let path_for_index = entity.path.clone();
        let op = EntityOp {
            // Assigned by the engine in `append_writer_assigned`; see
            // `Dataset::assign_sort_key`. A placeholder here, never the real key.
            op_seq: 0,
            path: entity.path.clone(),
            version: entity.version,
            op: EntityOpKind::Registered(Box::new(entity)),
            // v1 writes never carry an envelope actor (§2.1).
            actor: None,
        };
        // Forward first, for the same reason as the c3 reverse row: a crash between
        // the two leaves the forward answer complete and the listing short by one.
        let forward_seq = self.append_entity(op)?;
        self.write_type_index(&path_for_index, &type_name, true)?;
        Ok(forward_seq)
    }

    /// Append one type-index row. Shared by register/archive/restore so the three
    /// cannot drift in how they build the key.
    fn write_type_index(&mut self, path: &str, resource_type: &str, live: bool) -> Result<u64> {
        let op = EntityOp {
            op_seq: 0,
            path: path.to_string(),
            // ⚠ Zero, never a real version. A type-index row is about the PATH, not
            // about one version of it: a listing must not show a path twice because
            // it has three versions. The forward folds filter these rows out, so the
            // 0 can never become a phantom version.
            version: 0,
            op: EntityOpKind::TypeIndex {
                index: crate::datasets::type_key(resource_type),
                path: path.to_string(),
                live,
            },
            actor: None,
        };
        self.append_entity(op)
    }

    /// **List every live resource of one type.**
    ///
    /// The query that would otherwise force a fifth dataset, and the one that makes
    /// AC3's claim — "adding a resource type costs no schema" — checkable rather than
    /// asserted. Before this, `catalog list` printed that it could not do it.
    ///
    /// ⚠ Folded per PATH, not with `.last()`. Many paths share one type key (~1,600
    /// under `playbook` at expected size), so `.last()` would return one of them,
    /// successfully. The sibling c3 index measured exactly that: 1 of 49.
    pub fn resources_of_type(&self, resource_type: &str) -> Result<Vec<String>> {
        let key = crate::datasets::type_key(resource_type);
        let ops = self.entities.read_index_after(&key, 0).map_err(from_ehdb)?;
        // Only type-index rows live under a type key (every other op, a lifecycle op
        // included, is indexed by its path); the other arms are listed explicitly so
        // a new variant has to be considered here.
        let folded = fold_latest_by(ops, |o| match &o.op {
            EntityOpKind::TypeIndex { path, .. } => path.clone(),
            EntityOpKind::Registered(_)
            | EntityOpKind::Archived { .. }
            | EntityOpKind::Restored
            | EntityOpKind::Lifecycle { .. } => o.path.clone(),
        });
        let mut out: Vec<String> = folded
            .into_values()
            .filter_map(|op| match op.op {
                EntityOpKind::TypeIndex {
                    path, live: true, ..
                } => Some(path),
                EntityOpKind::TypeIndex { live: false, .. }
                | EntityOpKind::Registered(_)
                | EntityOpKind::Archived { .. }
                | EntityOpKind::Restored
                | EntityOpKind::Lifecycle { .. } => None,
            })
            .collect();
        out.sort();
        Ok(out)
    }

    /// Soft-delete one version (the legacy v1 archive).
    ///
    /// ⚠ Archive is **not** a lifecycle state (§2.3): it appends an `Archived` op and
    /// never touches the revision's lifecycle, which [`Self::revisions`] keeps
    /// showing next to the distinct `archived` flag.
    ///
    /// # Permissive on unregistered versions (decision, PR 12 review)
    ///
    /// `archive` does **not** check that `(path, version)` was ever registered: an
    /// unregistered version gets an orphan `Archived` op, exactly as in v1 (the v1
    /// `DELETE /api/catalog/objects/{path}?version=N` route checks only that the
    /// path has *some* live version, and answers 200). Kept on purpose: a v1 store
    /// may already hold such orphans, so tightening this would not protect existing
    /// data, and `store_err` would map a `not found:` here to 500. Instead
    /// [`Self::publish`] skips past, and [`Self::import`] refuses, any revision that
    /// already carries forward ops, so no revision is ever born archived.
    pub fn archive(&mut self, path: &str, version: u32, at: i64) -> Result<u64> {
        let op = EntityOp {
            // Assigned by the engine in `append_writer_assigned`; see
            // `Dataset::assign_sort_key`. A placeholder here, never the real key.
            op_seq: 0,
            path: path.to_string(),
            version,
            op: EntityOpKind::Archived { at },
            actor: None,
        };
        let forward_seq = self.append_entity(op)?;
        self.refresh_type_index(path)?;
        Ok(forward_seq)
    }

    /// Undo a legacy archive of one version.
    ///
    /// ⚠ Restore clears only the `archived` flag; it never resets or reverses the
    /// revision's lifecycle (a yanked revision stays yanked).
    ///
    /// # Refused on a yanked revision (design §2.3; PR 12)
    ///
    /// `Restored` applies only to legacy archives and never reverses a yank: when
    /// the revision's latest lifecycle op is `Yanked`, the restore is refused with
    /// [`CatalogError::InvalidState`] (`invalid state: restore refused: …`) and
    /// nothing is appended. Checked whatever the v2 gate says (with the gate off a
    /// lifecycle op can only have been written earlier with it on). ⚠ The v1
    /// `POST /api/catalog/restore` route maps `invalid state` to **500** today
    /// (`store_err`); PR 20 should map it to 409. Archiving a yanked revision stays
    /// allowed (archive and lifecycle are independent axes).
    ///
    /// Like [`Self::archive`], restore of a never-registered version is permissive
    /// (it appends an orphan `Restored`); publish/import treat that version as
    /// orphaned too.
    pub fn restore(&mut self, path: &str, version: u32) -> Result<u64> {
        let ops: Vec<EntityOp> = self
            .entities
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| o.version == version && !o.op.is_type_index())
            .collect();
        if catalog_model::revision::fold_lifecycle(ops.iter().map(|o| &o.op)).is_terminal() {
            return Err(CatalogError::InvalidState(format!(
                "restore refused: {path:?} version {version} is yanked; `Restored` applies \
                 only to legacy archives and never reverses a yank (republish as a new \
                 revision)"
            )));
        }
        let op = EntityOp {
            // Assigned by the engine in `append_writer_assigned`; see
            // `Dataset::assign_sort_key`. A placeholder here, never the real key.
            op_seq: 0,
            path: path.to_string(),
            version,
            op: EntityOpKind::Restored,
            actor: None,
        };
        let forward_seq = self.append_entity(op)?;
        self.refresh_type_index(path)?;
        Ok(forward_seq)
    }

    /// **Append a lifecycle transition for one revision** (design/unified-catalog.md
    /// §2.3, §3.2 `catalog.version.lifecycle_changed`, §3.4 "lifecycle"; roadmap
    /// PR 11). Returns the new op's sequence.
    ///
    /// Checked in this order, under the single writer, before anything is appended
    /// (a refusal appends nothing):
    ///
    /// 1. **The v2 gate.** A lifecycle op is v2-only; with v2 writes off it is
    ///    refused with `invalid identifier: v2 write refused: a lifecycle op …`
    ///    (HTTP 400 class), whatever else is wrong with the request.
    /// 2. `path` is not a synthetic key and (PR 20a) not in the reserved `system`
    ///    namespace; `actor`, trimmed, is non-empty, at most
    ///    [`MAX_ACTOR_BYTES`] and free of control characters (it is stored trimmed);
    ///    `reason`, when given, is not blank and at most
    ///    [`MAX_LIFECYCLE_REASON_BYTES`]; `at` is not negative; `to` is a valid value
    ///    (a yank needs a reason). Each is `invalid identifier:`.
    /// 3. **The revision exists**: some `Registered` op was written for
    ///    `(path, version)`, archived or not. Otherwise `not found:`.
    /// 4. **Only legal transitions** ([`Lifecycle::transition`]): the current state
    ///    is the fold of the revision's lifecycle ops (latest wins), `Published` when
    ///    there is none (the §3.5 upcast). Self-transitions are refused and `Yanked`
    ///    is terminal. A refusal is [`CatalogError::InvalidState`] (`invalid state:
    ///    lifecycle transition refused …`). ⚠ `catalog-api`'s `store_err` maps that
    ///    prefix to **500** today; this PR adds no route, and the PR 20 lifecycle
    ///    route must map it to 409.
    ///
    /// The op is `Lifecycle { to, at, reason, actor }` with the actor **inline** and
    /// the envelope `actor` absent (§2.1). `at` is supplied by the caller, exactly as
    /// for [`Self::archive`]: the store has no clock of its own (`catalog-api` stamps
    /// both from `SystemTime::now()` in epoch micros).
    ///
    /// **ASSUMPTION:** an **archived** revision may change lifecycle. Archive and
    /// lifecycle are independent axes (§2.3: `archived` is shown *next to* the
    /// lifecycle), so a yank of an archived revision is recorded, and it stays
    /// yanked if the revision is later restored.
    ///
    /// **ASSUMPTION:** v1 reads (`versions`, `latest`, `resources_of_type`, the v1
    /// HTTP routes) are **unchanged** by lifecycle ops in this release — a yanked or
    /// deprecated revision still appears in them. Lifecycle-aware selection (`Latest`
    /// skips `Draft`/`Yanked`, archived revisions unresolvable) is PR 19's resolve.
    /// [`Self::revisions`] is the read that shows lifecycle.
    pub fn transition_lifecycle(
        &mut self,
        path: &str,
        version: u32,
        to: Lifecycle,
        reason: Option<String>,
        actor: String,
        at: i64,
    ) -> Result<u64> {
        if !self.v2_writes {
            return Err(v2_write_refused("a lifecycle op"));
        }
        assert_forward_path_is_not_a_synthetic_key(path)
            .map_err(CatalogError::InvalidIdentifier)?;
        // PR 20a: the reserved `system` namespace is written only by internal seeding.
        v2_api::refuse_system_path(path, "a lifecycle op")?;
        let actor = validate_actor(&actor, "a lifecycle op")?;
        let bad = |m: String| Err(CatalogError::InvalidIdentifier(m));
        if let Some(r) = &reason {
            if r.trim().is_empty() || r.len() > MAX_LIFECYCLE_REASON_BYTES {
                return bad(format!(
                    "a lifecycle op reason, when given, must be non-blank and at most \
                     {MAX_LIFECYCLE_REASON_BYTES} bytes (omit it for no reason)"
                ));
            }
        }
        if at < 0 {
            return bad(format!("a lifecycle op `at` ({at}) cannot be negative"));
        }
        to.validate()
            .map_err(|e| CatalogError::InvalidIdentifier(format!("lifecycle target: {e}")))?;

        let ops: Vec<EntityOp> = self
            .entities
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| o.version == version && !o.op.is_type_index())
            .collect();
        let registered = ops.iter().any(|o| match &o.op {
            EntityOpKind::Registered(_) => true,
            EntityOpKind::Archived { .. }
            | EntityOpKind::Restored
            | EntityOpKind::Lifecycle { .. }
            | EntityOpKind::TypeIndex { .. } => false,
        });
        if !registered {
            return Err(CatalogError::NotFound(format!(
                "{path:?} version {version} is not registered; a lifecycle op needs a \
                 registered revision"
            )));
        }
        let current = catalog_model::revision::fold_lifecycle(ops.iter().map(|o| &o.op));
        current.transition(to.clone()).map_err(|e| {
            CatalogError::InvalidState(format!(
                "lifecycle transition refused for {path:?} version {version}: {e}"
            ))
        })?;

        self.append_entity(EntityOp {
            op_seq: 0,
            path: path.to_string(),
            version,
            op: EntityOpKind::Lifecycle {
                to,
                at,
                reason,
                actor,
            },
            // §2.1: a lifecycle op carries its actor inline, never in the envelope.
            actor: None,
        })
    }

    // --- v2 publish / import (PR 12) ------------------------------------------

    /// **Publish one version: the store allocates the revision** (design
    /// §2.3, §3.2 `catalog.registered` with `meta`, §3.4 "publish"; roadmap PR 12).
    ///
    /// Checked in this order, under the single writer (`&mut self`), and **every
    /// refusal happens before any row is appended** (nothing is written to c1–c4):
    ///
    /// 1. **The v2 gate.** With v2 writes off: `invalid identifier: v2 write refused:
    ///    a publish …` (HTTP 400 class, as PR 6 / PR 11), whatever else is wrong.
    ///    * **Then: not a pointer type** (PR 15, D3 as settled in round 3): a
    ///      `resource_type` of `dataset`, `artifact` or `model` is refused outright
    ///      with `invalid identifier: … pointer revisions are written only through
    ///      register_pointer`, before the content is parsed, canonicalized or hashed
    ///      (a string compare), so every v2 pointer revision gets the
    ///      `<ns>/<segment>/<name>` path mapping and its `sys.at_uri.*` URI index
    ///      (and so `pointers_at_uri` is the full set). The same applies to
    ///      [`Self::import`]. A v1 `register` of these types is unchanged (pointer
    ///      reads ignore it: no envelope actor).
    /// 2. **Inputs** (`invalid identifier:`): `path` is a canonical
    ///    [`CatalogPath`] (so it has no control character and can never be, or be
    ///    confused with, a `\u{1}` synthetic key or the `\u{1f}` semver separator);
    ///    `resource_type` is non-empty, lowercase and trimmed (refused, never
    ///    rewritten); the actor follows the lifecycle-op rules (stored trimmed);
    ///    `meta` passes [`catalog_model::VersionMeta::validate`]; the content has a
    ///    canonical digest ([`canonical_digest`]; content that is not one YAML/JSON
    ///    document **cannot be published**, and the error never echoes it);
    ///    `meta.canonical_digest` equals it; and a semver, when given, is
    ///    selectable: `<path>@<semver>` parses back as a canonical
    ///    [`CatalogRef`] at [`VersionSelector::Semver`] equal to the label, within
    ///    the 2048-byte reference limit.
    ///    * **ASSUMPTION — `server:` source on publish:** `meta.source =
    ///      "server:<catalog_id>"` (§3.6) is accepted on `publish` too, not only on
    ///      `import`; the store does not tie a source to an operation. Restricting
    ///      who may claim server provenance is the callers' authorization (PR 20).
    /// 3. **One resource type per path** (PR 10, [`Self::check_single_type`]), over
    ///    the same one read of the path's forward history as everything below.
    /// 4. **Dedup by canonical digest, per path** (§2.3). Decided from the path's
    ///    authoritative forward `Registered` rows — never from the `\u{1}digest`
    ///    index alone, so a crash that lost an index row can never produce a second
    ///    revision of the same content. A recorded revision "holds" the content when
    ///    its canonical digest (**computed from its body** when it has one —
    ///    `meta.canonical_digest` is never trusted over the body — else its
    ///    `meta`'s) equals the request's, or — for a legacy revision with no
    ///    digest — when its `content_sha256` does. Only **resolvable** revisions
    ///    count: `Published`, `Deprecated` (and `Draft`) revisions that are not
    ///    archived (restored ones count again). A **yanked** revision and a
    ///    **legacy-archived** (archived, not restored) one are skipped, so the same
    ///    content published again gets a **new** revision — §2.3 "a yanked version
    ///    that must come back is republished as a new revision", §2.2 archived
    ///    revisions are unresolvable. A hit returns that revision with
    ///    `deduplicated: true` and the original forward `op_seq`, appending nothing.
    ///    When several eligible revisions hold it (a republish after a yank, an
    ///    import, or a legacy store), the **highest** is returned (deterministic).
    ///    A **legacy v1 revision** holding the content dedups too, and does so
    ///    **permanently**: nothing is appended, so it stays without digest/semver
    ///    index rows (the repair only indexes v2 forward rows) and is not listed by
    ///    [`Self::paths_with_digest`].
    ///    * **ASSUMPTION — same digest, semver:** no semver requested, or exactly
    ///      the semver the revision already carries, is the idempotent dedup. A
    ///      *different* semver, or a semver for a revision recorded without one, is
    ///      refused with `already exists:` — a label is never silently dropped,
    ///      added to an existing revision later, or re-pointed (ADR-2: "set at most
    ///      once per revision").
    /// 5. **Semver uniqueness per path** (§2.3): a requested semver already bound to
    ///    another revision of the path — **any** recorded revision, yanked and
    ///    archived ones included, so a label is never reused — is refused with `already exists:`, never re-pointed. Compared
    ///    ignoring build metadata ([`semver_identity`], ADR-2). Decided from the
    ///    forward rows, like dedup.
    /// 6. **Allocate** `revision = max(version of every Registered op ever written
    ///    for the path) + 1` — archived, restored and legacy v1 versions included,
    ///    so a revision number is never reused; `1` for a fresh path. **Orphan
    ///    skip (PR 12 review):** a candidate revision that already carries forward
    ///    ops although it was never registered — an orphan `Archived`/`Restored`
    ///    left by the permissive legacy [`Self::archive`] / [`Self::restore`] (or
    ///    the v1 `DELETE` route) — is skipped, so a new revision is never born
    ///    archived; the skipped number stays a permanent hole.
    ///
    /// Then append, **forward row first** (§3.4 crash ordering): the `Registered`
    /// entity (`content`, raw `content_sha256`, `meta` copied in, envelope `actor`),
    /// the type-index row, the `\u{1}digest/<hex>` row and, with a semver, the
    /// `\u{1}semver/<path>\u{1f}<semver>` row — each index row in the
    /// [`revision_index_op`] shape with the envelope `actor`. A crash between
    /// them leaves the forward row authoritative: a replay still dedups (step 4), a
    /// conflicting semver is still refused (step 5), and [`Self::tick`] re-derives
    /// the missing index rows.
    ///
    /// **Initial lifecycle (decision):** none is written; every published revision
    /// starts `Published` (the §3.5 upcast of "no lifecycle op"). A `Draft` start is
    /// **deferred**: written as a separate lifecycle row after the forward row, a
    /// crash between the two would leave a revision meant to be a draft visible as
    /// `Published` (selectable by `Latest`); written before it, an orphaned draft row
    /// would be inherited by whatever revision next took that number. Making the
    /// initial state impossible to lose needs it inside the `Registered` record — a
    /// persisted-format change outside §2.1's list, so an owner decision for a later
    /// PR.
    ///
    /// **Not done here**: extraction of edges/attributes (a publish writes no c2/c3
    /// rows). PR 20a's refusals of the reserved `system` namespace and of managed
    /// resource types are in [`Self::publish_generic`] / [`Self::import_generic`]
    /// (what the HTTP routes call), not here: this raw method stays the internal
    /// entry point (typed writers, fixtures). The secret-material scan is
    /// `catalog-api`'s (it parses the request).
    pub fn publish(&mut self, req: PublishRequest) -> Result<Published> {
        self.publish_or_import(req, None, PointerTypes::Refused)
    }

    /// **Import one version at a caller-supplied revision** — the internal-scope
    /// ADR-2 exception used for seeding (§3.6, `revision = server version`) and the
    /// shadow dual-write (§4.5); roadmap PR 12. `publish` never takes a revision.
    ///
    /// Same gate (`… v2 write refused: an import …`), input validation and PR 10
    /// type rule as [`Self::publish`], in the same order and before any append.
    /// `revision` 0 is refused (`invalid identifier:`). Then, with `max` the highest
    /// version of any `Registered` op ever written for the path (0 for a fresh path):
    ///
    /// * **`(path, revision)` already recorded with the same content** (same rule as
    ///   publish dedup): an idempotent replay — `deduplicated: true`, the original
    ///   `op_seq`, nothing appended. The same-digest semver rule of publish applies
    ///   (no semver or the recorded one; anything else `already exists:`).
    /// * **`(path, revision)` recorded with different content:** `already exists:`
    ///   naming the path and revision, never the content (HTTP 409 today).
    /// * **`revision > max + 1` (a gap):** refused as `invalid state: import gap: …`
    ///   with the **expected** revision in the message, so the caller back-fills in
    ///   order. ⚠ `catalog-api`'s `store_err` maps `invalid state` to **500** today;
    ///   PR 20's import route must map it to 409 (as for the lifecycle refusal).
    /// * **`revision < max + 1` and never recorded (a hole below `max`,** e.g. a
    ///   legacy v1 path registered at 1 and 5): refused as `invalid state: import
    ///   hole: …` (500 today, 409 in PR 20). Import never fills a hole: the
    ///   history below `max` is already decided, and accepting a back-dated revision
    ///   would let `max+1`-style reasoning diverge between the store and the server.
    /// * **`revision == max + 1` but already carrying forward ops** (an orphan
    ///   `Archived`/`Restored` appended by the permissive legacy [`Self::archive`] /
    ///   [`Self::restore`] for a never-registered version): refused as `invalid
    ///   state: import refused: …` (500 today, 409 in PR 20), appending nothing —
    ///   the imported revision would otherwise be born archived. Unlike publish,
    ///   import cannot skip past it: the revision is the caller's.
    /// * **`revision == max + 1`:** appended exactly like a publish at that revision,
    ///   after semver uniqueness (publish step 5). An **earlier revision already
    ///   holding the same digest does not block it** (§3.4, §7 row 12, ADR-2): the
    ///   server's history is replayed as is, so a path may hold several revisions
    ///   with one digest (otherwise seeding such a path would be blocked for good).
    ///   [`Self::paths_with_digest`] then reports the highest of them.
    ///
    /// **ASSUMPTION — import creates only live revisions.** §3.6 server-export
    /// rows carry `archived_at`, but `import` always writes `archived_at: None`:
    /// PR 12's scope is next-revision append or same-digest replay. Seeding an
    /// archived server row is `import` followed by
    /// [`archive(path, revision, at)`](Self::archive) by the caller (PR 20/22). A
    /// crash between the two leaves a live revision; the caller's idempotent
    /// replay (the import returns `deduplicated: true`) then archives it. A replay
    /// of the import after the archive dedups and never un-archives it.
    ///
    /// **Provenance:** §3.6 records `meta.source = "server:<catalog_id>"` for a
    /// seeded revision; `VersionMeta` accepts that form from this release on (the
    /// reader must accept it before PR 20/22 write it). The store does not require
    /// any particular `source` on import.
    pub fn import(&mut self, req: PublishRequest, revision: u32) -> Result<Published> {
        self.publish_or_import(req, Some(revision), PointerTypes::Refused)
    }

    fn publish_or_import(
        &mut self,
        req: PublishRequest,
        import: Option<u32>,
        pointer_types: PointerTypes,
    ) -> Result<Published> {
        self.publish_or_import_typed(req, import, pointer_types)
            .map_err(PublishFailure::into_catalog)
    }

    /// [`Self::publish_or_import`] with the import conflicts typed (PR 20a); the
    /// rendered errors are identical.
    fn publish_or_import_typed(
        &mut self,
        req: PublishRequest,
        import: Option<u32>,
        pointer_types: PointerTypes,
    ) -> std::result::Result<Published, PublishFailure> {
        let what = if import.is_some() {
            "an import"
        } else {
            "a publish"
        };
        // 1. The gate, before anything else (and before any read).
        if !self.v2_writes {
            return Err(v2_write_refused(&format!(
                "{what} (a registration carrying `Entity.meta` and an envelope `actor`)"
            ))
            .into());
        }
        // 1b. PR 15 (D3): a public publish/import of a pointer type is refused
        // before anything parses the content; only `register_pointer` (which writes
        // the path mapping and the URI index) writes pointer revisions.
        if pointer_types == PointerTypes::Refused {
            pointers::refuse_pointer_publish(&req, what)?;
        }
        // 2. Inputs.
        let (actor, digest, sha) = Self::validate_publish(&req, what)?;
        if import == Some(0) {
            return Err(CatalogError::InvalidIdentifier(format!(
                "{:?}: revision 0 cannot be imported; revisions start at 1",
                req.path
            ))
            .into());
        }
        let entity = Entity {
            resource_type: req.resource_type,
            path: req.path,
            // Placeholder until the plan below allocates or confirms it.
            version: 0,
            entity_id: req.entity_id,
            content: Some(req.content),
            content_sha256: sha,
            archived_at: None,
            meta: Some(req.meta),
        };
        // 3.–6. Over one read of the path's forward history.
        let ops = self
            .entities
            .read_index_after(&entity.path, 0)
            .map_err(from_ehdb)?;
        Self::check_single_type(&entity, &ops)?;
        let plan = Self::plan_publish(&entity, &digest, &ops, import)?;
        let revision = match plan {
            PublishPlan::Dedup { revision, op_seq } => {
                return Ok(Published {
                    revision,
                    op_seq,
                    deduplicated: true,
                    canonical_digest: digest,
                });
            }
            PublishPlan::Append { revision } => revision,
        };
        let mut entity = entity;
        entity.version = revision;
        // Checked above; nothing has been appended since (single writer).
        let mut op_seq = None;
        for op in Self::publish_rows(entity, &actor) {
            let seq = self.append_entity(op)?;
            op_seq.get_or_insert(seq);
        }
        Ok(Published {
            revision,
            op_seq: op_seq.expect("publish_rows always yields the forward row first"),
            deduplicated: false,
            canonical_digest: digest,
        })
    }

    /// Step 2 of publish/import: returns `(trimmed actor, canonical digest, raw
    /// content_sha256)`. Every refusal is `invalid identifier:` and never echoes the
    /// content.
    fn validate_publish(req: &PublishRequest, what: &str) -> Result<(String, Digest, String)> {
        let bad = |m: String| CatalogError::InvalidIdentifier(m);
        CatalogPath::parse(&req.path).map_err(|e| bad(format!("{what}: {e}")))?;
        // Redundant with the canonical-path rule (no control characters), kept as
        // the same backstop every forward c1 write has.
        assert_forward_path_is_not_a_synthetic_key(&req.path).map_err(bad)?;
        let t = &req.resource_type;
        if t.is_empty() || *t != t.trim().to_lowercase() || t.chars().any(char::is_control) {
            return Err(bad(format!(
                "{what}: resource type {t:?} must be non-empty, lowercase and without \
                 surrounding whitespace (the store's canonical form)"
            )));
        }
        let actor = validate_actor(&req.actor, what)?;
        req.meta
            .validate()
            .map_err(|e| bad(format!("{what} of {:?}: {e}", req.path)))?;
        if let Some(v) = &req.meta.semver {
            check_semver_reference(&req.path, v).map_err(|e| bad(format!("{what}: {e}")))?;
        }
        let digest = canonical_digest(&req.content).map_err(|_| {
            bad(format!(
                "{what} of {:?}: the content is not a single YAML/JSON document, so it has \
                 no canonical digest and cannot be published (content not echoed)",
                req.path
            ))
        })?;
        if req.meta.canonical_digest != digest {
            return Err(bad(format!(
                "{what} of {:?}: meta.canonical_digest {} does not match the content's \
                 canonical digest {digest}",
                req.path, req.meta.canonical_digest
            )));
        }
        let sha = Digest::sha256(req.content.as_bytes()).hex().to_string();
        Ok((actor, digest, sha))
    }

    /// Steps 4–6 of publish (`import: None`) and the import matrix
    /// (`import: Some(revision)`), from the path's forward `ops`. Pure.
    fn plan_publish(
        entity: &Entity,
        digest: &Digest,
        ops: &[EntityOp],
        import: Option<u32>,
    ) -> std::result::Result<PublishPlan, PublishFailure> {
        use v2_api::ImportConflict;
        let path = &entity.path;
        let wanted = recorded_semver(entity);
        let recorded = Self::recorded_by_version(ops);
        let max = recorded.keys().next_back().copied().unwrap_or(0);
        // Revisions publish may dedup onto: not yanked, not legacy-archived (§2.2,
        // §2.3 — those are unresolvable, so identical content gets a new revision).
        let mut per_version: BTreeMap<u32, Vec<&EntityOpKind>> = BTreeMap::new();
        for o in ops.iter().filter(|o| !o.op.is_type_index()) {
            per_version.entry(o.version).or_default().push(&o.op);
        }
        let dedup_eligible = |v: &u32| {
            per_version
                .get(v)
                .and_then(|ops| RevisionView::fold(ops.iter().copied()))
                .is_some_and(|r| !r.archived && !r.lifecycle.is_terminal())
        };
        // Ascending by revision.
        let holding: Vec<(u32, u64, &Entity)> = recorded
            .iter()
            .filter(|(v, (_, e))| {
                dedup_eligible(v) && holds_content(e, digest, &entity.content_sha256)
            })
            .map(|(v, (seq, e))| (*v, *seq, e))
            .collect();
        // A version above `max` can still carry forward ops: an orphan `Archived`
        // (or `Restored`) appended by the permissive legacy `archive()`/`restore()`
        // (or the v1 `DELETE` / restore routes) for a version that was never
        // registered. A revision allocated there would be born archived, so
        // publish skips past it and import refuses it (P2, PR 12 review).
        let orphaned = |v: u32| per_version.contains_key(&v);
        let exhausted = || {
            CatalogError::InvalidState(format!(
                "{path:?}: the revision space is exhausted (revision {max} is u32::MAX, or \
                 every revision above it carries orphan archive/restore ops)"
            ))
        };
        let expected = max.checked_add(1).ok_or_else(exhausted);
        let next = expected.clone().and_then(|mut v| {
            while orphaned(v) {
                v = v.checked_add(1).ok_or_else(exhausted)?;
            }
            Ok(v)
        });

        match import {
            None => {
                if !holding.is_empty() {
                    return Self::dedup_or_label_conflict(path, &holding, wanted)
                        .map_err(PublishFailure::from);
                }
                Self::check_semver_free(path, &recorded, wanted)?;
                Ok(PublishPlan::Append { revision: next? })
            }
            Some(revision) => {
                if let Some((seq, e)) = recorded.get(&revision) {
                    if holds_content(e, digest, &entity.content_sha256) {
                        let same = [(revision, *seq, e)];
                        return Self::dedup_or_label_conflict(path, &same, wanted)
                            .map_err(PublishFailure::from);
                    }
                    return Err(PublishFailure::Import(
                        ImportConflict::Collision,
                        CatalogError::AlreadyExists(format!(
                            "{path:?} revision {revision} is already recorded with a different \
                             canonical digest; an import never overwrites a revision (content \
                             not echoed)"
                        )),
                    ));
                }
                let expected = expected?;
                if revision > expected {
                    let orphan_note = if orphaned(expected) {
                        format!(
                            " (note: revision {expected} already carries orphan archive/restore \
                             ops, so importing it is refused too; this path cannot be imported \
                             past {max})"
                        )
                    } else {
                        String::new()
                    };
                    return Err(PublishFailure::Import(
                        ImportConflict::Gap { expected },
                        CatalogError::InvalidState(format!(
                            "import gap: {path:?} has revisions up to {max}; the next expected \
                             revision is {expected}, refusing revision {revision} — back-fill \
                             the missing revisions in order{orphan_note}"
                        )),
                    ));
                }
                if revision < expected {
                    return Err(PublishFailure::Import(
                        ImportConflict::Hole { expected },
                        CatalogError::InvalidState(format!(
                            "import hole: {path:?} revision {revision} was never recorded and \
                             lies below the next expected revision {expected}; an import never \
                             fills a hole in a path's history"
                        )),
                    ));
                }
                if orphaned(revision) {
                    return Err(PublishFailure::Import(
                        ImportConflict::Orphan,
                        CatalogError::InvalidState(format!(
                            "import refused: {path:?} revision {revision} was never registered \
                             but already carries archive/restore ops (an orphan legacy \
                             archive); importing it would create a revision born archived"
                        )),
                    ));
                }
                // An earlier revision holding the same digest does not block the
                // import (§3.4, §7 row 12, ADR-2): the server's history is replayed
                // as is, so a path may hold several revisions with one digest.
                Self::check_semver_free(path, &recorded, wanted)?;
                Ok(PublishPlan::Append { revision })
            }
        }
    }

    /// The same-content outcome: dedup, unless the request's semver is not exactly
    /// the one the revision carries (see the ASSUMPTION on [`Self::publish`]).
    /// `holding` is ascending by revision and non-empty.
    fn dedup_or_label_conflict(
        path: &str,
        holding: &[(u32, u64, &Entity)],
        wanted: Option<&semver::Version>,
    ) -> Result<PublishPlan> {
        let pick = match wanted {
            None => holding.last(),
            Some(w) => holding
                .iter()
                .rev()
                .find(|(_, _, e)| recorded_semver(e) == Some(w)),
        };
        if let Some((revision, op_seq, _)) = pick {
            return Ok(PublishPlan::Dedup {
                revision: *revision,
                op_seq: *op_seq,
            });
        }
        let (revision, _, e) = holding.last().expect("non-empty");
        let has = match recorded_semver(e) {
            Some(v) => format!("semver {v}"),
            None => "no semver".to_string(),
        };
        Err(CatalogError::AlreadyExists(format!(
            "{path:?} already holds this content at revision {revision} with {has}; refusing \
             semver {}: a semver label is set at most once per revision (never added later, \
             changed or re-pointed)",
            wanted.expect("pick is Some when wanted is None")
        )))
    }

    /// Semver uniqueness per path: `wanted` must not label any recorded revision
    /// (compared by [`semver_identity`]).
    fn check_semver_free(
        path: &str,
        recorded: &BTreeMap<u32, (u64, Entity)>,
        wanted: Option<&semver::Version>,
    ) -> Result<()> {
        let Some(w) = wanted else {
            return Ok(());
        };
        let id = semver_identity(w);
        for (version, (_, e)) in recorded {
            if let Some(v) = recorded_semver(e).filter(|v| semver_identity(v) == id) {
                return Err(CatalogError::AlreadyExists(format!(
                    "{path:?}: semver {w} is already bound to revision {version} (as {v}); a \
                     semver label is never re-pointed or reused"
                )));
            }
        }
        Ok(())
    }

    /// **The rows of one publish/import, in append order** (§3.4: forward row
    /// first, then the synthetic rows): the `Registered` forward row, the type-index
    /// row, the `\u{1}digest` row and, with a semver, the `\u{1}semver` row. Every
    /// one carries `actor` in its envelope (§2.1). The single definition, so the
    /// crash-simulation tests write exactly what `publish` writes. Public only so
    /// the rollback-limit test (`tests/v1_reader_rejects_v2_records.rs`) checks the
    /// production rows; it appends nothing.
    #[doc(hidden)]
    pub fn publish_rows(entity: Entity, actor: &str) -> Vec<EntityOp> {
        let path = entity.path.clone();
        let revision = entity.version;
        let meta = entity
            .meta
            .clone()
            .expect("a published entity carries meta");
        let mut rows = vec![
            EntityOp {
                op_seq: 0,
                path: path.clone(),
                version: revision,
                op: EntityOpKind::Registered(Box::new(entity.clone())),
                actor: Some(actor.to_string()),
            },
            EntityOp {
                op_seq: 0,
                path: path.clone(),
                // A type row is about the path: version 0, as `write_type_index`.
                version: 0,
                op: EntityOpKind::TypeIndex {
                    index: crate::datasets::type_key(&entity.resource_type),
                    path: path.clone(),
                    live: true,
                },
                actor: Some(actor.to_string()),
            },
            revision_index_op(digest_key(&meta.canonical_digest), &path, revision, actor),
        ];
        if let Some(v) = &meta.semver {
            rows.push(revision_index_op(
                semver_key(&path, v),
                &path,
                revision,
                actor,
            ));
        }
        rows
    }

    /// **Every path holding `digest`, with its revision** — the global
    /// `\u{1}digest` index (§2.2, §3.1), folded **per path** (never `.last()`: many
    /// paths share one digest key). Sorted by path.
    ///
    /// Digest rows are keyed `(path, revision)`, and a path may hold several
    /// revisions with one digest (an import replaying the server's history, or a
    /// republish after a yank/archive). The fold is deterministic: rows fold per
    /// `(path, revision)` (latest wins), and of the live **index rows** the
    /// **highest indexed revision** per path is returned — never "whichever row was appended last"
    /// (a `tick()` repair may append rows out of revision order).
    ///
    /// Lists what `publish` / `import` (and the `tick()` repair) indexed. A legacy
    /// v1 revision, or one written by a raw meta-carrying `register`, has no index
    /// row and is not listed, even when its body has this digest. The PR 19 digest
    /// lookups (`blob`, bare-digest `resolve`) therefore union this with a forward
    /// scan ([`Self::digest_candidate_paths`]).
    ///
    /// ⚠ **Lifecycle and archive are not applied.** Revision-index rows are always
    /// live (nothing tombstones them), so the returned revision may be **yanked or
    /// archived**; PR 19's resolve must apply both before selecting it.
    pub fn paths_with_digest(&self, digest: &Digest) -> Result<Vec<(String, u32)>> {
        let ops = self
            .entities
            .read_index_after(&digest_key(digest), 0)
            .map_err(from_ehdb)?;
        Ok(Self::fold_revision_rows(ops).into_iter().collect())
    }

    /// The revision of `path` carrying the semver label `semver`, from the
    /// `\u{1}semver` index (§3.1), or `None`. Matched by [`semver_identity`]
    /// (build metadata ignored, ADR-2).
    pub fn revision_by_semver(&self, path: &str, semver: &semver::Version) -> Result<Option<u32>> {
        let ops = self
            .entities
            .read_index_after(&semver_key(path, semver), 0)
            .map_err(from_ehdb)?;
        Ok(Self::fold_revision_rows(ops).remove(path))
    }

    /// Fold revision-index rows per `(path, revision)` (latest row wins), keep the
    /// live ones whose payload path matches the envelope, and return the **highest
    /// indexed** revision per path (lifecycle/archive not applied; PR 19 resolve
    /// must) (deterministic whatever the append order). Any other
    /// op kind under such a key is impossible (exact-key reads, disjoint key
    /// spaces) and is dropped.
    fn fold_revision_rows(ops: Vec<EntityOp>) -> BTreeMap<String, u32> {
        let rows: Vec<EntityOp> = ops
            .into_iter()
            .filter(|o| match &o.op {
                EntityOpKind::TypeIndex { index, path, .. } => {
                    is_revision_index_key(index) && *path == o.path
                }
                EntityOpKind::Registered(_)
                | EntityOpKind::Archived { .. }
                | EntityOpKind::Restored
                | EntityOpKind::Lifecycle { .. } => false,
            })
            .collect();
        let mut out: BTreeMap<String, u32> = BTreeMap::new();
        // BTreeMap order: ascending (path, revision), so the last insert per path
        // is its highest indexed revision.
        for ((path, revision), o) in fold_latest_by(rows, |o| (o.path.clone(), o.version)) {
            match o.op {
                EntityOpKind::TypeIndex { live: true, .. } => {
                    out.insert(path, revision);
                }
                EntityOpKind::TypeIndex { live: false, .. }
                | EntityOpKind::Registered(_)
                | EntityOpKind::Archived { .. }
                | EntityOpKind::Restored
                | EntityOpKind::Lifecycle { .. } => {}
            }
        }
        out
    }

    // --- v2 tags with compare-and-swap (PR 13) --------------------------------

    /// **Move (or create) a tag: compare-and-swap** (design §2.1, §2.2, §3.2
    /// `catalog.tag.moved`, §3.4 "tag move"; roadmap PR 13). Points `tag` on `path`
    /// at `revision`, provided the tag's current state is exactly `expected`:
    ///
    /// * `expected: None` means "the tag must currently be **absent**" (create-only);
    /// * `expected: Some(r)` means "it must currently point at revision `r`".
    ///
    /// Anything else is a conflict: `invalid state: tag compare-and-swap conflict:
    /// expected <x>, found <y>` (a 409-style refusal; `catalog-api` would map the
    /// `invalid state` prefix to 500 today, and PR 20's route must map it to 409), and
    /// nothing is appended. **An unconditional move** is a read ([`Self::tags_of`])
    /// followed by this call with the value read, retried on conflict.
    ///
    /// Checked in this order, under the single writer (`&mut self`); **every refusal
    /// happens before any row is appended** (nothing is written to c1–c4):
    ///
    /// 1. **The v2 gate.** With v2 writes off: `invalid identifier: v2 write refused:
    ///    a tag move …` (HTTP 400 class, as PR 6/11/12), whatever else is wrong.
    /// 2. **Path:** a canonical [`CatalogPath`] (so never a `\u{1}` synthetic key),
    ///    not in the reserved `system` namespace (PR 20a).
    /// 3. **Actor:** the shared rules of `validate_actor` (non-empty after trimming,
    ///    at most [`MAX_ACTOR_BYTES`], no control characters; stored trimmed).
    /// 4. **Tag, revision, reference** (`invalid identifier:`): `tag` passes
    ///    [`validate_tag_name`] (`[a-z][a-z0-9._-]*`, at most 128 bytes, and never
    ///    something that reads as another selector: `latest`, `3`, `1.2.3`, `v1`,
    ///    `^1`, `sha256:…`); `revision` and an `expected: Some(r)` are not 0; and
    ///    `<path>@<tag>` parses back as that path with a [`VersionSelector::Tag`]
    ///    equal to `tag`, within the 2048-byte reference limit.
    /// 5. **Existence:** `(path, revision)` has a `Registered` op, else `not found:`.
    /// 6. **Target state** (`invalid state:`): a revision that is currently
    ///    **archived** (a legacy archive, not restored) is refused — it is not
    ///    resolvable (§2.2) — and so is one whose latest lifecycle is **Yanked**
    ///    (§2.3: `Range`/`Latest` never pick it; pointing a tag at it is refused).
    ///    `Draft`, `Published` and `Deprecated` targets are accepted. **Skipped for
    ///    the no-op** (the tag already names `revision` and `expected` matches):
    ///    nothing moves, so a tag that survived a later archive or yank of its
    ///    revision can still be confirmed (and self-healed); a real move onto an
    ///    archived or yanked revision is always refused.
    /// 7. **Compare-and-swap** against [`Self::tags_of`] (see above).
    /// 8. **Append**, forward row first (§3.4 crash ordering): the c3 `Set` of
    ///    `sys.tag.<tag>` = `Ref(pinned(<recorded resource type>, path, revision))`
    ///    (`lang: None`, `entity_id` of the target revision), then its reverse row
    ///    (`live: true`) — both with the envelope `actor` (§2.1).
    ///
    /// **No-op.** Moving a tag to the revision it already names (with a matching
    /// `expected`) appends no forward row and returns `changed: false` with the
    /// existing row's `op_seq`. **Self-heal (§3.4, D6):** only on the no-op, when the
    /// folded **actor-carrying** reverse row for `(tag, path)` is not live (a crash
    /// between the two rows of an earlier call), this call appends only the
    /// corrective reverse row (with `actor`) and reports `reverse_repaired: true`; a
    /// second call appends nothing. Actor-less (forgeable) reverse rows are ignored
    /// and never touched. A real change never reads the reverse index (it appends a
    /// fresh reverse row anyway).
    ///
    /// **ASSUMPTIONS (owner sign-off, design §3.4 As built PR 13):** an existing tag
    /// is **not** removed or moved by a later archive or yank of its revision — it
    /// survives (and per the PR 8 resolver a tag on a yanked revision still resolves,
    /// one on an archived revision does not). No `at` is taken or stored
    /// (`AttributeOp` has no timestamp; the history is ordered by `op_seq`). Tags
    /// never cross paths. `tick()` does not repair tag rows.
    pub fn move_tag(
        &mut self,
        path: &str,
        tag: &str,
        revision: u32,
        expected: Option<u32>,
        actor: &str,
    ) -> Result<TagChange> {
        const WHAT: &str = "a tag move";
        // 1. The gate, before anything else (and before any read).
        if !self.v2_writes {
            return Err(v2_write_refused(
                "a tag move (`sys.tag.*` attribute rows carrying an envelope `actor`)",
            ));
        }
        // 2.–4. Inputs.
        let actor = Self::validate_tag_inputs(path, tag, expected, actor, WHAT)?;
        if revision == 0 {
            return Err(CatalogError::InvalidIdentifier(format!(
                "{WHAT}: {path:?} revision 0 does not exist; revisions start at 1"
            )));
        }
        // 5. Existence, 6. target state — over one read of the path's c1 history.
        let ops: Vec<EntityOp> = self
            .entities
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| o.version == revision && !o.op.is_type_index())
            .collect();
        let Some(view) = RevisionView::fold(ops.iter().map(|o| &o.op)) else {
            return Err(CatalogError::NotFound(format!(
                "{path:?} revision {revision} is not registered; a tag must name a \
                 registered revision"
            )));
        };
        let state = self.tag_state(path)?;
        let (current, current_seq) = state.get(tag).copied().unwrap_or((None, None));
        // The no-op (the tag already names `revision` and `expected` matches): nothing
        // moves, so the target-state check (6) is skipped — a tag that survived a later
        // archive or yank of its revision can still be confirmed and self-healed.
        let no_op = current == Some(revision) && expected == current;
        if !no_op {
            // 6. Target state — only for a real move.
            if view.archived {
                return Err(CatalogError::InvalidState(format!(
                    "tag move refused: {path:?} revision {revision} is archived (a legacy \
                     archive, not restored), so it is not resolvable; restore it first"
                )));
            }
            if view.lifecycle.is_terminal() {
                return Err(CatalogError::InvalidState(format!(
                    "tag move refused: {path:?} revision {revision} is yanked; a tag may \
                     not be pointed at a yanked revision"
                )));
            }
            // 7. Compare-and-swap.
            Self::compare_and_swap(path, tag, expected, current)?;
        }
        // 8. Append (or no-op + self-heal). Only the no-op reads the reverse index: a
        // real change appends a fresh reverse row anyway.
        if no_op {
            let reverse_repaired = self.tag_reverse_state(tag, path)? != Some(true);
            if reverse_repaired {
                self.append_attribute(Self::tag_reverse_row(path, tag, true, &actor))?;
            }
            return Ok(TagChange {
                op_seq: current_seq,
                changed: false,
                previous: current,
                current,
                reverse_repaired,
            });
        }
        let [forward, reverse_row] = Self::tag_set_rows(
            &view.entity.resource_type.to_lowercase(),
            path,
            tag,
            revision,
            view.entity.entity_id,
            &actor,
        );
        let op_seq = self.append_attribute(forward)?;
        self.append_attribute(reverse_row)?;
        Ok(TagChange {
            op_seq: Some(op_seq),
            changed: true,
            previous: current,
            current: Some(revision),
            reverse_repaired: false,
        })
    }

    /// **Remove a tag: compare-and-swap** (§3.2 `catalog.tag.removed`, §3.4; PR 13).
    ///
    /// The same rule as [`Self::move_tag`]: the tag's current state must be exactly
    /// `expected`, else `invalid state: tag compare-and-swap conflict: …` and nothing
    /// is appended.
    ///
    /// * Tag **absent** and `expected: None`: an idempotent success, nothing
    ///   appended, `changed: false`.
    /// * Tag present and matching `Some(r)`: the c3 `Unset` of `sys.tag.<tag>`
    ///   (`lang: None`), then the reverse tombstone (`live: false`), both with the
    ///   envelope `actor`.
    ///
    /// Same check order as [`Self::move_tag`] minus the revision and target-state
    /// steps: 1 gate (`… v2 write refused: a tag removal …`), 2 path, 3 actor, 4 tag
    /// name / reference, 5 existence (the path has at least one `Registered` op, else
    /// `not found:`), 7 compare-and-swap, 8 append. The same self-heal applies, only
    /// on the absent branch: an absent tag whose actor-carrying reverse row still
    /// reads live gets only the corrective tombstone (actor-less rows are ignored).
    pub fn remove_tag(
        &mut self,
        path: &str,
        tag: &str,
        expected: Option<u32>,
        actor: &str,
    ) -> Result<TagChange> {
        const WHAT: &str = "a tag removal";
        if !self.v2_writes {
            return Err(v2_write_refused(
                "a tag removal (`sys.tag.*` attribute rows carrying an envelope `actor`)",
            ));
        }
        let actor = Self::validate_tag_inputs(path, tag, expected, actor, WHAT)?;
        let registered = self
            .entities
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .iter()
            .any(|o| matches!(o.op, EntityOpKind::Registered(_)));
        if !registered {
            return Err(CatalogError::NotFound(format!(
                "{path:?} is not registered; it carries no tags"
            )));
        }
        let state = self.tag_state(path)?;
        let (current, current_seq) = state.get(tag).copied().unwrap_or((None, None));
        Self::compare_and_swap(path, tag, expected, current)?;
        // Only the absent branch reads the reverse index (a real removal appends a
        // fresh tombstone anyway).
        if current.is_none() {
            let reverse_repaired = self.tag_reverse_state(tag, path)? == Some(true);
            if reverse_repaired {
                self.append_attribute(Self::tag_reverse_row(path, tag, false, &actor))?;
            }
            return Ok(TagChange {
                op_seq: current_seq,
                changed: false,
                previous: None,
                current: None,
                reverse_repaired,
            });
        }
        let [forward, tombstone] = Self::tag_unset_rows(path, tag, &actor);
        let op_seq = self.append_attribute(forward)?;
        self.append_attribute(tombstone)?;
        Ok(TagChange {
            op_seq: Some(op_seq),
            changed: true,
            previous: current,
            current: None,
            reverse_repaired: false,
        })
    }

    /// Steps 2–4 of `move_tag` / `remove_tag` (revision 0 aside): returns the trimmed
    /// actor. Every refusal is `invalid identifier:`.
    fn validate_tag_inputs(
        path: &str,
        tag: &str,
        expected: Option<u32>,
        actor: &str,
        what: &str,
    ) -> Result<String> {
        let bad = |m: String| CatalogError::InvalidIdentifier(m);
        CatalogPath::parse(path).map_err(|e| bad(format!("{what}: {e}")))?;
        // Redundant with the canonical-path rule (no control characters), kept as the
        // same backstop every forward write has.
        assert_forward_path_is_not_a_synthetic_key(path).map_err(bad)?;
        assert_forward_path_is_not_a_reverse_key(path).map_err(bad)?;
        // PR 20a: the reserved `system` namespace is written only by internal seeding.
        v2_api::refuse_system_path(path, what)?;
        let actor = validate_actor(actor, what)?;
        validate_tag_name(tag).map_err(|e| bad(format!("{what}: {e}")))?;
        check_tag_reference(path, tag).map_err(|e| bad(format!("{what}: {e}")))?;
        if expected == Some(0) {
            return Err(bad(format!(
                "{what}: expected revision 0 can never match; use no expected revision for \
                 \"the tag must be absent\""
            )));
        }
        Ok(actor)
    }

    /// Step 7: the compare-and-swap itself.
    fn compare_and_swap(
        path: &str,
        tag: &str,
        expected: Option<u32>,
        current: Option<u32>,
    ) -> Result<()> {
        if expected == current {
            return Ok(());
        }
        Err(CatalogError::InvalidState(format!(
            "tag compare-and-swap conflict: expected {}, found {} (tag {tag:?} on {path:?}); \
             re-read the tag and retry",
            tag_state_text(expected),
            tag_state_text(current)
        )))
    }

    /// **The rows of one tag move, in append order** (§3.4: forward first): the c3
    /// `Set` of `sys.tag.<tag>` = `Ref(pinned(resource_type, path, revision))` and its
    /// live reverse row, each with the envelope `actor` (§2.1). The single
    /// definition, so tests write exactly what [`Self::move_tag`] writes. Public only
    /// so the rollback-limit test (`tests/v1_reader_rejects_v2_records.rs`) checks the
    /// production rows; it appends nothing and validates nothing.
    #[doc(hidden)]
    pub fn tag_set_rows(
        resource_type: &str,
        path: &str,
        tag: &str,
        revision: u32,
        entity_id: i64,
        actor: &str,
    ) -> [AttributeOp; 2] {
        [
            AttributeOp {
                op_seq: 0,
                path: path.to_string(),
                op: AttributeOpKind::Set(Box::new(Attribute::new(
                    entity_id,
                    tag_attribute_name(tag),
                    AttributeValue::Ref(EntityRef::pinned(resource_type, path, revision)),
                ))),
                actor: Some(actor.to_string()),
            },
            Self::tag_reverse_row(path, tag, true, actor),
        ]
    }

    /// **The rows of one tag removal, in append order**: the c3 `Unset` of
    /// `sys.tag.<tag>` (`lang: None`) and the reverse tombstone, each with the
    /// envelope `actor`. Public for the same reason as [`Self::tag_set_rows`].
    #[doc(hidden)]
    pub fn tag_unset_rows(path: &str, tag: &str, actor: &str) -> [AttributeOp; 2] {
        [
            AttributeOp {
                op_seq: 0,
                path: path.to_string(),
                op: AttributeOpKind::Unset {
                    name: tag_attribute_name(tag),
                    lang: None,
                },
                actor: Some(actor.to_string()),
            },
            Self::tag_reverse_row(path, tag, false, actor),
        ]
    }

    /// The reverse-index row of a tag (`\u{1}attr/sys.tag.<tag>` → `path`).
    fn tag_reverse_row(path: &str, tag: &str, live: bool, actor: &str) -> AttributeOp {
        AttributeOp {
            op_seq: 0,
            path: path.to_string(),
            op: AttributeOpKind::Reverse {
                index: crate::datasets::reverse_key(&tag_attribute_name(tag)),
                path: path.to_string(),
                live,
            },
            actor: Some(actor.to_string()),
        }
    }

    /// The trusted tag changes recorded on `path`, in log (`op_seq`) order. See
    /// [`tag_event`] for which rows are trusted.
    fn tag_events(&self, path: &str) -> Result<Vec<TagEvent>> {
        Ok(self
            .attributes
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .iter()
            .filter(|o| !o.op.is_reverse())
            .filter_map(|o| tag_event(path, o))
            .collect())
    }

    /// Every tag ever recorded on `path` → (current revision or `None` when removed,
    /// the `op_seq` of the row deciding it). Folded per tag, latest wins.
    fn tag_state(&self, path: &str) -> Result<TagState> {
        let mut out = BTreeMap::new();
        for e in self.tag_events(path)? {
            out.insert(e.tag, (e.to, Some(e.op_seq)));
        }
        Ok(out)
    }

    /// The folded **actor-carrying** reverse row of `(tag, path)`: `Some(live)` of the
    /// latest reverse row with an envelope `actor` for `path` under
    /// `\u{1}attr/sys.tag.<tag>`, `None` when there is none. Actor-less reverse rows
    /// (forgeable by a v1 write in an older binary) are ignored, as [`Self::tags_of`]
    /// ignores actor-less forward rows, so the self-heal never touches them: healing
    /// a forged row would make the v1 by-attribute read disagree with the v1
    /// `attributes()` read, which still shows the forged forward row.
    ///
    /// Cost: one read of every row under the tag's reverse key (all paths), so it is
    /// called only on the no-op branches of `move_tag` / `remove_tag`.
    fn tag_reverse_state(&self, tag: &str, path: &str) -> Result<Option<bool>> {
        let key = crate::datasets::reverse_key(&tag_attribute_name(tag));
        Ok(self
            .attributes
            .read_index_after(&key, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .rev()
            .filter(|o| o.actor.is_some())
            .find_map(|o| match o.op {
                AttributeOpKind::Reverse { path: p, live, .. } if p == path => Some(live),
                AttributeOpKind::Reverse { .. }
                | AttributeOpKind::Set(_)
                | AttributeOpKind::Unset { .. } => None,
            }))
    }

    /// **The tags of one path** (§3.3 "tags of a path"; PR 13): tag → revision, for
    /// every tag currently on `path`.
    ///
    /// Folded per tag (latest wins, never `.last()` over the path) from the path's c3
    /// forward rows, counting only **trusted** tag rows: `sys.tag.<tag>` with a valid
    /// tag name, `lang: None`, the envelope `actor` present, and for a `Set` a pinned
    /// `Ref` to this same path. A `sys.tag.*` row without an actor (forgeable by a
    /// generic v1 write in older binaries) is ignored, so it can neither add, move nor
    /// remove a tag here. Reads whatever the v2 gate says. v1 reads
    /// ([`Self::attributes`], [`Self::resources_with_attribute`]) keep showing the raw
    /// `sys.tag.*` rows unchanged.
    pub fn tags_of(&self, path: &str) -> Result<BTreeMap<String, u32>> {
        Ok(self
            .tag_state(path)?
            .into_iter()
            .filter_map(|(tag, (rev, _))| rev.map(|r| (tag, r)))
            .collect())
    }

    /// **Every path carrying `tag`, with the revision it names there** (§3.3 "paths
    /// with tag"; PR 13) — the full set, never a page, sorted by path, as
    /// `{tag, count, complete: true, items}` (§3.2 read rule).
    ///
    /// Candidates are every path the `\u{1}attr/sys.tag.<tag>` reverse index has ever
    /// named (live **or** tombstoned) plus every path with an actor-carrying forward
    /// row for the tag (an in-memory index of the c3 log, see [`TagScan`]: the first
    /// call after open scans the c3 log once in bounded batches, later calls only
    /// what was appended since). Each candidate is then **confirmed against
    /// [`Self::tags_of`]**, so a stale, missing or forged reverse row — e.g. a crash
    /// between a move's forward and reverse rows, even on a path's first tag — never
    /// produces a wrong answer (D6). `tag` must be a valid tag name
    /// ([`validate_tag_name`]), else `invalid identifier:`. Reads whatever the v2
    /// gate says.
    pub fn paths_with_tag(&self, tag: &str) -> Result<TaggedPaths> {
        validate_tag_name(tag)
            .map_err(|e| CatalogError::InvalidIdentifier(format!("paths with tag: {e}")))?;
        let key = crate::datasets::reverse_key(&tag_attribute_name(tag));
        let mut candidates: BTreeSet<String> = self
            .attributes
            .read_index_after(&key, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter_map(|o| match o.op {
                AttributeOpKind::Reverse { path, .. } => Some(path),
                AttributeOpKind::Set(_) | AttributeOpKind::Unset { .. } => None,
            })
            .collect();
        candidates.extend(self.tag_scan_candidates(tag)?);
        let mut items = Vec::new();
        for path in candidates {
            if let Some(revision) = self.tags_of(&path)?.get(tag).copied() {
                items.push(TaggedPath { path, revision });
            }
        }
        Ok(TaggedPaths {
            tag: tag.to_string(),
            count: items.len(),
            complete: true,
            items,
        })
    }

    /// Bring the in-memory [`TagScan`] up to date with the c3 log and return the
    /// paths with an actor-carrying forward row for `tag`.
    fn tag_scan_candidates(&self, tag: &str) -> Result<BTreeSet<String>> {
        let scan = self.attribute_scan_refreshed()?;
        Ok(scan.candidates.get(tag).cloned().unwrap_or_default())
    }

    /// Bring the in-memory [`TagScan`] up to date with the c3 log and return it,
    /// locked: one bounded-batch pass from the watermark fills both the tag and
    /// the URI-index candidates (PR 15).
    fn attribute_scan_refreshed(&self) -> Result<std::sync::MutexGuard<'_, TagScan>> {
        let mut scan = self
            .tag_scan
            .lock()
            .map_err(|_| CatalogError::Storage("tag scan cache lock poisoned".to_string()))?;
        let from = scan.watermark;
        let mut scanned_to = from;
        for shard in 0..self.shard_count {
            let mut cursor = from;
            loop {
                let batch = self
                    .attributes
                    .read_partition_after_limited(shard, cursor, REPAIR_SCAN_BATCH)
                    .map_err(from_ehdb)?;
                let full = batch.len() >= REPAIR_SCAN_BATCH;
                for op in batch {
                    cursor = cursor.max(op.op_seq);
                    scanned_to = scanned_to.max(op.op_seq);
                    if op.actor.is_none() {
                        continue;
                    }
                    let name = match &op.op {
                        AttributeOpKind::Set(a) => a.name.as_str(),
                        AttributeOpKind::Unset { name, .. } => name.as_str(),
                        AttributeOpKind::Reverse { index, path, live } => {
                            if let Some(h) = index
                                .strip_prefix(crate::datasets::REVERSE_KEY_PREFIX)
                                .and_then(uri_hash_of_attribute_name)
                            {
                                scan.at_uri_reverse
                                    .insert((h.to_string(), path.clone()), *live);
                            }
                            continue;
                        }
                    };
                    if let Some(t) = tag_of_attribute_name(name) {
                        scan.candidates
                            .entry(t.to_string())
                            .or_default()
                            .insert(op.path.clone());
                    } else if let Some(h) = uri_hash_of_attribute_name(name) {
                        scan.at_uri
                            .entry(h.to_string())
                            .or_default()
                            .insert(op.path.clone());
                    }
                }
                if !full {
                    break;
                }
            }
        }
        scan.watermark = scanned_to;
        Ok(scan)
    }

    /// **The history of one tag on one path** (§3.2: "history = the c3 log itself";
    /// PR 13): every trusted change, in `op_seq` order, as `{op_seq, from, to,
    /// actor}` (`None` = absent). ⚠ No `at`: `AttributeOp` has no timestamp
    /// (ASSUMPTION, design §3.2 As built PR 13). `tag` must be a valid tag name, else
    /// `invalid identifier:`. Reads whatever the v2 gate says.
    pub fn tag_history(&self, path: &str, tag: &str) -> Result<Vec<TagHistoryEntry>> {
        validate_tag_name(tag)
            .map_err(|e| CatalogError::InvalidIdentifier(format!("tag history: {e}")))?;
        let mut current = None;
        Ok(self
            .tag_events(path)?
            .into_iter()
            .filter(|e| e.tag == tag)
            .map(|e| {
                let entry = TagHistoryEntry {
                    op_seq: e.op_seq,
                    from: current,
                    to: e.to,
                    actor: e.actor,
                };
                current = e.to;
                entry
            })
            .collect())
    }

    /// **The `tick()` repair pass** (§3.4; PR 12): re-derive the v2 index rows a
    /// crash between a publish's forward row and its synthetic rows left missing.
    /// Returns `(repaired, pending)`.
    ///
    /// * **Enumeration.** The c1 log is scanned with `ehdb-l0`'s
    ///   `read_partition_after(shard, after_seq)` over every shard — the raw log, not
    ///   the type index, because a crash before the type-index row would make the
    ///   path invisible there. A row is a **v2 forward row** when it is `Registered`
    ///   with `meta` **and** an envelope `actor`: exactly what `publish`/`import`
    ///   write. A raw meta-carrying `register` (no actor) and every v1 row are left
    ///   alone — v1 rows are never touched.
    /// * **What is derived**, for each v2 forward row `(path, revision)`: its
    ///   `\u{1}digest` row, its `\u{1}semver` row when `meta` has a semver, and a
    ///   type-index row when the path's type-index rows, **folded** (latest wins),
    ///   disagree with its current state — computed from [`Self::latest`] exactly as
    ///   archive/restore compute it — or are absent. So a stale tombstone left by
    ///   an all-archived path whose next publish crashed after its forward row is
    ///   superseded, and an archived path is never resurrected. Digest/semver rows
    ///   are compared by `(key, path, revision)`; present rows are never rewritten. Repaired rows carry the envelope actor
    ///   [`REPAIR_ACTOR`].
    /// * **Gate off:** a repair row is a v2 record, so nothing is written; the
    ///   missing rows are counted as `pending` and the watermark is not advanced.
    /// * **Idempotent:** a second pass finds every row present and appends nothing.
    /// * **Cost.** The first pass after [`Self::open`] scans the whole c1 log once
    ///   (O(c1 ops); ~1,600 objects expected, a few ops each), drained per shard in
    ///   batches of [`REPAIR_SCAN_BATCH`] with `read_partition_after_limited` and
    ///   keeping only each v2 row's type and `meta` (never its body), so peak
    ///   memory is one part plus one batch plus the v2 metas, not the whole log —
    ///   still under the API mutex plus one indexed read
    ///   per distinct digest/semver/type key of the v2 rows found. After a pass with
    ///   nothing pending, the in-memory watermark moves to the highest `op_seq`
    ///   scanned, so later ticks read only what was appended since (normally
    ///   nothing, or the rows of the last few publishes). With the gate off and rows
    ///   pending, every tick rescans from the old watermark. A non-zero
    ///   `Ticked::repair_pending` reports it, but nothing alerts on it yet: the
    ///   caller must surface it (log/metric) for an operator to notice.
    /// * **Deferred:** re-deriving a half-written **v1** registration's type-index
    ///   row and extraction edges/attributes (the PR 9 follow-up). A v1 path has no
    ///   v2 forward row, so this pass does not look at it.
    fn repair_index_rows(&mut self) -> Result<(usize, usize)> {
        let from = self.repair_watermark;
        let mut scanned_to = from;
        // Only what the derivation needs (resource type + meta), never the bodies.
        let mut v2_forward: BTreeMap<(String, u32), (String, catalog_model::VersionMeta)> =
            BTreeMap::new();
        for shard in 0..self.shard_count {
            // Drained in bounded batches (records arrive in sort-key order), so
            // the peak is one part plus one batch, not the whole c1 log.
            let mut cursor = from;
            loop {
                let batch = self
                    .entities
                    .read_partition_after_limited(shard, cursor, REPAIR_SCAN_BATCH)
                    .map_err(from_ehdb)?;
                let full = batch.len() >= REPAIR_SCAN_BATCH;
                for op in batch {
                    cursor = cursor.max(op.op_seq);
                    scanned_to = scanned_to.max(op.op_seq);
                    match op.op {
                        EntityOpKind::Registered(e) if op.actor.is_some() => {
                            let e = *e;
                            if let Some(meta) = e.meta {
                                v2_forward.insert((op.path, op.version), (e.resource_type, meta));
                            }
                        }
                        EntityOpKind::Registered(_)
                        | EntityOpKind::Archived { .. }
                        | EntityOpKind::Restored
                        | EntityOpKind::Lifecycle { .. }
                        | EntityOpKind::TypeIndex { .. } => {}
                    }
                }
                if !full {
                    break;
                }
            }
        }

        let mut reads: BTreeMap<String, Vec<EntityOp>> = BTreeMap::new();
        let mut missing: Vec<EntityOp> = Vec::new();
        let mut type_checked: std::collections::BTreeSet<String> = Default::default();
        for ((path, revision), (resource_type, meta)) in &v2_forward {
            let mut keys = vec![digest_key(&meta.canonical_digest)];
            if let Some(v) = &meta.semver {
                keys.push(semver_key(path, v));
            }
            for key in keys {
                let rows = self.read_cached(&mut reads, &key)?;
                let present = rows.iter().any(|o| {
                    o.version == *revision
                        && matches!(&o.op, EntityOpKind::TypeIndex { path: p, live: true, .. } if p == path)
                });
                if !present {
                    missing.push(revision_index_op(key, path, *revision, REPAIR_ACTOR));
                }
            }
            if type_checked.insert(path.clone()) {
                let key = crate::datasets::type_key(resource_type);
                let rows = self.read_cached(&mut reads, &key)?;
                // Fold the path's type-index rows (latest wins), never "any row":
                // after every revision was archived, a publish that crashed after
                // its forward row would otherwise leave the old tombstone
                // authoritative forever.
                let folded = rows.iter().rev().find_map(|o| match &o.op {
                    EntityOpKind::TypeIndex { path: p, live, .. } if p == path => Some(*live),
                    _ => None,
                });
                let live = self.latest(path)?.is_some();
                if folded != Some(live) {
                    missing.push(EntityOp {
                        op_seq: 0,
                        path: path.clone(),
                        version: 0,
                        op: EntityOpKind::TypeIndex {
                            index: key,
                            path: path.clone(),
                            live,
                        },
                        actor: Some(REPAIR_ACTOR.to_string()),
                    });
                }
            }
        }

        if !self.v2_writes {
            if missing.is_empty() {
                self.repair_watermark = scanned_to;
            }
            return Ok((0, missing.len()));
        }
        let repaired = missing.len();
        for op in missing {
            self.append_entity(op)?;
        }
        self.repair_watermark = scanned_to;
        Ok((repaired, 0))
    }

    /// One exact-key c1 read, memoised for the duration of a repair pass.
    fn read_cached<'a>(
        &self,
        cache: &'a mut BTreeMap<String, Vec<EntityOp>>,
        key: &str,
    ) -> Result<&'a Vec<EntityOp>> {
        if !cache.contains_key(key) {
            let rows = self.entities.read_index_after(key, 0).map_err(from_ehdb)?;
            cache.insert(key.to_string(), rows);
        }
        Ok(&cache[key])
    }

    /// Recompute a path's presence in the type listing after an archive or restore.
    ///
    /// ⚠⚠ **Archiving a version is not archiving the path.** A path carries many
    /// versions; archiving v1 while v2 and v3 are live must leave the path in the
    /// listing. So the tombstone is derived from `latest(path)` — "is any version
    /// still live" — rather than from the op that just happened. Writing
    /// `live: false` on every archive would silently drop paths that are still
    /// perfectly serveable, and the listing would under-report.
    ///
    /// The type name comes from `latest()` when a live version exists, and otherwise
    /// from the newest *registered* version, because a tombstone still has to be
    /// filed under the right key to shadow the live row it supersedes. If no
    /// registration exists at all there is nothing to index and this is a no-op.
    fn refresh_type_index(&mut self, path: &str) -> Result<()> {
        let is_live = self.latest(path)?.is_some();

        // ⚠ The type name must come from the raw ops, NOT from `versions()`.
        //
        // This is where the first draft was wrong, and the archive test caught it.
        // `versions()` folds latest-op-per-version and emits only `Registered`, so
        // once every version is archived it returns an EMPTY vec — the fallback found
        // no type name, returned early, and wrote **no tombstone at all**. The path
        // stayed listed forever, which is precisely the under-reporting this function
        // exists to prevent, arriving by the opposite route.
        //
        // So: scan for the most recent `Registered` op regardless of what later
        // archive/restore ops say about it. A path that was never registered has no
        // type and nothing to index.
        let ops = self.entities.read_index_after(path, 0).map_err(from_ehdb)?;
        let type_name = ops.iter().rev().find_map(|o| match &o.op {
            EntityOpKind::Registered(e) => Some(e.resource_type.clone()),
            // A lifecycle op names no type and must not shadow the registration.
            EntityOpKind::Archived { .. }
            | EntityOpKind::Restored
            | EntityOpKind::Lifecycle { .. }
            | EntityOpKind::TypeIndex { .. } => None,
        });
        let Some(type_name) = type_name else {
            return Ok(());
        };

        self.write_type_index(path, &type_name, is_live)?;
        Ok(())
    }

    /// Set an attribute, writing the forward row **and** its reverse-index row.
    ///
    /// Returns the **forward** op's sequence — that is the write a caller means when
    /// it asks "what sequence did this land at". The reverse row is an index
    /// artefact of the same logical write, not a second attribute.
    ///
    /// ⚠ The two appends are not atomic; `ehdb-l0` has no multi-append transaction.
    /// The ordering is deliberate: **forward first**. If the process dies between
    /// them the forward answer is complete and the reverse answer is missing one
    /// entry — recoverable by replaying the forward rows. The other order would
    /// leave the reverse index claiming a resource carries an attribute that the
    /// forward read says it does not, which is a contradiction between two stores
    /// and far worse to reason about.
    ///
    /// ⚠ **The reserved `sys.` namespace (§2.1, PR 13):** a `sys.*` name is refused
    /// with `invalid identifier:` whatever the v2 gate says, and nothing is appended
    /// (see [`refuse_reserved_attribute_name`]). `sys.*` rows are written only by
    /// the typed writers: tags (`sys.tag.*`) by [`Self::move_tag`] /
    /// [`Self::remove_tag`], URI-index rows (`sys.at_uri.*`) by
    /// [`Self::register_pointer`] (PR 15).
    pub fn set_attribute(&mut self, path: &str, attr: Attribute) -> Result<u64> {
        assert_forward_path_is_not_a_reverse_key(path).map_err(CatalogError::InvalidIdentifier)?;
        refuse_reserved_attribute_name(&attr.name, "attribute write")?;

        // ⚠⚠ Validated HERE and deliberately NOT during extraction.
        //
        // This is an explicit write: a caller asserting a fact. `register_from_source`'s
        // extraction is not validated, and its doc comment says why — "Extraction is
        // additive information about a registration, never a gate on it", because
        // noetl/server accepts documents this extractor reads imperfectly, and refusing a
        // registration on an extraction result would make the catalog reject things the
        // platform accepts.
        //
        // The constraints are only those noetl itself enforces, cited in
        // `catalog_model::constraints`. A speculative constraint is worse than none: it
        // refuses real data and gets switched off.
        catalog_model::validate_attribute(&attr.name, &attr.value)
            .map_err(|v| CatalogError::InvalidIdentifier(v.to_string()))?;
        self.set_attribute_unchecked(path, attr)
    }

    /// Set an attribute **without** constraint validation.
    ///
    /// ⚠⚠ Used only by extraction, and the asymmetry is the whole point. The first draft
    /// put validation in `set_attribute` alone and believed that was enough — but
    /// `register_from_source` *calls* `set_attribute`, so enforcement leaked into the
    /// extraction path and real data caught it within seconds:
    ///
    /// ```text
    /// catalog: ingest: invalid identifier: attribute "uses_tool.agent": "agent" is not
    /// one of noetl's 25 tool kinds
    /// ```
    ///
    /// `noetl/travel`'s `playbooks/catalog/calendar/list.yaml` really does declare a step
    /// with `tool.kind: agent` — a kind `validate_tool_kinds` rejects (noetl/ai-meta#256),
    /// so that playbook cannot run. Refusing to *catalogue* it would make the catalog
    /// blind to exactly the documents worth finding: the whole value of recording
    /// `uses_tool.agent` is that someone can then ask which resources are unrunnable.
    ///
    /// So extraction records what the document says, and an explicit write asserts a
    /// claim. A catalogue that only admits valid data cannot report invalid data.
    ///
    /// ⚠ Never reached with a `sys.*` name: [`Self::set_attribute`] refuses one and
    /// [`Self::register_from_source`] drops one before calling this (§2.1, PR 13).
    fn set_attribute_unchecked(&mut self, path: &str, attr: Attribute) -> Result<u64> {
        assert_forward_path_is_not_a_reverse_key(path).map_err(CatalogError::InvalidIdentifier)?;
        debug_assert!(!is_reserved_attribute_name(&attr.name));
        let name = attr.name.clone();
        let op = AttributeOp {
            // Assigned by the engine in `append_writer_assigned`; see
            // `Dataset::assign_sort_key`. A placeholder here, never the real key.
            op_seq: 0,
            path: path.to_string(),
            op: AttributeOpKind::Set(Box::new(attr)),
            actor: None,
        };
        let forward_seq = self.append_attribute(op)?;
        self.write_reverse(path, &name, true)?;
        Ok(forward_seq)
    }

    /// Unset an attribute, and **tombstone** its reverse row.
    ///
    /// ⚠ The tombstone is the whole reason the reverse row carries a `live` flag
    /// rather than being append-only-present. Without it, unsetting an attribute
    /// would leave the resource in `resources_with_attribute` forever: the reverse
    /// index would only grow, and "which resources use this credential" would
    /// accumulate resources that stopped using it. That is a wrong answer that
    /// never self-corrects.
    ///
    /// ⚠ A `sys.*` name is refused (§2.1, PR 13), as on [`Self::set_attribute`]: a tag
    /// is removed by [`Self::remove_tag`] only, and a URI-index row
    /// (`sys.at_uri.*`, written by [`Self::register_pointer`]) is never removed (PR 15,
    /// append-only).
    pub fn unset_attribute(&mut self, path: &str, name: &str) -> Result<u64> {
        assert_forward_path_is_not_a_reverse_key(path).map_err(CatalogError::InvalidIdentifier)?;
        refuse_reserved_attribute_name(name, "attribute removal")?;
        let op = AttributeOp {
            // Assigned by the engine in `append_writer_assigned`; see
            // `Dataset::assign_sort_key`. A placeholder here, never the real key.
            op_seq: 0,
            path: path.to_string(),
            op: AttributeOpKind::Unset {
                name: name.to_string(),
                lang: None,
            },
            actor: None,
        };
        let forward_seq = self.append_attribute(op)?;
        self.write_reverse(path, name, false)?;
        Ok(forward_seq)
    }

    /// Append one reverse-index row. Shared by set and unset so the two paths
    /// cannot drift in how they build the key.
    fn write_reverse(&mut self, path: &str, name: &str, live: bool) -> Result<u64> {
        let op = AttributeOp {
            op_seq: 0,
            // For a reverse row `path` is the ANSWER, not the key.
            path: path.to_string(),
            op: AttributeOpKind::Reverse {
                index: crate::datasets::reverse_key(name),
                path: path.to_string(),
                live,
            },
            actor: None,
        };
        self.append_attribute(op)
    }

    /// Assert an edge, writing the forward row **and** its reverse-edge row.
    ///
    /// Forward first, for the same reason as the other two indexes: a crash between
    /// them leaves the forward answer complete and the caller list short by one.
    ///
    /// ⚠ A v2 edge (`depends_on`/`produces`/`consumes`, or `Provenance::Resolved`)
    /// is refused unless v2 writes are on — see [`V2_WRITES_ENV`]. The gate runs on
    /// the forward op before anything is appended.
    ///
    /// ⚠ Both endpoints are refused if they begin with the `c2` reverse-edge sentinel
    /// (see [`assert_relation_endpoints_are_not_reverse_keys`]), before anything is
    /// appended.
    pub fn assert_relation(&mut self, rel: Relation) -> Result<u64> {
        assert_relation_endpoints_are_not_reverse_keys(&rel.from_entity.path, &rel.to_entity.path)
            .map_err(CatalogError::InvalidIdentifier)?;
        let from = rel.from_entity.path.clone();
        let to = rel.to_entity.path.clone();
        // The kind LABEL — see the note in `RelationOp::edge_key`. The reverse index
        // must answer with a label a reader can interpret ("references"), not a
        // Debug-rendered struct.
        let kind = rel.kind.discriminant().to_string();
        let op = RelationOp {
            // Assigned by the engine in `append_writer_assigned`; see
            // `Dataset::assign_sort_key`. A placeholder here, never the real key.
            op_seq: 0,
            from_path: from.clone(),
            op: RelationOpKind::Asserted(Box::new(rel)),
            // v1 writes never carry an actor (§2.1), so the record stays
            // byte-identical to v1.0.1's.
            actor: None,
        };
        let forward_seq = self.append_relation(op)?;
        self.write_reverse_edge(&to, &from, &kind, true)?;
        Ok(forward_seq)
    }

    /// Retract an edge, tombstoning its reverse row so the caller list shrinks.
    ///
    /// ⚠⚠ `kind` is the **discriminant label** (`"references"`, `"invokes"`), not a
    /// `Debug` rendering. An unknown label is REFUSED rather than written, because a
    /// tombstone that matches no edge is a silent no-op: the caller believes the edge
    /// is gone, `relations_from` still returns it, and nothing errored. This was
    /// observed for real when the labels changed from `Debug` casing (`"Invokes"`) to
    /// the discriminant (`"invokes"`) — a retraction passing the old spelling appended
    /// a tombstone that matched nothing.
    ///
    /// # Not gated by `CATALOG_V2_WRITES`, deliberately
    ///
    /// A `Retracted` row and its `ReverseEdge` tombstone carry the kind as a plain
    /// label **string**, so both are readable by a v1.0.x binary whatever label they
    /// name — including `"depends_on"`. Retracting a v2 edge is therefore allowed with
    /// the gate off: it can only shrink what a reader sees, and it keeps the reverse
    /// index consistent with the forward fold (both rows are written, as for v1).
    pub fn retract_relation(
        &mut self,
        from_path: &str,
        to: catalog_model::EntityRef,
        kind: &str,
    ) -> Result<u64> {
        let known: Vec<&str> = catalog_model::RelationKind::all()
            .iter()
            .map(|k| k.discriminant())
            .collect();
        if !known.contains(&kind) {
            return Err(CatalogError::InvalidIdentifier(format!(
                "unknown relation kind {kind:?}; a tombstone with an unrecognised kind \
                 would match no edge and silently no-op. Known: {known:?}"
            )));
        }
        // The same c2 reverse-key guard as `assert_relation`: a retraction is a forward
        // c2 write too, and its tombstone is keyed by the target.
        assert_relation_endpoints_are_not_reverse_keys(from_path, &to.path)
            .map_err(CatalogError::InvalidIdentifier)?;
        let to_path = to.path.clone();
        let op = RelationOp {
            op_seq: 0,
            from_path: from_path.to_string(),
            op: RelationOpKind::Retracted {
                to: Box::new(to),
                kind: kind.to_string(),
            },
            actor: None,
        };
        let forward_seq = self.append_relation(op)?;
        self.write_reverse_edge(&to_path, from_path, kind, false)?;
        Ok(forward_seq)
    }

    fn write_reverse_edge(
        &mut self,
        to_path: &str,
        from_path: &str,
        kind: &str,
        live: bool,
    ) -> Result<u64> {
        let op = RelationOp {
            op_seq: 0,
            // For a reverse row `from_path` is the ANSWER; the key is the target.
            from_path: from_path.to_string(),
            op: RelationOpKind::ReverseEdge {
                index: crate::datasets::edge_to_key(to_path),
                from_path: from_path.to_string(),
                kind: kind.to_string(),
                live,
            },
            actor: None,
        };
        self.append_relation(op)
    }

    /// **Who calls this?** Every live source that points at `to_path`.
    ///
    /// The direction that matters when changing or retiring a resource:
    /// `relations_from` says what a playbook invokes, and this says who would break.
    ///
    /// ⚠ Folded per `(from_path, kind)`, **not** per `edge_key()`. Under one reverse
    /// key every caller shares the same `(to_path, to_version, kind)`, so folding by
    /// the edge identity would collapse all callers into one — the same partial-answer
    /// shape the sibling indexes measured at 1 of 49 and 1 of 53. Here it would read
    /// 1 of however many callers a shared dependency has, which for a central MCP
    /// playbook is the whole point of asking.
    ///
    /// Returns `(from_path, kind)` pairs, sorted.
    pub fn relations_to(&self, to_path: &str) -> Result<Vec<(String, String)>> {
        let key = crate::datasets::edge_to_key(to_path);
        let ops = self
            .relations
            .read_index_after(&key, 0)
            .map_err(from_ehdb)?;
        let folded = fold_latest_by(ops, |o| match &o.op {
            RelationOpKind::ReverseEdge {
                from_path, kind, ..
            } => (from_path.clone(), kind.clone()),
            _ => (o.from_path.clone(), String::new()),
        });
        let mut out: Vec<(String, String)> = folded
            .into_values()
            .filter_map(|op| match op.op {
                RelationOpKind::ReverseEdge {
                    from_path,
                    kind,
                    live: true,
                    ..
                } => Some((from_path, kind)),
                _ => None,
            })
            .collect();
        out.sort();
        Ok(out)
    }

    pub fn declare_type(&mut self, t: ResourceType) -> Result<u64> {
        let op = TypeOp {
            // Assigned by the engine in `append_writer_assigned`; see
            // `Dataset::assign_sort_key`. A placeholder here, never the real key.
            op_seq: 0,
            name: t.name.clone(),
            declared: t.clone(),
        };
        let seq = self.types.append_writer_assigned(op).map_err(from_ehdb)?;
        // And index it under the registry key, so the set of declared types is
        // enumerable. Without this a declared type is reachable only if you already
        // know its name — see `TYPE_REGISTRY_KEY` for why that was a real defect.
        self.types
            .append_writer_assigned(TypeOp {
                op_seq: 0,
                name: crate::datasets::TYPE_REGISTRY_KEY.to_string(),
                declared: t,
            })
            .map_err(from_ehdb)?;
        Ok(seq)
    }

    /// Every type declared in this store, in name order.
    ///
    /// Reads the one registry key rather than scanning, because the engine offers no
    /// scan. A type declared before the registry existed is **not** listed — the index
    /// is built at write time, so this is append-only history, not a migration.
    pub fn resource_types(&self) -> Result<Vec<ResourceType>> {
        let ops = self
            .types
            .read_index_after(crate::datasets::TYPE_REGISTRY_KEY, 0)
            .map_err(from_ehdb)?;
        let folded = fold_latest_by(ops, |o| o.declared.name.clone());
        let mut out: Vec<ResourceType> = folded.into_values().map(|o| o.declared).collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    /// Register a playbook from its source, recording the references it declares.
    ///
    /// This is the point of P3: registration today extracts the parent's own metadata
    /// and **discards** the child paths its steps name, so a playbook can be
    /// registered referencing a child that does not exist and nothing says so until
    /// the step runs. Here the edges are recorded alongside the entity.
    ///
    /// Returns [`Registered`] — the entity's op sequence plus how many relations and
    /// attributes were recorded.
    ///
    /// # ⚠ The entity is registered even when extraction finds nothing
    ///
    /// And even when the source does not parse as a playbook. `noetl/server` accepts
    /// documents this extractor cannot find references in — a `kind: Subscription`
    /// entry has no `workflow:` at all — so refusing to register on an extraction
    /// failure would make this store reject things the platform accepts. Extraction is
    /// *additive information about* a registration, never a gate on it.
    ///
    /// The `Err` case is a storage or identifier failure (or the immutability refusal
    /// below), never an extraction failure.
    ///
    /// # Immutability (§7 row 9)
    ///
    /// The [`Self::register`] rule is checked **first**, before extraction and before
    /// any append:
    ///
    /// * same `(path, version)` + same `content_sha256` → idempotent no-op: nothing is
    ///   appended to any dataset (no entity, type-index, relation or attribute row), and
    ///   the result is `Registered { op_seq: <original>, relations: 0, attributes: 0 }`.
    ///   The counts mean "appended **by this call**", which is what the type documents,
    ///   so a replay honestly reports zero; the edges and attributes of the first call
    ///   are still there and unchanged.
    /// * a different `content_sha256` → `already exists:`, and nothing is appended.
    ///
    /// The one-type-per-path rule (§7 row 10, see [`Self::register`]) runs before
    /// both: a path recorded under another type is refused with
    /// `already exists: resource type conflict: …` and nothing is appended — no entity,
    /// type-index, relation or attribute row.
    ///
    /// ⚠ **A replay does not heal a half-written registration.** A call that crashed
    /// after the forward row but before its type-index row or all of its extraction
    /// edges/attributes leaves a partial registration; a same-hash replay is still a
    /// no-op (decided from the forward row alone) and reports zero counts, so the
    /// missing rows stay missing. Archive + restore re-append the type-index row only.
    /// Repair is deferred to the `tick()` repair pass (design §3.4).
    ///
    /// An extracted relation with an endpoint in the `c2` reverse-edge key space is
    /// **dropped** (not counted) rather than failing the call half-way: extraction is
    /// additive information and never a gate, and refusing it after the entity row
    /// was appended would leave a half-registered entity.
    pub fn register_from_source(
        &mut self,
        entity: Entity,
        source: &str,
        extracted_at: i64,
    ) -> Result<Registered> {
        assert_forward_path_is_not_a_synthetic_key(&entity.path)
            .map_err(CatalogError::InvalidIdentifier)?;
        // The v2 gate for `Entity.meta`, before the type/immutability checks and
        // before extraction or any append (see `register`).
        self.check_registration_meta(&entity)?;
        if let Some(op_seq) = self.check_registration(&entity)? {
            return Ok(Registered {
                op_seq,
                relations: 0,
                attributes: 0,
            });
        }

        let parent = entity.as_ref_pinned();
        let path = entity.path.clone();
        let entity_id = entity.entity_id;

        // Extract BEFORE the append, so a malformed source cannot leave a
        // half-registered entity with no edges and no record of why.
        let found = catalog_extract::find_references(source).unwrap_or_default();
        let rels: Vec<Relation> = catalog_extract::relations_from(&parent, &found, extracted_at)
            .into_iter()
            .filter(|r| {
                assert_relation_endpoints_are_not_reverse_keys(
                    &r.from_entity.path,
                    &r.to_entity.path,
                )
                .is_ok()
            })
            .collect();
        // ⚠ §2.1 (PR 13): an extracted attribute in the reserved `sys.` namespace is
        // DROPPED, not written and not counted — extraction never gates a
        // registration, and a document must not be able to forge a store-owned row
        // (a `sys.tag.*` tag or a `sys.at_uri.*` URI-index row). Today's extractor emits no `sys.*` name; the
        // filter is unit-tested directly (`drop_reserved_extracted_attributes`).
        let attrs = drop_reserved_extracted_attributes(
            catalog_extract::find_attributes(source, entity_id).unwrap_or_default(),
        );

        // Checked above; nothing has been appended since (single writer).
        let op_seq = self.append_registration(entity)?;
        let mut relations = 0;
        for r in rels {
            self.assert_relation(r)?;
            relations += 1;
        }
        let mut attributes = 0;
        for a in attrs {
            // ⚠ UNCHECKED, deliberately — see `set_attribute_unchecked`. Extraction
            // records what the document declares, including a tool kind the platform
            // rejects, because that is a fact worth having rather than a reason to refuse
            // the document.
            self.set_attribute_unchecked(&path, a)?;
            attributes += 1;
        }
        Ok(Registered {
            op_seq,
            relations,
            attributes,
        })
    }

    // --- reads (folds) ------------------------------------------------------

    /// Every live version at `path`, newest version last.
    ///
    /// ⚠ Folded **per version**, not per path. One `path` carries many versions, so
    /// the index key does not identify the folded entity — see [`fold_latest_by`].
    pub fn versions(&self, path: &str) -> Result<Vec<Entity>> {
        let ops = self.entities.read_index_after(path, 0).map_err(from_ehdb)?;
        // Type-index rows excluded from the fold INPUT; see the same note on
        // `attributes`. They carry `version: 0`, so admitting them would create a
        // phantom version 0 alongside the real ones.
        //
        // ⚠⚠ Lifecycle ops (PR 11) are excluded from the fold INPUT too. They are
        // per-version rows, so admitting them would make a lifecycle op the "latest
        // op" of its version and the match below would drop the version — a yank or
        // deprecation would silently HIDE the entity from this v1 read. Lifecycle is
        // shown by `revisions()`; v1 reads are unchanged by it in this release.
        let ops: Vec<_> = ops
            .into_iter()
            .filter(|o| !o.op.is_type_index() && !o.op.is_lifecycle())
            .collect();
        let folded = fold_latest_by(ops, |o| o.version);
        let mut out = Vec::new();
        for op in folded.into_values() {
            match op.op {
                EntityOpKind::Registered(e) => out.push(*e),
                // An archive/restore with no preceding register cannot be
                // reconstructed into an Entity, and inventing one would fabricate a
                // record. Skipped, deliberately.
                EntityOpKind::Archived { .. } | EntityOpKind::Restored => {}
                // Unreachable: filtered above.
                EntityOpKind::TypeIndex { .. } | EntityOpKind::Lifecycle { .. } => {}
            }
        }
        Ok(out)
    }

    /// The newest non-archived version at `path`.
    pub fn latest(&self, path: &str) -> Result<Option<Entity>> {
        let ops = self.entities.read_index_after(path, 0).map_err(from_ehdb)?;
        let ops: Vec<_> = ops.into_iter().filter(|o| !o.op.is_type_index()).collect();
        // Replay per version so archive/restore apply to the version they name.
        let mut per_version: BTreeMap<u32, (Option<Entity>, Option<i64>)> = BTreeMap::new();
        for op in ops {
            let slot = per_version.entry(op.version).or_insert((None, None));
            match op.op {
                EntityOpKind::Registered(e) => slot.0 = Some(*e),
                EntityOpKind::Archived { at } => slot.1 = Some(at),
                EntityOpKind::Restored => slot.1 = None,
                // Lifecycle never changes the v1 view (PR 11): a yanked revision is
                // still the latest live one for this v1 read; resolve (PR 19) skips it.
                EntityOpKind::Lifecycle { .. } => {}
                // Unreachable: filtered above.
                EntityOpKind::TypeIndex { .. } => {}
            }
        }
        Ok(per_version
            .into_iter()
            .rev()
            .find_map(|(_, (e, archived))| match (e, archived) {
                (Some(e), None) => Some(e),
                _ => None,
            }))
    }

    /// **The v2 view of every revision at `path`** (PR 11), sorted by version —
    /// archived revisions **included**, with their distinct `archived` flag.
    ///
    /// Each revision's ops (type-index rows excluded) are grouped **per version** —
    /// never `.last()` over the path — and folded in log order by
    /// [`RevisionView::fold`]: the latest `Registered` op is the entity, the latest
    /// archive/restore decides `archived`, the latest lifecycle op decides the
    /// lifecycle (`Published` when there is none: the §3.5 upcast), and the digest is
    /// `meta`'s, else computed from the body, else `legacy-raw-only`. A version with
    /// no `Registered` op is skipped (nothing to show, as in [`Self::versions`]).
    ///
    /// Reads v2 records whatever [`V2_WRITES_ENV`] says. Nothing is persisted.
    pub fn revisions(&self, path: &str) -> Result<Vec<RevisionView>> {
        let ops = self.entities.read_index_after(path, 0).map_err(from_ehdb)?;
        let mut per_version: BTreeMap<u32, Vec<EntityOpKind>> = BTreeMap::new();
        for op in ops {
            if op.op.is_type_index() {
                continue;
            }
            per_version.entry(op.version).or_default().push(op.op);
        }
        Ok(per_version
            .into_values()
            .filter_map(|ops| RevisionView::fold(&ops))
            .collect())
    }

    /// The v2 view of one revision, archived or not; `None` when `(path, version)`
    /// was never registered. See [`Self::revisions`].
    pub fn revision(&self, path: &str, version: u32) -> Result<Option<RevisionView>> {
        let ops: Vec<EntityOpKind> = self
            .entities
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| o.version == version && !o.op.is_type_index())
            .map(|o| o.op)
            .collect();
        Ok(RevisionView::fold(&ops))
    }

    /// Every live attribute on `path`, keyed by name.
    ///
    /// ⚠ This is where a copied `ProjectionStore` fold loses data silently.
    pub fn attributes(&self, path: &str) -> Result<BTreeMap<String, Attribute>> {
        let ops = self
            .attributes
            .read_index_after(path, 0)
            .map_err(from_ehdb)?;

        // ⚠ Reverse rows are excluded from the fold INPUT, not from its output.
        //
        // They live under a disjoint key space (`\u{1}attr/…`) and
        // `read_index_after` matches the index key exactly, so none should arrive
        // here. But if one ever did, its `name()` would equal a real attribute name
        // and it would **shadow** that attribute in the fold — a wrong value, not a
        // missing one. Dropping them before the fold means the worst case is a
        // missing reverse row rather than a corrupted forward answer.
        let forward: Vec<_> = ops.into_iter().filter(|o| !o.op.is_reverse()).collect();

        // ⚠ Folded by (name, lang). Keying on the name alone makes a second language
        // overwrite the first — measured at 1 translation where 3 were written.
        let folded = fold_latest_by(forward, |o| o.op.fold_key());

        Ok(folded
            .into_iter()
            .filter_map(|((name, lang), op)| match op.op {
                // The NEUTRAL read returns only language-neutral values. A noetl caller
                // asking for a playbook's attributes must not receive translations, and
                // `None` is not `Some("en")`.
                AttributeOpKind::Set(a) if lang.is_none() => Some((name, *a)),
                _ => None,
            })
            .collect())
    }

    /// Every live attribute on `path`, **including every translation**, keyed by
    /// `(name, lang)`.
    pub fn attributes_all_langs(
        &self,
        path: &str,
    ) -> Result<BTreeMap<(String, Option<String>), Attribute>> {
        let ops = self
            .attributes
            .read_index_after(path, 0)
            .map_err(from_ehdb)?;
        let forward: Vec<_> = ops.into_iter().filter(|o| !o.op.is_reverse()).collect();
        let folded = fold_latest_by(forward, |o| o.op.fold_key());
        Ok(folded
            .into_iter()
            .filter_map(|(key, op)| match op.op {
                AttributeOpKind::Set(a) => Some((key, *a)),
                _ => None,
            })
            .collect())
    }

    /// Read `path`'s attributes **in one language**, falling back to the
    /// language-neutral value where no translation exists.
    ///
    /// ⚠ The fallback is the point. Without it an untranslated attribute would simply
    /// vanish from a localized read — a partial record that looks complete, which is the
    /// failure mode this crate keeps finding. adiona encodes the same intent with
    /// `default_lang_code` on the parent row.
    ///
    /// `lang` is matched case-insensitively: `lang_code` arrives as `en`/`EN`/`En`
    /// across adiona's columns.
    pub fn attributes_in(&self, path: &str, lang: &str) -> Result<BTreeMap<String, Attribute>> {
        let want = lang.trim().to_lowercase();
        let all = self.attributes_all_langs(path)?;
        let mut out: BTreeMap<String, Attribute> = BTreeMap::new();
        // Neutral values first, so a translation can overwrite them.
        for ((name, l), a) in &all {
            if l.is_none() {
                out.insert(name.clone(), a.clone());
            }
        }
        for ((name, l), a) in &all {
            if l.as_deref() == Some(want.as_str()) {
                out.insert(name.clone(), a.clone());
            }
        }
        Ok(out)
    }

    /// Which languages `path` has translations in, sorted. Unanswerable if the language
    /// is encoded in the attribute name.
    pub fn languages_of(&self, path: &str) -> Result<Vec<String>> {
        let all = self.attributes_all_langs(path)?;
        let mut langs: std::collections::BTreeSet<String> = Default::default();
        for (_, l) in all.keys() {
            if let Some(l) = l {
                langs.insert(l.clone());
            }
        }
        Ok(langs.into_iter().collect())
    }

    /// Remove **one translation**, leaving the other languages and the neutral value.
    ///
    /// ⚠ A `sys.*` name is refused (§2.1, PR 13), as on [`Self::set_attribute`].
    pub fn unset_localized_attribute(&mut self, path: &str, name: &str, lang: &str) -> Result<u64> {
        assert_forward_path_is_not_a_reverse_key(path).map_err(CatalogError::InvalidIdentifier)?;
        refuse_reserved_attribute_name(name, "localized attribute removal")?;
        let op = AttributeOp {
            op_seq: 0,
            path: path.to_string(),
            op: AttributeOpKind::Unset {
                name: name.to_string(),
                lang: Some(lang.trim().to_lowercase()),
            },
            actor: None,
        };
        // ⚠ No reverse-index tombstone here, deliberately: the reverse index answers
        // "which resources carry attribute N", which stays true while ANY language or
        // the neutral value remains. Tombstoning on one translation would drop the
        // resource from that answer while it still carries the attribute.
        self.append_attribute(op)
    }

    /// **Reverse lookup: every live resource carrying the attribute `name`.**
    ///
    /// The query this exists for: `uses_credential.adiona_actor` — rotating a
    /// keychain alias means knowing which resources break. The forward index is
    /// keyed by `path`, so answering it without a reverse index means reading every
    /// path in the catalog.
    ///
    /// # ⚠ Why this is folded per PATH and not with `.last()`
    ///
    /// Every resource carrying the attribute shares **one** reverse key, so this is
    /// the dataset's worst case for the `.last()` idiom documented on
    /// [`crate::fold_latest_by`]. Measured on the real corpus before this was folded
    /// correctly: `.last()` returned **1 path out of 49** — and returned it
    /// *successfully*. A partial answer to "which resources use this credential" is
    /// more dangerous than an empty one, because an empty answer gets investigated.
    ///
    /// Returns paths sorted, so a caller diffing two runs sees a stable order.
    pub fn resources_with_attribute(&self, name: &str) -> Result<Vec<String>> {
        let key = crate::datasets::reverse_key(name);
        let ops = self
            .attributes
            .read_index_after(&key, 0)
            .map_err(from_ehdb)?;

        // Fold per PATH: the latest op for each path under this key decides whether
        // that path still carries the attribute.
        let folded = fold_latest_by(ops, |o| match &o.op {
            AttributeOpKind::Reverse { path, .. } => path.clone(),
            // A forward row cannot appear under a reverse key (disjoint key spaces,
            // exact-match read). Keyed by its own path so it cannot collapse other
            // entries if it somehow did.
            _ => o.path.clone(),
        });

        let mut out: Vec<String> = folded
            .into_values()
            .filter_map(|op| match op.op {
                AttributeOpKind::Reverse {
                    path, live: true, ..
                } => Some(path),
                _ => None,
            })
            .collect();
        out.sort();
        Ok(out)
    }

    /// Every live outgoing edge from `from_path`.
    ///
    /// Reads v2 edges whatever [`V2_WRITES_ENV`] says: the gate is on writes only.
    pub fn relations_from(&self, from_path: &str) -> Result<Vec<Relation>> {
        let ops = self
            .relations
            .read_index_after(from_path, 0)
            .map_err(from_ehdb)?;
        // Reverse rows excluded from the fold INPUT, as in the sibling indexes.
        let ops: Vec<_> = ops.into_iter().filter(|o| !o.is_reverse_edge()).collect();
        let folded = fold_latest_by(ops, |o| o.edge_key());
        Ok(folded
            .into_values()
            .filter_map(|op| match op.op {
                RelationOpKind::Asserted(r) => Some(*r),
                // Unreachable: filtered above.
                RelationOpKind::ReverseEdge { .. } => None,
                RelationOpKind::Retracted { .. } => None,
            })
            .collect())
    }

    /// The current declaration for one resource type.
    pub fn resource_type(&self, name: &str) -> Result<Option<ResourceType>> {
        let key = name.to_lowercase();
        let ops = self.types.read_index_after(&key, 0).map_err(from_ehdb)?;
        Ok(fold_latest_by(ops, |o| o.name.clone())
            .into_iter()
            .next_back()
            .map(|(_, op)| op.declared))
    }

    // --- lifecycle ----------------------------------------------------------

    /// Seal any part older than [`SEAL_MAX_AGE`] on every dataset.
    ///
    /// Finally runs the **repair pass** (PR 12, [`Self::repair_index_rows`]):
    /// missing `\u{1}digest`/`\u{1}semver` rows (and a missing or stale type-index
    /// row of a published path) are re-derived from v2 forward rows, idempotently; with v2
    /// writes off nothing is written and the count is reported as `repair_pending`.
    ///
    /// ⚠⚠ **This must be called on a timer.** `seal_max_age` alone is inert on
    /// exactly the shard it protects: an idle shard takes no appends, so nothing
    /// triggers a size- or count-based seal, and the records never reach the
    /// substrate. Setting the config field and never calling this is the
    /// configured-but-unreachable shape that `representation-drift.md` is about.
    ///
    /// Also drives **merges**, which nothing else does either.
    ///
    /// ⚠ `run_pending_merges` is caller-owned exactly like `seal_aged_parts`: the only
    /// thing EHDB runs on its own is the background uploader. Measured here before
    /// adding it — 3,500 records produced 3 parts and `run_pending_merges()` performed
    /// **0**, because `MergePolicy::d1` needs a run of **4** consecutive *durable*
    /// small parts. So at the default `seal_max_records` of 1024 a partition needs
    /// ~**4,096** ops before a merge is even planned.
    ///
    /// That is why this was harmless and still worth fixing: the catalog's ~1,600
    /// entries will not reach it on the entity log, but the **attribute** log will —
    /// 1,600 resources carrying several labels each is thousands of ops in one
    /// partition. Past that point parts accumulate monotonically with nothing merging
    /// them, which is the shape that filled a prod PVC while the writer reported
    /// `Ready`.
    ///
    /// # And then reclaims what the merge superseded
    ///
    /// ⚠⚠ Driving merges without reclaiming is not a fix, it is a trade: measured on
    /// 200 writes at `seal_max_records = 8`, one `tick()` cut the manifest from 25 parts
    /// to **4** while part files on disk went 49 → 56 and bytes **94,784 → 189,568**.
    /// The merge doubled storage. `reclaim_orphans` is caller-owned like the other two,
    /// and `ehdb-l0` documents it as deleting precisely "the superseded source parts a
    /// merge (L0.3) leaves behind".
    ///
    /// It runs **after** the merges in the same tick so the manifest swap has already
    /// dropped the sources — reclaiming first would find nothing unreferenced and
    /// report a healthy `0`.
    ///
    /// # The PR 12 repair pass, last
    ///
    /// After seal/merge/reclaim (and their metrics) the tick runs the v2 index
    /// repair. ⚠ A repair error (a failed read or append) makes `tick()` return
    /// `Err` **although seal/merge/reclaim already ran**, so callers see an error
    /// for a tick that did most of its work, and `POST /api/catalog/tick` answers
    /// with the error instead of the counts. The repair watermark does not advance
    /// on error, so the next tick retries it (the repair is idempotent).
    ///
    /// # The two lifecycle calls this deliberately does NOT make
    ///
    /// * **`apply_retention`** drops whole parts below a sequence floor. A catalog is
    ///   folded latest-op-wins over *every* op in the log, so a resource whose only
    ///   `Registered` op fell below the floor would silently vanish from `latest()`
    ///   while its later attribute ops survived. Retention is correct for an event
    ///   stream and wrong for a state log. Never call it here.
    /// * **`flush_and_wait_uploads`** is unnecessary for a graceful close:
    ///   `L0Engine::drop` sets `upload_tx = None` and joins the uploader thread, whose
    ///   loop is `while let Ok(job) = rx.recv()` — an mpsc receiver drains everything
    ///   already queued before it sees the disconnect. Verified in `ehdb-l0`
    ///   `engine.rs:654` / `:1701`. It remains the right call before a cold-load
    ///   equality check, which this store does not perform.
    pub fn tick(&mut self) -> Result<Ticked> {
        let mut sealed = 0;
        sealed += self.entities.seal_aged_parts().map_err(from_ehdb)?;
        sealed += self.attributes.seal_aged_parts().map_err(from_ehdb)?;
        sealed += self.relations.seal_aged_parts().map_err(from_ehdb)?;
        sealed += self.types.seal_aged_parts().map_err(from_ehdb)?;

        let mut merged = 0;
        merged += self.entities.run_pending_merges().map_err(from_ehdb)?;
        merged += self.attributes.run_pending_merges().map_err(from_ehdb)?;
        merged += self.relations.run_pending_merges().map_err(from_ehdb)?;
        merged += self.types.run_pending_merges().map_err(from_ehdb)?;

        // After the merges, never before: the manifest swap inside `run_pending_merges`
        // is what makes the source parts unreferenced in the first place.
        let mut reclaimed = 0;
        reclaimed += self.entities.reclaim_orphans().map_err(from_ehdb)?;
        reclaimed += self.attributes.reclaim_orphans().map_err(from_ehdb)?;
        reclaimed += self.relations.reclaim_orphans().map_err(from_ehdb)?;
        reclaimed += self.types.reclaim_orphans().map_err(from_ehdb)?;

        // ⚠ Recorded here, not left to the caller. The counters existed as return
        // values and nothing recorded them — the reachability-vs-existence shape
        // again, one level up from the lifecycle calls this function drives.
        crate::metrics::record_tick(sealed, merged, reclaimed);

        // PR 12: after seal/merge/reclaim, re-derive missing v2 index rows. Not
        // recorded in the tick metrics (their closed outcome set is unchanged).
        // ⚠ A repair error makes `tick()` return `Err` although seal/merge/reclaim
        // above already ran (and were recorded); the next tick retries the repair.
        let (repaired, repair_pending) = self.repair_index_rows()?;

        Ok(Ticked {
            sealed,
            merged,
            reclaimed,
            repaired,
            repair_pending,
        })
    }

    /// Sealed parts per partition on each dataset, for observability and tests.
    ///
    /// Reported per dataset rather than summed: a total cannot say *which* log is
    /// accumulating, and the attribute log is the one expected to grow fastest.
    pub fn part_counts(&self) -> PartCounts {
        let n = self.shard_count;
        let count =
            |m: ehdb_l0::Manifest| -> usize { (0..n).map(|p| m.parts_in_partition(p).len()).sum() };
        PartCounts {
            entities: count(self.entities.manifest_snapshot()),
            attributes: count(self.attributes.manifest_snapshot()),
            relations: count(self.relations.manifest_snapshot()),
            types: count(self.types.manifest_snapshot()),
        }
    }
}

/// The EHDB-backed repository: every method delegates to the inherent method of the same
/// name, which is where the logic and its documentation live.
///
/// ⚠ `CatalogStore::method(self, …)` resolves to the **inherent** method — inherent
/// associated functions take precedence over trait ones — so these are delegations, not
/// recursion. The inherent methods are kept so the many existing callers holding a
/// concrete `CatalogStore` need no trait import.
impl CatalogRepository for CatalogStore {
    fn register(&mut self, entity: Entity) -> Result<u64> {
        CatalogStore::register(self, entity)
    }

    fn register_from_source(
        &mut self,
        entity: Entity,
        source: &str,
        extracted_at: i64,
    ) -> Result<Registered> {
        CatalogStore::register_from_source(self, entity, source, extracted_at)
    }

    fn archive(&mut self, path: &str, version: u32, at: i64) -> Result<u64> {
        CatalogStore::archive(self, path, version, at)
    }

    fn restore(&mut self, path: &str, version: u32) -> Result<u64> {
        CatalogStore::restore(self, path, version)
    }

    fn versions(&self, path: &str) -> Result<Vec<Entity>> {
        CatalogStore::versions(self, path)
    }

    fn latest(&self, path: &str) -> Result<Option<Entity>> {
        CatalogStore::latest(self, path)
    }

    fn resources_of_type(&self, resource_type: &str) -> Result<Vec<String>> {
        CatalogStore::resources_of_type(self, resource_type)
    }

    fn set_attribute(&mut self, path: &str, attr: Attribute) -> Result<u64> {
        CatalogStore::set_attribute(self, path, attr)
    }

    fn unset_attribute(&mut self, path: &str, name: &str) -> Result<u64> {
        CatalogStore::unset_attribute(self, path, name)
    }

    fn unset_localized_attribute(&mut self, path: &str, name: &str, lang: &str) -> Result<u64> {
        CatalogStore::unset_localized_attribute(self, path, name, lang)
    }

    fn attributes(&self, path: &str) -> Result<BTreeMap<String, Attribute>> {
        CatalogStore::attributes(self, path)
    }

    fn attributes_all_langs(
        &self,
        path: &str,
    ) -> Result<BTreeMap<(String, Option<String>), Attribute>> {
        CatalogStore::attributes_all_langs(self, path)
    }

    fn attributes_in(&self, path: &str, lang: &str) -> Result<BTreeMap<String, Attribute>> {
        CatalogStore::attributes_in(self, path, lang)
    }

    fn languages_of(&self, path: &str) -> Result<Vec<String>> {
        CatalogStore::languages_of(self, path)
    }

    fn resources_with_attribute(&self, name: &str) -> Result<Vec<String>> {
        CatalogStore::resources_with_attribute(self, name)
    }

    fn assert_relation(&mut self, rel: Relation) -> Result<u64> {
        CatalogStore::assert_relation(self, rel)
    }

    fn retract_relation(&mut self, from_path: &str, to: EntityRef, kind: &str) -> Result<u64> {
        CatalogStore::retract_relation(self, from_path, to, kind)
    }

    fn relations_from(&self, from_path: &str) -> Result<Vec<Relation>> {
        CatalogStore::relations_from(self, from_path)
    }

    fn relations_to(&self, to_path: &str) -> Result<Vec<(String, String)>> {
        CatalogStore::relations_to(self, to_path)
    }

    fn declare_type(&mut self, t: ResourceType) -> Result<u64> {
        CatalogStore::declare_type(self, t)
    }

    fn resource_types(&self) -> Result<Vec<ResourceType>> {
        CatalogStore::resource_types(self)
    }

    fn resource_type(&self, name: &str) -> Result<Option<ResourceType>> {
        CatalogStore::resource_type(self, name)
    }

    fn tick(&mut self) -> Result<Ticked> {
        CatalogStore::tick(self)
    }

    fn part_counts(&self) -> PartCounts {
        CatalogStore::part_counts(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// ⚠ `catalog-api` returns `CatalogError`'s text as the response body and picks the
    /// status from it, so the conversion must render exactly what `EhdbError` did.
    #[test]
    fn every_ehdb_error_renders_identically_after_conversion() {
        use ehdb_core::EhdbError as E;
        for e in [
            E::InvalidIdentifier("x".into()),
            E::InvalidState("x".into()),
            E::AlreadyExists("x".into()),
            E::NotFound("x".into()),
            E::Storage("x".into()),
        ] {
            assert_eq!(from_ehdb(e.clone()).to_string(), e.to_string());
        }
    }

    #[test]
    fn only_the_exact_value_on_enables_v2_writes() {
        for on in ["on", " on", "on\n", "\ton "] {
            assert!(v2_writes_from_env_value(Some(on)), "{on:?} must enable");
        }
        for off in [
            None,
            Some(""),
            Some("off"),
            Some("ON"),
            Some("On"),
            Some("true"),
            Some("1"),
            Some("yes"),
            Some("o n"),
        ] {
            assert!(
                !v2_writes_from_env_value(off),
                "{off:?} must leave v2 writes off"
            );
        }
    }

    fn relation_op_count(s: &CatalogStore, key: &str) -> usize {
        s.relations.read_index_after(key, 0).expect("read").len()
    }

    /// No public API sets `RelationOp.actor` yet (that is the v2 write API, PR 20),
    /// so the envelope gate is exercised at the private choke point every c2 append
    /// goes through.
    #[test]
    fn an_actor_on_a_relation_op_is_refused_unless_v2_writes_are_on() {
        use catalog_model::{EntityRef, Provenance, RelationKind};
        let op = || RelationOp {
            op_seq: 0,
            from_path: "a/actor".into(),
            op: RelationOpKind::Asserted(Box::new(Relation::new(
                EntityRef::pinned("playbook", "a/actor", 1),
                EntityRef::latest("playbook", "a/target"),
                RelationKind::Invokes,
                Provenance::Declared,
            ))),
            actor: Some("token:publish".into()),
        };
        let dir = tempfile::tempdir().expect("tempdir");

        let root = dir.path().join("off");
        let mut off =
            CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(false)).expect("open");
        assert!(!off.v2_writes_enabled());
        let err = off.append_relation(op()).expect_err("must refuse");
        let msg = err.to_string();
        assert!(
            msg.starts_with("invalid identifier: v2 write refused: an op envelope `actor`")
                && msg.contains(V2_WRITES_ENV),
            "{msg}"
        );
        assert_eq!(
            relation_op_count(&off, "a/actor"),
            0,
            "nothing may be written"
        );
        // The same op without an actor is a v1 record and is accepted.
        let mut v1 = op();
        v1.actor = None;
        off.append_relation(v1).expect("v1 op");
        assert_eq!(relation_op_count(&off, "a/actor"), 1);

        let root = dir.path().join("on");
        {
            let mut on =
                CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(true)).expect("open");
            on.append_relation(op()).expect("gate on accepts an actor");
        }
        // Read back after reopen with the gate OFF: reads never depend on the gate.
        let s = CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(false)).expect("reopen");
        let ops = s.relations.read_index_after("a/actor", 0).expect("read");
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].actor.as_deref(), Some("token:publish"));
        assert_eq!(s.relations_from("a/actor").expect("read").len(), 1);
    }

    fn v1_entity(path: &str, version: u32) -> Entity {
        Entity {
            resource_type: "playbook".into(),
            path: path.into(),
            version,
            entity_id: 1,
            content: None,
            content_sha256: "0".repeat(64),
            archived_at: None,
            meta: None,
        }
    }

    fn entity_op_count(s: &CatalogStore, key: &str) -> usize {
        s.entities.read_index_after(key, 0).expect("read").len()
    }

    fn attribute_op_count(s: &CatalogStore, key: &str) -> usize {
        s.attributes.read_index_after(key, 0).expect("read").len()
    }

    /// No public API sets `EntityOp.actor` (that is the v2 write API, PR 20), so the
    /// c1 envelope gate is exercised at the private choke point every c1 append goes
    /// through — for every v1 payload kind.
    #[test]
    fn an_actor_on_an_entity_op_is_refused_unless_v2_writes_are_on() {
        let ops = || {
            vec![
                EntityOpKind::Registered(Box::new(v1_entity("a/actor", 1))),
                EntityOpKind::Archived { at: 1 },
                EntityOpKind::Restored,
            ]
            .into_iter()
            .map(|op| EntityOp {
                op_seq: 0,
                path: "a/actor".into(),
                version: 1,
                op,
                actor: Some("token:publish".into()),
            })
            .collect::<Vec<_>>()
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let mut off =
            CatalogStore::open(&StoreConfig::new(dir.path().join("off")).with_v2_writes(false))
                .expect("open");
        for (written, op) in ops().into_iter().enumerate() {
            let msg = off
                .append_entity(op.clone())
                .expect_err("must refuse")
                .to_string();
            assert!(
                msg.starts_with("invalid identifier: v2 write refused: an op envelope `actor`")
                    && msg.contains(V2_WRITES_ENV),
                "{msg}"
            );
            assert_eq!(
                entity_op_count(&off, "a/actor"),
                written,
                "nothing may be written by the refusal"
            );
            // The same op without the envelope is a v1 record and is accepted.
            let mut v1 = op;
            v1.actor = None;
            off.append_entity(v1).expect("v1 op");
        }
        assert_eq!(entity_op_count(&off, "a/actor"), 3);
        // A type-index row with an actor is refused too (it is keyed by its index).
        let ti = EntityOp {
            op_seq: 0,
            path: "a/actor".into(),
            version: 0,
            op: EntityOpKind::TypeIndex {
                index: crate::datasets::type_key("playbook"),
                path: "a/actor".into(),
                live: true,
            },
            actor: Some("token:publish".into()),
        };
        assert!(off.append_entity(ti).is_err());
        assert_eq!(
            entity_op_count(&off, &crate::datasets::type_key("playbook")),
            0
        );

        let root = dir.path().join("on");
        {
            let mut on =
                CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(true)).expect("open");
            on.append_entity(ops().remove(0))
                .expect("gate on accepts an actor");
        }
        // Reads never depend on the gate: the record reads and folds with it off.
        let s = CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(false)).expect("reopen");
        let read = s.entities.read_index_after("a/actor", 0).expect("read");
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].actor.as_deref(), Some("token:publish"));
        assert_eq!(s.versions("a/actor").expect("versions").len(), 1);
    }

    /// A lifecycle op with an envelope actor (actor in two places, §2.1) is refused
    /// at the c1 choke point even with v2 writes on, and nothing is written.
    #[test]
    fn a_lifecycle_op_with_an_envelope_actor_is_refused_even_with_the_gate_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s =
            CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(true)).expect("open");
        s.register(v1_entity("a/two", 1)).expect("register");
        let before = entity_op_count(&s, "a/two");
        let op = |actor: Option<&str>| EntityOp {
            op_seq: 0,
            path: "a/two".into(),
            version: 1,
            op: EntityOpKind::Lifecycle {
                to: Lifecycle::yanked("cve").unwrap(),
                at: 1,
                reason: None,
                actor: "token:admin".into(),
            },
            actor: actor.map(str::to_string),
        };
        let msg = s
            .append_entity(op(Some("token:x")))
            .expect_err("actor in two places")
            .to_string();
        assert!(
            msg.starts_with("invalid identifier:") && msg.contains("envelope `actor`"),
            "{msg}"
        );
        assert_eq!(entity_op_count(&s, "a/two"), before, "nothing written");
        s.append_entity(op(None)).expect("inline actor only");
    }

    /// The c3 envelope gate, at the private choke point every c3 append goes through.
    #[test]
    fn an_actor_on_an_attribute_op_is_refused_unless_v2_writes_are_on() {
        use catalog_model::AttributeValue;
        let set = |actor: Option<&str>| AttributeOp {
            op_seq: 0,
            path: "a/attr".into(),
            op: AttributeOpKind::Set(Box::new(Attribute::new(
                1,
                "labels.team",
                AttributeValue::Text("data".into()),
            ))),
            actor: actor.map(str::to_string),
        };
        let reverse = AttributeOp {
            op_seq: 0,
            path: "a/attr".into(),
            op: AttributeOpKind::Reverse {
                index: crate::datasets::reverse_key("labels.team"),
                path: "a/attr".into(),
                live: true,
            },
            actor: Some("token:publish".into()),
        };
        let dir = tempfile::tempdir().expect("tempdir");
        let mut off =
            CatalogStore::open(&StoreConfig::new(dir.path().join("off")).with_v2_writes(false))
                .expect("open");
        for op in [set(Some("token:publish")), reverse.clone()] {
            let msg = off
                .append_attribute(op)
                .expect_err("must refuse")
                .to_string();
            assert!(
                msg.starts_with("invalid identifier: v2 write refused: an op envelope `actor`"),
                "{msg}"
            );
        }
        assert_eq!(attribute_op_count(&off, "a/attr"), 0);
        assert_eq!(
            attribute_op_count(&off, &crate::datasets::reverse_key("labels.team")),
            0
        );
        off.append_attribute(set(None)).expect("v1 op");
        assert_eq!(attribute_op_count(&off, "a/attr"), 1);

        let root = dir.path().join("on");
        {
            let mut on =
                CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(true)).expect("open");
            on.append_attribute(set(Some("token:publish")))
                .expect("gate on");
            on.append_attribute(reverse).expect("gate on");
        }
        let s = CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(false)).expect("reopen");
        assert_eq!(s.attributes("a/attr").expect("attrs").len(), 1);
        assert_eq!(
            s.resources_with_attribute("labels.team").expect("reverse"),
            vec!["a/attr".to_string()]
        );
    }

    /// The persisted lifecycle op: actor inline (trimmed), envelope absent, `at` and
    /// `reason` as given.
    #[test]
    fn a_lifecycle_op_is_persisted_with_the_actor_inline_and_no_envelope() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s =
            CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(true)).expect("open");
        s.register(v1_entity("a/l", 1)).expect("register");
        let seq = s
            .transition_lifecycle(
                "a/l",
                1,
                Lifecycle::yanked("cve").unwrap(),
                Some("CVE-2026-1".into()),
                "  token:admin \n".into(),
                42,
            )
            .expect("yank");
        let ops = s.entities.read_index_after("a/l", 0).expect("read");
        let op = ops.iter().find(|o| o.op_seq == seq).expect("the op");
        assert_eq!(op.actor, None, "§2.1: the envelope stays absent");
        assert_eq!(op.version, 1);
        assert_eq!(
            op.op,
            EntityOpKind::Lifecycle {
                to: Lifecycle::yanked("cve").unwrap(),
                at: 42,
                reason: Some("CVE-2026-1".into()),
                actor: "token:admin".into(),
            }
        );
    }

    /// `Draft` cannot be reached through this PR's API (no op starts a revision as
    /// Draft until PR 12's publish, and `Published → Draft` is illegal), so a Draft
    /// op is seeded at the c1 choke point — as a future writer would record it — and
    /// the transition rules are checked from there.
    #[test]
    fn transitions_out_of_a_seeded_draft_follow_the_table() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s =
            CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(true)).expect("open");
        s.register(v1_entity("a/d", 1)).expect("register");
        s.append_entity(EntityOp {
            op_seq: 0,
            path: "a/d".into(),
            version: 1,
            op: EntityOpKind::Lifecycle {
                to: Lifecycle::Draft,
                at: 1,
                reason: None,
                actor: "token:publish".into(),
            },
            actor: None,
        })
        .expect("seed draft");
        assert_eq!(
            s.revision("a/d", 1).unwrap().unwrap().lifecycle,
            Lifecycle::Draft
        );
        for refused in [
            Lifecycle::Draft,
            Lifecycle::Deprecated { replacement: None },
            Lifecycle::yanked("x").unwrap(),
        ] {
            let err = s
                .transition_lifecycle("a/d", 1, refused.clone(), None, "t".into(), 2)
                .expect_err("refused");
            assert!(
                matches!(err, CatalogError::InvalidState(_)),
                "{refused}: {err}"
            );
        }
        s.transition_lifecycle("a/d", 1, Lifecycle::Published, None, "t".into(), 3)
            .expect("draft -> published");
        assert_eq!(
            s.revision("a/d", 1).unwrap().unwrap().lifecycle,
            Lifecycle::Published
        );
    }

    // --- PR 12: publish rows, crash between rows, tick() repair ---------------

    const BODY_A: &str = "kind: Playbook\nname: a\n";
    const BODY_B: &str = "kind: Playbook\nname: b\n";

    fn req(path: &str, body: &str, semver: Option<&str>) -> PublishRequest {
        let r = PublishRequest::new(
            "playbook",
            path,
            body,
            catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK,
            "token:publish",
        )
        .expect("digestable");
        match semver {
            Some(v) => r.with_semver(semver::Version::parse(v).unwrap()),
            None => r,
        }
    }

    fn open_gate(root: &std::path::Path, on: bool) -> CatalogStore {
        CatalogStore::open(&StoreConfig::new(root).with_v2_writes(on)).expect("open")
    }

    /// Simulate a crash after the first `keep` rows of a publish: write exactly what
    /// `publish` would (same plan, same row builder), but stop early.
    fn crash_publish(s: &mut CatalogStore, r: PublishRequest, keep: usize) -> u32 {
        let (actor, digest, sha) = CatalogStore::validate_publish(&r, "a publish").unwrap();
        let mut e = Entity {
            resource_type: r.resource_type,
            path: r.path,
            version: 0,
            entity_id: r.entity_id,
            content: Some(r.content),
            content_sha256: sha,
            archived_at: None,
            meta: Some(r.meta),
        };
        let ops = s.entities.read_index_after(&e.path, 0).unwrap();
        let PublishPlan::Append { revision } =
            CatalogStore::plan_publish(&e, &digest, &ops, None).unwrap()
        else {
            panic!("expected an append")
        };
        e.version = revision;
        for op in CatalogStore::publish_rows(e, &actor).into_iter().take(keep) {
            s.append_entity(op).unwrap();
        }
        revision
    }

    #[test]
    fn publish_writes_forward_first_then_type_digest_semver_rows_with_the_envelope_actor() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open_gate(dir.path(), true);
        let p = s.publish(req("n/p", BODY_A, Some("1.0.0+b1"))).unwrap();
        assert_eq!((p.revision, p.deduplicated), (1, false));
        let fwd = s.entities.read_index_after("n/p", 0).unwrap();
        assert_eq!(fwd.len(), 1);
        assert_eq!(fwd[0].op_seq, p.op_seq);
        assert_eq!(fwd[0].actor.as_deref(), Some("token:publish"));
        let digest = canonical_digest(BODY_A).unwrap();
        let semver = semver::Version::parse("1.0.0").unwrap();
        for key in [
            crate::datasets::type_key("playbook"),
            digest_key(&digest),
            semver_key("n/p", &semver),
        ] {
            let rows = s.entities.read_index_after(&key, 0).unwrap();
            assert_eq!(rows.len(), 1, "{key:?}");
            assert!(rows[0].op_seq > p.op_seq, "forward row first");
            assert_eq!(rows[0].actor.as_deref(), Some("token:publish"));
            assert!(rows[0].is_v2());
        }
        let d = s
            .entities
            .read_index_after(&digest_key(&digest), 0)
            .unwrap();
        assert_eq!(
            d[0],
            revision_index_op(digest_key(&digest), "n/p", 1, "token:publish").with_seq(d[0].op_seq)
        );
        // None of them reaches a path-keyed v1/v2 fold.
        assert_eq!(s.versions("n/p").unwrap().len(), 1);
        assert_eq!(s.revisions("n/p").unwrap().len(), 1);
        assert_eq!(s.resources_of_type("playbook").unwrap(), vec!["n/p"]);
    }

    trait WithSeq {
        fn with_seq(self, seq: u64) -> Self;
    }
    impl WithSeq for EntityOp {
        fn with_seq(mut self, seq: u64) -> Self {
            self.op_seq = seq;
            self
        }
    }

    #[test]
    fn a_crash_after_the_forward_row_is_repaired_by_tick_and_never_duplicates_a_revision() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open_gate(dir.path(), true);
        let rev = crash_publish(&mut s, req("c/p", BODY_A, Some("2.0.0")), 1);
        assert_eq!(rev, 1);
        let digest = canonical_digest(BODY_A).unwrap();
        let v2 = semver::Version::parse("2.0.0").unwrap();
        assert_eq!(s.paths_with_digest(&digest).unwrap(), vec![]);
        assert_eq!(s.revision_by_semver("c/p", &v2).unwrap(), None);
        assert!(s.resources_of_type("playbook").unwrap().is_empty());

        // Before repair: a replay dedups from the forward row, appending nothing…
        let before = s.entities.global_sequence();
        let replay = s.publish(req("c/p", BODY_A, Some("2.0.0"))).unwrap();
        assert_eq!((replay.revision, replay.deduplicated), (1, true));
        assert_eq!(s.entities.global_sequence(), before);
        // …and the same semver with different content is still refused.
        let err = s.publish(req("c/p", BODY_B, Some("2.0.0"))).unwrap_err();
        assert!(matches!(err, CatalogError::AlreadyExists(_)), "{err}");
        assert_eq!(s.entities.global_sequence(), before);

        let t = s.tick().unwrap();
        assert_eq!(
            (t.repaired, t.repair_pending),
            (3, 0),
            "type + digest + semver"
        );
        assert_eq!(
            s.paths_with_digest(&digest).unwrap(),
            vec![("c/p".to_string(), 1)]
        );
        assert_eq!(s.revision_by_semver("c/p", &v2).unwrap(), Some(1));
        assert_eq!(s.resources_of_type("playbook").unwrap(), vec!["c/p"]);
        let rows = s
            .entities
            .read_index_after(&digest_key(&digest), 0)
            .unwrap();
        assert_eq!(rows[0].actor.as_deref(), Some(REPAIR_ACTOR));

        let seq = s.entities.global_sequence();
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (0, 0));
        assert_eq!(
            s.entities.global_sequence(),
            seq,
            "second tick appends nothing"
        );

        // Reopen: the watermark resets, the full rescan still finds nothing missing.
        drop(s);
        let mut s = open_gate(dir.path(), true);
        assert_eq!(s.tick().unwrap().repaired, 0);
        assert_eq!(s.entities.global_sequence(), seq);
        assert_eq!(s.revisions("c/p").unwrap().len(), 1);
    }

    /// **P2, PR 12 review: repair across shards.** With `shard_count` 8 the c1
    /// log is split into 8 partitions; the repair's `0..shard_count` scan plus the
    /// single global watermark must still find every crashed forward row, also on
    /// an incremental tick, and reopening with the same shard count is stable.
    #[test]
    fn tick_repairs_crashed_publishes_spread_across_eight_shards_incrementally() {
        const SHARDS: u32 = 8;
        let dir = tempfile::tempdir().unwrap();
        let open8 = || {
            let mut cfg = StoreConfig::new(dir.path()).with_v2_writes(true);
            cfg.shard_count = SHARDS;
            CatalogStore::open(&cfg).expect("open")
        };
        let mut s = open8();
        assert_eq!(s.entities.shard_count(), SHARDS);
        let body = |i: usize| format!("kind: Playbook\nname: m{i}\n");
        let path = |i: usize| format!("m/p{i}");
        // The store's own routing: a forward row lives in the shard of its path.
        let shard_of = |p: &str| <EntityDataset as Dataset>::read_partition(p, SHARDS);
        let distinct = |r: std::ops::Range<usize>| {
            r.map(|i| shard_of(&path(i)))
                .collect::<std::collections::BTreeSet<_>>()
                .len()
        };
        assert!(distinct(0..6) >= 3, "batch 1 must span several shards");
        assert!(distinct(6..12) >= 3, "batch 2 must span several shards");
        assert!(distinct(0..12) >= 5, "both batches must span most shards");

        let check = |s: &CatalogStore, i: usize, revision: u32, sv: &str| {
            let d = canonical_digest(&body(i)).unwrap();
            assert!(
                s.paths_with_digest(&d)
                    .unwrap()
                    .contains(&(path(i), revision)),
                "digest row of {} @ {revision}",
                path(i)
            );
            let v = semver::Version::parse(sv).unwrap();
            assert_eq!(
                s.revision_by_semver(&path(i), &v).unwrap(),
                Some(revision),
                "semver row of {}",
                path(i)
            );
        };

        // Batch 1: six paths crash right after their forward row (type + digest +
        // semver rows missing: 3 each).
        for i in 0..6 {
            assert_eq!(
                crash_publish(&mut s, req(&path(i), &body(i), Some("1.0.0")), 1),
                1
            );
        }
        assert!(s.resources_of_type("playbook").unwrap().is_empty());
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (18, 0));
        for i in 0..6 {
            check(&s, i, 1, "1.0.0");
        }

        // Batch 2 (incremental: the watermark moved): six more paths crash after
        // the forward row, and a second revision of an existing path crashes
        // after its type row (digest + semver missing: 2).
        for i in 6..12 {
            assert_eq!(
                crash_publish(&mut s, req(&path(i), &body(i), Some("1.0.0")), 1),
                1
            );
        }
        assert_eq!(
            crash_publish(&mut s, req(&path(0), &body(12), Some("2.0.0")), 2),
            2
        );
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (18 + 2, 0));
        for i in 0..12 {
            check(&s, i, 1, "1.0.0");
        }
        let d12 = canonical_digest(&body(12)).unwrap();
        assert_eq!(s.paths_with_digest(&d12).unwrap(), vec![(path(0), 2)]);
        assert_eq!(
            s.revision_by_semver(&path(0), &semver::Version::parse("2.0.0").unwrap())
                .unwrap(),
            Some(2)
        );
        let all: Vec<String> = {
            let mut v: Vec<String> = (0..12).map(path).collect();
            v.sort();
            v
        };
        assert_eq!(s.resources_of_type("playbook").unwrap(), all);

        // Idempotent: a second tick appends nothing.
        let seq = s.entities.global_sequence();
        assert_eq!(s.tick().unwrap().repaired, 0);
        assert_eq!(
            s.entities.global_sequence(),
            seq,
            "second tick appends nothing"
        );

        // Reopen with the same shard count: the full rescan finds nothing missing.
        drop(s);
        let mut s = open8();
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (0, 0));
        assert_eq!(s.entities.global_sequence(), seq);
        for i in 0..12 {
            check(&s, i, 1, "1.0.0");
        }
        assert_eq!(s.resources_of_type("playbook").unwrap(), all);
    }

    #[test]
    fn a_crash_before_the_semver_row_repairs_only_that_row() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open_gate(dir.path(), true);
        crash_publish(&mut s, req("c/q", BODY_A, Some("1.2.3")), 3);
        let t = s.tick().unwrap();
        assert_eq!(t.repaired, 1);
        let v = semver::Version::parse("1.2.3").unwrap();
        assert_eq!(s.revision_by_semver("c/q", &v).unwrap(), Some(1));
        assert_eq!(s.tick().unwrap().repaired, 0);
    }

    #[test]
    fn an_archived_path_crashed_before_its_type_row_is_not_resurrected_by_repair() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open_gate(dir.path(), true);
        crash_publish(&mut s, req("c/arch", BODY_A, None), 1);
        // archive writes a tombstone type row (refresh): repair must not touch it.
        s.archive("c/arch", 1, 5).unwrap();
        let t = s.tick().unwrap();
        assert_eq!(t.repaired, 1, "digest row only");
        assert!(s.resources_of_type("playbook").unwrap().is_empty());
    }

    #[test]
    fn an_all_archived_path_whose_next_publish_crashed_gets_its_tombstone_superseded() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open_gate(dir.path(), true);
        s.publish(req("c/back", BODY_A, None)).unwrap();
        s.archive("c/back", 1, 5).unwrap();
        assert!(s.resources_of_type("playbook").unwrap().is_empty());
        assert_eq!(s.tick().unwrap().repaired, 0, "tombstone agrees with state");
        // New content after every revision is archived; crash after the forward row.
        let rev = crash_publish(&mut s, req("c/back", BODY_B, None), 1);
        assert_eq!(rev, 2);
        assert!(s.resources_of_type("playbook").unwrap().is_empty());
        let t = s.tick().unwrap();
        assert_eq!(t.repaired, 2, "type (live) + digest");
        assert_eq!(s.resources_of_type("playbook").unwrap(), vec!["c/back"]);
        assert_eq!(s.tick().unwrap().repaired, 0);
    }

    #[test]
    fn the_incremental_tick_repairs_a_crash_after_an_earlier_tick_without_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open_gate(dir.path(), true);
        s.publish(req("c/inc", BODY_A, None)).unwrap();
        assert_eq!(s.tick().unwrap().repaired, 0);
        let rev = crash_publish(&mut s, req("c/inc", BODY_B, Some("1.0.0")), 1);
        assert_eq!(rev, 2);
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (2, 0), "digest + semver");
        let digest = canonical_digest(BODY_B).unwrap();
        assert_eq!(
            s.paths_with_digest(&digest).unwrap(),
            vec![("c/inc".to_string(), 2)]
        );
        let v = semver::Version::parse("1.0.0").unwrap();
        assert_eq!(s.revision_by_semver("c/inc", &v).unwrap(), Some(2));
        assert_eq!(s.tick().unwrap().repaired, 0);
    }

    #[test]
    fn with_the_gate_off_tick_appends_nothing_and_reports_the_pending_rows() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = open_gate(dir.path(), true);
            crash_publish(&mut s, req("c/off", BODY_A, Some("1.0.0")), 1);
            s.publish(req("c/healthy", BODY_B, None)).unwrap();
        }
        let mut s = open_gate(dir.path(), false);
        let seq = s.entities.global_sequence();
        for _ in 0..2 {
            let t = s.tick().unwrap();
            assert_eq!((t.repaired, t.repair_pending), (0, 3));
            assert_eq!(
                s.entities.global_sequence(),
                seq,
                "nothing written gate off"
            );
        }
        // A healthy gate-off store (no pending rows) also writes nothing.
        drop(s);
        let mut s = open_gate(dir.path(), true);
        assert_eq!(s.tick().unwrap().repaired, 3);
        drop(s);
        let mut s = open_gate(dir.path(), false);
        let seq = s.entities.global_sequence();
        assert_eq!(s.tick().unwrap().repair_pending, 0);
        assert_eq!(s.entities.global_sequence(), seq);
    }

    #[test]
    fn a_raw_meta_registration_and_v1_rows_are_never_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open_gate(dir.path(), true);
        let mut e = v1_entity("raw/meta", 1);
        e.meta = Some(catalog_model::VersionMeta::new(
            Digest::sha256(b"x"),
            catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK,
        ));
        s.register(e).unwrap();
        s.register(v1_entity("raw/v1", 1)).unwrap();
        let seq = s.entities.global_sequence();
        assert_eq!(s.tick().unwrap().repaired, 0);
        assert_eq!(s.entities.global_sequence(), seq);
    }

    #[test]
    fn a_revision_index_row_without_an_actor_is_refused_whatever_the_gate() {
        let dir = tempfile::tempdir().unwrap();
        for on in [true, false] {
            let mut s = open_gate(&dir.path().join(on.to_string()), on);
            let mut op = revision_index_op(digest_key(&Digest::sha256(b"x")), "a/b", 1, "t");
            op.actor = None;
            assert!(s.append_entity(op).is_err());
            assert_eq!(s.entities.global_sequence(), 0);
        }
    }

    /// An explicit override wins over the environment, whatever it holds.
    #[test]
    fn the_programmatic_override_is_what_open_resolves() {
        assert!(StoreConfig::new("/x")
            .with_v2_writes(true)
            .resolve_v2_writes());
        assert!(!StoreConfig::new("/x")
            .with_v2_writes(false)
            .resolve_v2_writes());
        assert_eq!(
            StoreConfig::new("/x").v2_writes,
            None,
            "default defers to the env"
        );
    }

    // --- PR 13: tags --------------------------------------------------------

    fn tag_reverse_count(s: &CatalogStore, tag: &str) -> usize {
        attribute_op_count(s, &crate::datasets::reverse_key(&tag_attribute_name(tag)))
    }

    /// An actor-less `sys.tag.*` row (what a generic v1 write in an older binary
    /// could append) and every other malformed tag row are ignored by the tag reads;
    /// the v1 reads keep showing the raw rows (no v1 wire change).
    #[test]
    fn forged_or_malformed_tag_rows_are_ignored_by_the_tag_reads() {
        use catalog_model::AttributeValue;
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s =
            CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(true)).expect("open");
        for v in [1, 2] {
            s.register(v1_entity("a/f", v)).expect("register");
        }
        let set = |name: &str, r: EntityRef, lang: Option<&str>, actor: Option<&str>| {
            let mut a = Attribute::new(1, name, AttributeValue::Ref(r));
            a.lang = lang.map(str::to_string);
            AttributeOp {
                op_seq: 0,
                path: "a/f".into(),
                op: AttributeOpKind::Set(Box::new(a)),
                actor: actor.map(str::to_string),
            }
        };
        // The forged v1-style pair: no actor.
        s.append_attribute(set(
            "sys.tag.prod",
            EntityRef::pinned("playbook", "a/f", 1),
            None,
            None,
        ))
        .expect("forge");
        s.write_reverse("a/f", "sys.tag.prod", true)
            .expect("forge reverse");
        // Actor-carrying but malformed: cross-path, unpinned, localized, invalid name,
        // and a non-Ref value.
        for op in [
            set(
                "sys.tag.prod",
                EntityRef::pinned("playbook", "a/other", 1),
                None,
                Some("t"),
            ),
            set(
                "sys.tag.prod",
                EntityRef::latest("playbook", "a/f"),
                None,
                Some("t"),
            ),
            set(
                "sys.tag.prod",
                EntityRef::pinned("playbook", "a/f", 0),
                None,
                Some("t"),
            ),
            set(
                "sys.tag.prod",
                EntityRef::pinned("playbook", "a/f", 1),
                Some("de"),
                Some("t"),
            ),
            set(
                "sys.tag.Prod",
                EntityRef::pinned("playbook", "a/f", 1),
                None,
                Some("t"),
            ),
            set(
                "sys.tag.latest",
                EntityRef::pinned("playbook", "a/f", 1),
                None,
                Some("t"),
            ),
            AttributeOp {
                op_seq: 0,
                path: "a/f".into(),
                op: AttributeOpKind::Set(Box::new(Attribute::new(
                    1,
                    "sys.tag.prod",
                    AttributeValue::Integer(1),
                ))),
                actor: Some("t".into()),
            },
        ] {
            s.append_attribute(op).expect("gate on");
        }
        assert!(s.tags_of("a/f").unwrap().is_empty(), "every row is ignored");
        assert_eq!(s.paths_with_tag("prod").unwrap().count, 0);
        assert!(s.tag_history("a/f", "prod").unwrap().is_empty());
        // v1 reads unchanged: they still show the raw rows.
        assert!(s.attributes("a/f").unwrap().contains_key("sys.tag.prod"));
        assert_eq!(
            s.resources_with_attribute("sys.tag.prod").unwrap(),
            vec!["a/f".to_string()]
        );

        // The self-heal ignores the forged actor-less live reverse row, as `tags_of`
        // ignores the forged forward row: the idempotent removal of the (absent) tag
        // appends nothing, so the v1 by-attribute read keeps agreeing with the v1
        // `attributes()` read (both still show the forged `sys.tag.prod`).
        let reverse_before = tag_reverse_count(&s, "prod");
        let c = s
            .remove_tag("a/f", "prod", None, "token:t")
            .expect("idempotent");
        assert!(!c.changed && !c.reverse_repaired, "{c:?}");
        assert_eq!(tag_reverse_count(&s, "prod"), reverse_before);
        assert_eq!(
            s.resources_with_attribute("sys.tag.prod").unwrap(),
            vec!["a/f".to_string()]
        );

        // The forged row does not make the tag "present" for the compare-and-swap.
        let c = s
            .move_tag("a/f", "prod", 2, None, "token:t")
            .expect("create");
        assert!(c.changed && c.previous.is_none());
        // A forged actor-less reverse tombstone is ignored by the no-op self-heal
        // too: the actor-carrying reverse row (live) decides, nothing is appended.
        s.write_reverse("a/f", "sys.tag.prod", false)
            .expect("forge tombstone");
        let reverse_before = tag_reverse_count(&s, "prod");
        let c = s
            .move_tag("a/f", "prod", 2, Some(2), "token:t")
            .expect("no-op");
        assert!(!c.changed && !c.reverse_repaired, "{c:?}");
        assert_eq!(tag_reverse_count(&s, "prod"), reverse_before);
        // A later forged actor-less Unset cannot remove it.
        s.append_attribute(AttributeOp {
            op_seq: 0,
            path: "a/f".into(),
            op: AttributeOpKind::Unset {
                name: "sys.tag.prod".into(),
                lang: None,
            },
            actor: None,
        })
        .expect("forge unset");
        assert_eq!(
            s.tags_of("a/f").unwrap(),
            BTreeMap::from([("prod".to_string(), 2)])
        );
        let items = s.paths_with_tag("prod").unwrap().items;
        assert_eq!(
            items,
            vec![TaggedPath {
                path: "a/f".into(),
                revision: 2
            }]
        );
        assert_eq!(s.tag_history("a/f", "prod").unwrap().len(), 1);
    }

    /// A crash between a tag op's forward row and its reverse row (simulated by
    /// appending only the forward row of the production row builders): the reads stay
    /// correct — even for a path's FIRST tag, which has no reverse row at all — the
    /// next `move_tag` / `remove_tag` (a no-op included) appends only the corrective
    /// reverse row, and a second call appends nothing.
    #[test]
    fn a_crash_between_the_forward_and_reverse_tag_rows_reads_correctly_and_self_heals() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().join("s");
        let open =
            || CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(true)).expect("open");
        let mut s = open();
        for v in [1, 2] {
            s.register(v1_entity("a/c", v)).expect("register");
        }
        s.register(v1_entity("a/d", 1)).expect("register");
        s.move_tag("a/d", "prod", 1, None, "token:t")
            .expect("healthy tag");

        // Crash after the forward Set of a/c's first tag.
        let [fwd, _] = CatalogStore::tag_set_rows("playbook", "a/c", "prod", 1, 1, "token:t");
        s.append_attribute(fwd).expect("forward only");
        let want = |s: &CatalogStore, items: &[(&str, u32)]| {
            let got = s.paths_with_tag("prod").expect("paths_with_tag");
            let want: Vec<TaggedPath> = items
                .iter()
                .map(|(p, r)| TaggedPath {
                    path: p.to_string(),
                    revision: *r,
                })
                .collect();
            assert_eq!(got.items, want);
            assert_eq!(got.count, want.len());
            assert!(got.complete);
        };
        want(&s, &[("a/c", 1), ("a/d", 1)]);
        // The v1 reverse read is short by one: the reverse row is missing.
        assert_eq!(
            s.resources_with_attribute("sys.tag.prod").unwrap(),
            vec!["a/d"]
        );
        // A fresh open (empty scan cache) answers the same.
        drop(s);
        let mut s = open();
        want(&s, &[("a/c", 1), ("a/d", 1)]);

        // A no-op move self-heals only the reverse row…
        let reverse_before = tag_reverse_count(&s, "prod");
        let forward_before = attribute_op_count(&s, "a/c");
        let c = s
            .move_tag("a/c", "prod", 1, Some(1), "token:heal")
            .expect("no-op");
        assert!(!c.changed && c.reverse_repaired, "{c:?}");
        assert_eq!(c.current, Some(1));
        assert_eq!(
            attribute_op_count(&s, "a/c"),
            forward_before,
            "no forward row"
        );
        assert_eq!(tag_reverse_count(&s, "prod"), reverse_before + 1);
        let healed = s
            .attributes
            .read_index_after(&crate::datasets::reverse_key("sys.tag.prod"), 0)
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(healed.actor.as_deref(), Some("token:heal"));
        assert_eq!(
            s.resources_with_attribute("sys.tag.prod").unwrap(),
            vec!["a/c", "a/d"]
        );
        // …and a second call appends nothing.
        let c = s
            .move_tag("a/c", "prod", 1, Some(1), "token:heal")
            .expect("no-op");
        assert!(!c.changed && !c.reverse_repaired);
        assert_eq!(tag_reverse_count(&s, "prod"), reverse_before + 1);
        assert_eq!(attribute_op_count(&s, "a/c"), forward_before);

        // Crash after the forward Unset of a removal: the reverse row is stale-live.
        let [unset, _] = CatalogStore::tag_unset_rows("a/c", "prod", "token:t");
        s.append_attribute(unset).expect("forward only");
        want(&s, &[("a/d", 1)]);
        assert_eq!(
            s.resources_with_attribute("sys.tag.prod").unwrap(),
            vec!["a/c", "a/d"]
        );
        // A conflicting call heals nothing and appends nothing.
        let reverse_before = tag_reverse_count(&s, "prod");
        assert!(s.remove_tag("a/c", "prod", Some(1), "token:x").is_err());
        assert_eq!(tag_reverse_count(&s, "prod"), reverse_before);
        // The idempotent removal of the (now absent) tag appends only the tombstone.
        let c = s
            .remove_tag("a/c", "prod", None, "token:heal")
            .expect("idempotent");
        assert!(!c.changed && c.reverse_repaired, "{c:?}");
        assert_eq!(tag_reverse_count(&s, "prod"), reverse_before + 1);
        assert_eq!(
            s.resources_with_attribute("sys.tag.prod").unwrap(),
            vec!["a/d"]
        );
        let c = s
            .remove_tag("a/c", "prod", None, "token:heal")
            .expect("idempotent");
        assert!(!c.changed && !c.reverse_repaired);
        assert_eq!(tag_reverse_count(&s, "prod"), reverse_before + 1);

        // Crash in the middle of a move 1 → 2 (reverse already live): reads are right
        // and nothing needs healing.
        s.move_tag("a/c", "prod", 1, None, "token:t")
            .expect("re-create");
        let [fwd, _] = CatalogStore::tag_set_rows("playbook", "a/c", "prod", 2, 1, "token:t");
        s.append_attribute(fwd).expect("forward only");
        want(&s, &[("a/c", 2), ("a/d", 1)]);
        let reverse_before = tag_reverse_count(&s, "prod");
        let c = s
            .move_tag("a/c", "prod", 2, Some(2), "token:t")
            .expect("no-op");
        assert!(!c.changed && !c.reverse_repaired);
        assert_eq!(tag_reverse_count(&s, "prod"), reverse_before);
    }

    /// Real changes never consult the reverse index: whatever a crash left there
    /// (missing or stale-live), a real move or removal appends exactly its two rows
    /// and reports `reverse_repaired: false`, and the v1 reverse read ends up right
    /// because the fresh reverse row is the latest.
    #[test]
    fn real_tag_changes_append_exactly_two_rows_whatever_the_reverse_state() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s =
            CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(true)).expect("open");
        for v in [1, 2] {
            s.register(v1_entity("a/c", v)).expect("register");
        }
        // Crash after the forward Set of the first tag: no reverse row at all.
        let [fwd, _] = CatalogStore::tag_set_rows("playbook", "a/c", "prod", 1, 1, "token:t");
        s.append_attribute(fwd).expect("forward only");
        let (fwd_before, rev_before) =
            (attribute_op_count(&s, "a/c"), tag_reverse_count(&s, "prod"));
        let c = s
            .move_tag("a/c", "prod", 2, Some(1), "token:t")
            .expect("real move");
        assert!(c.changed && !c.reverse_repaired, "{c:?}");
        assert_eq!(attribute_op_count(&s, "a/c"), fwd_before + 1);
        assert_eq!(tag_reverse_count(&s, "prod"), rev_before + 1);
        assert_eq!(
            s.resources_with_attribute("sys.tag.prod").unwrap(),
            vec!["a/c"]
        );
        // Crash after the forward Unset: the reverse row is stale-live; a real
        // re-create appends its two rows, no extra repair row.
        let [unset, _] = CatalogStore::tag_unset_rows("a/c", "prod", "token:t");
        s.append_attribute(unset).expect("forward only");
        let (fwd_before, rev_before) =
            (attribute_op_count(&s, "a/c"), tag_reverse_count(&s, "prod"));
        let c = s
            .move_tag("a/c", "prod", 1, None, "token:t")
            .expect("re-create");
        assert!(c.changed && !c.reverse_repaired, "{c:?}");
        assert_eq!(attribute_op_count(&s, "a/c"), fwd_before + 1);
        assert_eq!(tag_reverse_count(&s, "prod"), rev_before + 1);
        // And a real removal: two rows, the tombstone is the latest reverse row.
        let (fwd_before, rev_before) =
            (attribute_op_count(&s, "a/c"), tag_reverse_count(&s, "prod"));
        let c = s
            .remove_tag("a/c", "prod", Some(1), "token:t")
            .expect("remove");
        assert!(c.changed && !c.reverse_repaired, "{c:?}");
        assert_eq!(attribute_op_count(&s, "a/c"), fwd_before + 1);
        assert_eq!(tag_reverse_count(&s, "prod"), rev_before + 1);
        assert!(s
            .resources_with_attribute("sys.tag.prod")
            .unwrap()
            .is_empty());
    }

    /// The no-op on a revision archived or yanked after it was tagged is not refused
    /// (nothing moves), so a crash-left missing reverse row still self-heals there.
    #[test]
    fn a_no_op_on_an_archived_or_yanked_tagged_revision_still_self_heals() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s =
            CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(true)).expect("open");
        for v in [1, 2] {
            s.register(v1_entity("a/c", v)).expect("register");
        }
        // Tag `y` on 1 and `a` on 2, each crashed after the forward row.
        for (tag, rev) in [("y", 1), ("a", 2)] {
            let [fwd, _] = CatalogStore::tag_set_rows("playbook", "a/c", tag, rev, 1, "token:t");
            s.append_attribute(fwd).expect("forward only");
        }
        s.transition_lifecycle(
            "a/c",
            1,
            catalog_model::Lifecycle::yanked("cve").unwrap(),
            None,
            "token:t".into(),
            1,
        )
        .expect("yank");
        s.archive("a/c", 2, 2).expect("archive");
        for (tag, rev) in [("y", 1), ("a", 2)] {
            let before = tag_reverse_count(&s, tag);
            let c = s
                .move_tag("a/c", tag, rev, Some(rev), "token:heal")
                .unwrap_or_else(|e| panic!("no-op {tag}: {e}"));
            assert!(!c.changed && c.reverse_repaired, "{tag}: {c:?}");
            assert_eq!(tag_reverse_count(&s, tag), before + 1);
            let c = s
                .move_tag("a/c", tag, rev, Some(rev), "token:heal")
                .expect("second no-op");
            assert!(!c.changed && !c.reverse_repaired, "{tag}: {c:?}");
            assert_eq!(tag_reverse_count(&s, tag), before + 1);
            assert_eq!(
                s.resources_with_attribute(&tag_attribute_name(tag))
                    .unwrap(),
                vec!["a/c"]
            );
        }
        // A real move onto them is still refused, appending nothing.
        let before = attribute_op_count(&s, "a/c");
        assert!(matches!(
            s.move_tag("a/c", "y", 2, Some(1), "token:t"),
            Err(CatalogError::InvalidState(_))
        ));
        assert!(matches!(
            s.move_tag("a/c", "a", 1, Some(2), "token:t"),
            Err(CatalogError::InvalidState(_))
        ));
        assert_eq!(attribute_op_count(&s, "a/c"), before);
    }

    /// The extraction filter itself (the integration test cannot reach it: today's
    /// extractor prefixes every label with `labels.`).
    #[test]
    fn extracted_attributes_in_the_reserved_namespace_are_dropped() {
        use catalog_model::AttributeValue;
        let a = |name: &str| Attribute::new(1, name, AttributeValue::Flag(true));
        let kept = drop_reserved_extracted_attributes(vec![
            a("sys.tag.prod"),
            a("labels.team"),
            a("sys.x"),
            a("sys."),
            a("SYS.tag.prod"),
            a("labels.sys.tag.prod"),
            a("system.x"),
        ]);
        let names: Vec<&str> = kept.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "labels.team",
                "SYS.tag.prod",
                "labels.sys.tag.prod",
                "system.x"
            ]
        );
    }
}
