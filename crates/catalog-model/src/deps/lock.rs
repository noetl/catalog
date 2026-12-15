//! [`Lock`]: the canonical, content-addressed record of one resolved closure
//! (design/unified-catalog.md §2.6).
//!
//! Pure and in-memory. **Nothing here writes a lock** (the store's `record_lock`
//! and its `Provenance::Resolved` edges, PR 14, do); this module fixes the document's shape,
//! its invariants and its byte encoding, so the store and the API later persist
//! and serve exactly what [`crate::deps::resolve()`] produced.
//!
//! ⚠⚠ **A lock's bytes are its identity.** The content is the canonical JSON
//! ([`crate::ids::canonical_json`]: sorted keys, no whitespace) and the lock's
//! digest is the sha256 of those bytes, which is also the entity's
//! `content_sha256` (§2.6). Field names, enum spellings and the ordering rules
//! below are therefore a persisted format: changing any of them changes every
//! lock digest. `tests/deps_lock.rs` pins golden bytes and a golden digest.
//!
//! Wire form (JSON, keys shown sorted as written):
//!
//! ```text
//! Lock           {"entries":[<LockEntry>…],"format":"noetl-lock/1","resolved_at":<i64>,
//!                 "resolver":"<semver>","root":<Pinned>,"unresolvable":[<UnresolvedDep>…]}
//! Pinned         {"digest":"sha256:…","path":"ns/a","resource_type":"playbook","revision":3}
//! LockEntry      {"constraint":<Constraint>,"pin":<Pinned>,"required_by":["ns/root",…]}
//! UnresolvedDep  {"constraint":"{{ ctx.x }}","location":"…","reason":<UnresolvedReason>,
//!                 "required_by":<Pinned>}
//! UnresolvedReason  "templated" | "optional_missing" | "remote_peer"
//! ```
//!
//! # Invariants ([`Lock::validate`]; deserialization enforces them too)
//!
//! * `format` is [`LOCK_FORMAT`]; `resolver` is a semver (the [`crate::MODEL_VERSION`]
//!   that resolved it, so a lock written by an older model still reads);
//!   `resolved_at` (epoch micros) is not negative.
//! * **One revision per path.** Every entry for a path pins the same revision and
//!   digest. A path may have several entries, one per distinct constraint that
//!   selected it (the diamond rule, see the [`crate::deps`] docs), never two with
//!   the same constraint.
//! * **Entries are in canonical topological order, root last.** The order is
//!   fully determined by the content: dependencies before dependents (an entry's
//!   `required_by` paths come later), ties broken by the smallest path first
//!   (Kahn's algorithm), and the entries of one path ordered by the canonical JSON
//!   of their constraint. The last entry pins [`Lock::root`] and has an empty
//!   `required_by`; every other entry has a non-empty one, its paths sorted,
//!   deduplicated, present in the lock and never its own path. So the closure is
//!   acyclic and every entry is reachable from the root. Requiring *the* canonical
//!   order (not just *a* topological order) makes equal closures byte-equal, so
//!   their digests deduplicate.
//! * An entry's constraint agrees with its pin: `{"revision":n}` pins revision
//!   `n` (so never `0`), `{"digest":d}` pins digest `d`, a tag is a valid tag name.
//! * `unresolvable` lists each dependency the lock does not cover, sorted by
//!   `(required_by.path, required_by.revision, location, constraint, reason)`
//!   without duplicates; `required_by` is a version pinned by an entry, and the
//!   constraint text is not empty.
//! * At most [`MAX_LOCK_ENTRIES`] entries, [`MAX_LOCK_UNRESOLVABLE`] unresolvable
//!   dependencies and [`MAX_LOCK_CONTENT_BYTES`] of canonical JSON.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Constraint;
use crate::ids::{canonical_json, validate_tag_name, CatalogPath, Digest, IdError, Revision};
use crate::typed::ModelError;
use crate::MODEL_VERSION;

/// The only lock format (§2.6).
pub const LOCK_FORMAT: &str = "noetl-lock/1";

/// The type segment of a lock path: `<ns>/locks/<root path without its ns>`.
pub const LOCKS_SEGMENT: &str = "locks";

/// Largest accepted lock content (canonical JSON), checked before parsing and on
/// every validation. 8 MiB holds a closure of the whole expected catalog (about
/// 1,600 resources, §3.3) many times over; anything bigger is refused rather
/// than parsed.
pub const MAX_LOCK_CONTENT_BYTES: usize = 8 * 1024 * 1024;

/// Most entries a lock may carry: four per node at the resolver's default node
/// cap ([`super::DEFAULT_MAX_NODES`]).
pub const MAX_LOCK_ENTRIES: usize = 16_384;

/// Most unresolvable dependencies a lock may list.
pub const MAX_LOCK_UNRESOLVABLE: usize = 16_384;

/// Longest accepted resource type name in a [`Pinned`].
pub const MAX_RESOURCE_TYPE_BYTES: usize = 64;

// ---------------------------------------------------------------------------
// Pinned, LockEntry, UnresolvedDep
// ---------------------------------------------------------------------------

/// One exact version: type, path, revision and the digest it had when pinned.
///
/// The same shape as the `pin` of `POST /api/catalog/v2/resolve` (§4.3).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pinned {
    /// `[a-z][a-z0-9_]*`, at most [`MAX_RESOURCE_TYPE_BYTES`] (the lowercase
    /// spelling `ResourceType::new` stores).
    pub resource_type: String,
    pub path: CatalogPath,
    pub revision: Revision,
    pub digest: Digest,
}

impl Pinned {
    /// A non-zero revision and a well-formed resource type name.
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.revision.get() == 0 {
            return invalid("pin.revision", format!("'{}' pins revision 0", self.path));
        }
        if !is_valid_resource_type(&self.resource_type) {
            return invalid(
                "pin.resource_type",
                format!(
                    "'{}' is not a resource type name ([a-z][a-z0-9_]*, at most \
                     {MAX_RESOURCE_TYPE_BYTES} bytes)",
                    clip(&self.resource_type)
                ),
            );
        }
        Ok(())
    }
}

impl std::fmt::Display for Pinned {
    /// `path@revision`, for messages.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}@{}", self.path, self.revision)
    }
}

/// `[a-z][a-z0-9_]*`, at most [`MAX_RESOURCE_TYPE_BYTES`] bytes.
pub fn is_valid_resource_type(s: &str) -> bool {
    let mut b = s.bytes();
    s.len() <= MAX_RESOURCE_TYPE_BYTES
        && b.next().is_some_and(|c| c.is_ascii_lowercase())
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// One pinned version in a lock, with the constraint that selected it and the
/// paths whose declarations asked for it under that constraint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LockEntry {
    pub pin: Pinned,
    /// Sorted, deduplicated paths of the closure members that declare this
    /// dependency with this constraint. Empty only for the root entry.
    pub required_by: Vec<CatalogPath>,
    /// What selected `pin`. For a dependency entry, the declaration's
    /// **effective** constraint, which the store (`CatalogStore::record_lock`,
    /// PR 14) records: `{"revision":n}` for a declaration pinned by
    /// `to_entity.version = n` (non-templated), whatever its spec's constraint
    /// says; otherwise the spec's constraint. It can therefore differ from the
    /// **original** `DependencySpec.constraint` carried by the matching
    /// `Provenance::Resolved` edge (§2.6, §3.4).
    ///
    /// For the root entry it is informational only: it records the root
    /// reference (`Latest` → `any`, exact semver `v` → `=v` without
    /// build metadata), and `pin` is authoritative.
    pub constraint: Constraint,
}

/// A declared dependency the lock does **not** cover, so a lock never claims
/// more completeness than it has (§2.6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnresolvedDep {
    /// The version that declares the dependency (always pinned by an entry).
    pub required_by: Pinned,
    /// The source reference as written: the template text
    /// (`{{ ctx.selected_playbook }}`), the `noetl://` peer reference, or
    /// `path[@constraint]` for a missing optional dependency.
    pub constraint: String,
    /// [`super::DependencySpec::via`], e.g. `workflow step "s", tool "t1"`.
    pub location: String,
    pub reason: UnresolvedReason,
}

/// Why a dependency is in [`Lock::unresolvable`] instead of [`Lock::entries`].
///
/// A *required*, non-templated, local dependency that fails to resolve is never
/// one of these: it refuses the resolution (§2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedReason {
    /// `templated: true`: recorded, never resolved.
    Templated,
    /// `optional: true` and it did not resolve.
    OptionalMissing,
    /// A `noetl://<peer>/…` reference: peer import is a server concern (§2.2).
    RemotePeer,
}

// ---------------------------------------------------------------------------
// Lock
// ---------------------------------------------------------------------------

/// The resolved `DependsOn` closure of one root version (§2.6): resource type
/// `lock`, path [`lock_path`]`(root.path)`, content [`Lock::to_canonical_json`].
///
/// Fields are public (the §2.6 shape), so an invalid value can be built; every
/// encoder checks [`Lock::validate`] first, and deserialization validates. Build
/// one with [`Lock::build`], which puts entries and unresolvable dependencies in
/// canonical order, or get one from [`crate::deps::resolve()`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LockWire")]
pub struct Lock {
    /// [`LOCK_FORMAT`].
    pub format: String,
    pub root: Pinned,
    /// Canonical topological order, root last (module docs).
    pub entries: Vec<LockEntry>,
    /// Sorted by `(required_by, location)`; empty when the closure is complete.
    pub unresolvable: Vec<UnresolvedDep>,
    /// Epoch micros.
    pub resolved_at: i64,
    /// The [`MODEL_VERSION`] of the catalog-model that resolved it.
    pub resolver: String,
}

/// The unchecked serde shape of [`Lock`]; only ever turned into one through
/// `TryFrom`, which runs [`Lock::validate`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LockWire {
    format: String,
    root: Pinned,
    entries: Vec<LockEntry>,
    unresolvable: Vec<UnresolvedDep>,
    resolved_at: i64,
    resolver: String,
}

impl TryFrom<LockWire> for Lock {
    type Error = ModelError;
    fn try_from(w: LockWire) -> Result<Self, Self::Error> {
        let l = Lock {
            format: w.format,
            root: w.root,
            entries: w.entries,
            unresolvable: w.unresolvable,
            resolved_at: w.resolved_at,
            resolver: w.resolver,
        };
        l.validate()?;
        Ok(l)
    }
}

impl Lock {
    /// A validated lock in canonical form, stamped with this crate's
    /// [`MODEL_VERSION`] and [`LOCK_FORMAT`].
    ///
    /// Normalizes what has one correct form: each `required_by` is sorted and
    /// deduplicated, entries with the same pin and constraint are merged (their
    /// `required_by` united), entries are put in canonical topological order and
    /// `unresolvable` is sorted and deduplicated. Everything else must already
    /// hold (one pin per path, the root entry present with an empty
    /// `required_by`, acyclic `required_by`, …); [`Lock::validate`] says what
    /// does not.
    pub fn build(
        root: Pinned,
        entries: Vec<LockEntry>,
        unresolvable: Vec<UnresolvedDep>,
        resolved_at: i64,
    ) -> Result<Lock, ModelError> {
        // Merge by (path, constraint key); pins of one key must agree.
        let mut merged: BTreeMap<(CatalogPath, String), LockEntry> = BTreeMap::new();
        for e in entries {
            let key = (e.pin.path.clone(), constraint_key(&e.constraint));
            match merged.get_mut(&key) {
                Some(have) if have.pin != e.pin => {
                    return invalid(
                        "entries",
                        format!(
                            "'{}' is pinned to both revision {} and revision {} under one \
                             constraint",
                            e.pin.path, have.pin.revision, e.pin.revision
                        ),
                    );
                }
                Some(have) => have.required_by.extend(e.required_by),
                None => {
                    merged.insert(key, e);
                }
            }
        }
        let mut entries: Vec<LockEntry> = merged.into_values().collect();
        for e in &mut entries {
            e.required_by.sort();
            e.required_by.dedup();
        }
        let order = path_order(&entries).map_err(|reason| ModelError::Invalid {
            field: "entries".into(),
            reason,
        })?;
        let rank: BTreeMap<&CatalogPath, usize> =
            order.iter().enumerate().map(|(i, p)| (p, i)).collect();
        entries.sort_by_cached_key(|e| (rank[&e.pin.path], constraint_key(&e.constraint)));

        let mut unresolvable = unresolvable;
        unresolvable.sort_by(|a, b| unresolved_key(a).cmp(&unresolved_key(b)));
        unresolvable.dedup();

        let lock = Lock {
            format: LOCK_FORMAT.to_string(),
            root,
            entries,
            unresolvable,
            resolved_at,
            resolver: MODEL_VERSION.to_string(),
        };
        lock.validate()?;
        Ok(lock)
    }

    /// Every invariant in the module docs.
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.format != LOCK_FORMAT {
            return invalid(
                "format",
                format!("'{}' is not '{LOCK_FORMAT}'", clip(&self.format)),
            );
        }
        if semver::Version::parse(&self.resolver).is_err() {
            return invalid(
                "resolver",
                format!(
                    "'{}' is not a catalog-model semver version",
                    clip(&self.resolver)
                ),
            );
        }
        if self.resolved_at < 0 {
            return invalid("resolved_at", "epoch micros cannot be negative");
        }
        self.root.validate()?;
        if self.entries.len() > MAX_LOCK_ENTRIES {
            return invalid(
                "entries",
                format!(
                    "{} entries, more than the {MAX_LOCK_ENTRIES} limit",
                    self.entries.len()
                ),
            );
        }
        if self.unresolvable.len() > MAX_LOCK_UNRESOLVABLE {
            return invalid(
                "unresolvable",
                format!(
                    "{} dependencies, more than the {MAX_LOCK_UNRESOLVABLE} limit",
                    self.unresolvable.len()
                ),
            );
        }
        let Some((last, rest)) = self.entries.split_last() else {
            return invalid("entries", "a lock has at least its root entry");
        };
        if last.pin != self.root {
            return invalid(
                "entries",
                format!(
                    "the last entry pins {} but the root is {}",
                    last.pin, self.root
                ),
            );
        }
        if !last.required_by.is_empty() {
            return invalid("entries", "the root entry has a non-empty required_by");
        }

        let mut pins: BTreeMap<&CatalogPath, &Pinned> = BTreeMap::new();
        let mut keys: BTreeSet<(&CatalogPath, String)> = BTreeSet::new();
        for e in &self.entries {
            e.pin.validate()?;
            check_constraint(e)?;
            if e.required_by.windows(2).any(|w| w[0] >= w[1]) {
                return invalid(
                    "entries.required_by",
                    format!("required_by of {} is not sorted and deduplicated", e.pin),
                );
            }
            match pins.get(&e.pin.path) {
                Some(p) if **p != e.pin => {
                    return invalid(
                        "entries",
                        format!(
                            "'{}' is pinned to both {} and {} (a lock pins one revision per \
                             path)",
                            e.pin.path, p.revision, e.pin.revision
                        ),
                    );
                }
                Some(_) => {}
                None => {
                    pins.insert(&e.pin.path, &e.pin);
                }
            }
            if !keys.insert((&e.pin.path, constraint_key(&e.constraint))) {
                return invalid(
                    "entries",
                    format!(
                        "{} appears twice with the same constraint (entries are unique by \
                         path and constraint)",
                        e.pin
                    ),
                );
            }
        }
        for e in rest {
            if e.pin.path == self.root.path {
                return invalid(
                    "entries",
                    format!(
                        "only the last entry may pin the root path '{}'",
                        self.root.path
                    ),
                );
            }
            if e.required_by.is_empty() {
                return invalid(
                    "entries.required_by",
                    format!("{} is not the root and nothing requires it", e.pin),
                );
            }
        }

        // The canonical order: recompute it from required_by and compare.
        let order = path_order(&self.entries).map_err(|reason| ModelError::Invalid {
            field: "entries".into(),
            reason,
        })?;
        let rank: BTreeMap<&CatalogPath, usize> =
            order.iter().enumerate().map(|(i, p)| (p, i)).collect();
        let actual: Vec<(usize, String)> = self
            .entries
            .iter()
            .map(|e| (rank[&e.pin.path], constraint_key(&e.constraint)))
            .collect();
        if actual.windows(2).any(|w| w[0] >= w[1]) {
            return invalid(
                "entries",
                "entries are not in canonical topological order (dependencies first, ties by \
                 path, then by constraint; root last)",
            );
        }

        for u in &self.unresolvable {
            u.required_by.validate()?;
            if pins.get(&u.required_by.path) != Some(&&u.required_by) {
                return invalid(
                    "unresolvable.required_by",
                    format!("{} is not a version pinned by this lock", u.required_by),
                );
            }
            if u.constraint.is_empty() {
                return invalid(
                    "unresolvable.constraint",
                    format!(
                        "an unresolvable dependency of {} has no text",
                        u.required_by
                    ),
                );
            }
        }
        if self
            .unresolvable
            .windows(2)
            .any(|w| unresolved_key(&w[0]) >= unresolved_key(&w[1]))
        {
            return invalid(
                "unresolvable",
                "not sorted by (required_by, location, constraint, reason) without duplicates",
            );
        }

        let len = canonical_json(&self.to_value()?).len();
        check_lock_size(len)
    }

    fn to_value(&self) -> Result<Value, ModelError> {
        serde_json::to_value(self).map_err(|e| ModelError::Content(e.to_string()))
    }

    /// Validate, then the canonical JSON: the lock entity's content.
    pub fn to_canonical_json(&self) -> Result<String, ModelError> {
        self.validate()?;
        Ok(canonical_json(&self.to_value()?))
    }

    /// The lock's identity: sha256 of [`Lock::to_canonical_json`]. Equal to the
    /// lock entity's `content_sha256` (§2.6).
    pub fn digest(&self) -> Result<Digest, ModelError> {
        Ok(Digest::sha256(self.to_canonical_json()?.as_bytes()))
    }

    /// The inverse of [`Lock::to_canonical_json`]. Refuses, in order: content
    /// over [`MAX_LOCK_CONTENT_BYTES`] (before parsing), content that is not JSON
    /// or not canonical, unknown fields, any broken invariant, and content that
    /// is not exactly what `to_canonical_json` writes.
    pub fn from_canonical_json(content: &str) -> Result<Lock, ModelError> {
        check_lock_size(content.len())?;
        let v: Value =
            serde_json::from_str(content).map_err(|e| ModelError::Content(e.to_string()))?;
        if canonical_json(&v) != content {
            return Err(ModelError::Content(
                "lock content is not canonical JSON (sorted keys, no whitespace)".into(),
            ));
        }
        let lock: Lock =
            serde_json::from_value(v).map_err(|e| ModelError::Content(e.to_string()))?;
        if lock.to_canonical_json()? != content {
            return Err(ModelError::Content("non-canonical encoding".into()));
        }
        Ok(lock)
    }

    /// Where this lock lives: [`lock_path`] of the root's path.
    pub fn path(&self) -> Result<CatalogPath, IdError> {
        lock_path(&self.root.path)
    }

    /// True when nothing is in [`Lock::unresolvable`].
    pub fn is_complete(&self) -> bool {
        self.unresolvable.is_empty()
    }
}

/// `<ns>/locks/<root path without its ns>`, with `ns` the root's namespace
/// (§2.2, §2.6, ADR-5): `muno/flows/a` → `muno/locks/flows/a`. Fails only when
/// the result would exceed [`crate::ids::MAX_PATH_BYTES`].
pub fn lock_path(root: &CatalogPath) -> Result<CatalogPath, IdError> {
    CatalogPath::new(format!(
        "{}/{LOCKS_SEGMENT}/{}",
        root.namespace(),
        root.rest()
    ))
}

/// The cap on lock content, as a pure check on a byte length.
pub fn check_lock_size(len: usize) -> Result<(), ModelError> {
    if len > MAX_LOCK_CONTENT_BYTES {
        return Err(ModelError::Content(format!(
            "lock content is {len} bytes; the cap is {MAX_LOCK_CONTENT_BYTES}"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers shared with the resolver
// ---------------------------------------------------------------------------

/// The canonical JSON of a constraint: the tie-break order of a path's entries
/// and the identity of an entry within its path.
pub(crate) fn constraint_key(c: &Constraint) -> String {
    canonical_json(&serde_json::to_value(c).expect("a Constraint always serializes"))
}

/// The sort key of an unresolvable dependency.
fn unresolved_key(u: &UnresolvedDep) -> (&CatalogPath, Revision, &str, &str, UnresolvedReason) {
    (
        &u.required_by.path,
        u.required_by.revision,
        &u.location,
        &u.constraint,
        u.reason,
    )
}

/// The constraint of an entry agrees with its pin.
fn check_constraint(e: &LockEntry) -> Result<(), ModelError> {
    match &e.constraint {
        Constraint::Revision(n) if *n != e.pin.revision.get() => invalid(
            "entries.constraint",
            format!("{{\"revision\":{n}}} cannot have selected {}", e.pin),
        ),
        Constraint::Digest(d) if *d != e.pin.digest => invalid(
            "entries.constraint",
            format!(
                "digest {d} cannot have selected {} ({})",
                e.pin, e.pin.digest
            ),
        ),
        Constraint::Tag(t) => validate_tag_name(t).map_err(|err| ModelError::Invalid {
            field: "entries.constraint".into(),
            reason: err.to_string(),
        }),
        _ => Ok(()),
    }
}

/// The canonical order of the entries' paths: Kahn's algorithm over the
/// `required_by` edges (a dependency before every path that requires it), the
/// smallest ready path first.
fn path_order(entries: &[LockEntry]) -> Result<Vec<CatalogPath>, String> {
    let nodes: BTreeSet<CatalogPath> = entries.iter().map(|e| e.pin.path.clone()).collect();
    let mut deps: BTreeMap<CatalogPath, BTreeSet<CatalogPath>> = BTreeMap::new();
    for e in entries {
        for r in &e.required_by {
            if *r == e.pin.path {
                return Err(format!("'{r}' requires itself"));
            }
            if !nodes.contains(r) {
                return Err(format!(
                    "'{}' is required by '{r}', which is not in the lock",
                    e.pin.path
                ));
            }
            deps.entry(r.clone())
                .or_default()
                .insert(e.pin.path.clone());
        }
    }
    topo_order(&nodes, &deps).ok_or_else(|| "required_by edges form a cycle".to_string())
}

/// Kahn's algorithm with the smallest ready node first. `deps[n]` is the set of
/// nodes `n` depends on; the result lists dependencies before dependents, or
/// `None` when the graph has a cycle. Deterministic: depends only on the sets.
pub(crate) fn topo_order(
    nodes: &BTreeSet<CatalogPath>,
    deps: &BTreeMap<CatalogPath, BTreeSet<CatalogPath>>,
) -> Option<Vec<CatalogPath>> {
    let mut pending: BTreeMap<&CatalogPath, usize> = nodes
        .iter()
        .map(|n| (n, deps.get(n).map_or(0, BTreeSet::len)))
        .collect();
    let mut dependents: BTreeMap<&CatalogPath, Vec<&CatalogPath>> = BTreeMap::new();
    for (n, ds) in deps {
        for d in ds {
            dependents.entry(d).or_default().push(n);
        }
    }
    let mut ready: BTreeSet<&CatalogPath> = pending
        .iter()
        .filter(|(_, c)| **c == 0)
        .map(|(n, _)| *n)
        .collect();
    let mut out = Vec::with_capacity(nodes.len());
    while let Some(n) = ready.pop_first() {
        out.push(n.clone());
        for m in dependents.get(n).into_iter().flatten() {
            let c = pending.get_mut(m)?;
            *c -= 1;
            if *c == 0 {
                ready.insert(m);
            }
        }
    }
    (out.len() == nodes.len()).then_some(out)
}

fn invalid<T>(field: &str, reason: impl Into<String>) -> Result<T, ModelError> {
    Err(ModelError::Invalid {
        field: field.into(),
        reason: reason.into(),
    })
}

/// At most 96 bytes of `s`, cut on a char boundary.
fn clip(s: &str) -> String {
    const MAX: usize = crate::ids::MAX_ECHO_BYTES;
    if s.len() <= MAX {
        return s.to_string();
    }
    let mut end = MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}
