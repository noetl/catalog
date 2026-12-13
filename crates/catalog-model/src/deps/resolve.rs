//! The pure resolver: a root reference and a candidate set in, a [`Lock`] out
//! (design/unified-catalog.md §2.2, §2.6).
//!
//! Nothing here reads the store or writes anything. A [`CandidateSource`]
//! supplies, per path, every known revision as a [`Candidate`] (lifecycle,
//! archived flag, semver label, tags and declared dependencies); the store
//! (PR 14) builds one from its folds, and tests use [`CandidateSet`].
//!
//! # Selection (§2.2)
//!
//! | selector / constraint | candidates | winner |
//! | :-- | :-- | :-- |
//! | `Latest`, [`Constraint::Any`] | `Published` | highest revision |
//! | `Range`, [`Constraint::Semver`] | `Published`, `Deprecated`, with a matching semver | highest semver |
//! | `Revision(n)`, [`Constraint::Revision`] | every lifecycle state | revision `n` (`0` never matches) |
//! | `Digest(d)`, [`Constraint::Digest`] | every lifecycle state, **this path only** | the highest unarchived revision with digest `d` |
//! | `Semver(v)` (exact) | every lifecycle state | the revision labelled `v` |
//! | `Tag(t)`, [`Constraint::Tag`] | every lifecycle state | the revision carrying tag `t`, after `t` passes [`crate::ids::validate_tag_name`] |
//!
//! **Archived (v1 `Archived`) revisions are never selected by anything.** `Range`
//! and `Latest` never select `Draft` or `Yanked`, and `Latest` never selects
//! `Deprecated`. A root reference's `expect` digest must equal the selected
//! revision's digest; resolution fails otherwise and **never falls back** to
//! another revision. A bare digest root (no path) resolves only when exactly one
//! path has a resolvable revision with that digest; more is
//! [`SelectError::AmbiguousDigest`] listing the paths. When the root names a
//! `resource_type`, only candidates of that type are considered.
//!
//! ASSUMPTION (§2.2 is silent): an exact `Semver(v)` and a `Tag` resolve in
//! every lifecycle state, like `Revision`. A semver label is immutable and unique
//! per path (ADR-2), so it is an exact pin; a tag is an explicit operator
//! pointer, so a tag left on a yanked revision still names it (moving the tag is
//! how an operator changes what it means). §2.2 restricts only `Range` and
//! `Latest`.
//!
//! ASSUMPTION (§2.2 and §2.3 are silent on duplicates): one digest may label
//! several revisions of one path. Legacy catalogs have them (`entity.rs:71-75`,
//! and the overwrite gap PR 9 closes), so duplicates are not refused. A digest
//! selects one fixed winner: **the highest unarchived revision at that path
//! with that digest**, in every lifecycle state. Only when every revision with
//! the digest is archived does it fail, as for any archived pin. A bare digest
//! root uses the same rule per path, so a path counts once however many of its
//! revisions share the digest.
//!
//! Stored tag names that fail [`crate::ids::validate_tag_name`] are ignored: a
//! wanted tag is validated first, so they can never match. A *valid* tag on two
//! revisions of one path is refused as inconsistent, because a tag is one
//! `sys.tag.<name>` `Ref` attribute per path (§3.1) and so names one revision.
//! Semver labels must be unique per path ignoring build metadata (ADR-2;
//! build metadata has no precedence), so `1.0.0+a` and `1.0.0+b` on two
//! revisions are refused.
//!
//! # Closure
//!
//! From the root, a depth-first walk over `DependsOn` declarations, each node's
//! declarations sorted first, so the result never depends on candidate or
//! declaration order. For each declaration:
//!
//! * `templated` → [`UnresolvedReason::Templated`] (the target is the text as
//!   written, [`DepTarget::Template`]); excluded from the closure;
//! * a `noetl://` peer reference → [`UnresolvedReason::RemotePeer`];
//! * a local path that fails to resolve → [`UnresolvedReason::OptionalMissing`]
//!   when `optional`, otherwise [`ResolveError::RequiredDependency`] naming the
//!   dependency and its location (never moved to `unresolvable`);
//! * otherwise the selected revision joins the closure.
//!
//! A `DependsOn` cycle is refused with [`ResolveError::Cycle`] carrying the
//! cycle path, rotated to start at its smallest path and closed (`a → b → a`).
//! `Invokes` edges ([`Candidate::invokes`]) are not part of the lock; a cycle
//! through at least one of them, among closure members, is *reported* in
//! [`Resolution::invokes_cycles`] (recursive playbooks are allowed, §2.6).
//!
//! # Diamonds and conflicts
//!
//! ASSUMPTION (documented in §2.6's PR 8 note): **each declaration resolves
//! independently under the fixed §2.2 rules — no backtracking, no unification —
//! and a lock pins one revision per path.** When one path is reached through
//! several declarations:
//!
//! * if they select the same revision, the lock has one entry per distinct
//!   constraint, each listing every declaring path in `required_by` (identical
//!   constraints merge);
//! * if they select different revisions, resolution fails with
//!   [`ResolveError::Conflict`] naming both selections.
//!
//! Why: the `.noetl` bundle's `manifest.json` (`noetl-bundle/1`, §4.1: its
//! `playbooks[]` are unique by path with one `digest`, its `children[]` are by
//! path) and the server's per-execution pins both identify a child playbook by
//! path, so two revisions of one path in one lock would leave "which one runs"
//! undefined. Backtracking
//! to a revision every constraint accepts would make the winner depend on the
//! search, not on §2.2's fixed rules. Keeping one entry per constraint (rather
//! than one per path) preserves what each declaration asked for, which is what
//! `LockEntry.constraint` is for.
//!
//! # Limits
//!
//! [`ResolveLimits`]: at most [`DEFAULT_MAX_NODES`] (4096) distinct paths in a
//! closure, about 2.5× the whole expected catalog (§3.3), and a longest
//! `DependsOn` chain from the root of at most [`DEFAULT_MAX_DEPTH`] (32) edges,
//! the default depth cap of the closure queries (§3.3). A lock cannot be
//! truncated, so exceeding either is an error, not a partial lock.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use semver::{Comparator, Op, Version, VersionReq};

use super::lock::{constraint_key, is_valid_resource_type, topo_order};
use super::{
    Constraint, DepRole, DependencySpec, Lock, LockEntry, Pinned, UnresolvedDep, UnresolvedReason,
};
use crate::ids::{
    validate_tag_name, CatalogPath, CatalogRef, Digest, Revision, SourceRef, VersionSelector,
};
use crate::lifecycle::Lifecycle;
use crate::typed::ModelError;

/// Default cap on the distinct paths of one closure (module docs).
pub const DEFAULT_MAX_NODES: usize = 4096;

/// Default cap on the longest `DependsOn` chain from the root, in edges (§3.3).
pub const DEFAULT_MAX_DEPTH: usize = 32;

// ---------------------------------------------------------------------------
// Input: candidates
// ---------------------------------------------------------------------------

/// What a dependency declaration points at.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DepTarget {
    /// A local catalog path; the version comes from the spec's constraint.
    Path(CatalogPath),
    /// A `noetl://<peer>/…` reference: never resolved by the catalog (§2.2).
    RemotePeer(SourceRef),
    /// A templated reference, as written (`{{ ctx.selected_playbook }}`). Only
    /// valid with `spec.templated == true`, and the only target allowed then.
    Template(String),
}

/// One `DependsOn` declaration of a candidate: the edge payload plus its target.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeclaredDep {
    pub target: DepTarget,
    pub spec: DependencySpec,
}

impl DeclaredDep {
    /// A declaration on a local path.
    pub fn path(path: CatalogPath, spec: DependencySpec) -> Self {
        DeclaredDep {
            target: DepTarget::Path(path),
            spec,
        }
    }

    /// The reference as the source wrote it: the template text, the peer URI,
    /// or `path` / `path@<constraint>`.
    pub fn written(&self) -> String {
        match &self.target {
            DepTarget::Template(t) => t.clone(),
            DepTarget::RemotePeer(r) => r.to_string(),
            DepTarget::Path(p) => match &self.spec.constraint {
                Constraint::Any => p.to_string(),
                c => format!("{p}@{}", constraint_text(c)),
            },
        }
    }

    fn check(&self) -> Result<(), String> {
        match (&self.target, self.spec.templated) {
            (DepTarget::Template(t), true) if !t.trim().is_empty() => Ok(()),
            (DepTarget::Template(_), true) => Err("a templated dependency has empty text".into()),
            (DepTarget::Template(_), false) => {
                Err("a Template target requires spec.templated = true".into())
            }
            (_, true) => Err("spec.templated = true requires a Template target".into()),
            (DepTarget::RemotePeer(r), false) if r.scheme() != "noetl" => Err(format!(
                "a remote peer reference is noetl://, not {}://",
                r.scheme()
            )),
            _ => Ok(()),
        }
    }

    /// Declarations are walked in this order, so the result never depends on
    /// the order a source listed them in.
    fn sort_key(&self) -> (u8, String, String, DepRole, String, bool, bool) {
        let (kind, target) = match &self.target {
            DepTarget::Path(p) => (0, p.to_string()),
            DepTarget::RemotePeer(r) => (1, r.to_string()),
            DepTarget::Template(t) => (2, t.clone()),
        };
        (
            kind,
            target,
            constraint_key(&self.spec.constraint),
            self.spec.role,
            self.spec.via.clone(),
            self.spec.optional,
            self.spec.templated,
        )
    }
}

/// One known revision of one path, as the resolver needs to see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub resource_type: String,
    pub path: CatalogPath,
    pub revision: Revision,
    /// The digest a [`Pinned`] records (`meta.canonical_digest`).
    pub digest: Digest,
    pub semver: Option<Version>,
    pub lifecycle: Lifecycle,
    /// Legacy v1 `Archived` (not `Restored`): never resolvable (§2.2).
    pub archived: bool,
    /// Tag names (`sys.tag.<name>`) on this revision.
    pub tags: BTreeSet<String>,
    /// Its `DependsOn` declarations.
    pub dependencies: Vec<DeclaredDep>,
    /// Paths it `Invokes`: used only to report recursion (§2.6), never pinned.
    pub invokes: Vec<CatalogPath>,
}

impl Candidate {
    /// A `Published`, unarchived revision with no semver, tags or edges.
    pub fn new(
        resource_type: impl Into<String>,
        path: CatalogPath,
        revision: Revision,
        digest: Digest,
    ) -> Self {
        Candidate {
            resource_type: resource_type.into(),
            path,
            revision,
            digest,
            semver: None,
            lifecycle: Lifecycle::Published,
            archived: false,
            tags: BTreeSet::new(),
            dependencies: Vec::new(),
            invokes: Vec::new(),
        }
    }

    pub fn with_semver(mut self, v: Version) -> Self {
        self.semver = Some(v);
        self
    }

    pub fn with_lifecycle(mut self, l: Lifecycle) -> Self {
        self.lifecycle = l;
        self
    }

    pub fn archived(mut self) -> Self {
        self.archived = true;
        self
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.insert(tag.into());
        self
    }

    pub fn depends_on(mut self, dep: DeclaredDep) -> Self {
        self.dependencies.push(dep);
        self
    }

    pub fn invokes(mut self, path: CatalogPath) -> Self {
        self.invokes.push(path);
        self
    }

    /// This revision as a lock pin.
    pub fn pin(&self) -> Pinned {
        Pinned {
            resource_type: self.resource_type.clone(),
            path: self.path.clone(),
            revision: self.revision,
            digest: self.digest.clone(),
        }
    }
}

/// Where the resolver gets candidates from. Implementations may return
/// revisions in any order; the resolver sorts and validates them.
pub trait CandidateSource {
    /// Every known revision at `path`, archived ones included (the resolver
    /// excludes them). Empty when nothing is catalogued there.
    fn revisions(&self, path: &CatalogPath) -> Vec<Candidate>;

    /// Paths that may hold a revision with `digest` (the `\u{1}digest/` index,
    /// §3.1), for a bare digest root. A reported path without an unarchived
    /// revision carrying `digest` (of the root's type) is ignored, but every
    /// reported path's candidates are still validated: one that fails
    /// validation refuses the resolution with
    /// [`ResolveError::InvalidCandidate`] rather than being skipped, so an
    /// inconsistent path can never make an ambiguous digest look unique.
    fn paths_with_digest(&self, digest: &Digest) -> Vec<CatalogPath>;
}

/// An in-memory [`CandidateSource`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateSet {
    by_path: BTreeMap<CatalogPath, Vec<Candidate>>,
}

impl CandidateSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one revision. Nothing is checked here; the resolver validates each
    /// path's candidates when it first reads them.
    pub fn insert(&mut self, c: Candidate) {
        self.by_path.entry(c.path.clone()).or_default().push(c);
    }
}

impl FromIterator<Candidate> for CandidateSet {
    fn from_iter<I: IntoIterator<Item = Candidate>>(iter: I) -> Self {
        let mut s = CandidateSet::new();
        for c in iter {
            s.insert(c);
        }
        s
    }
}

impl CandidateSource for CandidateSet {
    fn revisions(&self, path: &CatalogPath) -> Vec<Candidate> {
        self.by_path.get(path).cloned().unwrap_or_default()
    }

    fn paths_with_digest(&self, digest: &Digest) -> Vec<CatalogPath> {
        self.by_path
            .iter()
            .filter(|(_, cs)| cs.iter().any(|c| c.digest == *digest))
            .map(|(p, _)| p.clone())
            .collect()
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why one selector or constraint selected nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SelectError {
    /// No revision is catalogued at the target (of the requested type).
    #[error("nothing is catalogued at '{target}'")]
    NotFound { target: String },
    /// Revisions exist but none is selectable.
    #[error("'{target}' has no revision selectable by {selector}: {reason}")]
    NoMatch {
        target: String,
        selector: String,
        reason: String,
    },
    /// A tag name that fails the checked tag rules never matches.
    #[error("'{target}': {reason}")]
    InvalidTag { target: String, reason: String },
    /// A bare digest matches a resolvable revision at more than one path.
    #[error(
        "bare digest {digest} is ambiguous: it matches {count} paths ({list}); qualify it as \
         <path>@{digest}",
        count = .paths.len(),
        list = join(.paths)
    )]
    AmbiguousDigest {
        digest: Digest,
        paths: Vec<CatalogPath>,
    },
    /// The selected revision's digest is not the reference's `expect`.
    #[error(
        "'{path}' selected revision {revision} with digest {actual}, but the reference expects \
         {expected}; resolution never falls back to another revision"
    )]
    ExpectMismatch {
        path: CatalogPath,
        revision: Revision,
        expected: Digest,
        actual: Digest,
    },
    /// The candidates themselves are inconsistent.
    #[error("invalid candidates for '{path}': {reason}")]
    InvalidCandidate { path: CatalogPath, reason: String },
}

/// Why a resolution was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResolveError {
    /// The root reference is malformed.
    #[error("invalid root reference: {0}")]
    InvalidRef(String),
    /// The root did not resolve.
    #[error("cannot resolve the root: {0}")]
    Root(#[source] SelectError),
    /// A required, non-templated, local dependency did not resolve (§2.6).
    #[error(
        "required dependency '{target}' of {required_by} ({location}) does not resolve: {source}"
    )]
    RequiredDependency {
        required_by: Box<Pinned>,
        location: String,
        target: String,
        source: Box<SelectError>,
    },
    /// A `DependsOn` cycle; `cycle` starts and ends at its smallest path.
    #[error("DependsOn cycle: {}", join_arrow(.cycle))]
    Cycle { cycle: Vec<CatalogPath> },
    /// Two declarations select different revisions of one path.
    #[error(
        "version conflict on '{path}': revision {first} ({first_by}) and revision {second} \
         ({second_by}); a lock pins one revision per path"
    )]
    Conflict {
        path: CatalogPath,
        first: Revision,
        first_by: String,
        second: Revision,
        second_by: String,
    },
    /// The candidates for a path are inconsistent.
    #[error("invalid candidates for '{path}': {reason}")]
    InvalidCandidate { path: CatalogPath, reason: String },
    /// More distinct paths than [`ResolveLimits::max_nodes`].
    #[error("the closure has more than {limit} paths")]
    TooManyNodes { limit: usize },
    /// A `DependsOn` chain longer than [`ResolveLimits::max_depth`].
    #[error("the longest DependsOn chain is {depth} edges, more than the {limit} limit")]
    TooDeep { depth: usize, limit: usize },
    /// The resolved closure does not make a valid lock (e.g. over the size cap).
    #[error("the resolved closure is not a valid lock: {0}")]
    Lock(#[from] ModelError),
}

fn join(paths: &[CatalogPath]) -> String {
    paths
        .iter()
        .map(CatalogPath::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn join_arrow(paths: &[CatalogPath]) -> String {
    paths
        .iter()
        .map(CatalogPath::as_str)
        .collect::<Vec<_>>()
        .join(" -> ")
}

// ---------------------------------------------------------------------------
// Selection
// ---------------------------------------------------------------------------

/// What a selector or constraint asks for, after classification.
enum Want<'a> {
    Latest,
    Revision(u32),
    Semver(&'a Version),
    Range(&'a VersionReq),
    Tag(&'a str),
    Digest(&'a Digest),
}

impl<'a> Want<'a> {
    fn of_selector(s: &'a VersionSelector) -> Self {
        match s {
            VersionSelector::Latest => Want::Latest,
            VersionSelector::Revision(r) => Want::Revision(r.get()),
            VersionSelector::Semver(v) => Want::Semver(v),
            VersionSelector::Range(r) => Want::Range(r),
            VersionSelector::Tag(t) => Want::Tag(t),
            VersionSelector::Digest(d) => Want::Digest(d),
        }
    }

    fn of_constraint(c: &'a Constraint) -> Self {
        match c {
            Constraint::Any => Want::Latest,
            Constraint::Revision(n) => Want::Revision(*n),
            Constraint::Semver(r) => Want::Range(r),
            Constraint::Tag(t) => Want::Tag(t),
            Constraint::Digest(d) => Want::Digest(d),
        }
    }

    fn describe(&self) -> String {
        match self {
            Want::Latest => "latest".into(),
            Want::Revision(n) => format!("revision {n}"),
            Want::Semver(v) => format!("semver {v}"),
            Want::Range(r) => format!("range {r}"),
            Want::Tag(t) => format!("tag '{t}'"),
            Want::Digest(d) => format!("digest {d}"),
        }
    }
}

/// Select from `candidates` (validated, any order) by the §2.2 rules.
fn select_in<'c>(
    candidates: &[&'c Candidate],
    target: &str,
    want: &Want<'_>,
) -> Result<&'c Candidate, SelectError> {
    if candidates.is_empty() {
        return Err(SelectError::NotFound {
            target: target.to_string(),
        });
    }
    let no_match = |reason: String| SelectError::NoMatch {
        target: target.to_string(),
        selector: want.describe(),
        reason,
    };
    // An exact pin: the one revision `pred` names, unless archived.
    let exact =
        |pred: &dyn Fn(&Candidate) -> bool, what: String| match candidates.iter().find(|c| pred(c))
        {
            None => Err(no_match(format!("no revision has {what}"))),
            Some(c) if c.archived => Err(no_match(format!(
                "revision {} ({what}) is archived, and archived revisions are not resolvable",
                c.revision
            ))),
            Some(c) => Ok(*c),
        };
    match want {
        Want::Latest => candidates
            .iter()
            .filter(|c| !c.archived && matches!(c.lifecycle, Lifecycle::Published))
            .max_by_key(|c| c.revision)
            .copied()
            .ok_or_else(|| {
                no_match(
                    "no published, unarchived revision (latest never selects draft, deprecated \
                     or yanked revisions)"
                        .into(),
                )
            }),
        Want::Revision(0) => Err(no_match("revision 0 never matches".into())),
        Want::Revision(n) => exact(&|c| c.revision.get() == *n, format!("revision {n}")),
        Want::Semver(v) => exact(&|c| c.semver.as_ref() == Some(*v), format!("semver {v}")),
        Want::Digest(d) => match highest_with_digest(candidates.iter().copied(), d) {
            Some(c) => Ok(c),
            None => exact(&|c| c.digest == **d, format!("digest {d}")),
        },
        Want::Tag(t) => {
            validate_tag_name(t).map_err(|e| SelectError::InvalidTag {
                target: target.to_string(),
                reason: format!("{e}; an invalid tag never matches"),
            })?;
            exact(&|c| c.tags.contains(*t), format!("tag '{t}'"))
        }
        Want::Range(req) => candidates
            .iter()
            .filter(|c| {
                !c.archived
                    && matches!(
                        c.lifecycle,
                        Lifecycle::Published | Lifecycle::Deprecated { .. }
                    )
            })
            .filter_map(|c| {
                c.semver
                    .as_ref()
                    .filter(|v| req.matches(v))
                    .map(|v| (v, *c))
            })
            .max_by(|a, b| a.0.cmp(b.0))
            .map(|(_, c)| c)
            .ok_or_else(|| {
                no_match(
                    "no published or deprecated, unarchived revision has a matching semver \
                     (ranges never select draft or yanked revisions)"
                        .into(),
                )
            }),
    }
}

/// The digest winner (module docs): the highest unarchived revision with `d`.
fn highest_with_digest<'c>(
    candidates: impl Iterator<Item = &'c Candidate>,
    d: &Digest,
) -> Option<&'c Candidate> {
    candidates
        .filter(|c| c.digest == *d && !c.archived)
        .max_by_key(|c| c.revision)
}

/// Check the revisions of one path: all at `path`, revision > 0, a valid
/// resource type and lifecycle, unique revisions, semvers unique ignoring build
/// metadata (ADR-2), and each valid tag on at most one revision; each
/// declaration's target agrees with its `templated` flag. Duplicate digests and
/// invalid stored tag names are allowed (module docs).
fn validate_candidates(path: &CatalogPath, cands: &[Candidate]) -> Result<(), String> {
    let mut revs = BTreeSet::new();
    let mut semvers: BTreeMap<(u64, u64, u64, &semver::Prerelease), &Version> = BTreeMap::new();
    let mut tags = BTreeSet::new();
    for c in cands {
        if c.path != *path {
            return Err(format!("a candidate for '{path}' is at '{}'", c.path));
        }
        if c.revision.get() == 0 {
            return Err("revision 0".into());
        }
        if !is_valid_resource_type(&c.resource_type) {
            return Err(format!(
                "revision {} has an invalid resource type",
                c.revision
            ));
        }
        c.lifecycle
            .validate()
            .map_err(|e| format!("revision {}: {e}", c.revision))?;
        if !revs.insert(c.revision) {
            return Err(format!("revision {} appears twice", c.revision));
        }
        if let Some(v) = &c.semver {
            if let Some(prev) = semvers.insert((v.major, v.minor, v.patch, &v.pre), v) {
                return Err(format!(
                    "semver {v} labels two revisions (as {prev} and {v}; build metadata does \
                     not distinguish semvers)"
                ));
            }
        }
        // An invalid stored tag can never match (a wanted tag is validated
        // first), so it is ignored rather than refusing the path.
        for t in c.tags.iter().filter(|t| validate_tag_name(t).is_ok()) {
            if !tags.insert(t) {
                return Err(format!("tag '{t}' is on two revisions"));
            }
        }
        for d in &c.dependencies {
            d.check().map_err(|e| {
                format!("revision {}, dependency at {}: {e}", c.revision, d.spec.via)
            })?;
        }
    }
    Ok(())
}

/// Select a revision of `path` by a [`VersionSelector`] (§2.2).
pub fn select_version<'c>(
    candidates: &'c [Candidate],
    path: &CatalogPath,
    selector: &VersionSelector,
) -> Result<&'c Candidate, SelectError> {
    select_public(candidates, path, &Want::of_selector(selector))
}

/// Select a revision of `path` by a dependency [`Constraint`] (§2.2, §2.6).
pub fn select_constraint<'c>(
    candidates: &'c [Candidate],
    path: &CatalogPath,
    constraint: &Constraint,
) -> Result<&'c Candidate, SelectError> {
    select_public(candidates, path, &Want::of_constraint(constraint))
}

fn select_public<'c>(
    candidates: &'c [Candidate],
    path: &CatalogPath,
    want: &Want<'_>,
) -> Result<&'c Candidate, SelectError> {
    validate_candidates(path, candidates).map_err(|reason| SelectError::InvalidCandidate {
        path: path.clone(),
        reason,
    })?;
    let refs: Vec<&Candidate> = candidates.iter().collect();
    select_in(&refs, path.as_str(), want)
}

// ---------------------------------------------------------------------------
// The resolver
// ---------------------------------------------------------------------------

/// Defensive caps (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolveLimits {
    /// Most distinct paths in a closure, the root included.
    pub max_nodes: usize,
    /// Longest `DependsOn` chain from the root, in edges.
    pub max_depth: usize,
}

impl Default for ResolveLimits {
    fn default() -> Self {
        ResolveLimits {
            max_nodes: DEFAULT_MAX_NODES,
            max_depth: DEFAULT_MAX_DEPTH,
        }
    }
}

/// A successful resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub lock: Lock,
    /// Cycles through at least one `Invokes` edge among closure members
    /// (allowed, reported; §2.6). One per strongly connected component: the
    /// shortest cycle through its smallest path, starting and ending there.
    /// Sorted.
    pub invokes_cycles: Vec<Vec<CatalogPath>>,
}

/// [`Resolver::resolve`] with [`ResolveLimits::default`].
pub fn resolve(
    root: &CatalogRef,
    source: &impl CandidateSource,
    resolved_at: i64,
) -> Result<Resolution, ResolveError> {
    Resolver::default().resolve(root, source, resolved_at)
}

/// The resolver, configured with its limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resolver {
    pub limits: ResolveLimits,
}

/// One closure member.
struct Node {
    cand: Candidate,
    on_stack: bool,
    /// How it was first selected, for conflict messages.
    first_by: String,
}

/// One frame of the explicit depth-first stack.
struct Frame {
    path: CatalogPath,
    deps: Vec<DeclaredDep>,
    next: usize,
}

impl Resolver {
    pub fn new(limits: ResolveLimits) -> Self {
        Resolver { limits }
    }

    /// Resolve `root` and its `DependsOn` closure into a [`Lock`] stamped with
    /// `resolved_at` (epoch micros). Pure and deterministic: the same inputs give
    /// byte-identical locks, whatever order the source lists candidates or
    /// declarations in.
    pub fn resolve(
        &self,
        root: &CatalogRef,
        source: &impl CandidateSource,
        resolved_at: i64,
    ) -> Result<Resolution, ResolveError> {
        let mut cache: BTreeMap<CatalogPath, Vec<Candidate>> = BTreeMap::new();
        let root_cand = resolve_root(root, source, &mut cache)?;
        let root_pin = root_cand.pin();
        let root_path = root_pin.path.clone();

        let mut nodes: BTreeMap<CatalogPath, Node> = BTreeMap::new();
        let mut entries: BTreeMap<(CatalogPath, String), LockEntry> = BTreeMap::new();
        let mut edges: BTreeMap<CatalogPath, BTreeSet<CatalogPath>> = BTreeMap::new();
        let mut unresolvable: Vec<UnresolvedDep> = Vec::new();

        if self.limits.max_nodes == 0 {
            return Err(ResolveError::TooManyNodes { limit: 0 });
        }
        let root_constraint = selector_constraint(&root.selector);
        entries.insert(
            (root_path.clone(), constraint_key(&root_constraint)),
            LockEntry {
                pin: root_pin.clone(),
                required_by: Vec::new(),
                constraint: root_constraint,
            },
        );
        let mut stack = vec![frame(&root_cand)];
        nodes.insert(
            root_path.clone(),
            Node {
                cand: root_cand,
                on_stack: true,
                first_by: format!("the root reference '{root}'"),
            },
        );

        while let Some(top) = stack.last_mut() {
            let Some(dep) = top.deps.get(top.next).cloned() else {
                let done = stack.pop().expect("the stack is not empty");
                nodes
                    .get_mut(&done.path)
                    .expect("every frame has a node")
                    .on_stack = false;
                continue;
            };
            top.next += 1;
            let from = top.path.clone();
            let from_pin = nodes[&from].cand.pin();
            let unresolved = |reason| UnresolvedDep {
                required_by: from_pin.clone(),
                constraint: dep.written(),
                location: dep.spec.via.clone(),
                reason,
            };
            let to = match &dep.target {
                DepTarget::Template(_) => {
                    unresolvable.push(unresolved(UnresolvedReason::Templated));
                    continue;
                }
                DepTarget::RemotePeer(_) => {
                    unresolvable.push(unresolved(UnresolvedReason::RemotePeer));
                    continue;
                }
                DepTarget::Path(p) => p,
            };
            let cands = fetch(&mut cache, source, to)?;
            let refs: Vec<&Candidate> = cands.iter().collect();
            let picked = match select_in(
                &refs,
                to.as_str(),
                &Want::of_constraint(&dep.spec.constraint),
            ) {
                Ok(c) => c.clone(),
                Err(_) if dep.spec.optional => {
                    unresolvable.push(unresolved(UnresolvedReason::OptionalMissing));
                    continue;
                }
                Err(source) => {
                    return Err(ResolveError::RequiredDependency {
                        required_by: Box::new(from_pin),
                        location: dep.spec.via.clone(),
                        target: dep.written(),
                        source: Box::new(source),
                    });
                }
            };
            let selected_by = format!(
                "selected by '{}' declared by {from_pin} ({})",
                dep.written(),
                dep.spec.via
            );
            if let Some(node) = nodes.get(to) {
                if node.cand.revision != picked.revision {
                    return Err(ResolveError::Conflict {
                        path: to.clone(),
                        first: node.cand.revision,
                        first_by: node.first_by.clone(),
                        second: picked.revision,
                        second_by: selected_by,
                    });
                }
                if node.on_stack {
                    let start = stack
                        .iter()
                        .position(|f| f.path == *to)
                        .expect("an on-stack node has a frame");
                    let members: Vec<CatalogPath> =
                        stack[start..].iter().map(|f| f.path.clone()).collect();
                    return Err(ResolveError::Cycle {
                        cycle: canonical_cycle(members),
                    });
                }
            } else {
                if nodes.len() >= self.limits.max_nodes {
                    return Err(ResolveError::TooManyNodes {
                        limit: self.limits.max_nodes,
                    });
                }
                stack.push(frame(&picked));
                nodes.insert(
                    to.clone(),
                    Node {
                        cand: picked.clone(),
                        on_stack: true,
                        first_by: selected_by,
                    },
                );
            }
            edges.entry(from.clone()).or_default().insert(to.clone());
            entries
                .entry((to.clone(), constraint_key(&dep.spec.constraint)))
                .or_insert_with(|| LockEntry {
                    pin: picked.pin(),
                    required_by: Vec::new(),
                    constraint: dep.spec.constraint.clone(),
                })
                .required_by
                .push(from);
        }

        let depth = longest_chain(&nodes, &edges, &root_path);
        if depth > self.limits.max_depth {
            return Err(ResolveError::TooDeep {
                depth,
                limit: self.limits.max_depth,
            });
        }
        let invokes_cycles = invokes_cycles(&nodes, &edges);
        let lock = Lock::build(
            root_pin,
            entries.into_values().collect(),
            unresolvable,
            resolved_at,
        )?;
        Ok(Resolution {
            lock,
            invokes_cycles,
        })
    }
}

fn frame(c: &Candidate) -> Frame {
    let mut deps = c.dependencies.clone();
    deps.sort_by_cached_key(DeclaredDep::sort_key);
    deps.dedup();
    Frame {
        path: c.path.clone(),
        deps,
        next: 0,
    }
}

/// The validated, revision-sorted candidates of `path`, read once.
fn fetch<'c>(
    cache: &'c mut BTreeMap<CatalogPath, Vec<Candidate>>,
    source: &impl CandidateSource,
    path: &CatalogPath,
) -> Result<&'c [Candidate], ResolveError> {
    if !cache.contains_key(path) {
        let mut cands = source.revisions(path);
        validate_candidates(path, &cands).map_err(|reason| ResolveError::InvalidCandidate {
            path: path.clone(),
            reason,
        })?;
        cands.sort_by_key(|c| c.revision);
        cache.insert(path.clone(), cands);
    }
    Ok(&cache[path])
}

fn resolve_root(
    root: &CatalogRef,
    source: &impl CandidateSource,
    cache: &mut BTreeMap<CatalogPath, Vec<Candidate>>,
) -> Result<Candidate, ResolveError> {
    if let (VersionSelector::Digest(d), Some(e)) = (&root.selector, &root.expect) {
        if d != e {
            return Err(ResolveError::InvalidRef(format!(
                "selects {d} but expects {e}; the reference can never resolve"
            )));
        }
    }
    let of_type = |c: &&Candidate| {
        root.resource_type
            .as_ref()
            .is_none_or(|t| c.resource_type == *t)
    };
    let want = Want::of_selector(&root.selector);
    let picked = match (&root.path, &root.selector) {
        (Some(p), _) => {
            let cands = fetch(cache, source, p)?;
            let refs: Vec<&Candidate> = cands.iter().filter(of_type).collect();
            select_in(&refs, p.as_str(), &want)
                .map_err(ResolveError::Root)?
                .clone()
        }
        (None, VersionSelector::Digest(d)) => {
            let mut paths = source.paths_with_digest(d);
            paths.sort();
            paths.dedup();
            let mut hits: Vec<Candidate> = Vec::new();
            for p in &paths {
                let cands = fetch(cache, source, p)?;
                if let Some(c) = highest_with_digest(cands.iter().filter(of_type), d) {
                    hits.push(c.clone());
                }
            }
            match hits.len() {
                0 => {
                    return Err(ResolveError::Root(SelectError::NotFound {
                        target: d.to_string(),
                    }))
                }
                1 => hits.pop().expect("one hit"),
                _ => {
                    return Err(ResolveError::Root(SelectError::AmbiguousDigest {
                        digest: d.clone(),
                        paths: hits.into_iter().map(|c| c.path).collect(),
                    }))
                }
            }
        }
        (None, sel) => {
            return Err(ResolveError::InvalidRef(format!(
                "a reference without a path must be a digest, not a {} selector",
                sel.kind()
            )))
        }
    };
    if let Some(expected) = &root.expect {
        if picked.digest != *expected {
            return Err(ResolveError::Root(SelectError::ExpectMismatch {
                path: picked.path.clone(),
                revision: picked.revision,
                expected: expected.clone(),
                actual: picked.digest.clone(),
            }));
        }
    }
    Ok(picked)
}

/// The root entry's constraint: what the root reference asked for. An exact
/// semver becomes `=MAJOR.MINOR.PATCH[-pre]` (a requirement cannot carry build
/// metadata). It is informational: the root's pin is authoritative, and
/// re-resolving `=x.y.z` as a range is not how the root was selected.
fn selector_constraint(s: &VersionSelector) -> Constraint {
    match s {
        VersionSelector::Latest => Constraint::Any,
        VersionSelector::Revision(r) => Constraint::Revision(r.get()),
        VersionSelector::Semver(v) => Constraint::Semver(VersionReq {
            comparators: vec![Comparator {
                op: Op::Exact,
                major: v.major,
                minor: Some(v.minor),
                patch: Some(v.patch),
                pre: v.pre.clone(),
            }],
        }),
        VersionSelector::Range(r) => Constraint::Semver(r.clone()),
        VersionSelector::Tag(t) => Constraint::Tag(t.clone()),
        VersionSelector::Digest(d) => Constraint::Digest(d.clone()),
    }
}

/// A constraint's text after `@`.
fn constraint_text(c: &Constraint) -> String {
    match c {
        Constraint::Any => "latest".into(),
        Constraint::Revision(n) => n.to_string(),
        Constraint::Semver(r) => r.to_string(),
        Constraint::Tag(t) => t.clone(),
        Constraint::Digest(d) => d.to_string(),
    }
}

/// Rotate a simple cycle to start at its smallest path, and close it.
fn canonical_cycle(mut members: Vec<CatalogPath>) -> Vec<CatalogPath> {
    let min = members
        .iter()
        .enumerate()
        .min_by(|a, b| a.1.cmp(b.1))
        .map(|(i, _)| i)
        .unwrap_or(0);
    members.rotate_left(min);
    if let Some(first) = members.first().cloned() {
        members.push(first);
    }
    members
}

/// Edges of the longest `DependsOn` chain from `root` (the graph is acyclic).
fn longest_chain(
    nodes: &BTreeMap<CatalogPath, Node>,
    edges: &BTreeMap<CatalogPath, BTreeSet<CatalogPath>>,
    root: &CatalogPath,
) -> usize {
    let set: BTreeSet<CatalogPath> = nodes.keys().cloned().collect();
    let order = topo_order(&set, edges).expect("a refused cycle never reaches here");
    let mut below: BTreeMap<&CatalogPath, usize> = BTreeMap::new();
    for n in &order {
        let d = edges
            .get(n)
            .into_iter()
            .flatten()
            .map(|m| below[m] + 1)
            .max()
            .unwrap_or(0);
        below.insert(n, d);
    }
    below.get(root).copied().unwrap_or(0)
}

/// Cycles through an `Invokes` edge among closure members (module docs). The
/// `DependsOn` subgraph is acyclic, so every cycle of the combined graph uses at
/// least one `Invokes` edge.
fn invokes_cycles(
    nodes: &BTreeMap<CatalogPath, Node>,
    dep_edges: &BTreeMap<CatalogPath, BTreeSet<CatalogPath>>,
) -> Vec<Vec<CatalogPath>> {
    let mut g: BTreeMap<&CatalogPath, BTreeSet<&CatalogPath>> =
        nodes.keys().map(|k| (k, BTreeSet::new())).collect();
    let mut any_invokes = false;
    for (from, node) in nodes {
        for to in &node.cand.invokes {
            if let Some((k, _)) = nodes.get_key_value(to) {
                g.get_mut(from).expect("a node").insert(k);
                any_invokes = true;
            }
        }
    }
    if !any_invokes {
        return Vec::new();
    }
    for (from, tos) in dep_edges {
        for to in tos {
            g.get_mut(from).expect("a node").insert(to);
        }
    }
    let mut out: Vec<Vec<CatalogPath>> = sccs(&g)
        .into_iter()
        .filter(|c| c.len() > 1 || g[c[0]].contains(c[0]))
        .map(|c| shortest_cycle(&g, &c))
        .collect();
    out.sort();
    out
}

/// Strongly connected components (Kosaraju, iterative, sorted neighbours), each
/// sorted ascending.
fn sccs<'a>(g: &BTreeMap<&'a CatalogPath, BTreeSet<&'a CatalogPath>>) -> Vec<Vec<&'a CatalogPath>> {
    let mut seen: BTreeSet<&CatalogPath> = BTreeSet::new();
    let mut finish: Vec<&CatalogPath> = Vec::new();
    for &start in g.keys() {
        if !seen.insert(start) {
            continue;
        }
        let mut stack: Vec<(&CatalogPath, Vec<&CatalogPath>)> =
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
    let mut rev: BTreeMap<&CatalogPath, Vec<&CatalogPath>> = BTreeMap::new();
    for (&from, tos) in g {
        for &to in tos {
            rev.entry(to).or_default().push(from);
        }
    }
    let mut assigned: BTreeSet<&CatalogPath> = BTreeSet::new();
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
        out.push(comp);
    }
    out
}

/// The shortest cycle through the smallest member of `comp`, within `comp`
/// (breadth-first, neighbours in order), as `[min, …, min]`.
fn shortest_cycle(
    g: &BTreeMap<&CatalogPath, BTreeSet<&CatalogPath>>,
    comp: &[&CatalogPath],
) -> Vec<CatalogPath> {
    let start = comp[0];
    let inside: BTreeSet<&CatalogPath> = comp.iter().copied().collect();
    let mut parent: BTreeMap<&CatalogPath, &CatalogPath> = BTreeMap::new();
    let mut queue = VecDeque::from([start]);
    while let Some(x) = queue.pop_front() {
        for &y in &g[x] {
            if y == start {
                let mut path = vec![start.clone()];
                let mut cur = x;
                let mut back = Vec::new();
                while cur != start {
                    back.push(cur.clone());
                    cur = parent[cur];
                }
                path.extend(back.into_iter().rev());
                path.push(start.clone());
                return path;
            }
            if inside.contains(y) && !parent.contains_key(y) && y != start {
                parent.insert(y, x);
                queue.push_back(y);
            }
        }
    }
    unreachable!("a strongly connected component with a cycle has one through every member")
}
