//! **Dependency graph queries and lock recording: request/response DTOs**
//! (design/unified-catalog.md §2.6, §3.2 `catalog.lock.recorded`, §3.3 "dependency
//! closure" / "reverse deps / impact"; roadmap PR 14).
//!
//! Pure, EHDB-free DTOs, like [`crate::publish`] and [`crate::tag`]. The semantics
//! (selection, depth cap, node cap, `truncated`, cycles, trust rules, the
//! `record_lock` order, crash ordering and replay self-heal) are documented on the
//! reference implementation, `catalog_store::CatalogStore::{closure, rdeps,
//! record_lock}`. They live here so a consumer (the PR 19/20 API, the PR 22 server
//! client) can name them without linking EHDB.
//!
//! ⚠ **None of these types is persisted.** `record_lock` writes only existing
//! shapes: a lock entity through the PR 12 publish rows and `DependsOn` edges with
//! `Provenance::Resolved` (each with the envelope `actor`).

use serde::{Deserialize, Serialize};

use crate::deps::{Constraint, DepRole, Pinned, UnresolvedDep};
use crate::ids::Digest;
use crate::relation::Provenance;

/// The default depth of [`DependencyClosure`] / [`ReverseDependencies`] (§3.3), in
/// edges from the root. Equal to [`crate::deps::DEFAULT_MAX_DEPTH`].
pub const DEFAULT_GRAPH_DEPTH: u32 = 32;

/// The largest depth a graph query accepts. A larger request is **refused**
/// (`invalid identifier:`), never clamped, so a caller never mistakes a capped
/// answer for the one it asked for.
pub const MAX_GRAPH_DEPTH: u32 = 32;

/// The node cap of a graph query: past it the answer is `truncated`. Equal to the
/// resolver's [`crate::deps::DEFAULT_MAX_NODES`] (about 2.5× the expected catalog).
pub const MAX_GRAPH_NODES: usize = crate::deps::DEFAULT_MAX_NODES;

/// Which edges a forward closure walks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum GraphMode {
    /// The declared `DependsOn` (`Declared`/`Extracted` provenance; `Observed`
    /// rows are execution evidence, never declarations) and `Invokes` edges of
    /// each revision, each target selected with the resolver's §2.2 rules.
    Declared,
    /// The closure recorded in the lock document with this digest at
    /// `lock_path(root)` (the lock is authoritative, not the `Resolved` edges).
    /// Its edges carry `role: None` and `optional: false`: a lock entry records
    /// only the pin and the constraint.
    Locked { lock_digest: Digest },
}

/// One node: a path and, when known, the revision. `revision` is `None` only for
/// the root of a reverse query asked without a revision.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct GraphNodeId {
    pub path: String,
    pub revision: Option<u32>,
}

impl GraphNodeId {
    pub fn new(path: impl Into<String>, revision: Option<u32>) -> Self {
        GraphNodeId {
            path: path.into(),
            revision,
        }
    }
}

impl std::fmt::Display for GraphNodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.revision {
            Some(r) => write!(f, "{}@{r}", self.path),
            None => write!(f, "{}", self.path),
        }
    }
}

/// One node of a graph answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphNode {
    pub path: String,
    pub revision: Option<u32>,
    /// The revision's recorded resource type (lowercase); `None` when unknown (a
    /// reverse root asked without a revision).
    pub resource_type: Option<String>,
    /// Edges from the root along the breadth-first walk (root = 0).
    pub depth: u32,
}

impl GraphNode {
    pub fn id(&self) -> GraphNodeId {
        GraphNodeId::new(self.path.clone(), self.revision)
    }
}

/// One edge of a graph answer: `from` depends on / invokes `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub from: GraphNodeId,
    pub to: GraphNodeId,
    /// The relation kind label: `depends_on` or `invokes`.
    pub kind: String,
    /// The `DependsOn` role; `None` for `invokes` and for locked-mode edges (a lock
    /// records the constraint, not the role).
    pub role: Option<DepRole>,
    /// What selected `to`: the declaration's constraint (`any` for an unpinned
    /// `invokes`, `{"revision":n}` for a pinned one).
    pub constraint: Option<Constraint>,
    /// The declaration's `DependencySpec.optional` (`false` for `invokes`).
    /// **Always `false` for locked-mode edges**: a lock entry records the pin and
    /// the constraint, not the flag, and every entry it lists did resolve (an
    /// optional dependency that did not is a leaf in `unresolved`).
    pub optional: bool,
    pub provenance: Provenance,
}

/// Why a forward closure lists a declaration as an unresolved leaf (never an error
/// in a query).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GraphUnresolvedReason {
    /// `templated: true`: recorded, never resolved.
    Templated,
    /// A `noetl://<peer>/…` reference: peer import is a server concern.
    RemotePeer,
    /// An optional dependency that did not resolve (locked mode: from the lock).
    OptionalMissing,
    /// The target is neither a canonical catalog path nor a `noetl://` reference.
    InvalidTarget,
    /// The target path selects no revision under the constraint (nothing
    /// catalogued, nothing selectable, or inconsistent candidates).
    Unselectable,
}

/// A declaration a forward closure could not follow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphUnresolved {
    pub from: GraphNodeId,
    /// `depends_on` or `invokes`.
    pub kind: String,
    /// The target as written (template text, peer URI verbatim whatever its
    /// constraint, `path[@constraint]`; a blank target is `<empty>`), rendered as
    /// the lock's `UnresolvedDep.constraint` so both modes agree.
    pub target: String,
    pub constraint: Option<Constraint>,
    /// `DependencySpec.via`, when the declaration has one.
    pub location: Option<String>,
    pub optional: bool,
    pub reason: GraphUnresolvedReason,
    /// A short explanation (for `unselectable`, the selection error).
    pub detail: Option<String>,
}

/// **The forward dependency closure** of one revision (§3.3, §4.3 `deps`): the full
/// answer up to the depth and node caps, never a page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependencyClosure {
    pub root: GraphNodeId,
    pub mode: GraphMode,
    /// The depth the walk was limited to.
    pub depth_limit: u32,
    /// Sorted by `(depth, path, revision)`; the root first.
    pub nodes: Vec<GraphNode>,
    /// Sorted by `(from, to, kind, …)`.
    pub edges: Vec<GraphEdge>,
    /// Leaves the walk could not follow (templated, remote, unselectable …).
    pub unresolved: Vec<GraphUnresolved>,
    /// Cycles among the listed nodes (reported, never refused): one per strongly
    /// connected component, the shortest cycle through its smallest node, closed.
    pub cycles: Vec<Vec<GraphNodeId>>,
    /// The largest node depth reached.
    pub depth_reached: u32,
    /// `nodes.len()`.
    pub count: usize,
    /// `edges.len()`.
    pub edge_count: usize,
    /// True when the depth or node cap left something out.
    pub truncated: bool,
    /// `!truncated`.
    pub complete: bool,
}

/// **Reverse dependencies / impact** of a path or one revision (§3.3, §4.3 `rdeps`):
/// every revision that (transitively) depends on or invokes it, up to the caps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReverseDependencies {
    pub target: GraphNodeId,
    pub depth_limit: u32,
    /// Sorted by `(depth, path, revision)`; the target first.
    pub nodes: Vec<GraphNode>,
    /// `from` (a dependent revision) → `to` (what it depends on).
    pub edges: Vec<GraphEdge>,
    pub cycles: Vec<Vec<GraphNodeId>>,
    pub depth_reached: u32,
    pub count: usize,
    pub edge_count: usize,
    pub truncated: bool,
    pub complete: bool,
}

/// What one `record_lock` did (§3.2 `catalog.lock.recorded`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockRecorded {
    /// `<ns>/locks/<root rest>`.
    pub lock_path: String,
    /// The lock entity's revision (newly allocated, or the existing one).
    pub revision: u32,
    /// The lock digest (= the entity's `content_sha256` = its canonical digest).
    pub digest: Digest,
    /// The forward `Registered` op of the lock entity (the original one when
    /// `deduplicated`).
    pub op_seq: u64,
    /// True when the same lock content was already recorded at the lock path at a
    /// live (not yanked, not archived) revision, per PR 12 publish semantics;
    /// after that revision is yanked or archived, the same content is recorded as
    /// a new revision (`false`).
    pub deduplicated: bool,
    pub root: Pinned,
    /// Lock entries, the root's included.
    pub entries: usize,
    /// One `Resolved` edge per (non-root entry, `required_by` path), deduplicated
    /// by exact edge identity.
    pub edges: usize,
    /// Forward `Resolved` rows appended by this call (each with its reverse row).
    pub edges_appended: usize,
    /// Corrective reverse rows appended for edges whose forward row was already
    /// present (the replay self-heal).
    pub reverse_repaired: usize,
    /// The lock's `unresolvable` list (templated, optional-missing, remote-peer).
    pub unresolvable: Vec<UnresolvedDep>,
}
