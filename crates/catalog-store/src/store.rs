//! The store: four `L0Engine`s and the folds over them.

use crate::datasets::{
    assert_forward_path_is_not_a_reverse_key, assert_forward_path_is_not_a_synthetic_key,
    assert_relation_endpoints_are_not_reverse_keys, AttributeDataset, AttributeOp, AttributeOpKind,
    EntityDataset, EntityOp, EntityOpKind, RelationDataset, RelationOp, RelationOpKind,
    TypeDataset, TypeOp,
};
use crate::fold_latest_by;
use catalog_model::{
    Attribute, CatalogError, CatalogRepository, Entity, EntityRef, Lifecycle, Relation,
    ResourceType, RevisionView,
};
use ehdb_l0::{Dataset, FlushPolicy, L0Config, L0Engine, LocalFsSubstrate};

// Moved to `catalog_model::repository` with the trait that returns them; re-exported at
// their old path so `catalog_store::store::Registered` and friends keep compiling.
pub use catalog_model::{PartCounts, Registered, Ticked};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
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
}

type Result<T> = std::result::Result<T, CatalogError>;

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
    fn check_v2_entity_write(&self, op: &EntityOp) -> Result<()> {
        if self.v2_writes || !op.is_v2() {
            return Ok(());
        }
        let what = match &op.op {
            EntityOpKind::Lifecycle { .. } => "a lifecycle op",
            EntityOpKind::Registered(e) if e.is_v2() => "`Entity.meta` on a registration",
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
        Self::check_version_immutable(entity, ops)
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
    /// TODO(PR 12, design §2.3 / §7 row 12): refuse `Restored` on a revision whose
    /// latest lifecycle op is `Yanked`. Not done in PR 11 (reader release), which
    /// keeps the v1 restore route's behaviour unchanged.
    pub fn restore(&mut self, path: &str, version: u32) -> Result<u64> {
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
    /// 2. `path` is not a synthetic key; `actor`, trimmed, is non-empty, at most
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
        let actor = actor.trim().to_string();
        let bad = |m: String| Err(CatalogError::InvalidIdentifier(m));
        if actor.is_empty() {
            return bad("a lifecycle op needs a non-empty actor".into());
        }
        if actor.len() > MAX_ACTOR_BYTES || actor.chars().any(char::is_control) {
            return bad(format!(
                "a lifecycle op actor must be at most {MAX_ACTOR_BYTES} bytes without \
                 control characters"
            ));
        }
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
    pub fn set_attribute(&mut self, path: &str, attr: Attribute) -> Result<u64> {
        assert_forward_path_is_not_a_reverse_key(path).map_err(CatalogError::InvalidIdentifier)?;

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
    fn set_attribute_unchecked(&mut self, path: &str, attr: Attribute) -> Result<u64> {
        assert_forward_path_is_not_a_reverse_key(path).map_err(CatalogError::InvalidIdentifier)?;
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
    pub fn unset_attribute(&mut self, path: &str, name: &str) -> Result<u64> {
        assert_forward_path_is_not_a_reverse_key(path).map_err(CatalogError::InvalidIdentifier)?;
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
        let attrs = catalog_extract::find_attributes(source, entity_id).unwrap_or_default();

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
    pub fn unset_localized_attribute(&mut self, path: &str, name: &str, lang: &str) -> Result<u64> {
        assert_forward_path_is_not_a_reverse_key(path).map_err(CatalogError::InvalidIdentifier)?;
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

        Ok(Ticked {
            sealed,
            merged,
            reclaimed,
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
}
