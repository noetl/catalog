//! **v2 read projections** (design/unified-catalog.md §2.2, §3.3, §4.3; roadmap PR 19).
//!
//! Read-only helpers the v2 read API needs and the store did not yet have:
//!
//! * [`CatalogStore::resolve_ref`] — one reference to one pin, with the PR 8
//!   resolver's §2.2 selection rules ([`select_version`]) over the same
//!   [`StoreCandidates`] adapter `record_lock` and the declared closure use.
//! * [`CatalogStore::live_revisions_with_digest`] — every unarchived revision whose
//!   canonical digest is a given one (the `blob` lookup), found through the digest
//!   index **and** a read-time scan of the whole c1 forward log
//!   ([`CatalogStore::digest_candidate_paths`]), so a legacy or raw-registered
//!   revision with no index row is never missed.
//! * [`CatalogStore::lock_by_digest`] — the validated lock document with a digest.
//! * [`CatalogStore::scan_digest_candidates`] / [`CatalogStore::resolve_ref_with`]
//!   — the forward-scan half of [`CatalogStore::digest_candidate_paths`] for many
//!   digests in **one** pass ([`DigestScan`]), so a `resolve/batch` of bare digests
//!   scans once, not once per reference.
//! * [`CatalogStore::live_paths_of_type`] / [`CatalogStore::live_paths_with_attribute`]
//!   — the v2 `search` filter sets, complete without trusting a secondary index: the
//!   type index / attribute reverse index **unioned with** a full scan of the c1 / c3
//!   log, membership decided by the forward rows.
//!
//! Every full scan goes through one private helper per log
//! (`scan_entity_log`, `scan_attribute_log`): every shard, from sequence 0, in
//! bounded `REPAIR_SCAN_BATCH` batches with `read_partition_after_limited` — the
//! enumeration the `tick()` index repair uses.
//!
//! # Cost (every public method here)
//!
//! | Method | Cost per call |
//! |---|---|
//! | `resolve_ref` | path refs: one path read; a bare digest: **O(c1 log)** (one scan) |
//! | `resolve_ref_with` | as `resolve_ref`; a digest the [`DigestScan`] covers: no scan |
//! | `live_revisions_with_digest` | **O(c1 log)** + one path read per candidate path |
//! | `digest_candidate_paths` | **O(c1 log)** + one index read |
//! | `scan_digest_candidates` | **O(c1 log)** once, for any number of digests |
//! | `lock_by_digest` | as `live_revisions_with_digest` |
//! | `live_paths_of_type` | **O(c1 log)** + one index read |
//! | `latest_live_type_of` | one path read |
//! | `live_paths_with_attribute` | **O(c3 log)** + one index read |
//!
//! "O(c1 log)" is ≈ O(recorded revisions) plus their archive, lifecycle and index
//! rows (~1,600 objects expected); peak memory is one part plus one batch plus what
//! the method keeps (matching paths; for `live_paths_of_type` one small entry per
//! revision). All run under the API mutex; the routes that reach them are behind the
//! v2 read token.
//!
//! **Nothing here writes.** No op, field, variant or index is added or appended, no
//! cache other than the existing in-memory scans is touched, and the v2 write gate
//! is irrelevant: these read whatever `CATALOG_V2_WRITES` says.

use std::collections::{BTreeMap, BTreeSet};

use catalog_model::deps::select_version;
use catalog_model::revision::digest_of;
use catalog_model::typed::resource_types::LOCK;
use catalog_model::{
    Candidate, CandidateSource, CatalogError, CatalogPath, CatalogRef, Digest, Lock, RevisionView,
    SelectError, VersionSelector,
};

use super::graph::StoreCandidates;
use super::{from_ehdb, CatalogStore, Result, REPAIR_SCAN_BATCH};
use crate::datasets::{AttributeOp, AttributeOpKind, EntityOp, EntityOpKind};

/// What [`CatalogStore::resolve_ref`] selected, or why the selection failed.
///
/// The outer `Result` of `resolve_ref` is a store failure (retryable); this inner
/// one is the **selection outcome**, kept typed so a caller (the v2 API) can map
/// each [`SelectError`] to a status without reading prose.
pub type RefResolution = std::result::Result<Candidate, SelectError>;

/// The forward-scan half of [`CatalogStore::digest_candidate_paths`] for a **set** of
/// digests, computed in one pass of the c1 log
/// ([`CatalogStore::scan_digest_candidates`]) and shared by every
/// [`CatalogStore::resolve_ref_with`] call that uses it.
///
/// It covers exactly the digests it was built for (each mapped to every path whose
/// c1 log holds a `Registered` op with that digest, possibly none). A digest it does
/// not cover is scanned afresh by `resolve_ref_with`, never treated as "no path".
/// It is a snapshot: built and used under one hold of the API mutex.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DigestScan {
    found: BTreeMap<Digest, BTreeSet<String>>,
}

impl DigestScan {
    /// The scanned paths for `digest`, or `None` when this scan does not cover it.
    pub fn paths(&self, digest: &Digest) -> Option<&BTreeSet<String>> {
        self.found.get(digest)
    }
}

/// One revision's ops, as [`CatalogStore::live_paths_of_type`] collects them for
/// [`RevisionView::fold`]: `(op_seq, op)` for every `Registered` / `Archived` /
/// `Restored` op, each `Registered` entity with its body and `meta` dropped (the fold
/// reads only its type and `archived_at` here; dropping them keeps one small entity
/// per registration in memory and skips any canonicalisation). Sorted by `op_seq`
/// before folding, so the fold sees log order whatever order shards are read in.
type RevisionOps = Vec<(u64, EntityOpKind)>;

/// The type of the highest revision that [`RevisionView::fold`] says is registered
/// and not archived — the revision [`CatalogStore::revisions`] would show as the
/// highest live one — lowercase.
fn latest_live_type(revisions: BTreeMap<u32, RevisionOps>) -> Option<String> {
    for (_, mut ops) in revisions.into_iter().rev() {
        ops.sort_by_key(|(seq, _)| *seq);
        if let Some(view) = RevisionView::fold(ops.iter().map(|(_, op)| op)) {
            if !view.archived {
                return Some(view.entity.resource_type.to_lowercase());
            }
        }
    }
    None
}

impl CatalogStore {
    /// **Resolve one reference to one revision** (§2.2; roadmap PR 19 `resolve`).
    ///
    /// The root-selection half of the PR 8 resolver, without walking the
    /// dependency closure (a reference that pins fine must not fail because a
    /// dependency of it does not resolve):
    ///
    /// * `path@selector`: the candidates of `path` (of `r.resource_type`, when set),
    ///   selected by [`select_version`]: `Latest` is the highest `Published`,
    ///   unarchived revision; `Range` the highest matching semver among
    ///   `Published`/`Deprecated` unarchived revisions (so `Draft` and `Yanked` are
    ///   never selected by either); `Revision`, `Semver`, `Tag` and `Digest` select
    ///   in every lifecycle state except legacy-archived.
    /// * a bare `sha256:…`: every path [`Self::digest_candidate_paths`] names (the
    ///   digest index **plus** a full c1 forward scan, so an unindexed legacy or
    ///   raw-registered revision counts), each selected by that digest; exactly one
    ///   hit resolves, none is
    ///   [`SelectError::NotFound`], more than one is
    ///   [`SelectError::AmbiguousDigest`] (§2.2: 409, never "pick one").
    /// * `#sha256:…` (`expect`): the selected revision's digest must equal it, else
    ///   [`SelectError::ExpectMismatch`]; resolution never falls back.
    ///
    /// A failed store read is the outer `Err` (never "nothing catalogued"); an
    /// inconsistent candidate set is [`SelectError::InvalidCandidate`]. A reference
    /// without a path whose selector is not a digest is not well-formed
    /// (`invalid identifier:`); [`CatalogRef::parse`] never produces one.
    ///
    /// ⚠ **Cost:** a bare digest is one full c1 scan per call (see the module
    /// table); resolving many, use [`Self::resolve_ref_with`] with one
    /// [`Self::scan_digest_candidates`].
    pub fn resolve_ref(&self, r: &CatalogRef) -> Result<RefResolution> {
        self.resolve_ref_in(r, None)
    }

    /// [`Self::resolve_ref`], with a bare digest's forward-scan candidates taken from
    /// `scan` when it covers the digest (else scanned afresh, exactly as
    /// `resolve_ref` does). The answer is the same as `resolve_ref`'s for the same
    /// store state; only the number of scans differs.
    pub fn resolve_ref_with(&self, r: &CatalogRef, scan: &DigestScan) -> Result<RefResolution> {
        self.resolve_ref_in(r, Some(scan))
    }

    fn resolve_ref_in(&self, r: &CatalogRef, scan: Option<&DigestScan>) -> Result<RefResolution> {
        // A bare digest's candidate paths are gathered up front: a failed read is
        // the outer `Err`, never "nothing catalogued".
        let digest_paths = match (&r.path, &r.selector) {
            (None, VersionSelector::Digest(d)) => Some(self.digest_resolve_paths(d, scan)?),
            _ => None,
        };
        let source = StoreCandidates::new(self);
        let picked = select_root(&source, r, digest_paths);
        if let Some(e) = source.take_error() {
            return Err(e);
        }
        let picked = match picked? {
            Ok(c) => c,
            Err(e) => return Ok(Err(e)),
        };
        if let Some(expected) = &r.expect {
            if picked.digest != *expected {
                return Ok(Err(SelectError::ExpectMismatch {
                    path: picked.path.clone(),
                    revision: picked.revision,
                    expected: expected.clone(),
                    actual: picked.digest.clone(),
                }));
            }
        }
        Ok(Ok(picked))
    }

    /// **Every unarchived revision whose canonical digest is `digest`**, at every
    /// path [`Self::digest_candidate_paths`] names (the `\u{1}digest` index, §3.1,
    /// **unioned with** a read-time scan of every recorded forward revision), sorted
    /// and deduplicated by `(path, revision)`.
    ///
    /// Each candidate path's revisions are re-read and compared ([`Self::revisions`]),
    /// so a stale index row never yields a revision that does not carry the digest.
    /// Lifecycle is **not** filtered (a yanked revision's content stays fetchable,
    /// like its pin, §2.2); legacy-archived revisions are left out (unresolvable by
    /// any selector, §2.2). A legacy or raw-registered revision with **no index row
    /// is listed** when its digest — the recorded `meta.canonical_digest`, else
    /// computed from its body — is `digest`; a revision with neither (no meta, and
    /// no body that canonicalises: `legacy-raw-only`) has no canonical digest.
    ///
    /// ⚠ "Carries the digest" is the **recorded** digest (`meta.canonical_digest` when
    /// present), which a raw gate-on `register` stores unverified. A caller that serves
    /// bodies must recompute each body's digest (the v2 `blob` route does, failing
    /// closed); [`Self::lock_by_digest`] re-digests too.
    ///
    /// ⚠ **Cost:** O(c1 forward log) per call — see [`Self::digest_candidate_paths`].
    pub fn live_revisions_with_digest(&self, digest: &Digest) -> Result<Vec<RevisionView>> {
        let mut out = Vec::new();
        // Paths are a sorted set and `revisions` is sorted by revision, so the
        // output is sorted and every `(path, revision)` appears once.
        for path in self.digest_candidate_paths(digest)? {
            for view in self.revisions(&path)? {
                if !view.archived && view.canonical_digest.as_ref() == Some(digest) {
                    out.push(view);
                }
            }
        }
        Ok(out)
    }

    /// **Every path that may hold a revision with canonical digest `digest`**,
    /// sorted and deduplicated: the paths the `\u{1}digest` index names
    /// ([`Self::paths_with_digest`]) **unioned with** every path whose c1 log holds
    /// a `Registered` op whose digest is `digest` ([`digest_of`]: the recorded
    /// `meta.canonical_digest` when present, else computed from the body, exactly
    /// as [`Self::revisions`] computes it; no meta and no canonical body → skipped).
    ///
    /// A superset by design: the caller re-folds each path ([`Self::revisions`]) and
    /// applies archive and the digest itself, so a stale index row or a superseded
    /// op never yields a revision.
    ///
    /// # Completeness
    ///
    /// The scan reads the **raw c1 log**, every shard, from sequence 0, with
    /// `read_partition_after_limited` — the enumeration the `tick()` index repair
    /// uses — not the type index (a crash before a type-index row hides a path
    /// there) and not the digest index (written by `publish` / `import` / repair,
    /// never by a v1 `register` or a raw meta-carrying `register`). Every revision
    /// [`Self::revisions`] can fold has a `Registered` op in that log, and the fold's
    /// digest is that op's [`digest_of`], so no recorded revision is missed.
    ///
    /// # Cost
    ///
    /// **O(c1 forward log) per call** (≈ O(recorded revisions) plus their archive,
    /// lifecycle and index rows; ~1,600 objects expected), drained per shard in
    /// batches of `REPAIR_SCAN_BATCH` keeping only matching paths, so peak memory
    /// is one part plus one batch. A body is canonicalised (a YAML/JSON parse) only
    /// for a `Registered` op without `meta`. Nothing is cached, persisted or
    /// appended; it runs under the API mutex. The routes that reach it (v2 `blob`
    /// and a bare-digest `resolve`) are behind the v2 read token. A
    /// `resolve/batch` shares **one** scan for all its bare digests
    /// ([`Self::scan_digest_candidates`], [`Self::resolve_ref_with`]).
    pub fn digest_candidate_paths(&self, digest: &Digest) -> Result<Vec<String>> {
        self.digest_candidate_paths_in(digest, None)
    }

    /// [`Self::digest_candidate_paths`], the scan half taken from `scan` when it
    /// covers `digest`.
    fn digest_candidate_paths_in(
        &self,
        digest: &Digest,
        scan: Option<&DigestScan>,
    ) -> Result<Vec<String>> {
        let mut paths: BTreeSet<String> = self
            .paths_with_digest(digest)?
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        match scan.and_then(|s| s.paths(digest)) {
            Some(scanned) => paths.extend(scanned.iter().cloned()),
            None => {
                let mut fresh = self.scan_digest_candidates([digest])?;
                paths.extend(fresh.found.remove(digest).unwrap_or_default());
            }
        }
        Ok(paths.into_iter().collect())
    }

    /// **The scan half of [`Self::digest_candidate_paths`] for every digest in
    /// `digests`, in one pass of the c1 log**: each digest → every path whose c1 log
    /// holds a `Registered` op whose [`digest_of`] is that digest (the recorded
    /// `meta.canonical_digest`, else computed from the body; no meta and no
    /// canonical body → skipped). See [`Self::digest_candidate_paths`]
    /// "Completeness" for why this enumeration misses no recorded revision.
    ///
    /// ⚠ **Cost:** one O(c1 log) pass whatever the number of digests (none → no
    /// scan at all). Nothing is cached, persisted or appended.
    pub fn scan_digest_candidates<'a, I>(&self, digests: I) -> Result<DigestScan>
    where
        I: IntoIterator<Item = &'a Digest>,
    {
        let mut found: BTreeMap<Digest, BTreeSet<String>> = digests
            .into_iter()
            .map(|d| (d.clone(), BTreeSet::new()))
            .collect();
        if found.is_empty() {
            return Ok(DigestScan { found });
        }
        self.scan_entity_log(|op| match &op.op {
            EntityOpKind::Registered(e) => {
                if let Some(d) = digest_of(e).0 {
                    if let Some(paths) = found.get_mut(&d) {
                        paths.insert(op.path);
                    }
                }
            }
            // Archive, restore and lifecycle are applied by the per-path fold the
            // caller runs; index rows are not revisions.
            EntityOpKind::Archived { .. }
            | EntityOpKind::Restored
            | EntityOpKind::Lifecycle { .. }
            | EntityOpKind::TypeIndex { .. } => {}
        })?;
        Ok(DigestScan { found })
    }

    /// **Every op of the c1 forward log**, handed to `visit` one at a time: every
    /// shard, from sequence 0, drained in bounded `REPAIR_SCAN_BATCH` batches with
    /// `read_partition_after_limited` (the `tick()` repair's enumeration), so peak
    /// memory is one part plus one batch plus what `visit` keeps. Read-only.
    fn scan_entity_log(&self, mut visit: impl FnMut(EntityOp)) -> Result<()> {
        for shard in 0..self.shard_count {
            let mut cursor = 0;
            loop {
                let batch = self
                    .entities
                    .read_partition_after_limited(shard, cursor, REPAIR_SCAN_BATCH)
                    .map_err(from_ehdb)?;
                let full = batch.len() >= REPAIR_SCAN_BATCH;
                for op in batch {
                    cursor = cursor.max(op.op_seq);
                    visit(op);
                }
                if !full {
                    break;
                }
            }
        }
        Ok(())
    }

    /// **Every op of the c3 attribute log** (forward and reverse rows), handed to
    /// `visit` one at a time, enumerated exactly as [`Self::scan_entity_log`] does.
    /// Read-only; the in-memory tag scan (`TagScan`) is neither read nor advanced.
    fn scan_attribute_log(&self, mut visit: impl FnMut(AttributeOp)) -> Result<()> {
        for shard in 0..self.shard_count {
            let mut cursor = 0;
            loop {
                let batch = self
                    .attributes
                    .read_partition_after_limited(shard, cursor, REPAIR_SCAN_BATCH)
                    .map_err(from_ehdb)?;
                let full = batch.len() >= REPAIR_SCAN_BATCH;
                for op in batch {
                    cursor = cursor.max(op.op_seq);
                    visit(op);
                }
                if !full {
                    break;
                }
            }
        }
        Ok(())
    }

    /// **Every path whose latest live revision is of type `resource_type`**
    /// (ASCII-case-insensitive: compared lowercase, as the type index keys it) — the
    /// v2 `search?type=` set, complete without trusting the type index.
    ///
    /// The type index ([`Self::resources_of_type`]) is written **after** the forward
    /// row, so a crash between the two leaves a live path with no type row, and a
    /// v1 registration replay does not re-write it. So: the index's paths **unioned
    /// with** a full c1 scan (`scan_entity_log`) that collects, per path and
    /// revision, its `Registered` / `Archived` / `Restored` ops and folds them in
    /// `op_seq` order with [`RevisionView::fold`] itself — the fold
    /// [`Self::revisions`] runs — so archive state is exactly the v2 view's: a
    /// registration whose entity carries its own `archived_at` is archived, and a
    /// **later** registration resets the archive state to its own `archived_at`
    /// (lifecycle is ignored: it never archives). A path matches when its highest
    /// unarchived revision is of the type, so a path with no type row is found and a
    /// stale row (all revisions archived since, or a later revision of another type)
    /// is not. An index path the scan never saw (impossible for a recorded
    /// registration) is confirmed by [`Self::revisions`], the same fold.
    ///
    /// Sorted. ⚠ **Cost:** O(c1 log) + one index read; memory one small entry per
    /// recorded registration/archive/restore op (bodies and `meta` dropped).
    pub fn live_paths_of_type(&self, resource_type: &str) -> Result<Vec<String>> {
        let want = resource_type.to_lowercase();
        let mut fold: BTreeMap<String, BTreeMap<u32, RevisionOps>> = BTreeMap::new();
        self.scan_entity_log(|op| {
            let kept = match op.op {
                EntityOpKind::Registered(mut e) => {
                    e.content = None;
                    e.meta = None;
                    EntityOpKind::Registered(e)
                }
                kind @ (EntityOpKind::Archived { .. } | EntityOpKind::Restored) => kind,
                // Lifecycle never archives or restores (an independent axis); index
                // rows are not revisions.
                EntityOpKind::Lifecycle { .. } | EntityOpKind::TypeIndex { .. } => return,
            };
            fold.entry(op.path)
                .or_default()
                .entry(op.version)
                .or_default()
                .push((op.op_seq, kept));
        })?;
        let seen: BTreeSet<String> = fold.keys().cloned().collect();
        let mut out: BTreeSet<String> = fold
            .into_iter()
            .filter_map(|(p, revs)| {
                (latest_live_type(revs).as_deref() == Some(want.as_str())).then_some(p)
            })
            .collect();
        for p in self.resources_of_type(&want)? {
            if seen.contains(&p) {
                continue;
            }
            if self.latest_live_type_of(&p)?.as_deref() == Some(want.as_str()) {
                out.insert(p);
            }
        }
        Ok(out.into_iter().collect())
    }

    /// **The live type of `path`**: the lowercase type of its highest unarchived
    /// revision per [`Self::revisions`] (the [`RevisionView::fold`] view), or `None`
    /// when it has no live revision (unknown path, or every revision archived).
    ///
    /// This is the type [`Self::live_paths_of_type`] matches on, so the v2 search
    /// reports the same type for an `attr=`/`tag=` match as `type=` would find it
    /// under. Unlike v1 [`Self::latest`] it honours a registration's own
    /// `archived_at` and a later re-registration resetting the archive state.
    ///
    /// ⚠ **Cost:** one path read ([`Self::revisions`]).
    pub fn latest_live_type_of(&self, path: &str) -> Result<Option<String>> {
        Ok(self
            .revisions(path)?
            .into_iter()
            .rev()
            .find(|v| !v.archived)
            .map(|v| v.entity.resource_type.to_lowercase()))
    }

    /// **Every path carrying a live value of attribute `name`** (any language) — the
    /// v2 `search?attr=` set, complete without trusting the reverse index.
    ///
    /// The reverse row is written **after** the forward row, so a crash between the
    /// two leaves a path carrying the attribute with no reverse row. So: the reverse
    /// index's paths ([`Self::resources_with_attribute`]) **unioned with** a full c3
    /// scan (`scan_attribute_log`) that folds the forward `Set`/`Unset` rows
    /// named `name` per `(path, lang)`, latest `op_seq` wins — the fold
    /// [`Self::attributes_all_langs`] runs. A path matches when some language (or the
    /// neutral value) is live. A reverse-index path the scan saw no forward row of is
    /// confirmed by [`Self::attributes_all_langs`]; one the forward fold says is
    /// unset (a crash between a forward `Unset` and its reverse tombstone) is not a
    /// match: the forward rows decide.
    ///
    /// The fold is the same as `attributes_all_langs`' (audited, Codex round 5): the
    /// same `(name, lang)` key (`AttributeOpKind::fold_key`), reverse rows dropped,
    /// and the latest forward op wins (`op_seq` order, which is log order). An
    /// attribute op has no archive state of its own, so nothing else can differ.
    ///
    /// Sorted. ⚠ **Cost:** O(c3 log) + one index read; memory one entry per
    /// `(path, lang)` carrying `name`.
    pub fn live_paths_with_attribute(&self, name: &str) -> Result<Vec<String>> {
        let mut fold: BTreeMap<(String, Option<String>), (u64, bool)> = BTreeMap::new();
        self.scan_attribute_log(|op| {
            let live = match &op.op {
                AttributeOpKind::Set(_) => true,
                AttributeOpKind::Unset { .. } => false,
                AttributeOpKind::Reverse { .. } => return,
            };
            if op.op.name() != name {
                return;
            }
            let lang = op.op.lang().map(str::to_string);
            let slot = fold.entry((op.path, lang)).or_insert((op.op_seq, live));
            if op.op_seq >= slot.0 {
                *slot = (op.op_seq, live);
            }
        })?;
        let seen: BTreeSet<&str> = fold.keys().map(|(p, _)| p.as_str()).collect();
        let mut out: BTreeSet<String> = fold
            .iter()
            .filter(|(_, (_, live))| *live)
            .map(|((p, _), _)| p.clone())
            .collect();
        for p in self.resources_with_attribute(name)? {
            if !seen.contains(p.as_str())
                && self
                    .attributes_all_langs(&p)?
                    .keys()
                    .any(|(n, _)| n == name)
            {
                out.insert(p);
            }
        }
        Ok(out.into_iter().collect())
    }

    /// The validated candidate paths of a bare-digest `resolve`
    /// ([`Self::digest_candidate_paths`]).
    ///
    /// An invalid path the **digest index** reports fails the whole call (as the
    /// PR 8 resolver's `paths_with_digest` adapter does), never skipped, so a bare
    /// digest can never resolve elsewhere instead. A scan-only path that is not a
    /// valid [`CatalogPath`] (a legacy v1 path) also fails the call when it holds an
    /// **unarchived** revision with the digest — that hit cannot be represented, and
    /// skipping it could make an ambiguous digest look unique; otherwise it is not a
    /// candidate and is skipped.
    fn digest_resolve_paths(
        &self,
        digest: &Digest,
        scan: Option<&DigestScan>,
    ) -> Result<Vec<CatalogPath>> {
        let indexed: BTreeSet<String> = self
            .paths_with_digest(digest)?
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        let mut out = Vec::new();
        for p in self.digest_candidate_paths_in(digest, scan)? {
            match CatalogPath::new(p.clone()) {
                Ok(cp) => out.push(cp),
                Err(e) => {
                    let hit = indexed.contains(&p)
                        || self
                            .revisions(&p)?
                            .iter()
                            .any(|v| !v.archived && v.canonical_digest.as_ref() == Some(digest));
                    if hit {
                        return Err(CatalogError::InvalidState(format!(
                            "a revision with {digest} is recorded at an invalid path {p:?}: {e}"
                        )));
                    }
                }
            }
        }
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// **The lock document with digest `digest`** (§2.6, §4.3 `locks`), or `None`.
    ///
    /// Only an unarchived revision of resource type `lock` counts, and its content
    /// must decode with [`Lock::from_canonical_json`] (which validates every lock
    /// invariant) **and** re-digest to `digest`; anything else is skipped, so a
    /// revision of another type with the same canonical digest is never served as a
    /// lock. A lock's content is its canonical JSON, so every matching revision
    /// holds the same bytes and the first is returned.
    pub fn lock_by_digest(&self, digest: &Digest) -> Result<Option<Lock>> {
        for view in self.live_revisions_with_digest(digest)? {
            if view.entity.resource_type.to_lowercase() != LOCK {
                continue;
            }
            let Some(content) = view.entity.content.as_deref() else {
                continue;
            };
            let Ok(lock) = Lock::from_canonical_json(content) else {
                continue;
            };
            if lock.digest().ok().as_ref() == Some(digest) {
                return Ok(Some(lock));
            }
        }
        Ok(None)
    }
}

/// The root selection of [`CatalogStore::resolve_ref`] (before `expect`). Store
/// failures are captured by `source` and surfaced by the caller.
///
/// `digest_paths` is the bare-digest candidate set
/// ([`CatalogStore::digest_resolve_paths`]), `Some` exactly for a bare digest.
fn select_root(
    source: &StoreCandidates<'_>,
    r: &CatalogRef,
    digest_paths: Option<Vec<CatalogPath>>,
) -> Result<RefResolution> {
    match (&r.path, &r.selector) {
        (Some(path), selector) => {
            let cands = candidates(source, r, path);
            Ok(select_version(&cands, path, selector).cloned())
        }
        (None, VersionSelector::Digest(d)) => {
            let paths = digest_paths.unwrap_or_default();
            let selector = VersionSelector::Digest(d.clone());
            let mut hits: Vec<Candidate> = Vec::new();
            for path in &paths {
                let cands = candidates(source, r, path);
                match select_version(&cands, path, &selector) {
                    Ok(c) => hits.push(c.clone()),
                    // This path holds no unarchived revision with the digest (or a
                    // stale index row): not a hit.
                    Err(SelectError::NotFound { .. } | SelectError::NoMatch { .. }) => {}
                    // An inconsistent path refuses the whole resolution, so it can
                    // never make an ambiguous digest look unique.
                    Err(e) => return Ok(Err(e)),
                }
            }
            Ok(match hits.len() {
                0 => Err(SelectError::NotFound {
                    target: d.to_string(),
                }),
                1 => Ok(hits.remove(0)),
                _ => Err(SelectError::AmbiguousDigest {
                    digest: d.clone(),
                    paths: hits.into_iter().map(|c| c.path).collect(),
                }),
            })
        }
        (None, selector) => Err(CatalogError::InvalidIdentifier(format!(
            "resolve: a reference without a path must be a digest, not a {} selector",
            selector.kind()
        ))),
    }
}

/// `path`'s candidates, only those of the reference's resource type when it names one
/// (a parsed reference never does; the type has no textual syntax, §2.2).
fn candidates(src: &StoreCandidates<'_>, r: &CatalogRef, path: &CatalogPath) -> Vec<Candidate> {
    let mut cands = src.revisions(path);
    if let Some(t) = &r.resource_type {
        cands.retain(|c| c.resource_type == *t);
    }
    cands
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreConfig;
    use catalog_model::{Attribute, AttributeValue, Entity};

    fn open(dir: &std::path::Path) -> CatalogStore {
        CatalogStore::open(&StoreConfig::new(dir).with_v2_writes(false)).expect("open")
    }

    fn entity(ty: &str, path: &str, version: u32, body: &str) -> Entity {
        Entity {
            resource_type: ty.into(),
            path: path.into(),
            version,
            entity_id: version.into(),
            content: Some(body.into()),
            content_sha256: Digest::sha256(body.as_bytes()).hex().to_string(),
            archived_at: None,
            meta: None,
        }
    }

    fn op(path: &str, version: u32, op: EntityOpKind) -> EntityOp {
        EntityOp {
            op_seq: 0,
            path: path.into(),
            version,
            op,
            actor: None,
        }
    }

    /// A crash after a registration's forward row, before its type-index row: only
    /// the forward op is appended (what `register` writes first).
    fn register_forward_only(s: &mut CatalogStore, e: Entity) {
        let (path, version) = (e.path.clone(), e.version);
        let registered = EntityOpKind::Registered(Box::new(e));
        raw(s, op(&path, version, registered));
    }

    fn raw(s: &mut CatalogStore, op: EntityOp) {
        s.append_entity(op).expect("raw c1 op");
    }

    fn raw_attr(s: &mut CatalogStore, path: &str, op: AttributeOpKind) {
        let op = AttributeOp {
            op_seq: 0,
            path: path.into(),
            op,
            actor: None,
        };
        s.append_attribute(op).expect("raw c3 op");
    }

    fn of_type(s: &CatalogStore, t: &str) -> Vec<String> {
        s.live_paths_of_type(t).expect("type scan")
    }

    fn with_attr(s: &CatalogStore, name: &str) -> Vec<String> {
        s.live_paths_with_attribute(name).expect("attr scan")
    }

    fn indexed_of_type(s: &CatalogStore, t: &str) -> Vec<String> {
        s.resources_of_type(t).expect("type index")
    }

    fn indexed_with_attr(s: &CatalogStore, name: &str) -> Vec<String> {
        s.resources_with_attribute(name).expect("reverse index")
    }

    fn has(paths: &[String], path: &str) -> bool {
        paths.iter().any(|p| p == path)
    }

    /// Codex round-4 P1: `search?type=` must not depend on the type index alone.
    #[test]
    fn a_path_missing_its_type_index_row_is_still_found_by_type() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = open(dir.path());
        register_forward_only(&mut s, entity("widget", "ns/w", 1, "w: 1\n"));
        let indexed = entity("widget", "ns/indexed", 1, "w: 2\n");
        s.register(indexed).expect("register");
        assert_eq!(indexed_of_type(&s, "widget"), ["ns/indexed"]);
        for t in ["widget", "Widget"] {
            assert_eq!(of_type(&s, t), ["ns/indexed", "ns/w"], "{t}");
        }
        assert!(of_type(&s, "playbook").is_empty());

        // A stale live row: the only revision archived by a raw op that never
        // refreshed the type index. The index still lists it; the forward log decides.
        let stale = entity("widget", "ns/stale", 1, "w: 3\n");
        s.register(stale).expect("register");
        raw(&mut s, op("ns/stale", 1, EntityOpKind::Archived { at: 1 }));
        assert!(has(&indexed_of_type(&s, "widget"), "ns/stale"));
        assert_eq!(of_type(&s, "widget"), ["ns/indexed", "ns/w"]);
        // Restored (raw again): live, and found.
        raw(&mut s, op("ns/stale", 1, EntityOpKind::Restored));
        let all = ["ns/indexed", "ns/stale", "ns/w"];
        assert_eq!(of_type(&s, "widget"), all);
        // Archiving the newest revision falls back to the older live one.
        register_forward_only(&mut s, entity("widget", "ns/w", 2, "w: 4\n"));
        s.archive("ns/w", 2, 2).expect("archive r2");
        assert!(has(&of_type(&s, "widget"), "ns/w"));
        s.archive("ns/w", 1, 3).expect("archive r1");
        assert!(!has(&of_type(&s, "widget"), "ns/w"));
    }

    /// Codex round-5 P1: the type scan folds archive state exactly as
    /// `RevisionView::fold` does — a registration's own `archived_at` counts, and a
    /// later registration resets an earlier archive.
    #[test]
    fn the_type_scan_folds_archive_state_like_revision_view() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = open(dir.path());
        let archived = |path: &str, version: u32, body: &str| {
            let mut e = entity("widget", path, version, body);
            e.archived_at = Some(7);
            e
        };
        let live_in_v2 = |s: &CatalogStore, path: &str| {
            s.revisions(path)
                .expect("revisions")
                .iter()
                .rev()
                .find(|v| !v.archived)
                .map(|v| v.entity.resource_type.clone())
        };

        // 1. Registered carrying its own `archived_at`: archived, so not found —
        //    neither by the scan (forward row only) nor via a stale index row.
        register_forward_only(&mut s, archived("ns/born_archived", 1, "a: 1\n"));
        s.register(archived("ns/indexed_archived", 1, "a: 2\n"))
            .expect("register");
        assert_eq!(live_in_v2(&s, "ns/born_archived"), None);
        assert_eq!(live_in_v2(&s, "ns/indexed_archived"), None);
        let found = of_type(&s, "widget");
        assert!(!has(&found, "ns/born_archived"), "{found:?}");
        assert!(!has(&found, "ns/indexed_archived"), "{found:?}");

        // 2. An archived revision re-registered later (unarchived entity): the later
        //    registration resets the archive state, so it is live and found.
        let path = "ns/reregistered";
        register_forward_only(&mut s, entity("widget", path, 1, "a: 3\n"));
        raw(&mut s, op(path, 1, EntityOpKind::Archived { at: 1 }));
        assert!(!has(&of_type(&s, "widget"), path));
        register_forward_only(&mut s, entity("widget", path, 1, "a: 3\n"));
        assert_eq!(live_in_v2(&s, path).as_deref(), Some("widget"));
        assert!(has(&of_type(&s, "widget"), path));

        // 3. The reverse: a live revision re-registered with its own `archived_at`
        //    is archived again, and a restore after that brings it back.
        let path = "ns/rearchived";
        register_forward_only(&mut s, entity("widget", path, 1, "a: 4\n"));
        assert!(has(&of_type(&s, "widget"), path));
        register_forward_only(&mut s, archived(path, 1, "a: 4\n"));
        assert_eq!(live_in_v2(&s, path), None);
        assert!(!has(&of_type(&s, "widget"), path));
        raw(&mut s, op(path, 1, EntityOpKind::Restored));
        assert!(has(&of_type(&s, "widget"), path));
    }

    /// Codex round-6 P2: `latest_live_type_of` (the type v2 `search` reports for an
    /// `attr=`/`tag=` match) agrees with `live_paths_of_type`, where v1 `latest` does
    /// not: a registration's own `archived_at` archives it, and a later re-registration
    /// of an archived revision makes it live again.
    #[test]
    fn the_live_type_of_a_path_matches_the_type_scan_not_v1_latest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = open(dir.path());
        let live_type =
            |s: &CatalogStore, path: &str| s.latest_live_type_of(path).expect("live type");
        let v1_latest = |s: &CatalogStore, path: &str| s.latest(path).expect("latest");

        // Only revision registered already archived: no live type; v1 names one.
        let mut born = entity("Widget", "ns/born_archived", 1, "b: 1\n");
        born.archived_at = Some(7);
        s.register(born).expect("register");
        assert_eq!(live_type(&s, "ns/born_archived"), None);
        assert!(v1_latest(&s, "ns/born_archived").is_some());
        assert!(!has(&of_type(&s, "widget"), "ns/born_archived"));

        // Archived, then re-registered live: live again (lowercased); v1 says none.
        let path = "ns/reregistered";
        register_forward_only(&mut s, entity("Widget", path, 1, "b: 2\n"));
        raw(&mut s, op(path, 1, EntityOpKind::Archived { at: 1 }));
        assert_eq!(live_type(&s, path), None);
        register_forward_only(&mut s, entity("Widget", path, 1, "b: 2\n"));
        assert_eq!(live_type(&s, path).as_deref(), Some("widget"));
        assert!(v1_latest(&s, path).is_none());
        assert!(has(&of_type(&s, "widget"), path));

        // Unknown path: none.
        assert_eq!(live_type(&s, "ns/unknown"), None);
    }

    /// Codex round-4 P1: `search?attr=` must not depend on the reverse index alone.
    #[test]
    fn a_path_missing_its_attribute_reverse_row_is_still_found_by_attr() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = open(dir.path());
        let team = || AttributeValue::Text("core".into());
        let neutral = |name: &str| Attribute::new(0, name, team());
        // Forward rows only: the crash between `set_attribute`'s two appends.
        let set = AttributeOpKind::Set(Box::new(neutral("labels.team")));
        raw_attr(&mut s, "ns/forward", set);
        let de = Attribute::localized(0, "labels.team", team(), "de");
        raw_attr(&mut s, "ns/localized", AttributeOpKind::Set(Box::new(de)));
        // Complete writes.
        for path in ["ns/both", "ns/gone"] {
            s.set_attribute(path, neutral("labels.team")).expect("set");
        }
        s.unset_attribute("ns/gone", "labels.team").expect("unset");
        let owner = neutral("labels.owner");
        s.set_attribute("ns/other", owner).expect("set");
        assert_eq!(indexed_with_attr(&s, "labels.team"), ["ns/both"]);
        let found = ["ns/both", "ns/forward", "ns/localized"];
        assert_eq!(with_attr(&s, "labels.team"), found);
        // A crash between a forward `Unset` and its reverse tombstone: the reverse
        // row still says live, the forward rows decide.
        let unset = AttributeOpKind::Unset {
            name: "labels.team".into(),
            lang: None,
        };
        raw_attr(&mut s, "ns/both", unset);
        assert!(has(&indexed_with_attr(&s, "labels.team"), "ns/both"));
        let found = ["ns/forward", "ns/localized"];
        assert_eq!(with_attr(&s, "labels.team"), found);
    }

    fn digest_at(s: &CatalogStore, path: &str) -> Digest {
        let view = s.revision(path, 1).expect("read").expect("registered");
        view.canonical_digest.expect("a digest")
    }

    /// Claude round-4 P3: one scan serves every bare digest of a batch, with the same
    /// answers as a per-reference scan.
    #[test]
    fn one_digest_scan_answers_like_one_scan_per_reference() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = open(dir.path());
        let bodies = [("ns/a", "a: 1\n"), ("ns/b", "b: 1\n"), ("ns/c", "b: 1\n")];
        for (path, body) in bodies {
            let e = entity("playbook", path, 1, body);
            s.register(e).expect("register");
        }
        let a = digest_at(&s, "ns/a");
        let b = digest_at(&s, "ns/b");
        let none = Digest::sha256(b"nothing has this digest");
        let uncovered = Digest::sha256(b"not in the scan");
        let scan = s.scan_digest_candidates([&a, &b, &none]);
        let scan = scan.expect("scan");
        let count = |d: &Digest| scan.paths(d).map(BTreeSet::len);
        assert_eq!(count(&a), Some(1));
        assert_eq!(count(&b), Some(2));
        assert_eq!(count(&none), Some(0));
        assert_eq!(count(&uncovered), None);
        let empty: [&Digest; 0] = [];
        let nothing = s.scan_digest_candidates(empty).expect("scan");
        assert_eq!(nothing, DigestScan::default());
        for d in [&a, &b, &none, &uncovered] {
            let r = CatalogRef::parse(&d.to_string()).expect("bare digest");
            let shared = s.resolve_ref_with(&r, &scan).expect("read");
            let own = s.resolve_ref(&r).expect("read");
            assert_eq!(shared, own, "{d}");
        }
        let r = CatalogRef::parse(&a.to_string()).expect("ref");
        let picked = s.resolve_ref_with(&r, &scan).expect("read");
        assert_eq!(picked.expect("unique").path.as_str(), "ns/a");
        let r = CatalogRef::parse(&b.to_string()).expect("ref");
        let ambiguous = s.resolve_ref_with(&r, &scan).expect("read");
        assert!(matches!(
            ambiguous,
            Err(SelectError::AmbiguousDigest { .. })
        ));
    }
}
