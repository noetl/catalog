//! **Dependency graph queries and lock recording** (design/unified-catalog.md §2.6,
//! §3.2 `catalog.lock.recorded`, §3.3, §3.4; roadmap PR 14).
//!
//! * [`CatalogStore::record_lock`] resolves a root reference with the PR 8 resolver
//!   over the store ([`StoreCandidates`], the `CandidateSource` adapter), records the
//!   lock entity through the PR 12 publish rows and writes one `Provenance::Resolved`
//!   `depends_on` edge per (lock entry, `required_by` path).
//! * [`CatalogStore::closure`] / [`CatalogStore::rdeps`] are the deterministic,
//!   capped graph reads (no gate).
//!
//! **No new persisted variant or field.** Everything written is an existing shape
//! that release N (v1.7.0) reads: a c1 `Registered` lock entity with `meta`, its
//! type-index and `\u{1}digest` rows (exactly [`CatalogStore::publish_rows`]), and
//! c2 `Asserted(Relation { kind: DependsOn(spec), discovered_by: Resolved { at, lock } })`
//! and `ReverseEdge` rows ([`CatalogStore::resolved_edge_rows`]), every one with the
//! envelope `actor`.
//!
//! # The per-revision fold (D3)
//!
//! [`catalog_model::ops::RelationOp::edge_key`] omits the **source** revision, so the
//! v1 [`CatalogStore::relations_from`] fold collapses `a/b@1 → c/d` and `a/b@2 → c/d`
//! into one edge. The graph reads use a private read-side fold over the raw c2 ops
//! of the source path keyed `(from revision, to_path, to_version, kind, resolved?)`
//! ([`fold_revision_edges`]); nothing persisted changes and the v1 reads are
//! untouched. Rules:
//!
//! * **One declaration per (revision, target, kind)**: a later `Asserted` row with
//!   the same key replaces the earlier one (its `DependencySpec` included).
//! * A declared edge and a `Resolved` edge never collapse into each other (the
//!   `resolved?` component), even when a declaration was stored pinned.
//! * A `Retracted` row carries no source revision, so it removes the edge with its
//!   `(to_path, to_version, kind)` from **every** revision of the source, exactly as
//!   the v1 fold does.
//! * An `Asserted` row whose source is unpinned (`from_entity.version == None`)
//!   belongs to no revision and is ignored by the graph reads (ASSUMPTION;
//!   extraction and every v2 writer pin the source).
//! * **Trust (ASSUMPTION):** a `Resolved` edge counts only when its row carries the
//!   envelope `actor` (only `record_lock` writes one; an actor-less `Resolved` row
//!   could come from a generic gated `assert_relation`, so it is dropped from the
//!   fold input and can neither add nor supersede an edge). Declared `depends_on`
//!   and `invokes` edges count with or without an actor: they are written by the
//!   generic, gate-restricted (since PR 6) `assert_relation` and by extraction.
//! * **Declarations only:** a `depends_on` row with `Provenance::Observed`
//!   (execution evidence, §2.3) is dropped from the fold input, so it never becomes
//!   a declaration, never supersedes a `Declared`/`Extracted` one, and is never
//!   walked, resolved into a lock or counted as a dependent. The fold therefore
//!   keeps `Declared`/`Extracted` `depends_on` rows (the declaration view) and
//!   trusted `Resolved` ones (the resolved-edge view, kept apart by the
//!   `resolved?` key component). `invokes` rows are kept whatever their
//!   provenance (an `invokes` carries no `DependencySpec`; an observed call is a
//!   real call).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::rc::Rc;
use std::sync::MutexGuard;

use catalog_model::deps::{lock_path, select_constraint};
use catalog_model::graph::{MAX_GRAPH_DEPTH, MAX_GRAPH_NODES};
use catalog_model::lifecycle::MEDIA_TYPE_LOCK;
use catalog_model::typed::resource_types::LOCK;
use catalog_model::{
    canonical_digest, Candidate, CandidateSource, CatalogError, CatalogPath, CatalogRef,
    Constraint, DeclaredDep, DepTarget, DependencyClosure, DependencySpec, Digest, EntityRef,
    GraphEdge, GraphMode, GraphNode, GraphNodeId, GraphUnresolved, GraphUnresolvedReason, Lock,
    LockRecorded, LockVersion, Pinned, Provenance, PublishRequest, Relation, RelationKind,
    ResolveError, ResolveLimits, Resolver, ReverseDependencies, Revision, SelectError, SourceRef,
    UnresolvedDep, UnresolvedReason, VersionMeta,
};

use super::{
    from_ehdb, v2_write_refused, validate_actor, CatalogStore, PointerTypes, Result,
    REPAIR_SCAN_BATCH,
};
use crate::datasets::{edge_to_key, RelationOp, RelationOpKind};

use catalog_model::DepRole;

const DEPENDS_ON: &str = "depends_on";
const INVOKES: &str = "invokes";

/// One confirmed dependent: `(from path, from revision, its resource type, the edge)`.
/// The source revision is always registered, so its resource type is known.
type Dependent = (String, u32, String, Relation);

/// [`PathSnapshot::path_decls`]' key: `(declaring revision, target path, effective
/// constraint)`.
type DeclKey = (u32, String, Constraint);

// ---------------------------------------------------------------------------
// The per-revision fold (D3)
// ---------------------------------------------------------------------------

/// One edge of one source revision, as the per-revision fold keeps it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct RevisionEdge {
    pub(super) rel: Relation,
    pub(super) actor: Option<String>,
}

impl RevisionEdge {
    fn is_resolved(&self) -> bool {
        matches!(self.rel.discovered_by, Provenance::Resolved { .. })
    }
}

/// `(from revision, to_path, to_version, kind label, resolved?)`.
type RevisionEdgeKey = (u32, String, Option<u32>, String, bool);

/// **The D3 fold** over the forward c2 ops of `from_path`, in log order (module
/// docs): live edges grouped by source revision, each revision's edges in key order.
pub(super) fn fold_revision_edges(
    from_path: &str,
    ops: Vec<RelationOp>,
) -> BTreeMap<u32, Vec<RevisionEdge>> {
    let mut live: BTreeMap<RevisionEdgeKey, RevisionEdge> = BTreeMap::new();
    for op in ops {
        match op.op {
            RelationOpKind::Asserted(r) => {
                if op.from_path != from_path || r.from_entity.path != from_path {
                    continue;
                }
                let Some(version) = r.from_entity.version else {
                    continue;
                };
                let resolved = matches!(r.discovered_by, Provenance::Resolved { .. });
                if resolved && op.actor.is_none() {
                    // Untrusted: dropped from the fold INPUT.
                    continue;
                }
                if matches!(r.kind, RelationKind::DependsOn(_))
                    && matches!(r.discovered_by, Provenance::Observed { .. })
                {
                    // Execution evidence, not a declaration: dropped from the fold
                    // INPUT, so it can neither add nor supersede a declaration.
                    continue;
                }
                let key = (
                    version,
                    r.to_entity.path.clone(),
                    r.to_entity.version,
                    r.kind.discriminant().to_string(),
                    resolved,
                );
                live.insert(
                    key,
                    RevisionEdge {
                        rel: *r,
                        actor: op.actor,
                    },
                );
            }
            RelationOpKind::Retracted { to, kind } => {
                live.retain(|k, _| !(k.1 == to.path && k.2 == to.version && k.3 == kind));
            }
            RelationOpKind::ReverseEdge { .. } => {}
        }
    }
    let mut out: BTreeMap<u32, Vec<RevisionEdge>> = BTreeMap::new();
    for ((version, ..), e) in live {
        out.entry(version).or_default().push(e);
    }
    out
}

/// The **exact identity** of a `Resolved` `depends_on` edge, as the replay check
/// compares it: `(from revision, to path, to revision, DependencySpec (canonical
/// JSON), resolved_at, lock digest)`. The source path is implied (one set per
/// source path). Unlike the D3 fold key, two edges of different locks, or with
/// different specs towards the same pin, have different identities.
pub(super) type ResolvedIdentity = (u32, String, Option<u32>, String, i64, String);

pub(super) fn resolved_identity(rel: &Relation) -> Option<ResolvedIdentity> {
    let RelationKind::DependsOn(spec) = &rel.kind else {
        return None;
    };
    let Provenance::Resolved { at, lock } = &rel.discovered_by else {
        return None;
    };
    Some((
        rel.from_entity.version?,
        rel.to_entity.path.clone(),
        rel.to_entity.version,
        serde_json::to_string(spec).unwrap_or_default(),
        *at,
        lock.to_string(),
    ))
}

/// Every **trusted** (envelope actor) `Resolved` `depends_on` identity still live
/// among the forward c2 ops of `from_path`, over **all** rows in log order, not
/// only the latest per D3 key: an older lock's edge superseded in the fold by a
/// newer lock's edge is still present. A `Retracted { to, depends_on }` removes
/// every identity towards `(to.path, to.version)`, exactly as the folds do.
pub(super) fn trusted_resolved_identities(
    from_path: &str,
    ops: Vec<RelationOp>,
) -> BTreeSet<ResolvedIdentity> {
    let mut live = BTreeSet::new();
    for op in ops {
        match op.op {
            RelationOpKind::Asserted(r) => {
                if op.actor.is_none()
                    || op.from_path != from_path
                    || r.from_entity.path != from_path
                {
                    continue;
                }
                if let Some(id) = resolved_identity(&r) {
                    live.insert(id);
                }
            }
            RelationOpKind::Retracted { to, kind } => {
                if kind == DEPENDS_ON {
                    live.retain(|id: &ResolvedIdentity| !(id.1 == to.path && id.2 == to.version));
                }
            }
            RelationOpKind::ReverseEdge { .. } => {}
        }
    }
    live
}

/// The reverse rows under one `\u{1}to/<path>` key, folded per `(from, kind)`:
/// `(latest live?, latest actor-carrying live?)`.
pub(super) type ReverseState = BTreeMap<(String, String), (Option<bool>, Option<bool>)>;

/// What a declared `depends_on` edge's target is (D4): `to_entity.path` read as a
/// template (`templated`), a `noetl://` peer reference, or a canonical path.
enum Declaration {
    Dep(DeclaredDep),
    /// Neither: not resolvable, and not expressible as a [`DeclaredDep`].
    Malformed {
        written: String,
        spec: DependencySpec,
    },
    /// A templated declaration with blank target text: still a template (never
    /// resolved, never refuses a lock, optional or not), recorded as
    /// [`EMPTY_TARGET`] since a [`DeclaredDep`] cannot carry blank template text.
    BlankTemplate {
        spec: DependencySpec,
    },
}

/// How a blank declared target is rendered, in the lock's `UnresolvedDep.constraint`
/// and in both closure modes' `GraphUnresolved.target` alike.
const EMPTY_TARGET: &str = "<empty>";

/// `text`, or [`EMPTY_TARGET`] when it is blank.
fn non_blank(text: &str) -> String {
    if text.trim().is_empty() {
        EMPTY_TARGET.to_string()
    } else {
        text.to_string()
    }
}

fn declaration(rel: &Relation) -> Option<Declaration> {
    let spec = rel.kind.dependency()?.clone();
    let text = rel.to_entity.path.clone();
    let malformed = |spec: DependencySpec| Declaration::Malformed {
        written: text.clone(),
        spec,
    };
    if spec.templated {
        if text.trim().is_empty() {
            return Some(Declaration::BlankTemplate { spec });
        }
        return Some(Declaration::Dep(DeclaredDep {
            target: DepTarget::Template(text),
            spec,
        }));
    }
    if text.contains("://") {
        return Some(match SourceRef::parse(&text) {
            Ok(r) if r.scheme() == "noetl" => Declaration::Dep(DeclaredDep {
                target: DepTarget::RemotePeer(r),
                spec,
            }),
            _ => malformed(spec),
        });
    }
    Some(match CatalogPath::parse(&text) {
        Ok(p) => Declaration::Dep(DeclaredDep::path(p, spec)),
        Err(_) => malformed(spec),
    })
}

// ---------------------------------------------------------------------------
// The CandidateSource adapter (D4)
// ---------------------------------------------------------------------------

/// Everything the graph reads need about one path, from three indexed reads: the
/// path's c1 history ([`CatalogStore::revisions`]), its c3 forward rows
/// ([`CatalogStore::tags_of`]) and its c2 forward rows (the D3 fold).
#[derive(Debug, Default)]
pub(super) struct PathSnapshot {
    /// Resolver candidates: every registered revision **with a canonical digest**
    /// (a revision without one cannot be pinned, so it is skipped). Empty when the
    /// path is not a canonical [`CatalogPath`] (a legacy v1 path).
    pub(super) candidates: Vec<Candidate>,
    /// Every registered revision → its resource type (lowercase), digest or not.
    pub(super) types: BTreeMap<u32, String>,
    /// The D3 fold of the path's forward edges.
    pub(super) edges: BTreeMap<u32, Vec<RevisionEdge>>,
    /// Declared `depends_on` edges whose target is neither a canonical path nor a
    /// `noetl://` reference, per revision: `(written, spec)`.
    pub(super) malformed: BTreeMap<u32, Vec<(String, DependencySpec)>>,
    /// Templated declarations with blank target text, per revision
    /// ([`Declaration::BlankTemplate`]).
    pub(super) blank_templates: BTreeMap<u32, Vec<DependencySpec>>,
    /// [`trusted_resolved_identities`] of the path, from the SAME c2 read as
    /// [`Self::edges`] (`record_lock` step 7 reuses it rather than re-reading).
    pub(super) trusted: BTreeSet<ResolvedIdentity>,
    /// Declared `depends_on` edges on a canonical path, **indexed** by
    /// `(revision, target path, effective constraint)` → the ORIGINAL specs, built
    /// once per snapshot. The resolver sees the effective constraint
    /// ([`edge_constraint`]); a `Resolved` edge records the original spec (D1),
    /// looked up through the effective constraint (one map read per edge, never a
    /// rescan of the revision's declarations).
    pub(super) path_decls: HashMap<DeclKey, Vec<DependencySpec>>,
}

impl CatalogStore {
    /// One [`PathSnapshot`]. Three indexed reads; fallible (a failed read is an
    /// error, never "nothing catalogued").
    fn path_snapshot(&self, path: &str) -> Result<PathSnapshot> {
        let views = self.revisions(path)?;
        // PR 15: only graph rows (`depends_on` / `invokes` assertions and their
        // retractions) are kept, BEFORE the clone and the folds, so observed
        // lineage rows (`produces` / `consumes`, one per recorded execution, under
        // the playbook's path) are never cloned or folded here. Every snapshot
        // consumer reads graph kinds only ([`kind_label`]), so the answer is
        // unchanged. ⚠ The indexed c2 read itself still returns them (design §3.3
        // Cost, As built PR 15).
        let ops: Vec<RelationOp> = self
            .forward_relation_ops(path)?
            .into_iter()
            .filter(is_graph_op)
            .collect();
        let trusted = trusted_resolved_identities(path, ops.clone());
        let edges = fold_revision_edges(path, ops);
        let canonical = CatalogPath::parse(path).ok();
        let mut tags: BTreeMap<u32, BTreeSet<String>> = BTreeMap::new();
        for (tag, rev) in self.tags_of(path)? {
            tags.entry(rev).or_default().insert(tag);
        }
        let mut snap = PathSnapshot::default();
        for view in views {
            let version = view.entity.version;
            let resource_type = view.entity.resource_type.to_lowercase();
            snap.types.insert(version, resource_type.clone());
            let mut deps = Vec::new();
            let mut invokes = Vec::new();
            for e in edges.get(&version).into_iter().flatten() {
                if e.is_resolved() {
                    continue;
                }
                match &e.rel.kind {
                    RelationKind::DependsOn(_) => match declaration(&e.rel) {
                        // A canonical-path target is resolved by the same
                        // effective constraint the declared closure and `rdeps`
                        // use (`{"revision":n}` for a pinned, non-templated
                        // declaration), so differently pinned declarations of
                        // one revision stay distinct and the lock agrees with
                        // the declared graph.
                        Some(Declaration::Dep(mut d)) => {
                            if let DepTarget::Path(p) = &d.target {
                                let effective = edge_constraint(&e.rel);
                                snap.path_decls
                                    .entry((version, p.to_string(), effective.clone()))
                                    .or_default()
                                    .push(d.spec.clone());
                                d.spec.constraint = effective;
                            }
                            deps.push(d)
                        }
                        Some(Declaration::Malformed { written, spec }) => snap
                            .malformed
                            .entry(version)
                            .or_default()
                            .push((written, spec)),
                        Some(Declaration::BlankTemplate { spec }) => {
                            snap.blank_templates.entry(version).or_default().push(spec)
                        }
                        None => {}
                    },
                    RelationKind::Invokes => {
                        if let Ok(p) = CatalogPath::parse(&e.rel.to_entity.path) {
                            invokes.push(p);
                        }
                    }
                    _ => {}
                }
            }
            let (Some(path), Some(digest), Ok(revision)) = (
                canonical.clone(),
                view.canonical_digest.clone(),
                Revision::new(version),
            ) else {
                continue;
            };
            let mut c = Candidate::new(resource_type, path, revision, digest);
            c.semver = view.entity.meta.as_ref().and_then(|m| m.semver.clone());
            c.lifecycle = view.lifecycle.clone();
            c.archived = view.archived;
            c.tags = tags.remove(&version).unwrap_or_default();
            c.dependencies = deps;
            c.invokes = invokes;
            snap.candidates.push(c);
        }
        snap.edges = edges;
        snap.trusted = trusted;
        Ok(snap)
    }

    /// `from_path`'s forward c2 rows (reverse rows dropped): one indexed read.
    pub(super) fn forward_relation_ops(&self, from_path: &str) -> Result<Vec<RelationOp>> {
        Ok(self
            .relations
            .read_index_after(from_path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| !o.is_reverse_edge())
            .collect())
    }

    /// The D3 per-revision fold of `from_path`'s forward c2 rows (the graph
    /// reads use [`PathSnapshot::edges`]).
    #[cfg(test)]
    pub(super) fn revision_edges(
        &self,
        from_path: &str,
    ) -> Result<BTreeMap<u32, Vec<RevisionEdge>>> {
        Ok(fold_revision_edges(
            from_path,
            self.forward_relation_ops(from_path)?,
        ))
    }

    /// [`trusted_resolved_identities`] of `from_path`: one indexed c2 read
    /// (`record_lock` uses [`PathSnapshot::trusted`] instead).
    #[cfg(test)]
    fn resolved_identities(&self, from_path: &str) -> Result<BTreeSet<ResolvedIdentity>> {
        Ok(trusted_resolved_identities(
            from_path,
            self.forward_relation_ops(from_path)?,
        ))
    }

    /// The [`ReverseState`] of `to`: one indexed c2 read of its reverse key.
    pub(super) fn reverse_state(&self, to: &str) -> Result<ReverseState> {
        let mut state = ReverseState::new();
        for o in self
            .relations
            .read_index_after(&edge_to_key(to), 0)
            .map_err(from_ehdb)?
        {
            if let RelationOpKind::ReverseEdge {
                from_path,
                kind,
                live,
                ..
            } = o.op
            {
                let slot = state.entry((from_path, kind)).or_default();
                slot.0 = Some(live);
                if o.actor.is_some() {
                    slot.1 = Some(live);
                }
            }
        }
        Ok(state)
    }
}

/// Whether a [`ReverseState`] shows `(from, kind)` as it should after a `Resolved`
/// edge: the latest reverse row is live **and** the latest actor-carrying one is
/// live (so the edge's own reverse row was written).
pub(super) fn reverse_healthy(state: &ReverseState, from: &str, kind: &str) -> bool {
    state.get(&(from.to_string(), kind.to_string())) == Some(&(Some(true), Some(true)))
}

/// **The store as a [`CandidateSource`]** (D4). The trait is infallible, so the
/// first failed store read is captured and the whole call fails with it whatever
/// the resolver concluded ([`Self::take_error`]); a failed read is never treated as
/// "nothing catalogued". Snapshots are cached per path for the call, so the resolver
/// and the edge builder see one consistent view.
///
/// Cost: three indexed reads per reachable path (c1, c3, c2), plus one c1 index
/// read for a bare-digest root, all under the single writer.
pub(super) struct StoreCandidates<'a> {
    store: &'a CatalogStore,
    cache: RefCell<BTreeMap<String, Rc<PathSnapshot>>>,
    error: RefCell<Option<CatalogError>>,
}

impl<'a> StoreCandidates<'a> {
    pub(super) fn new(store: &'a CatalogStore) -> Self {
        StoreCandidates {
            store,
            cache: RefCell::new(BTreeMap::new()),
            error: RefCell::new(None),
        }
    }

    pub(super) fn snapshot(&self, path: &str) -> Result<Rc<PathSnapshot>> {
        if let Some(s) = self.cache.borrow().get(path) {
            return Ok(s.clone());
        }
        let s = Rc::new(self.store.path_snapshot(path)?);
        self.cache.borrow_mut().insert(path.to_string(), s.clone());
        Ok(s)
    }

    fn fail(&self, e: CatalogError) {
        let mut slot = self.error.borrow_mut();
        if slot.is_none() {
            *slot = Some(e);
        }
    }

    /// The first store error any trait call hit, if any.
    pub(super) fn take_error(&self) -> Option<CatalogError> {
        self.error.borrow_mut().take()
    }
}

impl CandidateSource for StoreCandidates<'_> {
    fn revisions(&self, path: &CatalogPath) -> Vec<Candidate> {
        match self.snapshot(path.as_str()) {
            Ok(s) => s.candidates.clone(),
            Err(e) => {
                self.fail(e);
                Vec::new()
            }
        }
    }

    fn paths_with_digest(&self, digest: &Digest) -> Vec<CatalogPath> {
        match self.store.paths_with_digest(digest) {
            // Every reported path is validated: an invalid one fails the whole call
            // (captured, surfaced after resolution), never silently skipped, so a
            // bare digest cannot resolve to another path instead (§2.6 PR 8 notes).
            Ok(v) => {
                let mut out = Vec::with_capacity(v.len());
                for (p, rev) in v {
                    match CatalogPath::new(p.clone()) {
                        Ok(cp) => out.push(cp),
                        Err(e) => self.fail(CatalogError::InvalidState(format!(
                            "the digest index reports an invalid path {p:?} (revision {rev}) \
                             for {digest}: {e}"
                        ))),
                    }
                }
                out
            }
            Err(e) => {
                self.fail(e);
                Vec::new()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The rdeps candidate scan
// ---------------------------------------------------------------------------

/// See `CatalogStore::edge_scan`.
#[derive(Debug, Default)]
pub(super) struct EdgeScan {
    watermark: u64,
    by_target: BTreeMap<String, BTreeSet<String>>,
    /// PR 15: the observed-lineage index (trusted identities with retractions
    /// applied, target → sources, lineage reverse-row state), filled by the same
    /// watermarked pass. Kept apart from `by_target`, which `rdeps` walks: lineage
    /// never enters the dependency graph (D6).
    pub(super) lineage: super::pointers::LineageIndex,
}

#[cfg(test)]
impl EdgeScan {
    pub(super) fn watermark(&self) -> u64 {
        self.watermark
    }
}

// ---------------------------------------------------------------------------
// Graph assembly helpers
// ---------------------------------------------------------------------------

/// Nodes, edges and leaves collected by one walk.
struct Walk {
    max_nodes: usize,
    nodes: BTreeMap<GraphNodeId, GraphNode>,
    edges: Vec<GraphEdge>,
    unresolved: Vec<GraphUnresolved>,
    truncated: bool,
}

impl Walk {
    fn new(max_nodes: usize, root: GraphNode) -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(root.id(), root);
        Walk {
            max_nodes,
            nodes,
            edges: Vec::new(),
            unresolved: Vec::new(),
            truncated: false,
        }
    }

    /// Add `edge` towards `node` (at `depth`), adding the node if new. Returns
    /// whether the node is new (so the caller enqueues it). Over the node cap the
    /// node and its edge are left out and the walk is `truncated`.
    fn reach(&mut self, node: GraphNode, edge: GraphEdge) -> bool {
        let id = node.id();
        let new = !self.nodes.contains_key(&id);
        if new {
            if self.nodes.len() >= self.max_nodes {
                self.truncated = true;
                return false;
            }
            self.nodes.insert(id, node);
        }
        self.edges.push(edge);
        new
    }

    /// At the depth limit: add `edge` when its target `to` is **already a node**
    /// (it adds no node, and a cycle it closes is reported); an edge that would
    /// add a new node is left out and the walk is `truncated`. Deterministic: the
    /// walks are breadth-first, so every node within the limit is in before any
    /// node at the limit is expanded.
    fn reach_at_limit(&mut self, to: &GraphNodeId, edge: GraphEdge) {
        if self.nodes.contains_key(to) {
            self.edges.push(edge);
        } else {
            self.truncated = true;
        }
    }

    /// Sorted nodes, edges and leaves; the cycles; the depth reached.
    #[allow(clippy::type_complexity)]
    fn finish(
        mut self,
    ) -> (
        Vec<GraphNode>,
        Vec<GraphEdge>,
        Vec<GraphUnresolved>,
        Vec<Vec<GraphNodeId>>,
        u32,
        bool,
    ) {
        let mut nodes: Vec<GraphNode> = self.nodes.into_values().collect();
        nodes.sort_by(|a, b| (a.depth, &a.path, a.revision).cmp(&(b.depth, &b.path, b.revision)));
        self.edges.sort_by_cached_key(edge_sort_key);
        self.edges.dedup();
        self.unresolved.sort_by_cached_key(|u| {
            (
                u.from.clone(),
                u.kind.clone(),
                u.target.clone(),
                u.location.clone(),
                u.reason,
                constraint_text(u.constraint.as_ref()),
            )
        });
        self.unresolved.dedup();
        let cycles = find_cycles(&self.edges);
        let depth_reached = nodes.iter().map(|n| n.depth).max().unwrap_or(0);
        (
            nodes,
            self.edges,
            self.unresolved,
            cycles,
            depth_reached,
            self.truncated,
        )
    }
}

fn constraint_text(c: Option<&Constraint>) -> String {
    c.map(|c| serde_json::to_string(c).unwrap_or_default())
        .unwrap_or_default()
}

#[allow(clippy::type_complexity)]
fn edge_sort_key(
    e: &GraphEdge,
) -> (
    GraphNodeId,
    GraphNodeId,
    String,
    String,
    String,
    bool,
    String,
) {
    (
        e.from.clone(),
        e.to.clone(),
        e.kind.clone(),
        constraint_text(e.constraint.as_ref()),
        e.role
            .map(|r| serde_json::to_string(&r).unwrap_or_default())
            .unwrap_or_default(),
        e.optional,
        serde_json::to_string(&e.provenance).unwrap_or_default(),
    )
}

/// Cycles among the edges: one per strongly connected component with a cycle, the
/// shortest cycle through its smallest node, closed (`[a, b, a]`). Sorted.
fn find_cycles(edges: &[GraphEdge]) -> Vec<Vec<GraphNodeId>> {
    let mut g: BTreeMap<&GraphNodeId, BTreeSet<&GraphNodeId>> = BTreeMap::new();
    for e in edges {
        g.entry(&e.from).or_default().insert(&e.to);
        g.entry(&e.to).or_default();
    }
    // Kosaraju, iterative.
    let mut seen: BTreeSet<&GraphNodeId> = BTreeSet::new();
    let mut finish: Vec<&GraphNodeId> = Vec::new();
    for &start in g.keys() {
        if !seen.insert(start) {
            continue;
        }
        let mut stack: Vec<(&GraphNodeId, Vec<&GraphNodeId>)> =
            vec![(start, g[start].iter().rev().copied().collect())];
        while let Some((n, next)) = stack.last_mut() {
            match next.pop() {
                Some(m) => {
                    if seen.insert(m) {
                        let succ = g[m].iter().rev().copied().collect();
                        stack.push((m, succ));
                    }
                }
                None => {
                    finish.push(n);
                    stack.pop();
                }
            }
        }
    }
    let mut rev: BTreeMap<&GraphNodeId, Vec<&GraphNodeId>> = BTreeMap::new();
    for (&from, tos) in &g {
        for &to in tos {
            rev.entry(to).or_default().push(from);
        }
    }
    let mut assigned: BTreeSet<&GraphNodeId> = BTreeSet::new();
    let mut out = Vec::new();
    for &n in finish.iter().rev() {
        if !assigned.insert(n) {
            continue;
        }
        let mut comp = vec![n];
        let mut todo = vec![n];
        while let Some(x) = todo.pop() {
            for &y in rev.get(x).into_iter().flatten() {
                if assigned.insert(y) {
                    comp.push(y);
                    todo.push(y);
                }
            }
        }
        comp.sort();
        let cyclic = comp.len() > 1 || g[comp[0]].contains(comp[0]);
        if !cyclic {
            continue;
        }
        // Shortest cycle through the smallest member, within the component.
        let start = comp[0];
        let inside: BTreeSet<&GraphNodeId> = comp.iter().copied().collect();
        let mut parent: BTreeMap<&GraphNodeId, &GraphNodeId> = BTreeMap::new();
        let mut queue = VecDeque::from([start]);
        let mut found = None;
        'bfs: while let Some(x) = queue.pop_front() {
            for &y in &g[x] {
                if y == start {
                    found = Some(x);
                    break 'bfs;
                }
                if inside.contains(y) && !parent.contains_key(y) {
                    parent.insert(y, x);
                    queue.push_back(y);
                }
            }
        }
        let Some(mut cur) = found else { continue };
        let mut back = Vec::new();
        while cur != start {
            back.push(cur.clone());
            cur = parent[cur];
        }
        let mut cycle = vec![start.clone()];
        cycle.extend(back.into_iter().rev());
        cycle.push(start.clone());
        out.push(cycle);
    }
    out.sort();
    out
}

/// The depth a graph query walks: default [`catalog_model::graph::DEFAULT_GRAPH_DEPTH`],
/// more than [`MAX_GRAPH_DEPTH`] refused (never clamped).
fn check_depth(depth: Option<u32>, what: &str) -> Result<u32> {
    let d = depth.unwrap_or(catalog_model::graph::DEFAULT_GRAPH_DEPTH);
    if d > MAX_GRAPH_DEPTH {
        return Err(CatalogError::InvalidIdentifier(format!(
            "{what}: depth {d} is more than the {MAX_GRAPH_DEPTH} maximum; a larger depth is \
             refused, never clamped"
        )));
    }
    Ok(d)
}

/// Whether a forward c2 op can affect the dependency graph: an `Asserted`
/// `depends_on` / `invokes` row or a `Retracted` row of one of those kinds. A
/// retraction of another kind removes only that kind's fold keys, so dropping it
/// with its assertions leaves the graph folds unchanged (PR 15: lineage rows are
/// skipped before they are cloned).
fn is_graph_op(op: &RelationOp) -> bool {
    match &op.op {
        RelationOpKind::Asserted(r) => kind_label(r).is_some(),
        RelationOpKind::Retracted { kind, .. } => kind == DEPENDS_ON || kind == INVOKES,
        RelationOpKind::ReverseEdge { .. } => false,
    }
}

/// Whether `rel` passes [`CatalogStore::rdeps_with_root_role`]'s root-edge filter:
/// always without a role; with one, only a `depends_on` edge declaring that role
/// (an `invokes` edge carries no role).
fn role_matches(role: Option<DepRole>, rel: &Relation) -> bool {
    match role {
        None => true,
        Some(want) => rel.kind.dependency().is_some_and(|s| s.role == want),
    }
}

fn kind_label(rel: &Relation) -> Option<&'static str> {
    match rel.kind {
        RelationKind::DependsOn(_) => Some(DEPENDS_ON),
        RelationKind::Invokes => Some(INVOKES),
        _ => None,
    }
}

/// The constraint an edge selects its target by. A **pinned** target
/// (`to_entity.version == Some(n)`) of a declared `depends_on` or an `invokes` is
/// `{"revision":n}`, whatever the declaration's constraint says (so the declared
/// closure and `rdeps` agree on what a pinned declaration names); an unpinned
/// declared `depends_on` uses its own constraint; an unpinned `invokes` is `any`
/// (latest). A templated declaration and a `Resolved` edge keep the recorded
/// constraint (a `Resolved` edge is never selected by it).
fn edge_constraint(rel: &Relation) -> Constraint {
    match &rel.kind {
        RelationKind::DependsOn(spec)
            if spec.templated || matches!(rel.discovered_by, Provenance::Resolved { .. }) =>
        {
            spec.constraint.clone()
        }
        RelationKind::DependsOn(spec) => match rel.to_entity.version {
            Some(n) => Constraint::Revision(n),
            None => spec.constraint.clone(),
        },
        _ => match rel.to_entity.version {
            Some(n) => Constraint::Revision(n),
            None => Constraint::Any,
        },
    }
}

fn written(rel: &Relation, constraint: &Constraint) -> String {
    let p = &rel.to_entity.path;
    match (&rel.kind, constraint) {
        (RelationKind::DependsOn(s), _) if s.templated => p.clone(),
        (_, Constraint::Any) => p.clone(),
        (_, c) => format!(
            "{p}@{}",
            match c {
                Constraint::Revision(n) => n.to_string(),
                Constraint::Semver(r) => r.to_string(),
                Constraint::Tag(t) => t.clone(),
                Constraint::Digest(d) => d.to_string(),
                Constraint::Any => "latest".into(),
            }
        ),
    }
}

fn graph_edge(from: GraphNodeId, to: GraphNodeId, rel: &Relation) -> GraphEdge {
    let spec = rel.kind.dependency();
    GraphEdge {
        from,
        to,
        kind: kind_label(rel).unwrap_or_default().to_string(),
        role: spec.map(|s| s.role),
        constraint: Some(edge_constraint(rel)),
        optional: spec.is_some_and(|s| s.optional),
        provenance: rel.discovered_by.clone(),
    }
}

/// How the per-lock entity id is derived (`Entity.entity_id` of a lock revision):
/// the first 60 bits of the lock digest. `record_lock` has no caller snowflake, and
/// a deterministic id keeps a replay byte-identical (ASSUMPTION, design §3.4 As
/// built PR 14).
fn lock_entity_id(digest: &Digest) -> i64 {
    i64::from_str_radix(&digest.hex()[..15], 16).unwrap_or(0)
}

fn map_resolve_error(e: ResolveError) -> CatalogError {
    match &e {
        ResolveError::InvalidRef(_) => {
            CatalogError::InvalidIdentifier(format!("a lock record: {e}"))
        }
        ResolveError::Root(SelectError::NotFound { .. } | SelectError::NoMatch { .. }) => {
            CatalogError::NotFound(format!("a lock record: {e}"))
        }
        ResolveError::Root(SelectError::InvalidTag { .. }) => {
            CatalogError::InvalidIdentifier(format!("a lock record: {e}"))
        }
        ResolveError::Root(_)
        | ResolveError::RequiredDependency { .. }
        | ResolveError::Cycle { .. }
        | ResolveError::Conflict { .. }
        | ResolveError::InvalidCandidate { .. }
        | ResolveError::TooManyNodes { .. }
        | ResolveError::TooDeep { .. }
        | ResolveError::Lock(_) => CatalogError::InvalidState(format!("lock refused: {e}")),
    }
}

/// A lock's root must not be in the reserved `system` namespace, and its lock path
/// must fit a [`CatalogPath`].
fn check_lock_root_path(p: &CatalogPath) -> Result<CatalogPath> {
    if p.is_system() {
        return Err(CatalogError::InvalidIdentifier(format!(
            "a lock record: root {p:?} is in the reserved `system` namespace, which is written \
             only by internal seeding (design/unified-catalog.md §2.2)"
        )));
    }
    lock_path(p).map_err(|e| {
        CatalogError::InvalidIdentifier(format!(
            "a lock record: the lock path of {p:?} is not a catalog path: {e}"
        ))
    })
}

/// Whether `resource_type` is the `lock` type, ASCII case-insensitively (every
/// lock-type check of `record_lock` and the locked closure uses this one rule).
fn is_lock_type(resource_type: &str) -> bool {
    resource_type.eq_ignore_ascii_case(LOCK)
}

fn refuse_lock_root(p: &str) -> CatalogError {
    CatalogError::InvalidIdentifier(format!(
        "a lock record: root {p:?} is a lock (resource type `lock`); a lock is never the \
         root of another lock"
    ))
}

impl CatalogStore {
    // --- record_lock ----------------------------------------------------------

    /// **Resolve and record a lock** (design §2.6, §3.2 `catalog.lock.recorded`,
    /// §3.4; roadmap PR 14).
    ///
    /// `resolved_at` (epoch micros) is caller-supplied — the store has no clock —
    /// and is part of the lock **content**: the same closure re-locked with another
    /// `resolved_at` is a new lock revision (and new `Resolved` edges); a replay with
    /// the same `resolved_at` deduplicates onto the existing live (not yanked, not archived) revision, per PR 12 publish semantics
    /// (a yanked or archived lock revision is never handed back as the current
    /// lock: the same content then gets a new lock revision, and its `Resolved`
    /// edges, which carry the same lock digest and `resolved_at`, dedup by exact
    /// identity and append nothing new).
    ///
    /// Checked in this order; **nothing is appended before step 6**, all under the
    /// single writer:
    ///
    /// 1. **The v2 gate**: `invalid identifier: v2 write refused: a lock record …`
    ///    whatever else is wrong.
    /// 2. **Inputs** (`invalid identifier:`): the actor (the shared rules, stored
    ///    trimmed); `resolved_at ≥ 0`.
    /// 3. **The root** (`invalid identifier:`): not in the reserved `system`
    ///    namespace, not a `lock` (by the reference's type or any recorded revision
    ///    of the path), and its lock path within the [`CatalogPath`] limits. Checked
    ///    again on the resolved pin (a bare-digest root has no path before).
    /// 4. **Resolve** with the PR 8 resolver over [`StoreCandidates`] and `limits`.
    ///    Each declaration on a canonical path is resolved by its **effective**
    ///    constraint ([`edge_constraint`]): `{"revision":n}` for a declaration
    ///    pinned by `to_entity.version = n` (non-templated), whatever its spec's
    ///    constraint says, exactly as the declared closure and `rdeps` select it;
    ///    so `LockEntry.constraint` is that effective constraint. Differently
    ///    pinned declarations of one revision stay distinct (two pins of one path
    ///    are a version conflict, one pin per path).
    ///    A root that selects nothing is `not found:`; a malformed reference or an
    ///    invalid tag is `invalid identifier:`; a cycle, a version conflict, a
    ///    required dependency that does not resolve, too deep / too many nodes, an
    ///    ambiguous bare digest, an `expect` mismatch or inconsistent candidates is
    ///    `invalid state: lock refused: <detail>` (a cycle names its path: `lock
    ///    refused: DependsOn cycle: a -> b -> a`). A failed store read fails the
    ///    call. Templated, optional-missing and remote-peer dependencies go to
    ///    `Lock.unresolvable` (the resolver does it); so does an **optional**
    ///    declaration whose target is neither a canonical path nor a `noetl://`
    ///    reference (a required one is refused, `invalid state: lock refused:`).
    /// 5. **Build**: the lock content (canonical JSON), its digest, and
    ///    `canonical_digest(content) == digest` (else `invalid state:`); the
    ///    `LockVersion` facade validates. The `Resolved` edges are built here too,
    ///    and with them **the role check** (§2.6): every resolved declaration (one
    ///    whose effective constraint selected a lock entry; `unresolvable` ones
    ///    are exempt) must have a [`DependencySpec::role`] that accepts the
    ///    selected pin's resource type ([`catalog_model::DepRole::accepts_resource_type`],
    ///    ASCII case-insensitive), else `invalid state: lock refused: dependency
    ///    role <role> does not accept resource type <type> (<from> -> <to>, <via>)`.
    /// 6. **The lock entity, first** (it is authoritative): the PR 12 publish path
    ///    at `lock_path(root)` with resource type `lock`, `meta.media_type =
    ///    application/vnd.noetl.lock+json`, `meta.canonical_digest` = the lock
    ///    digest = `content_sha256`, `entity_id` derived from the digest. The same
    ///    content at that path deduplicates onto the existing live (not yanked, not archived) revision, per PR 12 publish semantics;
    ///    after that revision is yanked or (legacy-)archived it is a new lock
    ///    revision (owner sign-off item, design §3.4 / §3.7). (The PR 10 type rule
    ///    applies: a lock path recorded under another type is `already exists:`.)
    /// 7. **The `Resolved` edges**, each forward then reverse, with the envelope
    ///    actor: for every non-root entry and every path in its `required_by`,
    ///    `Asserted(DependsOn(<the declaring revision's DependencySpec>),
    ///    Resolved { at: resolved_at, lock: digest })` from the declaring pinned
    ///    revision to the entry's pin.
    ///
    /// **Replay / crash (self-heal):** an edge whose **exact identity** (source
    /// path and revision, target path and revision, `DependencySpec`,
    /// `Resolved { at, lock }`) is already among the source's trusted forward rows
    /// (all of them, retractions honoured, not only the D3 fold's latest per key)
    /// is skipped; when it is present but its reverse row is missing or stale (the
    /// latest reverse row for `(from, depends_on)` is not live, or the latest
    /// actor-carrying one is not), only the reverse row is re-appended
    /// (`reverse_repaired`). The edges of one call are deduplicated by identity
    /// first. A crash after the lock entity and before (some of) its edges is
    /// completed by a replay; a second replay appends nothing, also when an older
    /// lock is replayed after a newer one and when one revision declares the same
    /// target twice. `tick()` is unchanged and repairs no edges. Lock entities
    /// start `Published`; nothing automates lock lifecycles.
    ///
    /// **Cost of step 7:** no forward c2 read (each source path's trusted
    /// identities come from the snapshot step 4 already read), at most one reverse
    /// c2 read per distinct target path (only when an edge is already present),
    /// read once per call; plus two appends per new edge. All under the writer.
    ///
    /// **Not written (owner sign-off):** no `sys.lock.*` c3 attributes (c3 folds
    /// per path, so they could describe only one lock revision; the lock content is
    /// the authority), no `meta.lock` on the root entity.
    pub fn record_lock(
        &mut self,
        root: &CatalogRef,
        resolved_at: i64,
        actor: &str,
        limits: ResolveLimits,
    ) -> Result<LockRecorded> {
        const WHAT: &str = "a lock record";
        // 1. The gate, before anything else (and before any read).
        if !self.v2_writes {
            return Err(v2_write_refused(
                "a lock record (a `lock` entity carrying `Entity.meta` and `depends_on` edges \
                 with `Provenance::Resolved`, each with an envelope `actor`)",
            ));
        }
        // 2. Inputs.
        let actor = validate_actor(actor, WHAT)?;
        if resolved_at < 0 {
            return Err(CatalogError::InvalidIdentifier(format!(
                "{WHAT}: resolved_at {resolved_at} is negative (epoch micros)"
            )));
        }
        // 3. The root, as far as the reference names it.
        if root.resource_type.as_deref().is_some_and(is_lock_type) {
            return Err(refuse_lock_root(
                &root
                    .path
                    .as_ref()
                    .map(|p| p.to_string())
                    .unwrap_or_default(),
            ));
        }
        if let Some(p) = &root.path {
            check_lock_root_path(p)?;
            if self
                .revisions(p.as_str())?
                .iter()
                .any(|v| is_lock_type(&v.entity.resource_type))
            {
                return Err(refuse_lock_root(p.as_str()));
            }
        }

        // 4.–5. Resolve and build, over one snapshot; nothing appended yet.
        let (lock, content, digest, edges, mut forward_ids) = {
            let source = StoreCandidates::new(self);
            let resolved = Resolver::new(limits).resolve(root, &source, resolved_at);
            if let Some(e) = source.take_error() {
                return Err(e);
            }
            let mut lock = resolved.map_err(map_resolve_error)?.lock;
            let lock_path = check_lock_root_path(&lock.root.path)?;
            if is_lock_type(&lock.root.resource_type) {
                return Err(refuse_lock_root(lock.root.path.as_str()));
            }
            lock = Self::with_malformed_declarations(lock, &source, resolved_at)?;
            let content = lock
                .to_canonical_json()
                .map_err(|e| CatalogError::InvalidState(format!("lock refused: {e}")))?;
            let digest = Digest::sha256(content.as_bytes());
            match canonical_digest(&content) {
                Ok(d) if d == digest => {}
                _ => {
                    return Err(CatalogError::InvalidState(format!(
                        "lock refused: the canonical digest of the lock content does not equal \
                         its sha256 {digest}"
                    )))
                }
            }
            LockVersion {
                revision: Revision(1),
                meta: Some(VersionMeta::new(digest.clone(), MEDIA_TYPE_LOCK)),
                lifecycle: None,
                lock: lock.clone(),
            }
            .validate()
            .map_err(|e| CatalogError::InvalidState(format!("lock refused: {e}")))?;
            debug_assert_eq!(lock.path().ok(), Some(lock_path));
            let edges: Vec<(ResolvedIdentity, Relation)> =
                Self::resolved_edges(&lock, &digest, resolved_at, &source)?
                    .into_iter()
                    .filter_map(|r| resolved_identity(&r).map(|id| (id, r)))
                    .collect();
            // Step 7's presence check reuses each source path's trusted identities
            // from the snapshot (the same c2 read the edges were built from).
            let mut forward_ids: BTreeMap<String, BTreeSet<ResolvedIdentity>> = BTreeMap::new();
            for (_, rel) in &edges {
                let from = &rel.from_entity.path;
                if !forward_ids.contains_key(from) {
                    let snap = source.snapshot(from)?;
                    forward_ids.insert(from.clone(), snap.trusted.clone());
                }
            }
            if let Some(e) = source.take_error() {
                return Err(e);
            }
            (lock, content, digest, edges, forward_ids)
        };
        let lock_path = lock
            .path()
            .map_err(|e| CatalogError::InvalidIdentifier(format!("{WHAT}: lock path: {e}")))?;

        // 6. The lock entity, first.
        let published = self.publish_or_import(
            PublishRequest {
                resource_type: LOCK.to_string(),
                path: lock_path.to_string(),
                content,
                entity_id: lock_entity_id(&digest),
                meta: VersionMeta::new(digest.clone(), MEDIA_TYPE_LOCK),
                actor: actor.clone(),
            },
            None,
            PointerTypes::Refused,
        )?;

        // 7. The Resolved edges, each forward then reverse.
        //
        // Presence is decided by the edge's exact identity (`ResolvedIdentity`)
        // over ALL trusted forward rows of its source (retractions honoured), not by
        // the D3 fold's latest edge per key: an older lock replayed after a newer
        // one, or two declarations of one revision pinning the same target, would
        // otherwise be re-appended on every replay. The forward identities and the
        // reverse state are read once per source / target path per call and kept
        // up to date with this call's own appends.
        let mut edges_appended = 0;
        let mut reverse_repaired = 0;
        let mut reverse_states: BTreeMap<String, ReverseState> = BTreeMap::new();
        let total = edges.len();
        for (id, rel) in edges {
            let from = rel.from_entity.path.clone();
            let to = rel.to_entity.path.clone();
            let present = forward_ids.get(&from).is_some_and(|ids| ids.contains(&id));
            if !present {
                let [forward, reverse] = Self::resolved_edge_rows(rel, &actor);
                self.append_relation(forward)?;
                self.append_relation(reverse)?;
                forward_ids.entry(from.clone()).or_default().insert(id);
                if let Some(state) = reverse_states.get_mut(&to) {
                    state.insert((from, DEPENDS_ON.to_string()), (Some(true), Some(true)));
                }
                edges_appended += 1;
                continue;
            }
            if !reverse_states.contains_key(&to) {
                let state = self.reverse_state(&to)?;
                reverse_states.insert(to.clone(), state);
            }
            if !reverse_healthy(&reverse_states[&to], &from, DEPENDS_ON) {
                let [_, reverse] = Self::resolved_edge_rows(rel, &actor);
                self.append_relation(reverse)?;
                reverse_states
                    .entry(to)
                    .or_default()
                    .insert((from, DEPENDS_ON.to_string()), (Some(true), Some(true)));
                reverse_repaired += 1;
            }
        }
        Ok(LockRecorded {
            lock_path: lock_path.to_string(),
            revision: published.revision,
            digest,
            op_seq: published.op_seq,
            deduplicated: published.deduplicated,
            root: lock.root.clone(),
            entries: lock.entries.len(),
            edges: total,
            edges_appended,
            reverse_repaired,
            unresolvable: lock.unresolvable,
        })
    }

    /// Step 4's malformed-target rule: an optional declaration of a closure member
    /// whose target is neither a canonical path nor a `noetl://` reference joins
    /// `unresolvable` as `optional_missing`; a required one refuses the lock.
    fn with_malformed_declarations(
        lock: Lock,
        source: &StoreCandidates<'_>,
        resolved_at: i64,
    ) -> Result<Lock> {
        let mut extra = Vec::new();
        let mut pins: Vec<&Pinned> = lock.entries.iter().map(|e| &e.pin).collect();
        pins.sort_by(|a, b| (&a.path, a.revision).cmp(&(&b.path, b.revision)));
        pins.dedup();
        for pin in pins {
            let snap = source.snapshot(pin.path.as_str())?;
            for (written, spec) in snap
                .malformed
                .get(&pin.revision.get())
                .into_iter()
                .flatten()
            {
                if !spec.optional {
                    return Err(CatalogError::InvalidState(format!(
                        "lock refused: required dependency {written:?} of {pin} ({}) is \
                         neither a canonical catalog path nor a noetl:// reference",
                        spec.via
                    )));
                }
                extra.push(UnresolvedDep {
                    required_by: pin.clone(),
                    constraint: non_blank(written),
                    location: spec.via.clone(),
                    reason: UnresolvedReason::OptionalMissing,
                });
            }
            // A blank templated declaration is still a template: recorded, never
            // resolved, never refusing the lock, optional or not.
            for spec in snap
                .blank_templates
                .get(&pin.revision.get())
                .into_iter()
                .flatten()
            {
                extra.push(UnresolvedDep {
                    required_by: pin.clone(),
                    constraint: EMPTY_TARGET.to_string(),
                    location: spec.via.clone(),
                    reason: UnresolvedReason::Templated,
                });
            }
        }
        if extra.is_empty() {
            return Ok(lock);
        }
        let mut unresolvable = lock.unresolvable;
        unresolvable.extend(extra);
        Lock::build(lock.root, lock.entries, unresolvable, resolved_at)
            .map_err(|e| CatalogError::InvalidState(format!("lock refused: {e}")))
    }

    /// The `Resolved` edges of `lock`, in lock-entry order: one per (non-root
    /// entry, `required_by` path), carrying the declaring revision's own,
    /// **original** `DependencySpec` (D1): the declaration whose target is the
    /// entry's path and whose **effective** constraint ([`edge_constraint`], what
    /// the resolver saw) is the entry's; the smallest by role, `via`, flags, then
    /// original constraint when several.
    /// **Deduplicated** by exact identity ([`ResolvedIdentity`]), first occurrence
    /// kept, so one call never writes the same edge twice.
    fn resolved_edges(
        lock: &Lock,
        digest: &Digest,
        resolved_at: i64,
        source: &StoreCandidates<'_>,
    ) -> Result<Vec<Relation>> {
        let pins: BTreeMap<&CatalogPath, &Pinned> =
            lock.entries.iter().map(|e| (&e.pin.path, &e.pin)).collect();
        let mut out: Vec<Relation> = Vec::new();
        let mut seen: BTreeSet<(String, ResolvedIdentity)> = BTreeSet::new();
        for entry in &lock.entries {
            for r in &entry.required_by {
                let from = pins.get(r).copied().ok_or_else(|| {
                    CatalogError::InvalidState(format!("lock refused: {r} is not pinned"))
                })?;
                let snap = source.snapshot(from.path.as_str())?;
                // Matched on the EFFECTIVE constraint (what the resolver saw and
                // the entry records); the edge carries the ORIGINAL spec (D1).
                // One indexed lookup per edge (`PathSnapshot::path_decls`).
                let key: DeclKey = (
                    from.revision.get(),
                    entry.pin.path.to_string(),
                    entry.constraint.clone(),
                );
                let matching: Vec<&DependencySpec> =
                    snap.path_decls.get(&key).into_iter().flatten().collect();
                // The role check (§2.6): EVERY resolved declaration selecting this
                // pin must have a role that accepts the pin's resource type, not
                // only the one the edge carries. Refused before anything is
                // appended (this runs in step 5).
                if let Some(bad) = matching
                    .iter()
                    .filter(|s| !s.role.accepts_resource_type(&entry.pin.resource_type))
                    .min_by_key(|s| (s.role, s.via.clone()))
                {
                    return Err(CatalogError::InvalidState(format!(
                        "lock refused: dependency role {} does not accept resource type {} \
                         ({from} -> {}, {})",
                        bad.role, entry.pin.resource_type, entry.pin, bad.via
                    )));
                }
                let spec = matching
                    .into_iter()
                    .cloned()
                    .min_by_key(|s| {
                        (
                            s.role,
                            s.via.clone(),
                            s.optional,
                            s.templated,
                            serde_json::to_string(&s.constraint).unwrap_or_default(),
                        )
                    })
                    .ok_or_else(|| {
                        CatalogError::InvalidState(format!(
                            "lock refused: {from} declares no dependency on {} matching the \
                             lock entry",
                            entry.pin
                        ))
                    })?;
                let rel = Relation::new(
                    EntityRef::pinned(&from.resource_type, from.path.as_str(), from.revision.get()),
                    EntityRef::pinned(
                        &entry.pin.resource_type,
                        entry.pin.path.as_str(),
                        entry.pin.revision.get(),
                    ),
                    RelationKind::DependsOn(spec),
                    Provenance::Resolved {
                        at: resolved_at,
                        lock: digest.clone(),
                    },
                );
                let id = resolved_identity(&rel).ok_or_else(|| {
                    CatalogError::InvalidState(
                        "lock refused: a resolved edge without a pinned source".to_string(),
                    )
                })?;
                // Identities are per source path: key by it too.
                if seen.insert((from.path.to_string(), id)) {
                    out.push(rel);
                }
            }
        }
        Ok(out)
    }

    /// **The rows of one `Resolved` edge, in append order** (forward first, §3.4):
    /// the c2 `Asserted` row and its live `ReverseEdge` row, each with the envelope
    /// `actor` (§2.1). The single definition, so tests write exactly what
    /// [`Self::record_lock`] writes. Public only so the rollback-limit test
    /// (`tests/v1_reader_rejects_v2_records.rs`) checks the production rows; it
    /// appends nothing and validates nothing.
    #[doc(hidden)]
    pub fn resolved_edge_rows(rel: Relation, actor: &str) -> [RelationOp; 2] {
        let from = rel.from_entity.path.clone();
        let to = rel.to_entity.path.clone();
        let kind = rel.kind.discriminant().to_string();
        [
            RelationOp {
                op_seq: 0,
                from_path: from.clone(),
                op: RelationOpKind::Asserted(Box::new(rel)),
                actor: Some(actor.to_string()),
            },
            RelationOp {
                op_seq: 0,
                from_path: from.clone(),
                op: RelationOpKind::ReverseEdge {
                    index: edge_to_key(&to),
                    from_path: from,
                    kind,
                    live: true,
                },
                actor: Some(actor.to_string()),
            },
        ]
    }

    /// Whether the reverse index shows `(from, kind)` under `to` as it should after
    /// a `Resolved` edge (see [`reverse_healthy`]). Tests only: `record_lock` reads
    /// the reverse state once per target per call.
    #[cfg(test)]
    fn reverse_edge_healthy(&self, to: &str, from: &str, kind: &str) -> Result<bool> {
        Ok(reverse_healthy(&self.reverse_state(to)?, from, kind))
    }

    // --- closure ----------------------------------------------------------------

    /// **The forward dependency closure of one revision** (§3.3 "dependency
    /// closure", §4.3 `deps`; PR 14). No gate: reads whatever `CATALOG_V2_WRITES`
    /// says. Deterministic (every map is ordered, edges and leaves sorted).
    ///
    /// * `depth`: default 32 ([`catalog_model::graph::DEFAULT_GRAPH_DEPTH`]); more
    ///   than [`MAX_GRAPH_DEPTH`] is refused (`invalid identifier:`), never clamped.
    ///   At a node at the depth limit, an edge to a node **already in the answer**
    ///   is still listed (and a cycle it closes reported); only an edge that would
    ///   add a **new** node makes the answer `truncated` (that edge is not listed).
    ///   Its leaves (templated, `noetl://`, malformed, unselectable) are still
    ///   listed and never truncate.
    /// * Node cap [`MAX_GRAPH_NODES`] (4096): a new node past it is left out (with
    ///   its edge) and the answer is `truncated`. `complete = !truncated`.
    /// * [`GraphMode::Declared`]: breadth-first over the declared `depends_on`
    ///   (`Declared`/`Extracted` provenance) and `invokes` edges of each revision
    ///   (the D3 per-revision fold), each target **selected with the resolver's
    ///   §2.2 rules**: a target pinned by `to_entity.version` (a pinned `depends_on`
    ///   or `invokes`) as `{"revision":n}`, as [`Self::rdeps`] counts it and
    ///   [`Self::record_lock`] resolves it; else a `depends_on` by its constraint
    ///   and an `invokes` as latest. Templated, `noetl://`, malformed and
    ///   unselectable targets are listed in `unresolved` as leaves, never errors.
    ///   `Resolved` edges are not walked.
    /// * [`GraphMode::Locked`]: the nodes and edges of the lock document with that
    ///   digest at `lock_path(path)` whose root is `path@revision` (the lock is
    ///   authoritative, not the possibly-missing `Resolved` edges); edges carry
    ///   `Resolved { at: resolved_at, lock }` provenance and the lock's
    ///   `unresolvable` entries are the leaves. Locked edges have `role: None` and
    ///   `optional: false` (a lock entry records neither). An unknown digest is
    ///   `not found:`.
    ///   The explicit digest is a conservative choice (owner sign-off): there is no
    ///   "latest lock" selection.
    /// * Cycles (`invokes` recursion, or `depends_on` cycles a declaration may
    ///   contain) are reported in `cycles`, never refused.
    ///
    /// `path@revision` must be registered (`not found:`), `path` canonical
    /// (`invalid identifier:`). Cost: three indexed reads (c1, c3, c2) per path
    /// reached, plus the targets' reads for selection; under the API mutex.
    pub fn closure(
        &self,
        path: &str,
        revision: u32,
        mode: GraphMode,
        depth: Option<u32>,
    ) -> Result<DependencyClosure> {
        self.closure_capped(path, revision, mode, depth, MAX_GRAPH_NODES)
    }

    /// [`Self::closure`] with an explicit node cap. Private: the public queries
    /// always apply [`MAX_GRAPH_NODES`]; only the in-crate tests pass a smaller one.
    fn closure_capped(
        &self,
        path: &str,
        revision: u32,
        mode: GraphMode,
        depth: Option<u32>,
        max_nodes: usize,
    ) -> Result<DependencyClosure> {
        const WHAT: &str = "dependency closure";
        let limit = check_depth(depth, WHAT)?;
        let root = CatalogPath::parse(path)
            .map_err(|e| CatalogError::InvalidIdentifier(format!("{WHAT}: {e}")))?;
        let walk = match &mode {
            GraphMode::Declared => self.declared_walk(&root, revision, limit, max_nodes)?,
            GraphMode::Locked { lock_digest } => {
                self.locked_walk(&root, revision, lock_digest, limit, max_nodes)?
            }
        };
        let (nodes, edges, unresolved, cycles, depth_reached, truncated) = walk.finish();
        Ok(DependencyClosure {
            root: GraphNodeId::new(root.as_str(), Some(revision)),
            mode,
            depth_limit: limit,
            count: nodes.len(),
            edge_count: edges.len(),
            nodes,
            edges,
            unresolved,
            cycles,
            depth_reached,
            truncated,
            complete: !truncated,
        })
    }

    fn declared_walk(
        &self,
        root: &CatalogPath,
        revision: u32,
        limit: u32,
        max_nodes: usize,
    ) -> Result<Walk> {
        let source = StoreCandidates::new(self);
        let snap = source.snapshot(root.as_str())?;
        let Some(root_type) = snap.types.get(&revision).cloned() else {
            return Err(CatalogError::NotFound(format!(
                "dependency closure: {root}@{revision} is not registered"
            )));
        };
        let mut walk = Walk::new(
            max_nodes,
            GraphNode {
                path: root.to_string(),
                revision: Some(revision),
                resource_type: Some(root_type),
                depth: 0,
            },
        );
        let mut queue = VecDeque::from([(root.to_string(), revision, 0u32)]);
        while let Some((path, rev, depth)) = queue.pop_front() {
            let snap = source.snapshot(&path)?;
            let out: Vec<&RevisionEdge> = snap
                .edges
                .get(&rev)
                .into_iter()
                .flatten()
                .filter(|e| !e.is_resolved() && kind_label(&e.rel).is_some())
                .collect();
            // At the depth limit the leaves (templated, remote, malformed,
            // unselectable) are still listed — they add no node —, an edge to a
            // node already in the answer is still listed (a cycle it closes is
            // reported), and only an edge that would add a new node makes it
            // `truncated`.
            let at_limit = depth >= limit;
            let from = GraphNodeId::new(path.clone(), Some(rev));
            for e in out {
                let rel = &e.rel;
                let constraint = edge_constraint(rel);
                let spec = rel.kind.dependency();
                // A leaf's target renders exactly as the lock's
                // `UnresolvedDep.constraint` does, so both modes agree.
                let leaf = |reason, detail: Option<String>, target: String| GraphUnresolved {
                    from: from.clone(),
                    kind: kind_label(rel).unwrap_or_default().to_string(),
                    target,
                    constraint: Some(constraint.clone()),
                    location: spec.map(|s| s.via.clone()),
                    optional: spec.is_some_and(|s| s.optional),
                    reason,
                    detail,
                };
                let target = match &rel.kind {
                    RelationKind::DependsOn(_) => match declaration(rel) {
                        Some(Declaration::Dep(DeclaredDep {
                            target: DepTarget::Path(p),
                            ..
                        })) => p,
                        Some(Declaration::Dep(
                            d @ DeclaredDep {
                                target: DepTarget::Template(_),
                                ..
                            },
                        )) => {
                            walk.unresolved.push(leaf(
                                GraphUnresolvedReason::Templated,
                                None,
                                d.written(),
                            ));
                            continue;
                        }
                        Some(Declaration::BlankTemplate { .. }) => {
                            walk.unresolved.push(leaf(
                                GraphUnresolvedReason::Templated,
                                None,
                                EMPTY_TARGET.to_string(),
                            ));
                            continue;
                        }
                        // The peer URI verbatim (`DeclaredDep::written`, as the
                        // lock records it), never `uri@constraint`.
                        Some(Declaration::Dep(
                            d @ DeclaredDep {
                                target: DepTarget::RemotePeer(_),
                                ..
                            },
                        )) => {
                            walk.unresolved.push(leaf(
                                GraphUnresolvedReason::RemotePeer,
                                None,
                                d.written(),
                            ));
                            continue;
                        }
                        Some(Declaration::Malformed { written, .. }) => {
                            walk.unresolved.push(leaf(
                                GraphUnresolvedReason::InvalidTarget,
                                None,
                                non_blank(&written),
                            ));
                            continue;
                        }
                        None => {
                            walk.unresolved.push(leaf(
                                GraphUnresolvedReason::InvalidTarget,
                                None,
                                written(rel, &constraint),
                            ));
                            continue;
                        }
                    },
                    _ => match CatalogPath::parse(&rel.to_entity.path) {
                        Ok(p) => p,
                        Err(_) => {
                            walk.unresolved.push(leaf(
                                GraphUnresolvedReason::InvalidTarget,
                                None,
                                written(rel, &constraint),
                            ));
                            continue;
                        }
                    },
                };
                let tsnap = source.snapshot(target.as_str())?;
                let picked = match select_constraint(&tsnap.candidates, &target, &constraint) {
                    Ok(c) => c,
                    Err(err) => {
                        walk.unresolved.push(leaf(
                            if spec.is_some_and(|s| s.optional) {
                                GraphUnresolvedReason::OptionalMissing
                            } else {
                                GraphUnresolvedReason::Unselectable
                            },
                            Some(err.to_string()),
                            written(rel, &constraint),
                        ));
                        continue;
                    }
                };
                let to = GraphNode {
                    path: target.to_string(),
                    revision: Some(picked.revision.get()),
                    resource_type: Some(picked.resource_type.clone()),
                    depth: depth + 1,
                };
                let edge = graph_edge(from.clone(), to.id(), rel);
                if at_limit {
                    walk.reach_at_limit(&to.id(), edge);
                    continue;
                }
                if walk.reach(to.clone(), edge) {
                    queue.push_back((to.path, picked.revision.get(), depth + 1));
                }
            }
        }
        Ok(walk)
    }

    fn locked_walk(
        &self,
        root: &CatalogPath,
        revision: u32,
        lock_digest: &Digest,
        limit: u32,
        max_nodes: usize,
    ) -> Result<Walk> {
        let lp = lock_path(root).map_err(|e| {
            CatalogError::InvalidIdentifier(format!("dependency closure: lock path: {e}"))
        })?;
        let mut found: Option<Lock> = None;
        for view in self.revisions(lp.as_str())? {
            // Only a lock revision whose recorded digest is the asked one is parsed
            // (and its digest still re-checked below): never every lock revision
            // of the path per query.
            if !is_lock_type(&view.entity.resource_type)
                || view.canonical_digest.as_ref() != Some(lock_digest)
            {
                continue;
            }
            let Some(content) = view.entity.content.as_deref() else {
                continue;
            };
            let Ok(lock) = Lock::from_canonical_json(content) else {
                continue;
            };
            if lock.digest().ok().as_ref() == Some(lock_digest)
                && lock.root.path == *root
                && lock.root.revision.get() == revision
            {
                found = Some(lock);
                break;
            }
        }
        let Some(lock) = found else {
            return Err(CatalogError::NotFound(format!(
                "dependency closure: no lock with digest {lock_digest} for {root}@{revision} \
                 at {lp:?}"
            )));
        };
        let provenance = Provenance::Resolved {
            at: lock.resolved_at,
            lock: lock_digest.clone(),
        };
        let id = |p: &Pinned| GraphNodeId::new(p.path.as_str(), Some(p.revision.get()));
        let pins: BTreeMap<&CatalogPath, &Pinned> =
            lock.entries.iter().map(|e| (&e.pin.path, &e.pin)).collect();
        // required_by path → (entry pin, constraint), in entry order.
        let mut out: BTreeMap<&CatalogPath, Vec<(&Pinned, &Constraint)>> = BTreeMap::new();
        for e in &lock.entries {
            for r in &e.required_by {
                out.entry(r).or_default().push((&e.pin, &e.constraint));
            }
        }
        let mut leaves: BTreeMap<&CatalogPath, Vec<&UnresolvedDep>> = BTreeMap::new();
        for u in &lock.unresolvable {
            leaves.entry(&u.required_by.path).or_default().push(u);
        }
        let node = |p: &Pinned, depth| GraphNode {
            path: p.path.to_string(),
            revision: Some(p.revision.get()),
            resource_type: Some(p.resource_type.clone()),
            depth,
        };
        let mut walk = Walk::new(max_nodes, node(&lock.root, 0));
        let mut queue = VecDeque::from([(&lock.root, 0u32)]);
        while let Some((pin, depth)) = queue.pop_front() {
            let deps = out.get(&pin.path).cloned().unwrap_or_default();
            let unres = leaves.get(&pin.path).cloned().unwrap_or_default();
            // As in the declared walk: leaves are listed at the depth limit too, an
            // entry edge to a node already in the answer too, and only an entry
            // edge to a node left out makes the answer `truncated`.
            for u in unres {
                walk.unresolved.push(GraphUnresolved {
                    from: id(pin),
                    kind: DEPENDS_ON.to_string(),
                    target: u.constraint.clone(),
                    constraint: None,
                    location: Some(u.location.clone()),
                    optional: u.reason == UnresolvedReason::OptionalMissing,
                    reason: match u.reason {
                        UnresolvedReason::Templated => GraphUnresolvedReason::Templated,
                        UnresolvedReason::OptionalMissing => GraphUnresolvedReason::OptionalMissing,
                        UnresolvedReason::RemotePeer => GraphUnresolvedReason::RemotePeer,
                    },
                    detail: None,
                });
            }
            let at_limit = depth >= limit;
            for (to, constraint) in deps {
                let to = pins.get(&to.path).copied().unwrap_or(to);
                let edge = GraphEdge {
                    from: id(pin),
                    to: id(to),
                    kind: DEPENDS_ON.to_string(),
                    role: None,
                    constraint: Some(constraint.clone()),
                    // A lock entry records no `optional` flag (only the
                    // constraint); every recorded entry resolved, so `false`.
                    optional: false,
                    provenance: provenance.clone(),
                };
                if at_limit {
                    walk.reach_at_limit(&id(to), edge);
                    continue;
                }
                if walk.reach(node(to, depth + 1), edge) {
                    queue.push_back((to, depth + 1));
                }
            }
        }
        Ok(walk)
    }

    // --- rdeps ------------------------------------------------------------------

    /// **Reverse dependencies / impact** (§3.3 "reverse deps / impact", §4.3
    /// `rdeps`; PR 14): every revision that transitively `depends_on` or `invokes`
    /// `path` (or `path@revision`), breadth-first, with the same depth rules (default
    /// 32, more refused) and node cap (4096 → `truncated`) as [`Self::closure`]. No
    /// gate. Deterministic.
    ///
    /// * **Candidates** for one target are every source path its `\u{1}to/<path>`
    ///   reverse rows ever named (live or tombstoned) plus every source path with a
    ///   forward `depends_on`/`invokes` row naming it (an in-memory index of the c2
    ///   log, [`EdgeScan`], brought up to date **once per call** before the walk:
    ///   the first call after open scans the c2 log once in bounded batches, later
    ///   calls only what was appended since; each per-target lookup is then a
    ///   plain map read). Reverse rows are **never trusted alone**: each candidate
    ///   is confirmed against its D3 per-revision forward fold, so a stale or
    ///   missing reverse row (a crash between an edge's forward and reverse rows)
    ///   never changes the answer.
    /// * **Dependents are registered revisions**: an edge counts only when its
    ///   source `(path, revision)` has a `Registered` op; a raw or forged row from
    ///   a revision (or path) that was never registered adds no node.
    /// * **Which edges count**: declared `depends_on`, `invokes`, and `Resolved`
    ///   `depends_on` edges **only when trusted** (envelope actor; see the module
    ///   docs). `Observed` `depends_on` rows never count (not declarations).
    ///   Without a revision every edge to the path counts. With one, an edge whose
    ///   target is **pinned** (`to_entity.version`: a `Resolved` edge, a pinned
    ///   declaration, a pinned `invokes`) counts only when it pins that revision —
    ///   its constraint is not consulted; an **unpinned** declared `depends_on`
    ///   counts when its constraint **selects** that revision now (§2.2 rules); an
    ///   unpinned `invokes` when latest is that revision. Templated / `noetl://`
    ///   declarations name no local path and never count.
    /// * Nodes are `(path, revision)` of the dependent revisions; edges point from
    ///   the dependent to what it depends on. Asked without a revision, the root
    ///   node `(path, None)` stands for every revision of `path`: a revision of
    ///   `path` that depends on `path` is the root itself (listed once), reported as
    ///   the self-cycle `[path, path]`. Cycles are reported, never refused.
    ///
    /// `path` must be canonical (`invalid identifier:`); with a revision,
    /// `path@revision` must be registered (`not found:`). Cost per target: the
    /// reverse key read, one in-memory scan-index map read, and per candidate path
    /// its three indexed reads (once per call, cached; plus the target's for
    /// selection); under the API mutex. Once per call, before the walk, the
    /// [`EdgeScan`] index is brought up to date (one tail read per shard; the
    /// **first** `rdeps` after an open scans the whole c2 log once, every shard in
    /// batches of `REPAIR_SCAN_BATCH`; later calls only rows appended since) and
    /// its lock is held for the rest of the call.
    pub fn rdeps(
        &self,
        path: &str,
        revision: Option<u32>,
        depth: Option<u32>,
    ) -> Result<ReverseDependencies> {
        self.rdeps_walk(path, revision, depth, None, MAX_GRAPH_NODES)
    }

    /// **Reverse dependencies with a root-edge role filter** (PR 21b; the v2
    /// `rdeps?role=` read). Exactly [`Self::rdeps`] — same candidates, trust rules,
    /// depth rules, node cap, cycles and ordering — except that, with `root_role`
    /// set, only the **incoming edges adjacent to the root** are filtered: a
    /// dependent of the root counts only through a `depends_on` edge whose
    /// `DependencySpec.role` is `root_role` (an `invokes` edge carries no role, so it
    /// never matches). Every node reached that way is then walked **upstream through
    /// every edge**, whatever its role, so the answer is "everything impacted
    /// because this target is used as `<role>`". The caps apply to this filtered
    /// walk (never to an unfiltered answer pruned afterwards), so `truncated` /
    /// `complete` describe exactly what is returned. `None` is [`Self::rdeps`].
    ///
    /// Read-only and additive: no op, index or cache other than the existing
    /// [`EdgeScan`] is touched; [`Self::rdeps`] is unchanged.
    pub fn rdeps_with_root_role(
        &self,
        path: &str,
        revision: Option<u32>,
        depth: Option<u32>,
        root_role: Option<DepRole>,
    ) -> Result<ReverseDependencies> {
        self.rdeps_walk(path, revision, depth, root_role, MAX_GRAPH_NODES)
    }

    /// [`Self::rdeps`] with an explicit node cap. Private, like
    /// [`Self::closure_capped`].
    #[cfg(test)]
    fn rdeps_capped(
        &self,
        path: &str,
        revision: Option<u32>,
        depth: Option<u32>,
        max_nodes: usize,
    ) -> Result<ReverseDependencies> {
        self.rdeps_walk(path, revision, depth, None, max_nodes)
    }

    /// The one reverse walk behind [`Self::rdeps`] and
    /// [`Self::rdeps_with_root_role`] (see both).
    fn rdeps_walk(
        &self,
        path: &str,
        revision: Option<u32>,
        depth: Option<u32>,
        root_role: Option<DepRole>,
        max_nodes: usize,
    ) -> Result<ReverseDependencies> {
        const WHAT: &str = "reverse dependencies";
        let limit = check_depth(depth, WHAT)?;
        let root = CatalogPath::parse(path)
            .map_err(|e| CatalogError::InvalidIdentifier(format!("{WHAT}: {e}")))?;
        let source = StoreCandidates::new(self);
        let root_type = match revision {
            None => None,
            Some(r) => Some(
                source
                    .snapshot(root.as_str())?
                    .types
                    .get(&r)
                    .cloned()
                    .ok_or_else(|| {
                        CatalogError::NotFound(format!("{WHAT}: {root}@{r} is not registered"))
                    })?,
            ),
        };
        let root_node = GraphNode {
            path: root.to_string(),
            revision,
            resource_type: root_type,
            depth: 0,
        };
        // The scan index is brought up to date ONCE per call; every per-target
        // lookup below is then a plain map read under the held guard.
        let scan = self.edge_scan_refreshed()?;
        let mut walk = Walk::new(max_nodes, root_node.clone());
        let mut queue = VecDeque::from([(root.to_string(), revision, 0u32)]);
        while let Some((target, rev, depth)) = queue.pop_front() {
            let dependents = self.dependents_of(&source, &scan, &target, rev)?;
            // At the depth limit a dependent already in the answer still adds its
            // edge (and the cycle it closes); only a new one truncates.
            let at_limit = depth >= limit;
            let to = GraphNodeId::new(target.clone(), rev);
            // PR 21b: only the root is expanded at depth 0 (it is never re-queued: a
            // node already in the answer is not enqueued again), so this filters
            // exactly the root's incoming edges.
            let at_root = depth == 0;
            for (from_path, from_rev, from_type, rel) in dependents {
                if at_root && !role_matches(root_role, &rel) {
                    continue;
                }
                // Asked without a revision, the root node stands for every revision
                // of the root path: a dependent revision of the root path itself is
                // the root (no second node), so `p@n → p` is the self-cycle `[p, p]`.
                let node = if revision.is_none() && from_path == root.as_str() {
                    root_node.clone()
                } else {
                    GraphNode {
                        path: from_path.clone(),
                        revision: Some(from_rev),
                        resource_type: Some(from_type),
                        depth: depth + 1,
                    }
                };
                let edge = graph_edge(node.id(), to.clone(), &rel);
                if at_limit {
                    walk.reach_at_limit(&node.id(), edge);
                    continue;
                }
                if walk.reach(node, edge) {
                    queue.push_back((from_path, Some(from_rev), depth + 1));
                }
            }
        }
        let (nodes, edges, _, cycles, depth_reached, truncated) = walk.finish();
        Ok(ReverseDependencies {
            target: GraphNodeId::new(root.as_str(), revision),
            depth_limit: limit,
            count: nodes.len(),
            edge_count: edges.len(),
            nodes,
            edges,
            cycles,
            depth_reached,
            truncated,
            complete: !truncated,
        })
    }

    /// The confirmed dependents of `target` (`@rev`): `(from path, from revision,
    /// its resource type, the edge)`, sorted. A dependent is a **registered**
    /// revision: an edge whose source `(path, revision)` has no `Registered` op (a
    /// raw or forged row from a revision that was never registered) is ignored, so
    /// it never adds a phantom node.
    fn dependents_of(
        &self,
        source: &StoreCandidates<'_>,
        scan: &EdgeScan,
        target: &str,
        rev: Option<u32>,
    ) -> Result<Vec<Dependent>> {
        let mut candidates: BTreeSet<String> = self
            .relations
            .read_index_after(&edge_to_key(target), 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter_map(|o| match o.op {
                RelationOpKind::ReverseEdge { from_path, .. } => Some(from_path),
                RelationOpKind::Asserted(_) | RelationOpKind::Retracted { .. } => None,
            })
            .collect();
        candidates.extend(scan.by_target.get(target).into_iter().flatten().cloned());
        let target_path = CatalogPath::parse(target).ok();
        let mut out = Vec::new();
        for from in candidates {
            let snap = source.snapshot(&from)?;
            for (from_rev, edges) in &snap.edges {
                let Some(from_type) = snap.types.get(from_rev) else {
                    // Not a registered revision of `from`: no dependent.
                    continue;
                };
                for e in edges {
                    let rel = &e.rel;
                    if rel.to_entity.path != target || kind_label(rel).is_none() {
                        continue;
                    }
                    let counts = match rev {
                        None => match &rel.kind {
                            RelationKind::DependsOn(s) => !s.templated,
                            _ => true,
                        },
                        Some(r) => self.edge_selects(source, e, target_path.as_ref(), r)?,
                    };
                    if counts {
                        out.push((from.clone(), *from_rev, from_type.clone(), rel.clone()));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Whether one edge to `target` names revision `r` (see [`Self::rdeps`]).
    fn edge_selects(
        &self,
        source: &StoreCandidates<'_>,
        e: &RevisionEdge,
        target: Option<&CatalogPath>,
        r: u32,
    ) -> Result<bool> {
        let rel = &e.rel;
        if e.is_resolved() {
            return Ok(rel.to_entity.version == Some(r));
        }
        if matches!(&rel.kind, RelationKind::DependsOn(s) if s.templated) {
            return Ok(false);
        }
        // A pinned target (a pinned declaration or `invokes`) counts only for its
        // pinned revision; only an unpinned edge selects by its constraint.
        if let Some(n) = rel.to_entity.version {
            return Ok(n == r);
        }
        let constraint = match &rel.kind {
            RelationKind::DependsOn(s) => s.constraint.clone(),
            _ => Constraint::Any,
        };
        let Some(target) = target else {
            return Ok(false);
        };
        let snap = source.snapshot(target.as_str())?;
        Ok(select_constraint(&snap.candidates, target, &constraint)
            .is_ok_and(|c| c.revision.get() == r))
    }

    /// Bring [`EdgeScan`] (target path → the source paths of forward `depends_on` /
    /// `invokes` rows naming it, and the PR 15 lineage index) up to date with the
    /// c2 log and return it, locked: the first call after open scans c2 once in
    /// bounded batches, every later one reads only the ops after the watermark
    /// (one tail read per shard). Called once per `rdeps` (the caller holds the
    /// guard for the walk) and once per lineage write or read.
    pub(super) fn edge_scan_refreshed(&self) -> Result<MutexGuard<'_, EdgeScan>> {
        let mut scan = self
            .edge_scan
            .lock()
            .map_err(|_| CatalogError::Storage("edge scan cache lock poisoned".to_string()))?;
        let from = scan.watermark;
        let mut scanned_to = from;
        for shard in 0..self.shard_count {
            let mut cursor = from;
            loop {
                let batch = self
                    .relations
                    .read_partition_after_limited(shard, cursor, REPAIR_SCAN_BATCH)
                    .map_err(from_ehdb)?;
                let full = batch.len() >= REPAIR_SCAN_BATCH;
                for op in batch {
                    cursor = cursor.max(op.op_seq);
                    scanned_to = scanned_to.max(op.op_seq);
                    if let RelationOpKind::Asserted(r) = &op.op {
                        if kind_label(r).is_some() {
                            scan.by_target
                                .entry(r.to_entity.path.clone())
                                .or_default()
                                .insert(op.from_path.clone());
                        }
                    }
                    scan.lineage.apply(&op);
                }
                if !full {
                    break;
                }
            }
        }
        scan.watermark = scanned_to;
        Ok(scan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StoreConfig;
    use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
    use catalog_model::{DepRole, VersionSelector};

    const ACTOR: &str = "token:publish";

    fn open(root: &std::path::Path) -> CatalogStore {
        CatalogStore::open(&StoreConfig::new(root).with_v2_writes(true)).expect("open")
    }

    fn publish(s: &mut CatalogStore, path: &str) {
        let body = format!("path: {path}\n");
        s.publish(PublishRequest::new("playbook", path, body, MEDIA_TYPE_PLAYBOOK, ACTOR).unwrap())
            .unwrap();
    }

    fn spec(constraint: Constraint) -> DependencySpec {
        DependencySpec {
            constraint,
            role: DepRole::ChildPlaybook,
            optional: false,
            templated: false,
            via: "v".into(),
        }
    }

    fn declared(from: &str, to: &str, constraint: Constraint) -> Relation {
        Relation::new(
            EntityRef::pinned("playbook", from, 1),
            EntityRef::latest("playbook", to),
            RelationKind::DependsOn(spec(constraint)),
            Provenance::Declared,
        )
    }

    /// `ns/app` → `ns/lib` → `ns/util`, and `ns/app` → `ns/util`.
    fn seed(s: &mut CatalogStore) {
        for p in ["ns/app", "ns/lib", "ns/util"] {
            publish(s, p);
        }
        for (f, t) in [
            ("ns/app", "ns/lib"),
            ("ns/app", "ns/util"),
            ("ns/lib", "ns/util"),
        ] {
            s.assert_relation(declared(f, t, Constraint::Any)).unwrap();
        }
    }

    fn root() -> CatalogRef {
        CatalogRef::new(
            CatalogPath::parse("ns/app").unwrap(),
            VersionSelector::Latest,
        )
    }

    /// Every c2 row of the store (forward and reverse), via the partition scan.
    fn c2_rows(s: &CatalogStore) -> Vec<RelationOp> {
        s.relations.read_partition_after(0, 0).expect("scan")
    }

    /// **Round 2 (PR 15): `path_snapshot` drops lineage rows before cloning.** A
    /// playbook with many recorded executions (`produces` / `consumes` rows under
    /// its path, plus a retraction of one) has a snapshot whose folds equal the
    /// folds of its graph rows alone, contain no lineage kind, and are identical to
    /// the snapshot before any lineage was written; [`is_graph_op`] keeps exactly
    /// `depends_on` / `invokes` assertions and retractions.
    #[test]
    fn the_path_snapshot_skips_lineage_rows_and_keeps_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        seed(&mut s);
        s.assert_relation(Relation::new(
            EntityRef::pinned("playbook", "ns/app", 1),
            EntityRef::latest("playbook", "ns/other"),
            RelationKind::Invokes,
            Provenance::Declared,
        ))
        .unwrap();
        let before = s.path_snapshot("ns/app").unwrap();
        s.register_pointer(
            "dataset",
            "ns/datasets/out",
            &catalog_model::DatasetPointer::new(
                catalog_model::Locator::parse("s3://bkt/out").unwrap(),
            ),
            ACTOR,
        )
        .unwrap();
        for exec in 1..=40 {
            for kind in [RelationKind::Produces, RelationKind::Consumes] {
                s.record_observed_lineage(exec, ("ns/app", 1), ("ns/datasets/out", 1), kind, ACTOR)
                    .unwrap();
            }
        }
        s.retract_relation(
            "ns/app",
            EntityRef::pinned("dataset", "ns/datasets/out", 1),
            "consumes",
        )
        .unwrap();
        let all = s.forward_relation_ops("ns/app").unwrap();
        let graph: Vec<RelationOp> = all.iter().filter(|o| is_graph_op(o)).cloned().collect();
        assert!(
            all.len() >= graph.len() + 81,
            "{} vs {}",
            all.len(),
            graph.len()
        );
        assert!(graph.iter().all(|o| match &o.op {
            RelationOpKind::Asserted(r) => kind_label(r).is_some(),
            RelationOpKind::Retracted { kind, .. } => kind == DEPENDS_ON || kind == INVOKES,
            RelationOpKind::ReverseEdge { .. } => false,
        }));
        let after = s.path_snapshot("ns/app").unwrap();
        assert_eq!(after.edges, fold_revision_edges("ns/app", graph.clone()));
        assert_eq!(after.trusted, trusted_resolved_identities("ns/app", graph));
        assert_eq!(after.edges, before.edges);
        assert_eq!(after.trusted, before.trusted);
        assert!(after
            .edges
            .values()
            .flatten()
            .all(|e| kind_label(&e.rel).is_some()));
        assert_eq!(after.candidates.len(), before.candidates.len());
    }

    /// **Crash after the lock entity, before (most of) its edges**: the lock is
    /// published and only the first edge's forward row is written (its reverse row
    /// lost). The replay deduplicates the lock, appends the missing edges and
    /// re-appends only the lost reverse row; a second replay appends nothing.
    #[test]
    fn a_crash_after_the_lock_entity_is_completed_by_the_replay_which_self_heals() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        seed(&mut s);
        let at = 77;
        // What record_lock would write, built by the same internals.
        let (lock, edges) = {
            let source = StoreCandidates::new(&s);
            let lock = Resolver::default()
                .resolve(&root(), &source, at)
                .unwrap()
                .lock;
            let digest = lock.digest().unwrap();
            let edges = CatalogStore::resolved_edges(&lock, &digest, at, &source).unwrap();
            (lock, edges)
        };
        let digest = lock.digest().unwrap();
        assert_eq!(edges.len(), 3);
        let crashed = s
            .publish_or_import(
                PublishRequest {
                    resource_type: LOCK.into(),
                    path: lock.path().unwrap().to_string(),
                    content: lock.to_canonical_json().unwrap(),
                    entity_id: lock_entity_id(&digest),
                    meta: VersionMeta::new(digest.clone(), MEDIA_TYPE_LOCK),
                    actor: ACTOR.into(),
                },
                None,
                PointerTypes::Refused,
            )
            .unwrap();
        let [forward, _lost] = CatalogStore::resolved_edge_rows(edges[0].clone(), ACTOR);
        s.append_relation(forward).unwrap();

        let rec = s
            .record_lock(&root(), at, ACTOR, ResolveLimits::default())
            .unwrap();
        assert!(rec.deduplicated);
        assert_eq!((rec.revision, rec.op_seq), (1, crashed.op_seq));
        assert_eq!(rec.digest, digest);
        assert_eq!(rec.edges, 3);
        assert_eq!(rec.edges_appended, 2, "the two edges never written");
        assert_eq!(rec.reverse_repaired, 1, "the lost reverse row");

        // Every Resolved row and its reverse row carry the envelope actor.
        let rows = c2_rows(&s);
        let resolved: Vec<&RelationOp> = rows
            .iter()
            .filter(|o| match &o.op {
                RelationOpKind::Asserted(r) => {
                    matches!(r.discovered_by, Provenance::Resolved { .. })
                }
                _ => false,
            })
            .collect();
        assert_eq!(resolved.len(), 3);
        assert!(resolved.iter().all(|o| o.actor.as_deref() == Some(ACTOR)));
        let reverse_with_actor = rows
            .iter()
            .filter(|o| o.is_reverse_edge() && o.actor.as_deref() == Some(ACTOR))
            .count();
        assert_eq!(reverse_with_actor, 3);
        for e in &edges {
            assert!(s
                .reverse_edge_healthy(&e.to_entity.path, &e.from_entity.path, DEPENDS_ON)
                .unwrap());
        }

        // A second replay appends nothing at all.
        let before = c2_rows(&s).len();
        let again = s
            .record_lock(&root(), at, ACTOR, ResolveLimits::default())
            .unwrap();
        assert_eq!((again.edges_appended, again.reverse_repaired), (0, 0));
        assert_eq!(c2_rows(&s).len(), before);

        // A stale reverse row (a later actor-carrying tombstone, e.g. a crash
        // mid-way through some other writer's correction) is healed too.
        s.append_relation(RelationOp {
            op_seq: 0,
            from_path: "ns/lib".into(),
            op: RelationOpKind::ReverseEdge {
                index: edge_to_key("ns/util"),
                from_path: "ns/lib".into(),
                kind: DEPENDS_ON.into(),
                live: false,
            },
            actor: Some(ACTOR.into()),
        })
        .unwrap();
        let healed = s
            .record_lock(&root(), at, ACTOR, ResolveLimits::default())
            .unwrap();
        assert_eq!((healed.edges_appended, healed.reverse_repaired), (0, 1));
    }

    /// Reverse impact never trusts reverse rows alone: a dependent whose reverse
    /// row was lost (a crash between an edge's forward and reverse rows) is still
    /// found, a stale tombstone does not hide a live edge, and a stale live reverse
    /// row with no forward edge adds nothing.
    #[test]
    fn rdeps_is_exact_whatever_the_reverse_rows_say() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        for p in ["ns/t", "ns/a", "ns/b", "ns/c"] {
            publish(&mut s, p);
        }
        // ns/a: forward row only (reverse lost).
        s.append_relation(RelationOp {
            op_seq: 0,
            from_path: "ns/a".into(),
            op: RelationOpKind::Asserted(Box::new(declared("ns/a", "ns/t", Constraint::Any))),
            actor: None,
        })
        .unwrap();
        // ns/b: a live edge whose reverse row was tombstoned by mistake.
        s.assert_relation(declared("ns/b", "ns/t", Constraint::Any))
            .unwrap();
        s.write_reverse_edge("ns/t", "ns/b", DEPENDS_ON, false)
            .unwrap();
        // ns/c: a live reverse row and no forward edge.
        s.write_reverse_edge("ns/t", "ns/c", DEPENDS_ON, true)
            .unwrap();

        // The v1 reverse read shows the gaps…
        assert_eq!(
            s.relations_to("ns/t").unwrap(),
            vec![("ns/c".to_string(), DEPENDS_ON.to_string())]
        );
        // …the graph read does not.
        for rev in [None, Some(1)] {
            let r = s.rdeps("ns/t", rev, None).unwrap();
            let got: Vec<String> = r.nodes.iter().skip(1).map(|n| n.path.clone()).collect();
            assert_eq!(got, vec!["ns/a", "ns/b"], "{rev:?}");
        }
        // Appended after the first (cached) scan: still found incrementally.
        publish(&mut s, "ns/d");
        s.append_relation(RelationOp {
            op_seq: 0,
            from_path: "ns/d".into(),
            op: RelationOpKind::Asserted(Box::new(declared("ns/d", "ns/t", Constraint::Any))),
            actor: None,
        })
        .unwrap();
        assert_eq!(s.rdeps("ns/t", None, None).unwrap().count, 4);
    }

    /// **Review round 5:** a dependent must be a registered revision. Raw forward
    /// rows (with reverse rows, and an envelope actor on a `Resolved` one) from an
    /// unregistered revision of a registered path, and from a path that was never
    /// registered, add no phantom node, with or without a revision, transitively
    /// or not.
    #[test]
    fn rdeps_ignores_edges_from_unregistered_source_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        for p in ["ns/t", "ns/a", "ns/real"] {
            publish(&mut s, p);
        }
        s.assert_relation(declared("ns/real", "ns/t", Constraint::Any))
            .unwrap();
        let forged = |from: &str, rev: u32, to: &str, prov: Provenance| {
            let mut r = declared(from, to, Constraint::Any);
            r.from_entity.version = Some(rev);
            r.to_entity.version = Some(1);
            r.discovered_by = prov;
            r
        };
        let resolved = Provenance::Resolved {
            at: 1,
            lock: Digest::sha256(b"forged"),
        };
        // ns/a@7 (ns/a has only revision 1), ns/ghost@1 (never registered), and
        // ns/ghost@1 → ns/real (a phantom second-level dependent).
        for rel in [
            forged("ns/a", 7, "ns/t", Provenance::Declared),
            forged("ns/a", 7, "ns/t", resolved.clone()),
            forged("ns/ghost", 1, "ns/t", Provenance::Declared),
            forged("ns/ghost", 1, "ns/real", resolved),
        ] {
            let [forward, reverse] = CatalogStore::resolved_edge_rows(rel, ACTOR);
            s.append_relation(forward).unwrap();
            s.append_relation(reverse).unwrap();
        }
        for rev in [None, Some(1)] {
            let r = s.rdeps("ns/t", rev, None).unwrap();
            let got: Vec<(String, Option<u32>, Option<String>)> = r
                .nodes
                .iter()
                .skip(1)
                .map(|n| (n.path.clone(), n.revision, n.resource_type.clone()))
                .collect();
            assert_eq!(
                got,
                vec![("ns/real".to_string(), Some(1), Some("playbook".to_string()))],
                "{rev:?}"
            );
            assert_eq!(r.edge_count, 1, "{rev:?}");
        }
        let r = s.rdeps("ns/real", Some(1), None).unwrap();
        assert_eq!(r.count, 1, "only the root: ns/ghost@1 is not a dependent");
    }

    /// The D3 fold rules in isolation.
    #[test]
    fn the_per_revision_fold_keeps_revisions_apart_and_applies_retractions_and_trust() {
        let rel = |from_v: Option<u32>, to: &str, prov: Provenance| {
            let mut r = declared("a/b", to, Constraint::Any);
            r.from_entity.version = from_v;
            r.discovered_by = prov;
            r
        };
        let op = |r: Relation, actor: Option<&str>| RelationOp {
            op_seq: 0,
            from_path: "a/b".into(),
            op: RelationOpKind::Asserted(Box::new(r)),
            actor: actor.map(str::to_string),
        };
        let resolved = Provenance::Resolved {
            at: 1,
            lock: Digest::sha256(b"l"),
        };
        let ops = vec![
            op(rel(Some(1), "c/d", Provenance::Declared), None),
            op(rel(Some(2), "c/d", Provenance::Declared), None),
            op(rel(None, "c/e", Provenance::Declared), None),
            op(rel(Some(1), "c/f", resolved.clone()), None),
            op(rel(Some(2), "c/f", resolved.clone()), Some("t")),
            op(rel(Some(1), "c/g", Provenance::Declared), None),
            RelationOp {
                op_seq: 0,
                from_path: "a/b".into(),
                op: RelationOpKind::Retracted {
                    to: Box::new(EntityRef::latest("playbook", "c/g")),
                    kind: DEPENDS_ON.into(),
                },
                actor: None,
            },
        ];
        let f = fold_revision_edges("a/b", ops);
        let targets = |v: u32| -> Vec<(String, bool)> {
            f.get(&v)
                .into_iter()
                .flatten()
                .map(|e| (e.rel.to_entity.path.clone(), e.is_resolved()))
                .collect()
        };
        assert_eq!(targets(1), vec![("c/d".to_string(), false)]);
        assert_eq!(
            targets(2),
            vec![("c/d".to_string(), false), ("c/f".to_string(), true)]
        );
        assert_eq!(f.len(), 2, "the unpinned source belongs to no revision");
    }

    // --- Round-1 review regressions ----------------------------------------------

    /// Publish a revision of `path` with distinct content per `tag`; returns it.
    fn publish_v(s: &mut CatalogStore, path: &str, tag: &str) -> u32 {
        let body = format!("path: {path}\ntag: {tag}\n");
        s.publish(PublishRequest::new("playbook", path, body, MEDIA_TYPE_PLAYBOOK, ACTOR).unwrap())
            .unwrap()
            .revision
    }

    fn latest_ref(path: &str) -> CatalogRef {
        CatalogRef::new(CatalogPath::parse(path).unwrap(), VersionSelector::Latest)
    }

    fn record(s: &mut CatalogStore, path: &str, at: i64) -> LockRecorded {
        s.record_lock(&latest_ref(path), at, ACTOR, ResolveLimits::default())
            .unwrap()
    }

    fn templated_spec(via: &str) -> DependencySpec {
        let mut s = spec(Constraint::Any);
        s.templated = true;
        s.via = via.into();
        s
    }

    /// P1: an `Observed` `depends_on` row (execution evidence) is not a
    /// declaration: it neither supersedes the declared row with the same D3 key
    /// (closure, lock entries and `Resolved` specs keep the declared constraint)
    /// nor makes a dependent on its own.
    #[test]
    fn observed_depends_on_rows_are_never_declarations() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        publish_v(&mut s, "ns/app", "1");
        publish_v(&mut s, "ns/obs", "1");
        assert_eq!(publish_v(&mut s, "ns/c", "1"), 1);
        assert_eq!(publish_v(&mut s, "ns/c", "2"), 2);
        s.assert_relation(declared("ns/app", "ns/c", Constraint::Revision(1)))
            .unwrap();
        // Same D3 key (app@1 → ns/c latest), later in the log, Observed, `any`.
        let mut observed = declared("ns/app", "ns/c", Constraint::Any);
        observed.discovered_by = Provenance::Observed { execution_id: 9 };
        s.assert_relation(observed.clone()).unwrap();
        // ns/obs only ever *observed* calling ns/c.
        let mut only_observed = declared("ns/obs", "ns/c", Constraint::Any);
        only_observed.discovered_by = Provenance::Observed { execution_id: 9 };
        s.assert_relation(only_observed).unwrap();

        // The fold keeps the declaration.
        let fold = s.revision_edges("ns/app").unwrap();
        assert_eq!(fold[&1].len(), 1);
        assert_eq!(fold[&1][0].rel.discovered_by, Provenance::Declared);
        assert!(s.revision_edges("ns/obs").unwrap().is_empty());

        let c = s.closure("ns/app", 1, GraphMode::Declared, None).unwrap();
        let to: Vec<_> = c.edges.iter().map(|e| e.to.clone()).collect();
        assert_eq!(to, vec![GraphNodeId::new("ns/c", Some(1))]);
        assert_eq!(c.edges[0].provenance, Provenance::Declared);

        let rec = record(&mut s, "ns/app", 5);
        assert_eq!(rec.edges, 1);
        let lock_c2: Vec<Relation> = c2_rows(&s)
            .into_iter()
            .filter_map(|o| match o.op {
                RelationOpKind::Asserted(r)
                    if matches!(r.discovered_by, Provenance::Resolved { .. }) =>
                {
                    Some(*r)
                }
                _ => None,
            })
            .collect();
        assert_eq!(lock_c2.len(), 1);
        assert_eq!(lock_c2[0].to_entity.version, Some(1));
        assert_eq!(
            lock_c2[0].kind.dependency().unwrap().constraint,
            Constraint::Revision(1)
        );

        let r = s.rdeps("ns/c", None, None).unwrap();
        let from: BTreeSet<String> = r.nodes.iter().skip(1).map(|n| n.path.clone()).collect();
        assert_eq!(from, BTreeSet::from(["ns/app".to_string()]), "not ns/obs");
    }

    /// P1: replaying an **older** lock after a newer `resolved_at` was recorded
    /// appends nothing (its edges are present, just not the D3 fold's latest).
    #[test]
    fn replaying_an_older_lock_after_a_newer_one_appends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        seed(&mut s);
        let first = record(&mut s, "ns/app", 1);
        assert_eq!(first.edges_appended, 3);
        let second = record(&mut s, "ns/app", 2);
        assert_eq!((second.revision, second.edges_appended), (2, 3));
        for _ in 0..2 {
            for at in [1, 2] {
                let before = c2_rows(&s).len();
                let again = record(&mut s, "ns/app", at);
                assert!(again.deduplicated);
                assert_eq!(
                    (again.edges_appended, again.reverse_repaired),
                    (0, 0),
                    "at {at}"
                );
                assert_eq!(c2_rows(&s).len(), before, "at {at}");
            }
        }
    }

    /// P1/P2: one revision declaring the same target twice (unpinned `any` and
    /// pinned `{"revision":1}`) yields two `Resolved` edges with the same D3 key;
    /// both are written once and every replay appends nothing.
    #[test]
    fn a_double_declaration_of_one_target_is_recorded_once_and_replays_append_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        publish_v(&mut s, "ns/a", "1");
        publish_v(&mut s, "ns/c", "1");
        s.assert_relation(declared("ns/a", "ns/c", Constraint::Any))
            .unwrap();
        let mut pinned = declared("ns/a", "ns/c", Constraint::Revision(1));
        pinned.to_entity = EntityRef::pinned("playbook", "ns/c", 1);
        s.assert_relation(pinned).unwrap();

        let rec = record(&mut s, "ns/a", 3);
        assert_eq!(
            (rec.edges, rec.edges_appended, rec.reverse_repaired),
            (2, 2, 0)
        );
        for _ in 0..3 {
            let before = c2_rows(&s).len();
            let again = record(&mut s, "ns/a", 3);
            assert_eq!((again.edges_appended, again.reverse_repaired), (0, 0));
            assert_eq!(c2_rows(&s).len(), before);
        }
    }

    /// The per-call dedupe of the edges to write and the identity set honour a
    /// retraction: a retracted Resolved edge is re-appended by a replay, once.
    #[test]
    fn identities_honour_retractions_and_a_replay_restores_a_retracted_edge_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        seed(&mut s);
        record(&mut s, "ns/app", 1);
        // Retract ns/lib@1 → ns/util@1 (depends_on): the Resolved edge goes.
        s.append_relation(RelationOp {
            op_seq: 0,
            from_path: "ns/lib".into(),
            op: RelationOpKind::Retracted {
                to: Box::new(EntityRef::pinned("playbook", "ns/util", 1)),
                kind: DEPENDS_ON.into(),
            },
            actor: Some(ACTOR.into()),
        })
        .unwrap();
        assert!(s.resolved_identities("ns/lib").unwrap().is_empty());
        let again = record(&mut s, "ns/app", 1);
        assert_eq!(again.edges_appended, 1);
        let before = c2_rows(&s).len();
        let third = record(&mut s, "ns/app", 1);
        assert_eq!((third.edges_appended, third.reverse_repaired), (0, 0));
        assert_eq!(c2_rows(&s).len(), before);
    }

    /// P1: `rdeps(path, Some(n))` counts a pinned declaration only for its pinned
    /// revision, whatever its constraint selects; an unpinned one by selection.
    #[test]
    fn rdeps_with_a_revision_honours_a_pinned_declaration_target() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        publish_v(&mut s, "ns/t", "1");
        publish_v(&mut s, "ns/t", "2");
        publish_v(&mut s, "ns/pin", "1");
        publish_v(&mut s, "ns/any", "1");
        // Pinned to t@1, but with an `any` constraint (which selects t@2).
        let mut pinned = declared("ns/pin", "ns/t", Constraint::Any);
        pinned.to_entity = EntityRef::pinned("playbook", "ns/t", 1);
        s.assert_relation(pinned).unwrap();
        s.assert_relation(declared("ns/any", "ns/t", Constraint::Any))
            .unwrap();
        let deps = |s: &CatalogStore, rev| -> Vec<String> {
            s.rdeps("ns/t", Some(rev), None)
                .unwrap()
                .nodes
                .iter()
                .skip(1)
                .map(|n| n.path.clone())
                .collect()
        };
        assert_eq!(deps(&s, 1), vec!["ns/pin"]);
        assert_eq!(deps(&s, 2), vec!["ns/any"]);
    }

    /// P2: the node cap (in-crate only; the public queries always use 4,096)
    /// truncates closure and rdeps deterministically.
    #[test]
    fn the_node_cap_truncates_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        publish_v(&mut s, "ns/hub", "1");
        publish_v(&mut s, "ns/sink", "1");
        for i in 0..20 {
            let p = format!("ns/s{i:02}");
            publish_v(&mut s, &p, "1");
            s.assert_relation(declared("ns/hub", &p, Constraint::Any))
                .unwrap();
            s.assert_relation(declared(&p, "ns/sink", Constraint::Any))
                .unwrap();
        }
        let full = s.closure("ns/hub", 1, GraphMode::Declared, None).unwrap();
        assert_eq!(full.count, 22);
        assert!(full.complete);
        let capped = s
            .closure_capped("ns/hub", 1, GraphMode::Declared, None, 5)
            .unwrap();
        assert_eq!(capped.count, 5);
        assert!(capped.truncated && !capped.complete);
        assert_eq!(
            capped,
            s.closure_capped("ns/hub", 1, GraphMode::Declared, None, 5)
                .unwrap()
        );
        let r = s.rdeps_capped("ns/sink", None, None, 5).unwrap();
        assert_eq!(r.count, 5);
        assert!(r.truncated);
        assert_eq!(r, s.rdeps_capped("ns/sink", None, None, 5).unwrap());
        assert!(s.rdeps("ns/sink", None, None).unwrap().complete);
    }

    /// P3: a node at the depth limit whose only outgoing edges are leaves
    /// (templated, remote, malformed) does not truncate, in both modes; its leaves
    /// are listed. A followable edge at the limit still truncates.
    #[test]
    fn leaves_at_the_depth_limit_do_not_truncate() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        publish_v(&mut s, "ns/a", "1");
        publish_v(&mut s, "ns/b", "1");
        s.assert_relation(declared("ns/a", "ns/b", Constraint::Any))
            .unwrap();
        let mut t = declared("ns/b", "{{ ctx.x }}", Constraint::Any);
        t.kind = RelationKind::DependsOn(templated_spec("templ"));
        s.assert_relation(t).unwrap();
        s.assert_relation(declared("ns/b", "noetl://peer/ns/z", Constraint::Any))
            .unwrap();
        let mut m = declared("ns/b", "single", Constraint::Any);
        let mut ms = spec(Constraint::Any);
        ms.optional = true;
        m.kind = RelationKind::DependsOn(ms);
        s.assert_relation(m).unwrap();

        let c = s.closure("ns/a", 1, GraphMode::Declared, Some(1)).unwrap();
        assert_eq!((c.count, c.unresolved.len()), (2, 3));
        assert!(c.complete && !c.truncated, "{c:?}");
        let b = s.closure("ns/b", 1, GraphMode::Declared, Some(0)).unwrap();
        assert_eq!((b.count, b.unresolved.len()), (1, 3));
        assert!(b.complete);
        let a0 = s.closure("ns/a", 1, GraphMode::Declared, Some(0)).unwrap();
        assert!(a0.truncated, "a followable edge at the limit truncates");

        let rec = record(&mut s, "ns/a", 1);
        assert_eq!(rec.unresolvable.len(), 3);
        let locked = GraphMode::Locked {
            lock_digest: rec.digest.clone(),
        };
        let l = s.closure("ns/a", 1, locked.clone(), Some(1)).unwrap();
        assert_eq!((l.count, l.unresolved.len()), (2, 3));
        assert!(l.complete, "{l:?}");
        assert!(l.edges.iter().all(|e| !e.optional && e.role.is_none()));
        assert!(s.closure("ns/a", 1, locked, Some(0)).unwrap().truncated);
    }

    /// P3: `rdeps(p, None)` on a self-dependent `p` lists `p` once and reports the
    /// self-cycle; through another path the cycle closes on the root too.
    #[test]
    fn rdeps_without_a_revision_normalises_the_root_and_reports_self_cycles() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        publish_v(&mut s, "ns/p", "1");
        s.assert_relation(declared("ns/p", "ns/p", Constraint::Any))
            .unwrap();
        let r = s.rdeps("ns/p", None, None).unwrap();
        assert_eq!(r.count, 1, "{r:?}");
        assert_eq!(r.nodes[0].path, "ns/p");
        let root = GraphNodeId::new("ns/p", None);
        assert_eq!(r.cycles, vec![vec![root.clone(), root.clone()]]);
        assert!(r.complete);
        // With the revision, p@1 → p@1 is the same self-cycle.
        let r1 = s.rdeps("ns/p", Some(1), None).unwrap();
        assert_eq!(r1.count, 1);
        let p1 = GraphNodeId::new("ns/p", Some(1));
        assert_eq!(r1.cycles, vec![vec![p1.clone(), p1]]);

        // ns/q → ns/r → ns/q: rdeps(ns/q) closes the cycle on the root.
        publish_v(&mut s, "ns/q", "1");
        publish_v(&mut s, "ns/r", "1");
        s.assert_relation(declared("ns/q", "ns/r", Constraint::Any))
            .unwrap();
        s.assert_relation(declared("ns/r", "ns/q", Constraint::Any))
            .unwrap();
        let q = s.rdeps("ns/q", None, None).unwrap();
        let paths: Vec<String> = q.nodes.iter().map(|n| n.path.clone()).collect();
        assert_eq!(paths, vec!["ns/q", "ns/r"]);
        assert_eq!(q.cycles.len(), 1);
        assert_eq!(q.cycles[0].first(), Some(&GraphNodeId::new("ns/q", None)));
    }

    // --- Round-2 review regressions ----------------------------------------------

    fn ids(edges: &[GraphEdge]) -> Vec<(String, String)> {
        edges
            .iter()
            .map(|e| (e.from.to_string(), e.to.to_string()))
            .collect()
    }

    /// P2 (declared closure): at the depth limit an edge to a node already in the
    /// answer is listed and the cycle it closes reported, without truncating; an
    /// edge to a genuinely new node beyond the limit still truncates.
    #[test]
    fn declared_closure_lists_edges_to_known_nodes_at_the_depth_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        for p in ["ns/a", "ns/b", "ns/x", "ns/y", "ns/z"] {
            publish_v(&mut s, p, "1");
        }
        // ns/a → ns/b → ns/a: the cycle closes exactly at depth 1.
        s.assert_relation(declared("ns/a", "ns/b", Constraint::Any))
            .unwrap();
        s.assert_relation(declared("ns/b", "ns/a", Constraint::Any))
            .unwrap();
        let c = s.closure("ns/a", 1, GraphMode::Declared, Some(1)).unwrap();
        assert!(c.complete && !c.truncated, "{c:?}");
        assert_eq!((c.count, c.edge_count), (2, 2));
        let a1 = GraphNodeId::new("ns/a", Some(1));
        let b1 = GraphNodeId::new("ns/b", Some(1));
        assert!(c.edges.iter().any(|e| e.from == b1 && e.to == a1), "{c:?}");
        assert_eq!(c.cycles.len(), 1, "{c:?}");
        assert!(c.cycles[0].contains(&a1) && c.cycles[0].contains(&b1));
        // Unchanged with more depth.
        let deeper = s.closure("ns/a", 1, GraphMode::Declared, None).unwrap();
        assert_eq!((deeper.edges, deeper.cycles), (c.edges, c.cycles));

        // ns/x → ns/y → ns/z: ns/z is new beyond depth 1 → truncated, left out.
        s.assert_relation(declared("ns/x", "ns/y", Constraint::Any))
            .unwrap();
        s.assert_relation(declared("ns/y", "ns/z", Constraint::Any))
            .unwrap();
        let t = s.closure("ns/x", 1, GraphMode::Declared, Some(1)).unwrap();
        assert!(t.truncated && !t.complete, "{t:?}");
        assert_eq!((t.count, t.edge_count), (2, 1));
        assert!(t.nodes.iter().all(|n| n.path != "ns/z"));
    }

    /// P2 (locked closure): at the depth limit a lock entry edge to a node already
    /// in the answer (a diamond's shared node) is listed without truncating; one to
    /// a new node truncates. (The resolver refuses cycles, so a lock has none.)
    #[test]
    fn locked_closure_lists_edges_to_known_nodes_at_the_depth_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        seed(&mut s); // app → lib → util, app → util
        let rec = record(&mut s, "ns/app", 1);
        let locked = GraphMode::Locked {
            lock_digest: rec.digest.clone(),
        };
        let c = s.closure("ns/app", 1, locked.clone(), Some(1)).unwrap();
        assert!(c.complete && !c.truncated, "{c:?}");
        assert_eq!((c.count, c.edge_count), (3, 3));
        assert!(ids(&c.edges).contains(&("ns/lib@1".to_string(), "ns/util@1".to_string())));
        assert_eq!(c.edges, s.closure("ns/app", 1, locked, None).unwrap().edges);

        // ns/x → ns/y → ns/z: ns/z is new beyond depth 1.
        for p in ["ns/x", "ns/y", "ns/z"] {
            publish_v(&mut s, p, "1");
        }
        s.assert_relation(declared("ns/x", "ns/y", Constraint::Any))
            .unwrap();
        s.assert_relation(declared("ns/y", "ns/z", Constraint::Any))
            .unwrap();
        let rx = record(&mut s, "ns/x", 1);
        let t = s
            .closure(
                "ns/x",
                1,
                GraphMode::Locked {
                    lock_digest: rx.digest,
                },
                Some(1),
            )
            .unwrap();
        assert!(t.truncated && !t.complete, "{t:?}");
        assert_eq!((t.count, t.edge_count), (2, 1));
    }

    /// P2 (rdeps): at the depth limit a dependent already in the answer adds its
    /// edge and the cycle, without truncating; a new dependent truncates.
    #[test]
    fn rdeps_lists_edges_from_known_dependents_at_the_depth_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        for p in ["ns/a", "ns/b", "ns/c"] {
            publish_v(&mut s, p, "1");
        }
        // ns/a → ns/b → ns/a.
        s.assert_relation(declared("ns/a", "ns/b", Constraint::Any))
            .unwrap();
        s.assert_relation(declared("ns/b", "ns/a", Constraint::Any))
            .unwrap();
        for rev in [None, Some(1)] {
            let r = s.rdeps("ns/a", rev, Some(1)).unwrap();
            assert!(r.complete && !r.truncated, "{rev:?}: {r:?}");
            assert_eq!((r.count, r.edge_count), (2, 2), "{rev:?}: {r:?}");
            let root = GraphNodeId::new("ns/a", rev);
            let b1 = GraphNodeId::new("ns/b", Some(1));
            assert!(
                r.edges.iter().any(|e| e.from == root && e.to == b1),
                "{rev:?}: {r:?}"
            );
            assert_eq!(r.cycles.len(), 1, "{rev:?}: {r:?}");
            assert!(r.cycles[0].contains(&root) && r.cycles[0].contains(&b1));
        }
        // ns/c → ns/b: ns/c is a new dependent two hops from ns/a.
        s.assert_relation(declared("ns/c", "ns/b", Constraint::Any))
            .unwrap();
        let r = s.rdeps("ns/a", Some(1), Some(1)).unwrap();
        assert!(r.truncated && !r.complete, "{r:?}");
        assert_eq!(
            (r.count, r.edge_count),
            (2, 2),
            "the cycle edge kept, ns/c left out"
        );
        assert!(r.nodes.iter().all(|n| n.path != "ns/c"));
        let full = s.rdeps("ns/a", Some(1), Some(2)).unwrap();
        assert!(full.complete && full.count == 3, "{full:?}");
    }

    /// P3: the declared closure selects a **pinned** declared `depends_on` by its
    /// pin (`{"revision":n}`, as `invokes` does), whatever its constraint says, so
    /// it agrees with `rdeps(path, Some(n))`.
    #[test]
    fn the_declared_closure_honours_a_pinned_declaration_like_rdeps() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        publish_v(&mut s, "ns/t", "1");
        publish_v(&mut s, "ns/t", "2");
        publish_v(&mut s, "ns/pin", "1");
        publish_v(&mut s, "ns/any", "1");
        // Pinned to t@1 with an `any` constraint (which alone would select t@2).
        let mut pinned = declared("ns/pin", "ns/t", Constraint::Any);
        pinned.to_entity = EntityRef::pinned("playbook", "ns/t", 1);
        s.assert_relation(pinned).unwrap();
        s.assert_relation(declared("ns/any", "ns/t", Constraint::Any))
            .unwrap();

        let c = s.closure("ns/pin", 1, GraphMode::Declared, None).unwrap();
        assert_eq!(c.edges.len(), 1, "{c:?}");
        assert_eq!(c.edges[0].to, GraphNodeId::new("ns/t", Some(1)));
        assert_eq!(c.edges[0].constraint, Some(Constraint::Revision(1)));
        let r = s.rdeps("ns/t", Some(1), None).unwrap();
        assert!(r
            .edges
            .iter()
            .any(|e| e.from == GraphNodeId::new("ns/pin", Some(1))
                && e.constraint == Some(Constraint::Revision(1))));
        // The unpinned declaration still selects by its constraint.
        let a = s.closure("ns/any", 1, GraphMode::Declared, None).unwrap();
        assert_eq!(a.edges[0].to, GraphNodeId::new("ns/t", Some(2)));
        assert_eq!(a.edges[0].constraint, Some(Constraint::Any));
        // A pin to a missing revision is an unselectable leaf, never a fallback.
        publish_v(&mut s, "ns/gone", "1");
        let mut missing = declared("ns/gone", "ns/t", Constraint::Any);
        missing.to_entity = EntityRef::pinned("playbook", "ns/t", 9);
        s.assert_relation(missing).unwrap();
        let g = s.closure("ns/gone", 1, GraphMode::Declared, None).unwrap();
        assert!(g.edges.is_empty(), "{g:?}");
        assert_eq!(g.unresolved.len(), 1);
        assert_eq!(g.unresolved[0].reason, GraphUnresolvedReason::Unselectable);
        assert_eq!(g.unresolved[0].target, "ns/t@9");
    }

    /// P2 (round 6): an invalid path the digest index reports fails a bare-digest
    /// `record_lock` closed (D4), instead of being skipped so the digest resolves
    /// to the only valid path; nothing is appended.
    #[test]
    fn an_invalid_path_in_the_digest_index_refuses_a_bare_digest_lock() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        publish(&mut s, "ns/app");
        let digest = s
            .revision("ns/app", 1)
            .unwrap()
            .unwrap()
            .canonical_digest
            .unwrap();
        // Before the corruption the bare digest resolves (control).
        {
            let source = StoreCandidates::new(&s);
            assert_eq!(
                source.paths_with_digest(&digest),
                vec![CatalogPath::parse("ns/app").unwrap()]
            );
            assert!(source.take_error().is_none());
        }
        let bad = "Bad Path/x y";
        assert!(CatalogPath::parse(bad).is_err());
        s.append_entity(crate::datasets::revision_index_op(
            crate::datasets::digest_key(&digest),
            bad,
            1,
            ACTOR,
        ))
        .unwrap();
        let before = c2_rows(&s).len();
        let err = s
            .record_lock(
                &CatalogRef::bare_digest(digest.clone()),
                5,
                ACTOR,
                ResolveLimits::default(),
            )
            .unwrap_err();
        assert!(
            matches!(&err, CatalogError::InvalidState(m)
                if m.contains("invalid path") && m.contains(bad)),
            "{err}"
        );
        let lp = lock_path(&CatalogPath::parse("ns/app").unwrap()).unwrap();
        assert!(
            s.revisions(lp.as_str()).unwrap().is_empty(),
            "no lock written"
        );
        assert_eq!(c2_rows(&s).len(), before, "no edge written");
    }

    /// P3 (round 6): the snapshot's trusted `Resolved` identities (which
    /// `record_lock` step 7 reuses instead of re-reading c2) are exactly the
    /// identities one dedicated read of the source path's forward rows gives, and
    /// a replay still appends nothing.
    #[test]
    fn the_snapshot_carries_the_trusted_identities_step_7_needs() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        seed(&mut s);
        let rec = s
            .record_lock(&root(), 9, ACTOR, ResolveLimits::default())
            .unwrap();
        assert_eq!(rec.edges_appended, 3);
        for p in ["ns/app", "ns/lib", "ns/util"] {
            let snap = s.path_snapshot(p).unwrap();
            assert_eq!(snap.trusted, s.resolved_identities(p).unwrap(), "{p}");
        }
        assert_eq!(s.path_snapshot("ns/app").unwrap().trusted.len(), 2);
        assert_eq!(s.path_snapshot("ns/lib").unwrap().trusted.len(), 1);
        let again = s
            .record_lock(&root(), 9, ACTOR, ResolveLimits::default())
            .unwrap();
        assert!(again.deduplicated);
        assert_eq!((again.edges_appended, again.reverse_repaired), (0, 0));
    }

    /// P3: every lock-type check is ASCII case-insensitive.
    #[test]
    fn the_lock_type_check_ignores_ascii_case() {
        for t in ["lock", "LOCK", "Lock", "lOcK"] {
            assert!(is_lock_type(t), "{t}");
        }
        for t in ["playbook", "locks", "lock ", ""] {
            assert!(!is_lock_type(t), "{t}");
        }
    }

    // --- PR 21b: the root-edge role filter ------------------------------------------

    fn with_role(from: &str, to: &str, role: DepRole) -> Relation {
        let mut r = declared(from, to, Constraint::Any);
        let mut sp = spec(Constraint::Any);
        sp.role = role;
        r.kind = RelationKind::DependsOn(sp);
        r
    }

    fn node_paths(r: &ReverseDependencies) -> Vec<String> {
        r.nodes.iter().map(|n| n.path.clone()).collect()
    }

    fn cred_rdeps(
        s: &CatalogStore,
        rev: Option<u32>,
        d: Option<u32>,
        r: Option<DepRole>,
    ) -> ReverseDependencies {
        s.rdeps_with_root_role("ns/cred", rev, d, r).unwrap()
    }

    /// PR 21b: the role filter applies to the root's incoming edges only (an
    /// `invokes` edge never matches), every upstream edge is then walked whatever
    /// its role, no role is exactly `rdeps`, and the node cap applies to the
    /// filtered walk.
    #[test]
    fn the_root_role_filter_applies_to_the_first_hop_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        for p in ["ns/cred", "ns/a", "ns/b", "ns/top", "ns/inv", "ns/c2"] {
            publish_v(&mut s, p, "1");
        }
        // ns/a and ns/c2 use ns/cred as a credential; ns/b as a child playbook;
        // ns/inv invokes it. ns/top depends on ns/a as a child playbook (upstream).
        for rel in [
            with_role("ns/a", "ns/cred", DepRole::Credential),
            with_role("ns/c2", "ns/cred", DepRole::Credential),
            with_role("ns/b", "ns/cred", DepRole::ChildPlaybook),
            with_role("ns/top", "ns/a", DepRole::ChildPlaybook),
        ] {
            s.assert_relation(rel).unwrap();
        }
        s.assert_relation(Relation::new(
            EntityRef::pinned("playbook", "ns/inv", 1),
            EntityRef::latest("playbook", "ns/cred"),
            RelationKind::Invokes,
            Provenance::Declared,
        ))
        .unwrap();
        let all = s.rdeps("ns/cred", None, None).unwrap();
        assert_eq!(all.count, 6, "{all:?}");
        assert_eq!(cred_rdeps(&s, None, None, None), all);
        for rev in [None, Some(1)] {
            let cred = cred_rdeps(&s, rev, None, Some(DepRole::Credential));
            assert_eq!(
                node_paths(&cred),
                vec!["ns/cred", "ns/a", "ns/c2", "ns/top"],
                "{rev:?}"
            );
            assert!(cred.complete && !cred.truncated, "{cred:?}");
            assert_eq!(cred.edge_count, 3, "{cred:?}");
            let top = cred.edges.iter().find(|e| e.from.path == "ns/top");
            let role = top.and_then(|e| e.role);
            assert_eq!(role, Some(DepRole::ChildPlaybook), "upstream kept");
        }
        let child = cred_rdeps(&s, None, None, Some(DepRole::ChildPlaybook));
        assert_eq!(node_paths(&child), vec!["ns/cred", "ns/b"]);
        let none = cred_rdeps(&s, None, None, Some(DepRole::Dataset));
        assert_eq!((none.count, none.edge_count), (1, 0));
        assert!(none.complete);
        // The cap applies to the filtered walk: 2 nodes of the filtered 4.
        let capped = s
            .rdeps_walk("ns/cred", None, None, Some(DepRole::Credential), 2)
            .unwrap();
        assert_eq!(capped.count, 2, "{capped:?}");
        assert!(capped.truncated && !capped.complete);
        // The depth limit too: depth 1 leaves ns/top out.
        let shallow = cred_rdeps(&s, None, Some(1), Some(DepRole::Credential));
        assert_eq!(node_paths(&shallow), vec!["ns/cred", "ns/a", "ns/c2"]);
        assert!(shallow.truncated);
    }
}
