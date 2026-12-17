//! **The read-sensitive v2 reads: `rdeps` and `audit`** (design/unified-catalog.md
//! §3.2, §3.3, §4.3, §6; PR 21b, "as built" — the catalog-side follow-up to PR 21,
//! not roadmap row 22). Routed by [`crate::v2::routes`] behind the
//! same [`crate::v2::guard`] as every v2 read; read-only (nothing is written,
//! appended or ticked).
//!
//! | Method | Path | Answer |
//! |---|---|---|
//! | GET | `/api/catalog/v2/rdeps/{*path}?rev=&depth=&role=` | `ReverseDependencies` |
//! | GET | `/api/catalog/v2/audit/{*path}` | `{path,count,complete,truncated_at,items}` |
//!
//! # Auth (owner sign-off items)
//!
//! Both routes are [`crate::policy::Rule::Scopes`]`(READ_SENSITIVE)`: **the
//! read-sensitive token only**. The internal token is **not** accepted (no implication
//! between scopes), and `CATALOG_V2_READS_OPEN=on` does **not** open them. This
//! tightens §6, which named only `rdeps?role=credential` as read-sensitive: an
//! unfiltered impact graph contains the credential edges anyway, so the whole route
//! is sensitive (sign-off). The edge check runs before any extractor
//! ([`crate::policy::v2_edge`]): the internal token unset is 503 `unconfigured` (as on
//! every v2 route), the read-sensitive scope unconfigured is 503
//! `scope_unconfigured`, any other bearer (or none) the uniform 403 `forbidden`, never
//! with `Allow`. A method these paths do not serve keeps PR 21's settled v2 rule
//! (`Lookup::MethodNotServed` accepts the internal token only): the internal token
//! gets axum's empty 405 **with** `Allow: GET,HEAD`, every other bearer the uniform 403
//! without it. ⚠ So with the read-sensitive scope **unconfigured**, an
//! unauthenticated `GET`/`HEAD` is 503 `scope_unconfigured` while an unserved method is
//! 403: the status reveals which methods the path serves — the public
//! [`crate::v2::ROUTES`] list says as much (documented, not a secret). With the scope
//! configured, both are the same 403.
//!
//! # Namespaces (ADR-5)
//!
//! The canonical target's `namespace()` must be granted to the read-sensitive scope
//! (`CATALOG_TOKEN_NAMESPACES`; exact compare, [`crate::namespaces`]) **before any
//! store access**, else 403 `namespace_forbidden`. `"*"` grants every namespace. The
//! path is parsed by `CatalogPath` after the guard's percent-escape check, so `MUNO/x`,
//! `%6duno/x`, `muno/../x`, full-width or zero-width spellings are another namespace,
//! a 400 `percent_encoded_path` or a 400 `invalid_path` — never `muno`.
//!
//! `rdeps` checks again **after the walk**: if **any** returned node's path is
//! outside the grant (a dependent in another namespace, or a path that is not
//! canonical), the answer is the same 403 — never a partial graph that looks complete
//! (sign-off). ⚠ That 403 leaks one bit: "some dependent outside your grant exists".
//! `"*"` skips the post-walk check. `audit` shows what is recorded under the authorized
//! path only; a dependency or relation **target** in another namespace is data of the
//! authorized source path and is shown (redacted when credential-shaped).
//!
//! # `rdeps`
//!
//! * `rev`: optional revision ≥ 1; omitted means every revision of the target
//!   (`CatalogStore::rdeps` with `None`). 0 is 400 `invalid_revision`.
//! * `depth`: default and maximum 32; more is 400 `depth_too_large`, 0 or not a number
//!   400 `invalid_depth` — never clamped.
//! * `role`: optional, exactly one lowercase `DepRole` wire name (`child_playbook`,
//!   `wasm_plugin`, `mcp_server`, `agent_tool`, `bundle`, `dataset`, `credential`,
//!   `tool_kind`); blank, repeated or unknown is 400 `invalid_role`. It filters **only
//!   the incoming edges adjacent to the target** (a `depends_on` declaring that role;
//!   an `invokes` edge has none), then walks every upstream edge whatever its role —
//!   "everything impacted because the target is used as `<role>`". It is applied
//!   **inside the store walk** (`CatalogStore::rdeps_with_root_role`), so the depth
//!   limit and the 4,096-node cap apply to the filtered walk and `truncated` /
//!   `complete` describe what is returned.
//! * Any other parameter, or `rev` / `depth` twice, is 400 `invalid_query`.
//! * An unknown target (no revision registered at the path; with `rev`, that revision
//!   not registered) is the uniform 404.
//! * The answer is `ReverseDependencies` unchanged (`target`, `depth_limit`, `nodes`,
//!   `edges`, `cycles`, `depth_reached`, `count`, `edge_count`, `truncated`,
//!   `complete`), with every edge's constraint passed through
//!   [`crate::v2::redact_constraint`] (a `tag` constraint is stored free text). Node
//!   paths are canonical identifiers; no content and no attribute is ever included.
//!
//! # `audit`
//!
//! The path's recorded history ([`catalog_store::store::PathHistory`]: three exact
//! indexed reads of the path's c1, c2 and c3 forward rows, no whole-log scan), mapped
//! to §3.2 event names. No query parameter is taken (any is 400 `invalid_query`;
//! there is no `limit`). A path with no op at all is the uniform 404.
//!
//! | Stored row | `event` |
//! |---|---|
//! | c1 `Registered` | `catalog.registered`; a `lock` type: `catalog.lock.recorded`; a pointer type (`dataset`/`artifact`/`model`): `catalog.pointer.registered` |
//! | c1 `Archived` / `Restored` | `catalog.archived` / `catalog.restored` |
//! | c1 `Lifecycle` | `catalog.version.lifecycle_changed` (`details.from` folded, `details.to`) |
//! | c3 trusted `sys.tag.<t>` `Set` / `Unset` | `catalog.tag.moved` / `catalog.tag.removed` (`tag`, revision) |
//! | c3 `sys.at_uri.*` | suppressed (part of the pointer registration) |
//! | c3 any other `Set` / `Unset` | `catalog.attribute.set` / `catalog.attribute.unset` (name, `lang`, value type — never a value) |
//! | c2 `Asserted` `depends_on`, `Declared` / `Extracted` | `catalog.dependency.declared` (`to`, `to_revision`, `role`, `constraint`, `optional`, `templated`) |
//! | c2 any other `Asserted` / `Retracted` | `catalog.relation.asserted` / `catalog.relation.retracted` (`kind`, `to`, `to_revision`) |
//!
//! **Excluded (sign-off):** c2 rows with `Resolved` provenance (the lock is
//! authoritative: `deps?mode=locked`) and observed execution evidence — any row with
//! `Observed` provenance and every `produces` / `consumes` assertion or retraction
//! (the `lineage` route serves them). A `sys.tag.*` row that is **not** a trusted tag
//! row (no envelope actor, a language, an invalid tag name, or a `Set` that is not a
//! pinned reference to this path — what `tags_of` ignores) is shown as the generic
//! `catalog.attribute.*` event, never as a tag move.
//!
//! Each item is `{event, stream ("c1"|"c2"|"c3"), op_seq, revision, digest,
//! resource_type, actor, at, details}`:
//!
//! * `revision`: the c1 op's revision; a dependency's / relation's declaring revision;
//!   a tag move's target revision; `null` otherwise. `digest` and `resource_type`:
//!   for c1 events, of that revision's latest `Registered` op (metadata only);
//!   `null` for c2 / c3 events.
//! * `actor`: the envelope actor (a lifecycle op's inline one), through
//!   [`crate::v2::redact_free_text`] (pre-PR 20a rows were never scanned); `null`
//!   when absent (every v1 write).
//! * `at`: **only where persisted** — `Archived.at`, `Lifecycle.at`, an `Extracted`
//!   provenance's `at`; otherwise `null` (a registration, a restore, a tag or attribute
//!   op persists no timestamp). ⚠ No global chronology (sign-off): items are ordered by
//!   **stream (c1, c2, c3), then `op_seq` ascending**; the three logs have separate
//!   `op_seq` spaces, so items of different streams are not ordered against each
//!   other. A total chronology needs a persisted change (deferred).
//! * Free text is redacted with [`crate::v2::redact_free_text`]: the actor, a yank
//!   reason and a lifecycle `reason` ([`crate::v2::redact_lifecycle`]), a dependency or
//!   relation target, a `tag` constraint ([`crate::v2::redact_constraint`]), an
//!   attribute name and language. **Never** content, an attribute value, a locator or
//!   a URI. A credential-type entity's history is therefore metadata only, like every
//!   other.
//!
//! **Cap:** at most [`MAX_AUDIT_EVENTS`] items, the first in the order above; past it
//! `complete: false` and `truncated_at: 500` (no cursor, no pagination: deferred).
//! `count` is the number of items returned.
//!
//! **Cost:** O(ops recorded under the path) in c1, c2 and c3, under the API mutex.
//! ⚠ The c2 read deserializes every forward row keyed by the path, including a
//! playbook's observed-lineage rows (one per recorded execution), even though they are
//! excluded from the answer.

use std::collections::BTreeMap;

use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::HeaderMap;
use axum::Json;
use catalog_model::graph::{ReverseDependencies, DEFAULT_GRAPH_DEPTH, MAX_GRAPH_DEPTH};
use catalog_model::ids::is_valid_tag_name;
use catalog_model::lineage::{is_pointer_resource_type, AT_URI_ATTRIBUTE_PREFIX};
use catalog_model::ops::{AttributeOp, AttributeOpKind, EntityOp, EntityOpKind};
use catalog_model::ops::{RelationOp, RelationOpKind};
use catalog_model::revision::digest_of;
use catalog_model::tag::tag_of_attribute_name;
use catalog_model::{AttributeValue, CatalogPath, DepRole, Lifecycle, Provenance, RelationKind};
use catalog_store::store::PathHistory;
use serde::Serialize;
use serde_json::{json, Value};

use crate::auth::AuthClass;
use crate::v2::{
    catalog_path, invalid_query, invalid_revision, namespace_forbidden, redact_constraint,
    redact_free_text, redact_lifecycle, store, store_failure, V2Error, V2Result,
};
use crate::{policy, ApiState};

/// Most items one `audit` answer carries; past it `complete: false` and
/// `truncated_at` (no `limit` parameter, no cursor).
pub const MAX_AUDIT_EVENTS: usize = 500;

/// The resource type whose registration is `catalog.lock.recorded`.
const LOCK_TYPE: &str = "lock";

/// The observed-lineage relation kinds (PR 15), excluded from `audit`.
const LINEAGE_KINDS: [&str; 2] = ["produces", "consumes"];

// ---------------------------------------------------------------------------
// shared steps
// ---------------------------------------------------------------------------

/// The handlers' defensive re-check of the edge rule (the guard already ran it): the
/// read-sensitive token only.
fn authorize_sensitive(state: &ApiState, headers: &HeaderMap) -> V2Result<()> {
    policy::check_scopes(state, headers, policy::READ_SENSITIVE)?;
    Ok(())
}

/// The target namespace check, **before any store access**: `"*"`, or the exact
/// `namespace()` of the parsed path in the read-sensitive grant.
fn authorize_target(state: &ApiState, path: &CatalogPath) -> V2Result<()> {
    if state.namespaces.permits(AuthClass::ReadSensitive, path) {
        Ok(())
    } else {
        Err(namespace_forbidden())
    }
}

/// Whether a stored path is inside the read-sensitive grant: `"*"`, or a canonical
/// path whose exact `namespace()` is granted. A path that is not canonical names no
/// granted namespace (fail closed).
fn path_in_grant(state: &ApiState, path: &str) -> bool {
    let grants = &state.namespaces;
    if grants.has_every(AuthClass::ReadSensitive) {
        return true;
    }
    CatalogPath::parse(path).is_ok_and(|p| grants.permits(AuthClass::ReadSensitive, &p))
}

// ---------------------------------------------------------------------------
// rdeps
// ---------------------------------------------------------------------------

/// `rdeps`' parsed query (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RdepsParams {
    pub rev: Option<u32>,
    pub depth: u32,
    pub role: Option<DepRole>,
}

fn invalid_role() -> V2Error {
    V2Error::bad_request(
        "invalid_role",
        "`role` is one dependency role: child_playbook, wasm_plugin, mcp_server, \
         agent_tool, bundle, dataset, credential or tool_kind (once, lowercase)",
    )
}

fn invalid_depth() -> V2Error {
    V2Error::bad_request(
        "invalid_depth",
        "`depth` is a number of edges from 1 to 32 (default 32)",
    )
}

fn depth_too_large() -> V2Error {
    V2Error::bad_request(
        "depth_too_large",
        "`depth` is more than 32; a larger depth is refused, never clamped",
    )
}

/// Parse `rdeps`' query pairs strictly (module docs). Never echoes a value.
pub fn rdeps_params(pairs: &[(String, String)]) -> V2Result<RdepsParams> {
    let mut rev: Option<&str> = None;
    let mut depth: Option<&str> = None;
    let mut roles: Vec<&str> = Vec::new();
    for (key, value) in pairs {
        match key.as_str() {
            "rev" if rev.is_none() => rev = Some(value.as_str()),
            "depth" if depth.is_none() => depth = Some(value.as_str()),
            "role" => roles.push(value.as_str()),
            _ => return Err(invalid_query()),
        }
    }
    let rev = match rev {
        None => None,
        Some(text) => match text.parse::<u32>() {
            Ok(0) => return Err(invalid_revision()),
            Ok(n) => Some(n),
            Err(_) => return Err(invalid_query()),
        },
    };
    let depth = match depth {
        None => DEFAULT_GRAPH_DEPTH,
        Some(text) => match text.parse::<u32>() {
            Ok(0) | Err(_) => return Err(invalid_depth()),
            Ok(d) if d > MAX_GRAPH_DEPTH => return Err(depth_too_large()),
            Ok(d) => d,
        },
    };
    let role = match roles.as_slice() {
        [] => None,
        [one] => Some(dep_role(one).ok_or_else(invalid_role)?),
        _ => return Err(invalid_role()),
    };
    Ok(RdepsParams { rev, depth, role })
}

/// The `DepRole` whose wire name is exactly `s` (no trimming, no case folding).
fn dep_role(s: &str) -> Option<DepRole> {
    DepRole::ALL.into_iter().find(|r| r.as_str() == s)
}

/// The `rdeps` answer with every edge's constraint passed through
/// [`redact_constraint`]. Structure is kept: no entry is dropped, so the counts,
/// `truncated` and `complete` are unchanged.
pub fn redact_rdeps(mut r: ReverseDependencies) -> ReverseDependencies {
    for e in &mut r.edges {
        e.constraint = e.constraint.take().map(redact_constraint);
    }
    r
}

/// `GET /api/catalog/v2/rdeps/{*path}?rev=&depth=&role=` — reverse dependencies /
/// impact (module docs): read-sensitive only, the target namespace checked before any
/// store access, the whole graph refused (403) when any node is outside the grant.
pub async fn rdeps(
    State(state): State<ApiState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    q: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> V2Result<Json<ReverseDependencies>> {
    authorize_sensitive(&state, &headers)?;
    let path = catalog_path(path)?;
    let Query(pairs) = q.map_err(|_| invalid_query())?;
    let params = rdeps_params(&pairs)?;
    authorize_target(&state, &path)?;
    let answer = {
        let s = store(&state)?;
        let revisions = s.revisions(path.as_str()).map_err(store_failure)?;
        if revisions.is_empty() {
            return Err(V2Error::not_found());
        }
        s.rdeps_with_root_role(path.as_str(), params.rev, Some(params.depth), params.role)
            .map_err(store_failure)?
    };
    // No partial graph: one node outside the grant refuses the whole answer.
    for node in &answer.nodes {
        if !path_in_grant(&state, &node.path) {
            return Err(namespace_forbidden());
        }
    }
    Ok(Json(redact_rdeps(answer)))
}

// ---------------------------------------------------------------------------
// audit
// ---------------------------------------------------------------------------

/// One `audit` event (module docs). Never carries content or an attribute value.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AuditItem {
    /// The §3.2 event name.
    pub event: &'static str,
    /// `c1`, `c2` or `c3`: the log the op is in.
    pub stream: &'static str,
    /// The op's sequence in its own log (not comparable across streams).
    pub op_seq: u64,
    pub revision: Option<u32>,
    pub digest: Option<String>,
    pub resource_type: Option<String>,
    /// Redacted when credential-shaped; `null` when the op carries none.
    pub actor: Option<String>,
    /// Only where persisted (epoch micros UTC); else `null`.
    pub at: Option<i64>,
    /// Event-specific identifiers (redacted free text; never a value).
    pub details: Value,
}

/// `GET /api/catalog/v2/audit/{*path}`'s answer.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Audit {
    pub path: String,
    /// `items.len()`.
    pub count: usize,
    /// `false` when more than [`MAX_AUDIT_EVENTS`] events were recorded.
    pub complete: bool,
    /// [`MAX_AUDIT_EVENTS`] when `complete` is `false`; else `null`.
    pub truncated_at: Option<usize>,
    /// Stream (c1, c2, c3), then `op_seq` ascending.
    pub items: Vec<AuditItem>,
}

/// An envelope actor, redacted when credential-shaped.
fn redacted_actor(a: Option<&String>) -> Option<String> {
    a.map(|a| redact_free_text(a.clone()))
}

/// The metadata of each revision's latest `Registered` op: `(resource type
/// (lowercase), digest)`.
fn registrations(ops: &[EntityOp]) -> BTreeMap<u32, (String, Option<String>)> {
    let mut out = BTreeMap::new();
    for op in ops {
        if let EntityOpKind::Registered(e) = &op.op {
            let digest = digest_of(e).0.map(|d| d.to_string());
            out.insert(op.version, (e.resource_type.to_lowercase(), digest));
        }
    }
    out
}

/// The c1 events, in `op_seq` order. A lifecycle event's `from` is the fold of the
/// revision's earlier lifecycle ops (`published` when there is none: the §3.5 upcast).
fn entity_events(ops: &[EntityOp]) -> Vec<AuditItem> {
    let meta = registrations(ops);
    let mut lifecycle: BTreeMap<u32, Lifecycle> = BTreeMap::new();
    let mut out = Vec::new();
    for op in ops {
        let (resource_type, digest) = meta.get(&op.version).cloned().unzip();
        let digest = digest.flatten();
        let (event, at, actor, details) = match &op.op {
            EntityOpKind::Registered(e) => {
                let t = e.resource_type.to_lowercase();
                let event = if t == LOCK_TYPE {
                    "catalog.lock.recorded"
                } else if is_pointer_resource_type(&t) {
                    "catalog.pointer.registered"
                } else {
                    "catalog.registered"
                };
                let semver = e.meta.as_ref().and_then(|m| m.semver.as_ref());
                let details = json!({"semver": semver.map(ToString::to_string)});
                (event, None, redacted_actor(op.actor.as_ref()), details)
            }
            EntityOpKind::Archived { at } => {
                let a = redacted_actor(op.actor.as_ref());
                ("catalog.archived", Some(*at), a, json!({}))
            }
            EntityOpKind::Restored => {
                let a = redacted_actor(op.actor.as_ref());
                ("catalog.restored", None, a, json!({}))
            }
            EntityOpKind::Lifecycle {
                to,
                at,
                reason,
                actor,
            } => {
                let from = lifecycle
                    .insert(op.version, to.clone())
                    .unwrap_or(Lifecycle::Published);
                let details = json!({
                    "from": redact_lifecycle(from),
                    "to": redact_lifecycle(to.clone()),
                    "reason": reason.clone().map(redact_free_text),
                });
                let a = Some(redact_free_text(actor.clone()));
                ("catalog.version.lifecycle_changed", Some(*at), a, details)
            }
            // Excluded from the history read; never an event.
            EntityOpKind::TypeIndex { .. } => continue,
        };
        out.push(AuditItem {
            event,
            stream: "c1",
            op_seq: op.op_seq,
            revision: Some(op.version),
            digest,
            resource_type,
            actor,
            at,
            details,
        });
    }
    out
}

/// The `at` a provenance persists (`Extracted` only, among the provenances shown).
fn provenance_at(p: &Provenance) -> Option<i64> {
    match p {
        Provenance::Extracted { at } => Some(*at),
        _ => None,
    }
}

/// Whether a provenance is left out of `audit`: `Resolved` (the lock is
/// authoritative) and `Observed` (execution evidence, the `lineage` route's).
fn excluded_provenance(p: &Provenance) -> bool {
    match p {
        Provenance::Resolved { .. } | Provenance::Observed { .. } => true,
        Provenance::Declared | Provenance::Extracted { .. } => false,
    }
}

/// Whether a relation kind label is an observed-lineage kind.
fn is_lineage_kind(kind: &str) -> bool {
    LINEAGE_KINDS.contains(&kind)
}

/// Whether a c2 row is left out of `audit` (module docs).
fn excluded_relation(op: &RelationOp) -> bool {
    match &op.op {
        RelationOpKind::Asserted(r) => {
            excluded_provenance(&r.discovered_by) || is_lineage_kind(r.kind.discriminant())
        }
        RelationOpKind::Retracted { kind, .. } => is_lineage_kind(kind),
        RelationOpKind::ReverseEdge { .. } => true,
    }
}

/// The c2 events, in `op_seq` order.
fn relation_events(ops: &[RelationOp]) -> Vec<AuditItem> {
    let mut out = Vec::new();
    for op in ops.iter().filter(|o| !excluded_relation(o)) {
        let (event, revision, at, details) = match &op.op {
            RelationOpKind::Asserted(r) => {
                let to = redact_free_text(r.to_entity.path.clone());
                let at = provenance_at(&r.discovered_by);
                match &r.kind {
                    RelationKind::DependsOn(spec) => {
                        let details = json!({
                            "to": to,
                            "to_revision": r.to_entity.version,
                            "role": spec.role,
                            "constraint": redact_constraint(spec.constraint.clone()),
                            "optional": spec.optional,
                            "templated": spec.templated,
                        });
                        let rev = r.from_entity.version;
                        ("catalog.dependency.declared", rev, at, details)
                    }
                    other => {
                        let details = json!({
                            "kind": other.discriminant(),
                            "to": to,
                            "to_revision": r.to_entity.version,
                        });
                        let rev = r.from_entity.version;
                        ("catalog.relation.asserted", rev, at, details)
                    }
                }
            }
            RelationOpKind::Retracted { to, kind } => {
                let details = json!({
                    "kind": redact_free_text(kind.clone()),
                    "to": redact_free_text(to.path.clone()),
                    "to_revision": to.version,
                });
                ("catalog.relation.retracted", None, None, details)
            }
            // Excluded above.
            RelationOpKind::ReverseEdge { .. } => continue,
        };
        out.push(AuditItem {
            event,
            stream: "c2",
            op_seq: op.op_seq,
            revision,
            digest: None,
            resource_type: None,
            actor: redacted_actor(op.actor.as_ref()),
            at,
            details,
        });
    }
    out
}

/// The tag change a c3 row records, when it is a **trusted** tag row (the rules
/// `CatalogStore::tags_of` applies): the envelope actor, `lang: None`, a valid tag
/// name, and for a `Set` a pinned reference (revision ≥ 1) to this same path.
/// `Some((tag, Some(revision)))` for a move, `Some((tag, None))` for a removal.
fn trusted_tag(path: &str, op: &AttributeOp) -> Option<(String, Option<u32>)> {
    op.actor.as_ref()?;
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
        _ => return None,
    };
    let tag = tag_of_attribute_name(name).filter(|t| is_valid_tag_name(t))?;
    Some((tag.to_string(), to))
}

/// The c3 events, in `op_seq` order.
fn attribute_events(path: &str, ops: &[AttributeOp]) -> Vec<AuditItem> {
    let mut out = Vec::new();
    for op in ops {
        if op.op.is_reverse() || op.op.name().starts_with(AT_URI_ATTRIBUTE_PREFIX) {
            // A reverse row is never returned by the history read; a URI-index row
            // is part of the pointer registration (its c1 event).
            continue;
        }
        let (event, revision, details) = match (trusted_tag(path, op), &op.op) {
            (Some((tag, Some(rev))), _) => {
                let details = json!({"tag": tag, "revision": rev});
                ("catalog.tag.moved", Some(rev), details)
            }
            (Some((tag, None)), _) => ("catalog.tag.removed", None, json!({"tag": tag})),
            (None, AttributeOpKind::Set(a)) => {
                let details = json!({
                    "name": redact_free_text(a.name.clone()),
                    "lang": a.lang.clone().map(redact_free_text),
                    "value_type": a.value.type_name(),
                });
                ("catalog.attribute.set", None, details)
            }
            (None, AttributeOpKind::Unset { name, lang }) => {
                let details = json!({
                    "name": redact_free_text(name.clone()),
                    "lang": lang.clone().map(redact_free_text),
                });
                ("catalog.attribute.unset", None, details)
            }
            (None, AttributeOpKind::Reverse { .. }) => continue,
        };
        out.push(AuditItem {
            event,
            stream: "c3",
            op_seq: op.op_seq,
            revision,
            digest: None,
            resource_type: None,
            actor: redacted_actor(op.actor.as_ref()),
            at: None,
            details,
        });
    }
    out
}

/// **The `audit` projection of one path's history** (module docs): every event in
/// stream-then-`op_seq` order, capped at [`MAX_AUDIT_EVENTS`]. Pure.
pub fn audit_of(path: &str, history: &PathHistory) -> Audit {
    let mut items = entity_events(&history.entities);
    items.extend(relation_events(&history.relations));
    items.extend(attribute_events(path, &history.attributes));
    let complete = items.len() <= MAX_AUDIT_EVENTS;
    items.truncate(MAX_AUDIT_EVENTS);
    Audit {
        path: path.to_string(),
        count: items.len(),
        complete,
        truncated_at: (!complete).then_some(MAX_AUDIT_EVENTS),
        items,
    }
}

/// `GET /api/catalog/v2/audit/{*path}` — the path's history as §3.2 events (module
/// docs): read-sensitive only, the target namespace checked before any store access,
/// no query parameter, the uniform 404 for a path with no op.
pub async fn audit(
    State(state): State<ApiState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    RawQuery(raw): RawQuery,
) -> V2Result<Json<Audit>> {
    authorize_sensitive(&state, &headers)?;
    let path = catalog_path(path)?;
    if raw.is_some_and(|q| !q.is_empty()) {
        return Err(invalid_query());
    }
    authorize_target(&state, &path)?;
    let history = {
        let s = store(&state)?;
        s.path_history(path.as_str()).map_err(store_failure)?
    };
    if history.is_empty() {
        return Err(V2Error::not_found());
    }
    Ok(Json(audit_of(path.as_str(), &history)))
}

#[cfg(test)]
mod tests {
    use super::*;

    use catalog_model::{Attribute, Constraint, DependencySpec, Digest};
    use catalog_model::{Entity, EntityRef, Relation};

    use crate::v2::REDACTED;

    fn pairs(q: &[(&str, &str)]) -> Vec<(String, String)> {
        q.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn code_of(q: &[(&str, &str)]) -> &'static str {
        rdeps_params(&pairs(q)).expect_err("refused").code
    }

    #[test]
    fn rdeps_params_are_strict() {
        let p = rdeps_params(&[]).expect("defaults");
        assert_eq!((p.rev, p.depth, p.role), (None, 32, None));
        let q = pairs(&[("rev", "2"), ("depth", "1"), ("role", "credential")]);
        let p = rdeps_params(&q).expect("valid");
        let want = (Some(2), 1, Some(DepRole::Credential));
        assert_eq!((p.rev, p.depth, p.role), want);
        for role in DepRole::ALL {
            let p = rdeps_params(&pairs(&[("role", role.as_str())])).expect("role");
            assert_eq!(p.role, Some(role));
        }
        assert_eq!(code_of(&[("rev", "0")]), "invalid_revision");
        assert_eq!(code_of(&[("rev", "x")]), "invalid_query");
        assert_eq!(code_of(&[("depth", "33")]), "depth_too_large");
        for d in ["0", "", "x", "-1", "99999999999"] {
            assert_eq!(code_of(&[("depth", d)]), "invalid_depth", "{d:?}");
        }
        let roles = ["", " ", "Credential", "CREDENTIAL", " credential"];
        for r in roles.into_iter().chain(["secret", "invokes"]) {
            assert_eq!(code_of(&[("role", r)]), "invalid_role", "{r:?}");
        }
        let twice = [("role", "credential"), ("role", "credential")];
        assert_eq!(code_of(&twice), "invalid_role");
        let unknown: [&[(&str, &str)]; 5] = [
            &[("rev", "1"), ("rev", "1")],
            &[("depth", "1"), ("depth", "2")],
            &[("mode", "locked")],
            &[("as_of", "1")],
            &[("Role", "credential")],
        ];
        for q in unknown {
            assert_eq!(code_of(q), "invalid_query", "{q:?}");
        }
    }

    // --- audit_of on synthetic histories (forged rows included) ---

    const P: &str = "ns/app";
    const ACTOR: &str = "token:publish";
    /// A userinfo URL: credential-bearing free text.
    const LEAK: &str = "https://user:hunter2@example.com/x";

    fn entity(resource_type: &str, version: u32) -> Entity {
        Entity {
            resource_type: resource_type.into(),
            path: P.into(),
            version,
            entity_id: i64::from(version),
            content: None,
            content_sha256: "0".repeat(64),
            archived_at: None,
            meta: None,
        }
    }

    fn c1(op_seq: u64, version: u32, op: EntityOpKind, actor: Option<&str>) -> EntityOp {
        EntityOp {
            op_seq,
            path: P.into(),
            version,
            op,
            actor: actor.map(str::to_string),
        }
    }

    fn registered(op_seq: u64, resource_type: &str, version: u32) -> EntityOp {
        let e = entity(resource_type, version);
        c1(op_seq, version, EntityOpKind::Registered(Box::new(e)), None)
    }

    fn lifecycle(op_seq: u64, to: Lifecycle, at: i64, actor: &str) -> EntityOp {
        let op = EntityOpKind::Lifecycle {
            to,
            at,
            reason: Some(LEAK.into()),
            actor: actor.into(),
        };
        c1(op_seq, 1, op, None)
    }

    fn c2(op_seq: u64, op: RelationOpKind) -> RelationOp {
        RelationOp {
            op_seq,
            from_path: P.into(),
            op,
            actor: Some(ACTOR.into()),
        }
    }

    fn asserted(kind: RelationKind, to: &str, by: Provenance) -> RelationOpKind {
        let from = EntityRef::pinned("playbook", P, 1);
        let to = EntityRef::latest("playbook", to);
        RelationOpKind::Asserted(Box::new(Relation::new(from, to, kind, by)))
    }

    fn depends_on(constraint: Constraint) -> RelationKind {
        RelationKind::DependsOn(DependencySpec {
            constraint,
            role: DepRole::Credential,
            optional: false,
            templated: false,
            via: LEAK.into(),
        })
    }

    fn c3(op_seq: u64, op: AttributeOpKind, actor: Option<&str>) -> AttributeOp {
        AttributeOp {
            op_seq,
            path: P.into(),
            op,
            actor: actor.map(str::to_string),
        }
    }

    fn set(name: &str, value: AttributeValue) -> AttributeOpKind {
        AttributeOpKind::Set(Box::new(Attribute::new(1, name, value)))
    }

    fn unset(name: &str) -> AttributeOpKind {
        AttributeOpKind::Unset {
            name: name.into(),
            lang: None,
        }
    }

    fn events(a: &Audit) -> Vec<(&'static str, &'static str, u64)> {
        a.items
            .iter()
            .map(|i| (i.stream, i.event, i.op_seq))
            .collect()
    }

    fn shape(a: &Audit) -> (usize, bool, Option<usize>) {
        (a.count, a.complete, a.truncated_at)
    }

    fn lock_digest() -> Digest {
        Digest::parse(&format!("sha256:{}", "a".repeat(64))).expect("digest")
    }

    #[test]
    fn every_mapping_in_stream_then_op_seq_order() {
        let yanked = Lifecycle::Yanked {
            reason: LEAK.into(),
        };
        let tag_dep = depends_on(Constraint::Tag(LEAK.into()));
        let dep = asserted(tag_dep, LEAK, Provenance::Declared);
        let extracted = Provenance::Extracted { at: 20 };
        let invokes = asserted(RelationKind::Invokes, "ns/b", extracted);
        let retracted = RelationOpKind::Retracted {
            to: Box::new(EntityRef::latest("playbook", "ns/b")),
            kind: "invokes".into(),
        };
        let tag_to = AttributeValue::Ref(EntityRef::pinned("x", P, 2));
        let team = AttributeValue::Text("value-never-shown".into());
        let history = PathHistory {
            entities: vec![
                registered(1, "playbook", 1),
                registered(2, "lock", 2),
                registered(3, "dataset", 3),
                c1(4, 1, EntityOpKind::Archived { at: 40 }, Some(LEAK)),
                c1(5, 1, EntityOpKind::Restored, Some(ACTOR)),
                lifecycle(6, Lifecycle::Draft, 60, ACTOR),
                lifecycle(7, yanked, 70, LEAK),
            ],
            relations: vec![c2(1, dep), c2(2, invokes), c2(3, retracted)],
            attributes: vec![
                c3(1, set("sys.tag.prod", tag_to), Some(ACTOR)),
                c3(2, unset("sys.tag.prod"), Some(ACTOR)),
                c3(3, set("labels.team", team), None),
                c3(4, unset("labels.team"), Some(ACTOR)),
            ],
        };
        let a = audit_of(P, &history);
        assert_eq!(
            events(&a),
            [
                ("c1", "catalog.registered", 1),
                ("c1", "catalog.lock.recorded", 2),
                ("c1", "catalog.pointer.registered", 3),
                ("c1", "catalog.archived", 4),
                ("c1", "catalog.restored", 5),
                ("c1", "catalog.version.lifecycle_changed", 6),
                ("c1", "catalog.version.lifecycle_changed", 7),
                ("c2", "catalog.dependency.declared", 1),
                ("c2", "catalog.relation.asserted", 2),
                ("c2", "catalog.relation.retracted", 3),
                ("c3", "catalog.tag.moved", 1),
                ("c3", "catalog.tag.removed", 2),
                ("c3", "catalog.attribute.set", 3),
                ("c3", "catalog.attribute.unset", 4),
            ]
        );
        assert_eq!(shape(&a), (14, true, None));
        let at: Vec<Option<i64>> = a.items.iter().map(|i| i.at).collect();
        let want = [None, None, None, Some(40), None, Some(60), Some(70)];
        assert_eq!(at[..7], want);
        assert_eq!(at[7..], [None, Some(20), None, None, None, None, None]);
        let actors: Vec<Option<&str>> = a.items.iter().map(|i| i.actor.as_deref()).collect();
        assert_eq!(actors[..4], [None, None, None, Some(REDACTED)]);
        assert_eq!(actors[5..7], [Some(ACTOR), Some(REDACTED)]);
        assert_eq!(actors[12], None, "an actor-less attribute op");
        // c1 metadata; revisions.
        let i = &a.items;
        assert_eq!(i[1].resource_type.as_deref(), Some("lock"));
        assert_eq!(i[3].revision, Some(1));
        assert_eq!((i[7].revision, i[7].digest.as_ref()), (Some(1), None));
        assert_eq!(i[10].revision, Some(2));
        // Lifecycle: `from` folded from published, then the previous target.
        assert_eq!(i[5].details["from"], json!({"state": "published"}));
        assert_eq!(i[5].details["to"], json!({"state": "draft"}));
        assert_eq!(i[6].details["from"], json!({"state": "draft"}));
        assert_eq!(i[6].details["to"]["reason"], json!(REDACTED));
        assert_eq!(i[6].details["reason"], json!(REDACTED));
        // Dependency: target and tag constraint redacted, role kept, `via` absent.
        assert_eq!(i[7].details["to"], json!(REDACTED));
        assert_eq!(i[7].details["role"], json!("credential"));
        assert!(i[7].details.get("via").is_none());
        assert_eq!(i[9].details["kind"], json!("invokes"));
        // Tags and attributes: names, never values.
        assert_eq!(i[10].details, json!({"tag": "prod", "revision": 2}));
        assert_eq!(i[11].details, json!({"tag": "prod"}));
        let want = json!({"name": "labels.team", "lang": null, "value_type": "text"});
        assert_eq!(i[12].details, want);
        let text = serde_json::to_string(&a).expect("json");
        for secret in ["hunter2", "value-never-shown"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
    }

    #[test]
    fn exclusions_and_untrusted_tag_rows() {
        let observed = || Provenance::Observed { execution_id: 9 };
        let resolved = Provenance::Resolved {
            at: 1,
            lock: lock_digest(),
        };
        let reverse = AttributeOpKind::Reverse {
            index: "\u{1}attr/labels.team".into(),
            path: P.into(),
            live: true,
        };
        let other_path = AttributeValue::Ref(EntityRef::pinned("x", "ns/other", 2));
        let mut with_lang = Attribute::new(1, "sys.tag.prod", other_path.clone());
        with_lang.lang = Some("en".into());
        let type_index = EntityOpKind::TypeIndex {
            index: "\u{1}type/playbook".into(),
            path: P.into(),
            live: true,
        };
        let any = depends_on(Constraint::Any);
        let declared = Provenance::Declared;
        let lineage_retracted = RelationOpKind::Retracted {
            to: Box::new(EntityRef::latest("dataset", "ns/d")),
            kind: "produces".into(),
        };
        let reverse_edge = RelationOpKind::ReverseEdge {
            index: "\u{1}to/ns/app".into(),
            from_path: "ns/z".into(),
            kind: "invokes".into(),
            live: true,
        };
        let uri = set("sys.at_uri.abc", AttributeValue::Text("s3://b/k".into()));
        let self_tag = AttributeValue::Ref(EntityRef::pinned("x", P, 1));
        let history = PathHistory {
            entities: vec![c1(1, 0, type_index, None)],
            relations: vec![
                c2(1, asserted(any, "ns/c", resolved)),
                c2(2, asserted(RelationKind::Invokes, "ns/c", observed())),
                c2(3, asserted(RelationKind::Produces, "ns/d", declared)),
                c2(4, asserted(RelationKind::Consumes, "ns/d", observed())),
                c2(5, lineage_retracted),
                c2(6, reverse_edge),
            ],
            attributes: vec![
                c3(1, uri, Some(ACTOR)),
                c3(2, reverse, Some(ACTOR)),
                // Untrusted tag rows: no actor; another path; a language; a bad name.
                c3(3, set("sys.tag.prod", self_tag), None),
                c3(4, set("sys.tag.prod", other_path), Some(ACTOR)),
                c3(5, AttributeOpKind::Set(Box::new(with_lang)), Some(ACTOR)),
                c3(6, unset("sys.tag.Prod!"), Some(ACTOR)),
                c3(7, set(LEAK, AttributeValue::Flag(true)), Some(ACTOR)),
            ],
        };
        let a = audit_of(P, &history);
        assert_eq!(
            events(&a),
            [
                ("c3", "catalog.attribute.set", 3),
                ("c3", "catalog.attribute.set", 4),
                ("c3", "catalog.attribute.set", 5),
                ("c3", "catalog.attribute.unset", 6),
                ("c3", "catalog.attribute.set", 7),
            ]
        );
        assert_eq!(a.items[2].details["lang"], json!("en"));
        assert_eq!(a.items[4].details["name"], json!(REDACTED));
        let text = serde_json::to_string(&a).expect("json");
        assert!(
            !text.contains("hunter2") && !text.contains("s3://"),
            "{text}"
        );
    }

    #[test]
    fn the_answer_is_capped_at_500_items() {
        let ops = |n: u64| PathHistory {
            attributes: (1..=n)
                .map(|s| c3(s, unset("labels.team"), Some(ACTOR)))
                .collect(),
            ..PathHistory::default()
        };
        let a = audit_of(P, &ops(500));
        assert_eq!(shape(&a), (500, true, None));
        let a = audit_of(P, &ops(501));
        assert_eq!(shape(&a), (500, false, Some(500)));
        assert_eq!(a.items.last().map(|i| i.op_seq), Some(500));
        let mut h = ops(500);
        h.entities.push(registered(9, "playbook", 1));
        let a = audit_of(P, &h);
        assert_eq!((a.count, a.complete), (500, false));
        assert_eq!(a.items[0].event, "catalog.registered", "c1 first, then c3");
    }
}
