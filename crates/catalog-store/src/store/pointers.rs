//! **Pointer registration, reverse lookup by URI and observed lineage**
//! (design/unified-catalog.md §2.7, §3.2 `catalog.pointer.registered` /
//! `catalog.lineage.observed`, §3.3, §3.4; roadmap PR 15).
//!
//! * [`CatalogStore::register_pointer`] publishes a [`DatasetPointer`] as a
//!   `dataset` / `artifact` / `model` entity through the PR 12 publish rows and
//!   indexes it by URI (`sys.at_uri.<hash>`, c3).
//! * [`CatalogStore::pointers_at_uri`] is the reverse lookup by URI.
//! * [`CatalogStore::record_observed_lineage`] writes one `Produces` / `Consumes`
//!   edge with `Provenance::Observed { execution_id }` (c2), and
//!   [`CatalogStore::produced_by`] / [`CatalogStore::consumed_by`] /
//!   [`CatalogStore::outputs_of`] / [`CatalogStore::inputs_of`] read them (one hop).
//!
//! **No new persisted variant or field.** Every row is an existing shape that
//! release N (v1.7.0) reads, each with the envelope `actor`:
//!
//! * c1: exactly [`CatalogStore::publish_rows`] of the pointer entity (`Registered`
//!   with `meta.media_type = application/vnd.noetl.pointer+json`, the type-index row
//!   and the `\u{1}digest` row);
//! * c3: [`CatalogStore::pointer_uri_rows`] — `Set(sys.at_uri.<hash> =
//!   Ref(pinned(type, path, revision)))` and its reverse row;
//! * c2: [`CatalogStore::lineage_edge_rows`] — `Asserted(Relation { Produces |
//!   Consumes, Observed { execution_id } })` and its `ReverseEdge` row.
//!
//! Nothing writes `sys.schema.digest` (c3 folds one value per `(path, name)`, so it
//! could describe only one pointer revision; the pointer content is the authority —
//! the same reason PR 14 writes no `sys.lock.*`; owner sign-off).
//!
//! # Trust
//!
//! Only **actor-carrying** rows count: an actor-less `sys.at_uri.*` row (forgeable by
//! an older binary's generic attribute write) and an actor-less `Produces` /
//! `Consumes` row (a generic gated `assert_relation` never writes an actor) are
//! ignored by every read here, and never healed. A pointer read also requires a
//! **pointer revision** ([`CatalogStore::pointer_revision`]: the exact `Registered`
//! row of `(path, revision)` carries the envelope `actor`, a pointer type,
//! `meta.media_type` = the pointer media type, content that decodes), so neither a
//! v1 registration nor a gated actor-less `register()` with a pointer `meta` ever is
//! one. Every v2 pointer revision is written by `register_pointer`: the public
//! `publish` / `import` refuse pointer types (D3).

use std::collections::{BTreeMap, BTreeSet};

use catalog_model::lifecycle::MEDIA_TYPE_POINTER;
use catalog_model::lineage::{
    at_uri_attribute_name, is_pointer_resource_type, pointer_path_segment,
    uri_hash_of_attribute_name, LineageEdge, LineageEdges, LineageRecorded, PointerAtUri,
    PointerRegistered, PointersAtUri,
};
use catalog_model::pointer::check_content_size;
use catalog_model::typed::resource_types::PLAYBOOK;
use catalog_model::{
    canonical_digest, Attribute, AttributeValue, CatalogError, CatalogPath, DatasetPointer, Digest,
    EntityRef, Locator, ModelError, Provenance, PublishRequest, Relation, RelationKind,
    RevisionView, VersionMeta,
};

use super::{from_ehdb, v2_write_refused, validate_actor, CatalogStore, PointerTypes, Result};
use crate::datasets::{
    assert_forward_path_is_not_a_reverse_key, assert_forward_path_is_not_a_synthetic_key,
    edge_to_key, reverse_key, AttributeOp, AttributeOpKind, EntityOpKind, RelationOp,
    RelationOpKind,
};

const WHAT_POINTER: &str = "a pointer registration";
const WHAT_LINEAGE: &str = "a lineage record";
const PRODUCES: &str = "produces";
const CONSUMES: &str = "consumes";

fn bad(m: String) -> CatalogError {
    CatalogError::InvalidIdentifier(m)
}

/// A [`ModelError`] as a message that never echoes input: `Content` without its
/// `invalid content:` prefix (so the cap reads `pointer content is N bytes; the cap
/// is 65536 …`), anything else as rendered.
fn model_msg(e: &ModelError) -> String {
    match e {
        ModelError::Content(m) => m.clone(),
        other => other.to_string(),
    }
}

/// How a pointer revision's entity id is derived: the first 60 bits of
/// `sha256(path NUL digest)`. `register_pointer` has no caller snowflake, and a
/// deterministic id keeps a replay byte-identical (ASSUMPTION, as PR 14's
/// `lock_entity_id`, design §3.4 As built PR 15).
fn pointer_entity_id(path: &str, digest: &Digest) -> i64 {
    let mut bytes = path.as_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(digest.to_string().as_bytes());
    i64::from_str_radix(&Digest::sha256(&bytes).hex()[..15], 16).unwrap_or(0)
}

/// The `file://` refusal of `register_pointer`.
fn refuse_dev_only(pointer: &DatasetPointer, what: &str) -> Result<()> {
    if pointer.locator.is_dev_only() {
        return Err(bad(format!(
            "{what}: a file:// locator is development-only and refused by the store \
             (design/unified-catalog.md §2.7; a per-namespace dev policy is PR 20)"
        )));
    }
    Ok(())
}

/// **D3: the publish/import bypass closure** (settled in round 3). A public
/// `publish` / `import` of a pointer type (`dataset`, `artifact`, `model`) is
/// refused outright with `invalid identifier: … pointer revisions are written only
/// through register_pointer`, whatever the content or `meta`: called right after
/// the v2 gate, before the content is parsed, canonicalized or hashed (a string
/// compare) and before any read, so nothing is appended. Every v2 pointer revision
/// is therefore written by `register_pointer`, with the `<ns>/<segment>/<name>`
/// path mapping and its `sys.at_uri.*` URI index — which is what makes
/// `pointers_at_uri` the full set. Other types are untouched; a v1 `register` of
/// these types is unchanged (and ignored by pointer reads: no envelope actor).
pub(super) fn refuse_pointer_publish(req: &PublishRequest, what: &str) -> Result<()> {
    if !is_pointer_resource_type(&req.resource_type) {
        return Ok(());
    }
    Err(bad(format!(
        "{what} of {:?}: a {} cannot be published or imported; pointer revisions are \
         written only through register_pointer (design/unified-catalog.md §2.7, ADR-1)",
        req.path, req.resource_type
    )))
}

/// The `sys.at_uri.<hash>` → revision a trusted c3 forward row of `path` records, or
/// `None` when the row is not trusted: it must carry the envelope `actor`, be a
/// language-neutral `Set` named `sys.at_uri.<64 lowercase hex>`, and hold a
/// **pinned** `Ref` (revision > 0) to this same `path`. Anything else (an
/// `Unset`, an actor-less row, a `Ref` to another path) is ignored.
fn at_uri_event(path: &str, op: &AttributeOp) -> Option<(String, u32)> {
    op.actor.as_ref()?;
    if op.path != path {
        return None;
    }
    let AttributeOpKind::Set(a) = &op.op else {
        return None;
    };
    if a.lang.is_some() {
        return None;
    }
    let hash = uri_hash_of_attribute_name(&a.name)?;
    match &a.value {
        AttributeValue::Ref(r) if r.path == path => match r.version {
            Some(v) if v > 0 => Some((hash.to_string(), v)),
            _ => None,
        },
        _ => None,
    }
}

/// `(from revision, to path, to revision, kind label, execution id)`: the replay
/// identity of an observed lineage edge of one source path (D5). Unlike
/// [`catalog_model::ops::RelationOp::edge_key`] it keeps the source revision and the
/// execution id, so two executions, or two source revisions, are distinct edges.
type LineageId = (u32, String, u32, &'static str, i64);

/// One observed lineage edge that passed every check of
/// [`CatalogStore::record_observed_lineage`] (steps 2–4), ready to append (PR 20a:
/// the split that lets a batch check every item before appending any).
#[derive(Debug)]
pub(super) struct CheckedLineage {
    /// Trimmed, validated.
    actor: String,
    execution_id: i64,
    /// `(path, revision, lowercase resource type)` of the playbook revision.
    from: (String, u32, String),
    /// `(path, revision, lowercase resource type)` of the pointer revision.
    to: (String, u32, String),
    kind: RelationKind,
    kind_text: &'static str,
}

fn lineage_kind(kind: &RelationKind) -> Option<&'static str> {
    match kind {
        RelationKind::Produces => Some(PRODUCES),
        RelationKind::Consumes => Some(CONSUMES),
        _ => None,
    }
}

/// The [`LineageId`] of a relation whose source is `from_path`, when it is an
/// observed lineage edge with both ends pinned.
fn lineage_identity(from_path: &str, r: &Relation) -> Option<LineageId> {
    if r.from_entity.path != from_path {
        return None;
    }
    let kind = lineage_kind(&r.kind)?;
    let Provenance::Observed { execution_id } = r.discovered_by else {
        return None;
    };
    let from_rev = r.from_entity.version.filter(|v| *v > 0)?;
    let to_rev = r.to_entity.version.filter(|v| *v > 0)?;
    Some((
        from_rev,
        r.to_entity.path.clone(),
        to_rev,
        kind,
        execution_id,
    ))
}

/// **The lineage index** (D5): an in-memory, watermarked fold of the whole c2 log
/// kept inside PR 14's [`super::graph::EdgeScan`] (one pass after open in bounded
/// batches, then only the ops after the watermark, including this store's own
/// appends; nothing persisted). It replaces per-call rescans of a source's forward
/// history, which grow with every execution.
///
/// * `by_source`: every trusted observed lineage identity still live among the
///   forward c2 ops of each source path, over **all** rows in log order, with the
///   `op_seq` of the first row that recorded it. Trusted = the envelope `actor`
///   present (only `record_observed_lineage` writes one on these kinds). A
///   `Retracted { to, kind }` row (any actor; retraction is never gated) removes
///   every identity towards `(to.path, to.version)` of that kind, whatever its
///   source revision or execution, exactly as the v1 fold does; a later record
///   restores it.
/// * `by_target`: pointer path → every source path that ever had a trusted
///   identity onto it (a superset: confirmed against `by_source` on read).
/// * `reverse`: `(\u{1}to/<target> key, source path, kind)` → the latest
///   lineage reverse row's `live` and the latest actor-carrying one's (the
///   [`super::graph::ReverseState`] shape), for the self-heal decision.
///
/// Every key's rows live in one shard (forward rows by source path, reverse rows
/// by their key), and shards are read in `op_seq` order, so per-key order is the
/// log order.
#[derive(Debug, Default)]
pub(super) struct LineageIndex {
    by_source: BTreeMap<String, BTreeMap<LineageId, u64>>,
    by_target: BTreeMap<String, BTreeSet<String>>,
    reverse: BTreeMap<ReverseKey, (Option<bool>, Option<bool>)>,
}

/// `(\u{1}to/<target> key, source path, kind)` of a lineage reverse row.
type ReverseKey = (String, String, String);

impl LineageIndex {
    /// Fold one c2 op (any kind, in log order) into the index.
    pub(super) fn apply(&mut self, op: &RelationOp) {
        match &op.op {
            RelationOpKind::Asserted(r) => {
                if op.actor.is_none() {
                    return;
                }
                if let Some(id) = lineage_identity(&op.from_path, r) {
                    self.by_target
                        .entry(id.1.clone())
                        .or_default()
                        .insert(op.from_path.clone());
                    self.by_source
                        .entry(op.from_path.clone())
                        .or_default()
                        .entry(id)
                        .or_insert(op.op_seq);
                }
            }
            RelationOpKind::Retracted { to, kind } => {
                if let Some(live) = self.by_source.get_mut(&op.from_path) {
                    live.retain(|id, _| {
                        !(id.1 == to.path && Some(id.2) == to.version && id.3 == kind)
                    });
                }
            }
            RelationOpKind::ReverseEdge {
                index,
                from_path,
                kind,
                live,
            } => {
                if kind != PRODUCES && kind != CONSUMES {
                    return;
                }
                let slot = self
                    .reverse
                    .entry((index.clone(), from_path.clone(), kind.clone()))
                    .or_default();
                slot.0 = Some(*live);
                if op.actor.is_some() {
                    slot.1 = Some(*live);
                }
            }
        }
    }

    /// The `op_seq` of the first row recording a live identity of `from_path`.
    fn existing(&self, from_path: &str, id: &LineageId) -> Option<u64> {
        self.by_source.get(from_path)?.get(id).copied()
    }

    /// Whether the reverse rows of `(to_path, from_path, kind)` are healthy: the
    /// latest one is live and the latest actor-carrying one is live (as
    /// [`reverse_healthy`] for dependency edges).
    fn reverse_healthy(&self, to_path: &str, from_path: &str, kind: &str) -> bool {
        self.reverse.get(&(
            edge_to_key(to_path),
            from_path.to_string(),
            kind.to_string(),
        )) == Some(&(Some(true), Some(true)))
    }

    /// The live identities of `from_path`.
    fn of_source(&self, from_path: &str) -> impl Iterator<Item = &LineageId> {
        self.by_source
            .get(from_path)
            .into_iter()
            .flat_map(|m| m.keys())
    }

    /// The source paths that ever had a trusted identity onto `to_path`.
    fn sources_of(&self, to_path: &str) -> impl Iterator<Item = &String> {
        self.by_target.get(to_path).into_iter().flatten()
    }
}

/// The [`LineageIndex`] fold of one source path's ops (tests).
#[cfg(test)]
fn trusted_lineage(from_path: &str, ops: Vec<RelationOp>) -> BTreeMap<LineageId, u64> {
    let mut index = LineageIndex::default();
    for op in ops.iter().filter(|o| o.from_path == from_path) {
        index.apply(op);
    }
    index.by_source.remove(from_path).unwrap_or_default()
}

fn lineage_edge(from_path: &str, id: &LineageId) -> LineageEdge {
    LineageEdge {
        playbook_path: from_path.to_string(),
        playbook_revision: id.0,
        pointer_path: id.1.clone(),
        pointer_revision: id.2,
        kind: id.3.to_string(),
        execution_id: id.4,
    }
}

/// A canonical, non-reverse, non-synthetic path, else `invalid identifier:`.
fn check_path(path: &str, what: &str) -> Result<CatalogPath> {
    let p = CatalogPath::parse(path).map_err(|e| bad(format!("{what}: {e}")))?;
    assert_forward_path_is_not_a_synthetic_key(path).map_err(bad)?;
    assert_forward_path_is_not_a_reverse_key(path).map_err(bad)?;
    Ok(p)
}

fn check_revision(path: &str, revision: u32, what: &str) -> Result<()> {
    if revision == 0 {
        return Err(bad(format!(
            "{what}: {path:?} revision 0 does not exist; revisions start at 1"
        )));
    }
    Ok(())
}

impl CatalogStore {
    // --- register_pointer -------------------------------------------------------

    /// **Register a metadata-only pointer** (design §2.7, ADR-1, §3.2
    /// `catalog.pointer.registered`, §3.4; roadmap PR 15).
    ///
    /// Checked in this order; **nothing is appended before step 6**, all under the
    /// single writer. Every refusal is `invalid identifier:` unless noted:
    ///
    /// 1. **The v2 gate**: `invalid identifier: v2 write refused: a pointer
    ///    registration …` whatever else is wrong.
    /// 2. **Actor**: the shared rules (stored trimmed).
    /// 3. **Type and path**: `resource_type` is `dataset`, `artifact` or `model`
    ///    (exact, lowercase); `path` is a canonical [`CatalogPath`], not in the
    ///    reserved `system` namespace, and its second segment matches the type —
    ///    `<ns>/datasets/<rest>`, `<ns>/artifacts/<rest>`, `<ns>/models/<rest>`
    ///    (**ASSUMPTION**, owner sign-off).
    /// 4. **The pointer**: [`DatasetPointer::validate`] (the PR 7 rules: closed
    ///    fields, a schema fingerprint only, no rows / column lists / schema bodies,
    ///    inline credentials refused) and **no `file://` locator** (owner sign-off;
    ///    a dev-namespace policy is deferred to PR 20).
    /// 5. **Content**: the canonical JSON ([`DatasetPointer::to_canonical_json`]),
    ///    capped at 65,536 bytes on the exact content bytes ([`check_content_size`]:
    ///    `invalid identifier: a pointer registration: pointer content is N bytes;
    ///    the cap is 65536 …`), then round-tripped through
    ///    [`DatasetPointer::from_canonical_json`] as a guard; its sha256 must equal
    ///    its canonical digest (else `invalid state:`).
    /// 6. **Publish** (PR 12): resource type as given, `meta.media_type =
    ///    application/vnd.noetl.pointer+json`, `meta.canonical_digest` = the content
    ///    digest, `entity_id` derived deterministically from path and digest (no
    ///    semver). The PR 10 one-type-per-path rule (`already exists:`) and the
    ///    per-path digest dedup onto a live revision apply. A dedup onto a revision
    ///    that is **not a pointer revision** ([`Self::pointer_revision`]: identical
    ///    bytes registered by a v1 `register` without `meta`, or by a gated
    ///    `register()` with a pointer `meta` but no envelope actor) is refused
    ///    (`invalid identifier:`; the dedup appended nothing), since no pointer
    ///    read would ever confirm it.
    /// 7. **The URI index** (c3), forward then reverse, with the envelope actor:
    ///    `sys.at_uri.<uri_hash>` names, per `(path, uri_hash)`, the **highest**
    ///    revision of the path registered at that URI. The `Set` (+ live reverse
    ///    row) is written only when the highest **confirmed** trusted revision is
    ///    absent or **lower**, so a dedup onto an older revision never moves it back.
    ///    A new revision at another URI writes the new hash's row and **never
    ///    unsets** the old one (revisions are immutable: `path@1` is still at the
    ///    old URI; owner sign-off). When no `Set` is needed and the actor-carrying
    ///    reverse row is not live (a crash between the two rows of an earlier call),
    ///    only the reverse row is re-appended (`reverse_repaired`).
    ///
    /// **Crash ordering and replay:** c1, then the c3 forward row, then the reverse
    /// row. A replay deduplicates the publish, re-checks the forward row and appends
    /// whatever is missing; a second replay appends nothing. `tick()` is unchanged.
    pub fn register_pointer(
        &mut self,
        resource_type: &str,
        path: &str,
        pointer: &DatasetPointer,
        actor: &str,
    ) -> Result<PointerRegistered> {
        // 1. The gate, before anything else (and before any read).
        if !self.v2_writes {
            return Err(v2_write_refused(
                "a pointer registration (a `dataset`/`artifact`/`model` entity carrying \
                 `Entity.meta` and `sys.at_uri.*` attribute rows, each with an envelope \
                 `actor`)",
            ));
        }
        // 2. Actor.
        let actor = validate_actor(actor, WHAT_POINTER)?;
        // 3. Type and path.
        let Some(segment) = pointer_path_segment(resource_type) else {
            return Err(bad(format!(
                "{WHAT_POINTER}: resource type {resource_type:?} is not a pointer type \
                 (dataset, artifact or model)"
            )));
        };
        // The `system` refusal first and ASCII case-insensitively (`System/…` too),
        // exactly as every other write (`v2_api::refuse_system_path`).
        super::v2_api::refuse_system_path(path, WHAT_POINTER)?;
        let p = check_path(path, WHAT_POINTER)?;
        match p.rest().split_once('/') {
            Some((second, rest)) if second == segment && !rest.is_empty() => {}
            _ => {
                return Err(bad(format!(
                    "{WHAT_POINTER}: a {resource_type} must be registered under \
                     <namespace>/{segment}/<name>; {path:?} is not"
                )))
            }
        }
        // 4. The pointer.
        pointer
            .validate()
            .map_err(|e| bad(format!("{WHAT_POINTER}: {}", model_msg(&e))))?;
        refuse_dev_only(pointer, WHAT_POINTER)?;
        // 5. Content: the cap on the exact bytes, then the round-trip guard.
        let content = pointer
            .to_canonical_json()
            .map_err(|e| bad(format!("{WHAT_POINTER}: {}", model_msg(&e))))?;
        check_content_size(content.len())
            .map_err(|e| bad(format!("{WHAT_POINTER}: {}", model_msg(&e))))?;
        match DatasetPointer::from_canonical_json(&content) {
            Ok(back) if &back == pointer => {}
            _ => {
                return Err(bad(format!(
                    "{WHAT_POINTER}: the pointer does not round-trip through its canonical \
                     content"
                )))
            }
        }
        let digest = Digest::sha256(content.as_bytes());
        match canonical_digest(&content) {
            Ok(d) if d == digest => {}
            _ => {
                return Err(CatalogError::InvalidState(format!(
                    "pointer refused: the canonical digest of the pointer content does not \
                     equal its sha256 {digest}"
                )))
            }
        }
        // 6. Publish, through the internal path that admits pointer types (the
        // public `publish` / `import` refuse them, D3).
        let published = self.publish_or_import(
            PublishRequest {
                resource_type: resource_type.to_string(),
                path: path.to_string(),
                content,
                entity_id: pointer_entity_id(path, &digest),
                meta: VersionMeta::new(digest.clone(), MEDIA_TYPE_POINTER),
                actor: actor.clone(),
            },
            None,
            PointerTypes::Allowed,
        )?;
        let revision = published.revision;
        // The recorded entity wins on a dedup (its entity id and type). A dedup onto
        // a revision that is not a pointer revision (identical bytes registered by a
        // v1 `register`: no `meta`, or a gated `register()` with a pointer `meta`
        // but no envelope actor): pointer reads ignore it, so indexing it would be
        // dead weight. Refused; the dedup appended nothing, so nothing is appended.
        // (A fresh append always carries the actor, so it always confirms.)
        let Some((view, _)) = self.pointer_revision(path, revision)? else {
            return Err(bad(format!(
                "{WHAT_POINTER}: {path:?} revision {revision} already holds this content \
                 but is not a pointer revision (no actor-carrying registration with \
                 meta.media_type {MEDIA_TYPE_POINTER}: a v1 registration); register changed \
                 content (e.g. a version_id) to allocate a new revision"
            )));
        };
        // 7. The URI index, forward then reverse.
        let uri_hash = pointer.locator.uri_hash();
        let current = match self.at_uri_state(path)?.get(&uri_hash) {
            Some(revs) => self
                .confirmed_at_uri(path, &uri_hash, revs)?
                .map(|(r, _)| r),
            None => None,
        };
        let mut index_appended = false;
        let mut reverse_repaired = false;
        if current.is_none_or(|c| c < revision) {
            let [forward, reverse] = Self::pointer_uri_rows(
                &view.entity.resource_type.to_lowercase(),
                path,
                &uri_hash,
                revision,
                view.entity.entity_id,
                &actor,
            );
            self.append_attribute(forward)?;
            self.append_attribute(reverse)?;
            index_appended = true;
        } else if self.at_uri_reverse_state(&uri_hash, path)? != Some(true) {
            self.append_attribute(Self::at_uri_reverse_row(path, &uri_hash, &actor))?;
            reverse_repaired = true;
        }
        Ok(PointerRegistered {
            path: path.to_string(),
            revision,
            digest,
            deduplicated: published.deduplicated,
            uri_hash,
            index_appended,
            reverse_repaired,
        })
    }

    /// **The rows of one URI-index write, in append order** (forward first, §3.4):
    /// the c3 `Set` of `sys.at_uri.<uri_hash>` = `Ref(pinned(resource_type, path,
    /// revision))` (`lang: None`, `entity_id` of the revision) and its live reverse
    /// row, each with the envelope `actor` (§2.1). The single definition, so tests
    /// write exactly what [`Self::register_pointer`] writes. Public only so the
    /// rollback-limit test (`tests/v1_reader_rejects_v2_records.rs`) checks the
    /// production rows; it appends nothing and validates nothing.
    #[doc(hidden)]
    pub fn pointer_uri_rows(
        resource_type: &str,
        path: &str,
        uri_hash: &str,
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
                    at_uri_attribute_name(uri_hash),
                    AttributeValue::Ref(EntityRef::pinned(resource_type, path, revision)),
                ))),
                actor: Some(actor.to_string()),
            },
            Self::at_uri_reverse_row(path, uri_hash, actor),
        ]
    }

    /// The live reverse-index row of a URI-index row (`\u{1}attr/sys.at_uri.<hash>` →
    /// `path`). Never tombstoned: the index is append-only (D4).
    fn at_uri_reverse_row(path: &str, uri_hash: &str, actor: &str) -> AttributeOp {
        AttributeOp {
            op_seq: 0,
            path: path.to_string(),
            op: AttributeOpKind::Reverse {
                index: reverse_key(&at_uri_attribute_name(uri_hash)),
                path: path.to_string(),
                live: true,
            },
            actor: Some(actor.to_string()),
        }
    }

    /// uri hash → **every** revision a trusted `sys.at_uri.*` row of `path` names
    /// ([`at_uri_event`]), unconfirmed. One indexed c3 read.
    fn at_uri_state(&self, path: &str) -> Result<BTreeMap<String, BTreeSet<u32>>> {
        let mut out: BTreeMap<String, BTreeSet<u32>> = BTreeMap::new();
        for op in self
            .attributes
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .iter()
            .filter(|o| !o.op.is_reverse())
        {
            if let Some((hash, rev)) = at_uri_event(path, op) {
                out.entry(hash).or_default().insert(rev);
            }
        }
        Ok(out)
    }

    /// The **highest confirmed** revision among `revisions` (the trusted
    /// `sys.at_uri.<uri_hash>` rows of `path`) with its view: each is confirmed
    /// first — a pointer revision ([`Self::pointer_revision`]: an actor-carrying
    /// `Registered` row, a pointer type, `meta.media_type` [`MEDIA_TYPE_POINTER`],
    /// content that decodes) whose
    /// locator hashes to `uri_hash` — highest first, so a higher stale, forged or
    /// malformed row never masks a valid lower one. One c1 indexed read per
    /// revision tried.
    fn confirmed_at_uri(
        &self,
        path: &str,
        uri_hash: &str,
        revisions: &BTreeSet<u32>,
    ) -> Result<Option<(u32, RevisionView)>> {
        for &rev in revisions.iter().rev() {
            if let Some((view, pointer)) = self.pointer_revision(path, rev)? {
                if pointer.locator.uri_hash() == uri_hash {
                    return Ok(Some((rev, view)));
                }
            }
        }
        Ok(None)
    }

    /// The folded **actor-carrying** reverse row of `(uri_hash, path)`: `Some(live)`
    /// of the latest one, `None` when there is none. Actor-less (forgeable) rows are
    /// ignored and never touched, as for tags (PR 13). Answered from the
    /// incremental c3 scan (`TagScan::at_uri_reverse`: one pass after open in
    /// bounded batches, then only the rows appended since, this store's own
    /// included), so a replay costs O(new c3 rows + log n) — never a read of every
    /// reverse row under the hash (all paths at that URI), which made N replays of
    /// N paths sharing a URI O(N²) under the writer (round 2 review). Called only
    /// when no forward row is needed.
    fn at_uri_reverse_state(&self, uri_hash: &str, path: &str) -> Result<Option<bool>> {
        let scan = self.attribute_scan_refreshed()?;
        Ok(scan
            .at_uri_reverse
            .get(&(uri_hash.to_string(), path.to_string()))
            .copied())
    }

    /// [`Self::at_uri_reverse_state`] by a full read of the hash's reverse key —
    /// the pre-round-2 definition, kept for tests as the oracle the scan must
    /// agree with.
    #[cfg(test)]
    fn at_uri_reverse_state_by_key(&self, uri_hash: &str, path: &str) -> Result<Option<bool>> {
        let key = reverse_key(&at_uri_attribute_name(uri_hash));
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

    // --- pointers_at_uri --------------------------------------------------------

    /// **Every pointer registered at a URI** (§3.3 "pointer by URI"; PR 15), with
    /// `uri` parsed and normalized by [`Locator::parse`] (an invalid locator is
    /// `invalid identifier:`), so every spelling of one normal form (`HTTPS://`,
    /// an uppercase host, a default port, an empty `https` path) answers alike, and
    /// different keys (`s3://b/Key` vs `s3://b/key`) never do. See
    /// [`Self::pointers_at_locator`].
    pub fn pointers_at_uri(&self, uri: &str) -> Result<PointersAtUri> {
        let locator = Locator::parse(uri).map_err(|e| bad(format!("pointers at uri: {e}")))?;
        self.pointers_at_locator(&locator)
    }

    /// **Every pointer registered at `locator`**: the full set, sorted by path, as
    /// `{uri, uri_hash, count, complete: true, items: [{path, revision,
    /// resource_type, archived, lifecycle}]}` — per path, the highest **confirmed**
    /// revision registered at that URI (D4).
    ///
    /// Candidates are every path the `\u{1}attr/sys.at_uri.<hash>` reverse index ever
    /// named plus every path with an actor-carrying forward `sys.at_uri.<hash>` row
    /// (the in-memory c3 scan generalising PR 13's tag scan: one pass after open in
    /// bounded batches, then incrementally from a watermark; nothing persisted).
    /// For each, every revision a trusted pinned `Ref` to the same path names is
    /// **confirmed first** — a pointer revision ([`Self::pointer_revision`]: an
    /// actor-carrying `Registered` row, pointer resource type, `meta.media_type`
    /// [`MEDIA_TYPE_POINTER`], content that decodes with
    /// [`DatasetPointer::from_canonical_json`]) whose locator's `uri_hash()` is this
    /// hash — and only then is the highest confirmed one taken. So a missing,
    /// stale or forged row (even a higher one) never changes the answer.
    ///
    /// **The full set:** every v2 pointer revision is written by
    /// [`Self::register_pointer`] (the public `publish` / `import` refuse pointer
    /// types, D3), which writes its URI row after c1 and heals it on replay.
    ///
    /// **No lifecycle filtering** (owner sign-off): a yanked or archived revision is
    /// listed with its `archived` / `lifecycle`, so callers decide. Reads whatever
    /// the v2 gate says. Cost: one reverse-key read, the incremental scan, and per
    /// candidate one c3 indexed read plus one c1 indexed read per revision tried
    /// (highest first, until one confirms).
    pub fn pointers_at_locator(&self, locator: &Locator) -> Result<PointersAtUri> {
        let uri_hash = locator.uri_hash();
        let key = reverse_key(&at_uri_attribute_name(&uri_hash));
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
        {
            let scan = self.attribute_scan_refreshed()?;
            candidates.extend(scan.at_uri.get(&uri_hash).into_iter().flatten().cloned());
        }
        let mut items = Vec::new();
        for path in candidates {
            let Some(revs) = self.at_uri_state(&path)?.remove(&uri_hash) else {
                continue;
            };
            if let Some((revision, view)) = self.confirmed_at_uri(&path, &uri_hash, &revs)? {
                items.push(PointerAtUri {
                    path,
                    revision,
                    resource_type: view.entity.resource_type.to_lowercase(),
                    archived: view.archived,
                    lifecycle: view.lifecycle,
                });
            }
        }
        Ok(PointersAtUri {
            uri: locator.as_str().to_string(),
            uri_hash,
            count: items.len(),
            complete: true,
            items,
        })
    }

    // --- observed lineage -------------------------------------------------------

    /// **Record one observed lineage edge** (design §2.7 "Lineage", §3.2
    /// `catalog.lineage.observed`, §3.4; roadmap PR 15): playbook revision `from`
    /// `Produces` / `Consumes` pointer revision `to` in execution `execution_id`.
    /// One edge per call.
    ///
    /// Checked in this order; nothing is appended before every check passed:
    ///
    /// 1. **The v2 gate**: `invalid identifier: v2 write refused: a lineage record …`.
    /// 2. **Actor** (the shared rules).
    /// 3. **Inputs** (`invalid identifier:`): `execution_id > 0`; `kind` is
    ///    `Produces` or `Consumes`; both paths canonical, revisions not 0.
    /// 4. **Ends**: both `(path, revision)` registered (`not found:`); the source's
    ///    resource type is `playbook` (**ASSUMPTION**, owner sign-off) and the
    ///    target is a **pointer revision** ([`Self::pointer_revision`]: `dataset`,
    ///    `artifact` or `model`, an actor-carrying `Registered` row, `meta.media_type`
    ///    [`MEDIA_TYPE_POINTER`] and content that decodes as a pointer, so never a
    ///    v1 or actor-less registration) (`invalid identifier:`).
    ///    Lineage onto an archived or yanked pointer is allowed (historical
    ///    evidence).
    /// 5. **Append**, forward then reverse, with the envelope actor:
    ///    `Asserted(Relation { from: pinned playbook, to: pinned pointer, kind,
    ///    Observed { execution_id } })` and its `ReverseEdge` row.
    ///
    /// **Replay (self-heal):** the identity is `(source path and revision, target
    /// path and revision, kind, execution_id)` over every trusted (actor-carrying)
    /// forward row of the source, retractions honoured, read from the incremental
    /// [`LineageIndex`] (O(new c2 ops) after the first call since open, never a
    /// rescan of the source's history). A present identity appends
    /// no forward row (`changed: false`, the original `op_seq`); when its reverse
    /// row is missing or stale only the reverse row is re-appended
    /// (`reverse_repaired`). A different execution, or a different source
    /// revision, is a distinct edge. Lineage edges never enter the PR 14
    /// dependency closure, `rdeps` or locks.
    pub fn record_observed_lineage(
        &mut self,
        execution_id: i64,
        from: (&str, u32),
        to: (&str, u32),
        kind: RelationKind,
        actor: &str,
    ) -> Result<LineageRecorded> {
        // 1. The gate, before anything else (and before any read).
        self.check_lineage_gate()?;
        let checked = self.check_observed_lineage(execution_id, from, to, kind, actor)?;
        self.append_observed_lineage(checked)
    }

    /// Step 1 of [`Self::record_observed_lineage`]: the v2 gate.
    pub(super) fn check_lineage_gate(&self) -> Result<()> {
        if !self.v2_writes {
            return Err(v2_write_refused(
                "a lineage record (a `produces`/`consumes` edge with \
                 `Provenance::Observed` and an envelope `actor`)",
            ));
        }
        Ok(())
    }

    /// Steps 2–4 of [`Self::record_observed_lineage`]: every check, **no append**
    /// and no write of any kind (a read of the two ends only), so a batch can check
    /// all its items before appending any (PR 20a,
    /// [`Self::record_observed_lineage_batch`]). The gate is the caller's.
    pub(super) fn check_observed_lineage(
        &self,
        execution_id: i64,
        from: (&str, u32),
        to: (&str, u32),
        kind: RelationKind,
        actor: &str,
    ) -> Result<CheckedLineage> {
        // 2. Actor.
        let actor = validate_actor(actor, WHAT_LINEAGE)?;
        // 3. Inputs.
        if execution_id <= 0 {
            return Err(bad(format!(
                "{WHAT_LINEAGE}: execution_id {execution_id} must be positive"
            )));
        }
        let Some(kind_text) = lineage_kind(&kind) else {
            return Err(bad(format!(
                "{WHAT_LINEAGE}: relation kind {:?} is not lineage; only produces and \
                 consumes are recorded",
                kind.discriminant()
            )));
        };
        let (from_path, from_rev) = from;
        let (to_path, to_rev) = to;
        check_path(from_path, WHAT_LINEAGE)?;
        check_path(to_path, WHAT_LINEAGE)?;
        // PR 20a: no lineage row lands under the reserved `system` namespace (the
        // rows are keyed by the source; a `system` target is refused too).
        super::v2_api::refuse_system_path(from_path, WHAT_LINEAGE)?;
        super::v2_api::refuse_system_path(to_path, WHAT_LINEAGE)?;
        check_revision(from_path, from_rev, WHAT_LINEAGE)?;
        check_revision(to_path, to_rev, WHAT_LINEAGE)?;
        // 4. Ends.
        let from_type = self.registered_type(from_path, from_rev)?;
        let to_view = self.registered_view(to_path, to_rev)?;
        let to_type = to_view.entity.resource_type.to_lowercase();
        if from_type != PLAYBOOK {
            return Err(bad(format!(
                "{WHAT_LINEAGE}: the source {from_path}@{from_rev} is a {from_type:?}; observed \
                 lineage is recorded from a playbook revision"
            )));
        }
        if !is_pointer_resource_type(&to_type) {
            return Err(bad(format!(
                "{WHAT_LINEAGE}: the target {to_path}@{to_rev} is a {to_type:?}; observed \
                 lineage is recorded onto a pointer (dataset, artifact or model)"
            )));
        }
        if self.pointer_revision(to_path, to_rev)?.is_none() {
            return Err(bad(format!(
                "{WHAT_LINEAGE}: the target {to_path}@{to_rev} is not a pointer revision \
                 (it must be registered with an envelope actor, carry meta.media_type \
                 {MEDIA_TYPE_POINTER} and decode as a pointer; a v1-registered {to_type} \
                 is not one)"
            )));
        }
        Ok(CheckedLineage {
            actor,
            execution_id,
            from: (from_path.to_string(), from_rev, from_type),
            to: (to_path.to_string(), to_rev, to_type),
            kind,
            kind_text,
        })
    }

    /// Step 5 of [`Self::record_observed_lineage`]: the replay check, then the
    /// append, for an edge [`Self::check_observed_lineage`] accepted.
    pub(super) fn append_observed_lineage(
        &mut self,
        checked: CheckedLineage,
    ) -> Result<LineageRecorded> {
        let CheckedLineage {
            actor,
            execution_id,
            from: (from_path, from_rev, from_type),
            to: (to_path, to_rev, to_type),
            kind,
            kind_text,
        } = checked;
        let (from_path, to_path) = (from_path.as_str(), to_path.as_str());
        // 5. Replay check, then append.
        let id: LineageId = (
            from_rev,
            to_path.to_string(),
            to_rev,
            kind_text,
            execution_id,
        );
        // One incremental refresh of the lineage index (O(new c2 ops) after the
        // first call since open), never a rescan of the source's history.
        let (existing, healthy) = {
            let scan = self.edge_scan_refreshed()?;
            (
                scan.lineage.existing(from_path, &id),
                scan.lineage.reverse_healthy(to_path, from_path, kind_text),
            )
        };
        let rel = Relation::new(
            EntityRef::pinned(&from_type, from_path, from_rev),
            EntityRef::pinned(&to_type, to_path, to_rev),
            kind,
            Provenance::Observed { execution_id },
        );
        if let Some(op_seq) = existing {
            if !healthy {
                let [_, reverse] = Self::lineage_edge_rows(rel, &actor);
                self.append_relation(reverse)?;
            }
            return Ok(LineageRecorded {
                op_seq,
                changed: false,
                reverse_repaired: !healthy,
            });
        }
        let [forward, reverse] = Self::lineage_edge_rows(rel, &actor);
        let op_seq = self.append_relation(forward)?;
        self.append_relation(reverse)?;
        Ok(LineageRecorded {
            op_seq,
            changed: true,
            reverse_repaired: false,
        })
    }

    /// **The rows of one observed lineage edge, in append order** (forward first,
    /// §3.4): the c2 `Asserted` row and its live `ReverseEdge` row, each with the
    /// envelope `actor` (§2.1). The single definition, so tests write exactly what
    /// [`Self::record_observed_lineage`] writes. Public only so the rollback-limit
    /// test checks the production rows; it appends nothing and validates nothing.
    #[doc(hidden)]
    pub fn lineage_edge_rows(rel: Relation, actor: &str) -> [RelationOp; 2] {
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

    /// The lowercase resource type of registered `path@revision`, else `not found:`.
    fn registered_type(&self, path: &str, revision: u32) -> Result<String> {
        Ok(self
            .registered_view(path, revision)?
            .entity
            .resource_type
            .to_lowercase())
    }

    /// The view of registered `path@revision`, else `not found:`.
    fn registered_view(&self, path: &str, revision: u32) -> Result<RevisionView> {
        self.revision(path, revision)?.ok_or_else(|| {
            CatalogError::NotFound(format!(
                "{WHAT_LINEAGE}: {path:?} revision {revision} is not registered"
            ))
        })
    }

    /// **Who produced a pointer** (§3.3 "lineage (produced-by)"; PR 15): every
    /// trusted observed `produces` edge onto `pointer_path` (onto `revision` only,
    /// when given), one hop, as the full sorted set with execution ids. See
    /// [`Self::consumed_by`] for the candidate rule.
    pub fn produced_by(&self, pointer_path: &str, revision: Option<u32>) -> Result<LineageEdges> {
        self.lineage_into(pointer_path, revision, PRODUCES)
    }

    /// **Who consumed a pointer** (§3.3 "lineage (consumed-by)"; PR 15): every
    /// trusted observed `consumes` edge onto `pointer_path` (`revision` filter
    /// optional), one hop, the full set sorted by (playbook path, playbook revision,
    /// pointer path, pointer revision, kind, execution id).
    ///
    /// Answered from the [`LineageIndex`] (an in-memory, watermarked fold of the c2
    /// log kept next to PR 14's `rdeps` scan, never walked by it): every source
    /// that ever had a trusted identity onto `pointer_path`, confirmed against its
    /// live identities (actor-carrying `Observed` edges only, retractions
    /// honoured), so a missing, stale or forged row never changes the answer. Reads whatever the gate says; `pointer_path` must be
    /// canonical and `revision` not 0 (`invalid identifier:`). No multi-hop or
    /// depth (PR 19).
    pub fn consumed_by(&self, pointer_path: &str, revision: Option<u32>) -> Result<LineageEdges> {
        self.lineage_into(pointer_path, revision, CONSUMES)
    }

    /// **What a playbook revision produced** (one hop): every trusted observed
    /// `produces` edge from `path@revision` (the [`LineageIndex`]).
    pub fn outputs_of(&self, path: &str, revision: u32) -> Result<LineageEdges> {
        self.lineage_from(path, revision, PRODUCES)
    }

    /// **What a playbook revision consumed** (one hop): every trusted observed
    /// `consumes` edge from `path@revision` (the [`LineageIndex`]).
    pub fn inputs_of(&self, path: &str, revision: u32) -> Result<LineageEdges> {
        self.lineage_from(path, revision, CONSUMES)
    }

    fn lineage_from(&self, path: &str, revision: u32, kind: &str) -> Result<LineageEdges> {
        const WHAT: &str = "a lineage query";
        check_path(path, WHAT)?;
        check_revision(path, revision, WHAT)?;
        let scan = self.edge_scan_refreshed()?;
        let items = scan
            .lineage
            .of_source(path)
            .filter(|id| id.0 == revision && id.3 == kind)
            .map(|id| lineage_edge(path, id))
            .collect();
        Ok(LineageEdges::from_items(items))
    }

    fn lineage_into(
        &self,
        pointer_path: &str,
        revision: Option<u32>,
        kind: &str,
    ) -> Result<LineageEdges> {
        const WHAT: &str = "a lineage query";
        check_path(pointer_path, WHAT)?;
        if let Some(r) = revision {
            check_revision(pointer_path, r, WHAT)?;
        }
        let scan = self.edge_scan_refreshed()?;
        let mut items = Vec::new();
        for from in scan.lineage.sources_of(pointer_path) {
            for id in scan.lineage.of_source(from) {
                if id.1 == pointer_path && id.3 == kind && revision.is_none_or(|r| r == id.2) {
                    items.push(lineage_edge(from, id));
                }
            }
        }
        Ok(LineageEdges::from_items(items))
    }
}

impl CatalogStore {
    /// **The one definition of a pointer revision** (round 3 review): the view and
    /// pointer of registered `path@revision` when
    ///
    /// * the **exact `Registered` row the revision's view folds** (the latest one of
    ///   `(path, revision)`) carries the envelope `actor` — so a gated v1
    ///   `register()` with a valid pointer `meta` and content (which never writes an
    ///   actor) is **not** one, and neither is any actor-less re-registration on top
    ///   of a `register_pointer` row; and
    /// * the view is [`pointer_content`]: a pointer type, `meta.media_type`
    ///   [`MEDIA_TYPE_POINTER`], content that decodes.
    ///
    /// `None` otherwise (including not registered). Used by every confirmation:
    /// `register_pointer`'s dedup check, the lineage target check and
    /// `pointers_at_uri`. One c1 indexed read.
    fn pointer_revision(
        &self,
        path: &str,
        revision: u32,
    ) -> Result<Option<(RevisionView, DatasetPointer)>> {
        let ops: Vec<_> = self
            .entities
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| o.version == revision && !o.op.is_type_index())
            .collect();
        let trusted = ops
            .iter()
            .rev()
            .find(|o| matches!(o.op, EntityOpKind::Registered(_)))
            .is_some_and(|o| o.actor.is_some());
        if !trusted {
            return Ok(None);
        }
        let Some(view) = RevisionView::fold(ops.iter().map(|o| &o.op)) else {
            return Ok(None);
        };
        Ok(pointer_content(&view).map(|p| (view, p)))
    }
}

/// The pointer of `view` when its content is pointer content: a pointer resource
/// type, `meta.media_type` [`MEDIA_TYPE_POINTER`] (so a v1 registration without
/// `meta` never is one) and content that decodes
/// ([`DatasetPointer::from_canonical_json`]). **Not sufficient on its own**: a
/// pointer revision also needs an actor-carrying `Registered` row
/// ([`CatalogStore::pointer_revision`]).
fn pointer_content(view: &RevisionView) -> Option<DatasetPointer> {
    if !is_pointer_resource_type(&view.entity.resource_type.to_lowercase()) {
        return None;
    }
    if view.entity.meta.as_ref().map(|m| m.media_type.as_str()) != Some(MEDIA_TYPE_POINTER) {
        return None;
    }
    view.entity
        .content
        .as_deref()
        .and_then(|c| DatasetPointer::from_canonical_json(c).ok())
}

#[cfg(test)]
mod tests {
    use super::super::graph::reverse_healthy;
    use super::*;
    use crate::store::StoreConfig;
    use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;

    const ACTOR: &str = "token:publish";

    fn open(root: &std::path::Path) -> CatalogStore {
        CatalogStore::open(&StoreConfig::new(root).with_v2_writes(true)).expect("open")
    }

    fn pointer(uri: &str) -> DatasetPointer {
        DatasetPointer::new(Locator::parse(uri).unwrap())
    }

    fn uri_hash(uri: &str) -> String {
        Locator::parse(uri).unwrap().uri_hash()
    }

    /// Exactly `register_pointer`'s c1 rows (step 6) without its c3 rows: a crash
    /// after the publish. The public `publish` refuses pointer types (D3), so the
    /// crash is simulated through the same internal path `register_pointer` uses.
    fn publish_c1_only(s: &mut CatalogStore, req: PublishRequest) -> catalog_model::Published {
        s.publish_or_import(req, None, PointerTypes::Allowed)
            .unwrap()
    }

    fn c3_count(s: &CatalogStore) -> usize {
        s.attributes.read_partition_after(0, 0).unwrap().len()
    }

    fn c2_count(s: &CatalogStore) -> usize {
        s.relations.read_partition_after(0, 0).unwrap().len()
    }

    fn paths_at(s: &CatalogStore, uri: &str) -> Vec<(String, u32)> {
        s.pointers_at_uri(uri)
            .unwrap()
            .items
            .into_iter()
            .map(|i| (i.path, i.revision))
            .collect()
    }

    /// **Crash before the reverse row**: the pointer entity and the forward
    /// `sys.at_uri` row are written, the reverse row is lost. The answer is
    /// already right (candidates include the forward-row scan); the replay
    /// deduplicates the publish, appends only the reverse row; a second replay
    /// appends nothing. A crash after c1 only (no c3 row at all) is completed by
    /// the replay with both rows.
    #[test]
    fn a_crash_before_the_uri_rows_reads_correctly_and_the_replay_heals_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let uri = "s3://bucket/a/key";
        let p = pointer(uri);
        let rec = s
            .register_pointer("dataset", "ns/datasets/a", &p, ACTOR)
            .unwrap();
        assert!(rec.index_appended && !rec.reverse_repaired && !rec.deduplicated);

        // Simulate the crash on a second path: c1 + forward c3 row only.
        let content = p.to_canonical_json().unwrap();
        let digest = Digest::sha256(content.as_bytes());
        let published = publish_c1_only(
            &mut s,
            PublishRequest::new(
                "dataset",
                "ns/datasets/b",
                content,
                MEDIA_TYPE_POINTER,
                ACTOR,
            )
            .unwrap()
            .with_entity_id(pointer_entity_id("ns/datasets/b", &digest)),
        );
        let [forward, _lost] = CatalogStore::pointer_uri_rows(
            "dataset",
            "ns/datasets/b",
            &uri_hash(uri),
            published.revision,
            pointer_entity_id("ns/datasets/b", &digest),
            ACTOR,
        );
        s.append_attribute(forward).unwrap();
        // The answer does not depend on the missing reverse row.
        assert_eq!(
            paths_at(&s, uri),
            vec![("ns/datasets/a".into(), 1), ("ns/datasets/b".into(), 1)]
        );
        assert_eq!(
            s.at_uri_reverse_state(&uri_hash(uri), "ns/datasets/b")
                .unwrap(),
            None
        );
        let before = c3_count(&s);
        let replay = s
            .register_pointer("dataset", "ns/datasets/b", &p, ACTOR)
            .unwrap();
        assert!(replay.deduplicated && !replay.index_appended && replay.reverse_repaired);
        assert_eq!(c3_count(&s), before + 1, "only the reverse row");
        assert_eq!(
            s.at_uri_reverse_state(&uri_hash(uri), "ns/datasets/b")
                .unwrap(),
            Some(true)
        );
        let again = s
            .register_pointer("dataset", "ns/datasets/b", &p, ACTOR)
            .unwrap();
        assert!(!again.index_appended && !again.reverse_repaired);
        assert_eq!(c3_count(&s), before + 1, "a second replay appends nothing");

        // Crash after c1 only: the replay writes both c3 rows.
        let q = pointer("s3://bucket/c/key");
        let content = q.to_canonical_json().unwrap();
        let digest = Digest::sha256(content.as_bytes());
        publish_c1_only(
            &mut s,
            PublishRequest::new(
                "dataset",
                "ns/datasets/c",
                content,
                MEDIA_TYPE_POINTER,
                ACTOR,
            )
            .unwrap()
            .with_entity_id(pointer_entity_id("ns/datasets/c", &digest)),
        );
        assert!(paths_at(&s, "s3://bucket/c/key").is_empty());
        let before = c3_count(&s);
        let replay = s
            .register_pointer("dataset", "ns/datasets/c", &q, ACTOR)
            .unwrap();
        assert!(replay.deduplicated && replay.index_appended && !replay.reverse_repaired);
        assert_eq!(c3_count(&s), before + 2);
        assert_eq!(
            paths_at(&s, "s3://bucket/c/key"),
            vec![("ns/datasets/c".into(), 1)]
        );
    }

    /// **Many paths sharing one URI** (round 2 review): the self-heal decision of a
    /// replay reads the incremental c3 scan (`TagScan::at_uri_reverse`), not every
    /// reverse row under the hash. 120 paths at one URI: replaying every one
    /// appends nothing; a crash-dropped reverse row (c1 + forward row only) is still
    /// healed by its replay, and only that row is appended; an actor-carrying
    /// reverse tombstone is healed, an actor-less (forged) one is ignored; and for
    /// every path the scan agrees with the full reverse-key read (the oracle),
    /// before and after a reopen (the scan is rebuilt from the log).
    #[test]
    fn replays_of_many_paths_at_one_uri_use_the_scan_and_still_heal() {
        const N: usize = 120;
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let uri = "s3://shared/one/key";
        let hash = uri_hash(uri);
        let p = pointer(uri);
        let path = |i: usize| format!("ns{}/datasets/d{i:03}", i % 4);
        let crashed = 77;
        for i in 0..N {
            if i == crashed {
                // c1 + the forward row only: the reverse row is lost.
                let content = p.to_canonical_json().unwrap();
                let digest = Digest::sha256(content.as_bytes());
                let id = pointer_entity_id(&path(i), &digest);
                let rev = publish_c1_only(
                    &mut s,
                    PublishRequest::new("dataset", path(i), content, MEDIA_TYPE_POINTER, ACTOR)
                        .unwrap()
                        .with_entity_id(id),
                )
                .revision;
                let [forward, _lost] =
                    CatalogStore::pointer_uri_rows("dataset", &path(i), &hash, rev, id, ACTOR);
                s.append_attribute(forward).unwrap();
            } else {
                let rec = s.register_pointer("dataset", &path(i), &p, ACTOR).unwrap();
                assert!(rec.index_appended && !rec.reverse_repaired);
            }
        }
        let all: Vec<(String, u32)> = {
            let mut v: Vec<_> = (0..N).map(|i| (path(i), 1)).collect();
            v.sort();
            v
        };
        assert_eq!(paths_at(&s, uri), all);
        let agree = |s: &CatalogStore| {
            for i in 0..N {
                assert_eq!(
                    s.at_uri_reverse_state(&hash, &path(i)).unwrap(),
                    s.at_uri_reverse_state_by_key(&hash, &path(i)).unwrap(),
                    "{}",
                    path(i)
                );
            }
        };
        agree(&s);
        assert_eq!(s.at_uri_reverse_state(&hash, &path(crashed)).unwrap(), None);

        // Replay every path: only the crashed path's reverse row is appended.
        let before = c3_count(&s);
        for i in 0..N {
            let rec = s.register_pointer("dataset", &path(i), &p, ACTOR).unwrap();
            assert!(rec.deduplicated && !rec.index_appended, "{}", path(i));
            assert_eq!(rec.reverse_repaired, i == crashed, "{}", path(i));
        }
        assert_eq!(c3_count(&s), before + 1, "only the healed reverse row");
        agree(&s);
        // A second round appends nothing at all.
        for i in 0..N {
            let rec = s.register_pointer("dataset", &path(i), &p, ACTOR).unwrap();
            assert!(!rec.index_appended && !rec.reverse_repaired);
        }
        assert_eq!(c3_count(&s), before + 1);

        // An actor-less (forged) tombstone is ignored; an actor-carrying one is
        // healed by the next replay.
        let tomb = |i: usize, actor: Option<&str>| AttributeOp {
            op_seq: 0,
            path: path(i),
            op: AttributeOpKind::Reverse {
                index: reverse_key(&at_uri_attribute_name(&hash)),
                path: path(i),
                live: false,
            },
            actor: actor.map(str::to_string),
        };
        s.append_attribute(tomb(3, None)).unwrap();
        s.append_attribute(tomb(5, Some(ACTOR))).unwrap();
        agree(&s);
        assert_eq!(s.at_uri_reverse_state(&hash, &path(3)).unwrap(), Some(true));
        assert_eq!(
            s.at_uri_reverse_state(&hash, &path(5)).unwrap(),
            Some(false)
        );
        let before = c3_count(&s);
        let r3 = s.register_pointer("dataset", &path(3), &p, ACTOR).unwrap();
        let r5 = s.register_pointer("dataset", &path(5), &p, ACTOR).unwrap();
        assert!(!r3.reverse_repaired && r5.reverse_repaired);
        assert_eq!(c3_count(&s), before + 1);
        assert_eq!(paths_at(&s, uri), all);
        agree(&s);

        // Reopen: the scan is rebuilt from the log and still agrees; replays append
        // nothing.
        drop(s);
        let mut s = open(dir.path());
        agree(&s);
        let before = c3_count(&s);
        for i in 0..N {
            let rec = s.register_pointer("dataset", &path(i), &p, ACTOR).unwrap();
            assert!(!rec.index_appended && !rec.reverse_repaired);
        }
        assert_eq!(c3_count(&s), before);
        assert_eq!(paths_at(&s, uri), all);
    }

    /// **Crash before the lineage reverse row**: the forward row alone is written.
    /// The queries already answer from the forward-row scan; the replay appends only
    /// the reverse row; a second replay appends nothing.
    #[test]
    fn a_crash_before_the_lineage_reverse_row_is_healed_by_the_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        s.publish(
            PublishRequest::new("playbook", "ns/etl", "a: 1\n", MEDIA_TYPE_PLAYBOOK, ACTOR)
                .unwrap(),
        )
        .unwrap();
        s.register_pointer(
            "dataset",
            "ns/datasets/out",
            &pointer("s3://bkt/out"),
            ACTOR,
        )
        .unwrap();
        let rel = Relation::new(
            EntityRef::pinned("playbook", "ns/etl", 1),
            EntityRef::pinned("dataset", "ns/datasets/out", 1),
            RelationKind::Produces,
            Provenance::Observed { execution_id: 7 },
        );
        let [forward, _lost] = CatalogStore::lineage_edge_rows(rel, ACTOR);
        let seq = s.append_relation(forward).unwrap();
        let got = s.produced_by("ns/datasets/out", None).unwrap();
        assert_eq!(got.count, 1);
        assert_eq!(got.execution_ids(), vec![7]);
        assert!(!reverse_healthy(
            &s.reverse_state("ns/datasets/out").unwrap(),
            "ns/etl",
            PRODUCES
        ));
        let before = c2_count(&s);
        let replay = s
            .record_observed_lineage(
                7,
                ("ns/etl", 1),
                ("ns/datasets/out", 1),
                RelationKind::Produces,
                ACTOR,
            )
            .unwrap();
        assert_eq!(
            replay,
            LineageRecorded {
                op_seq: seq,
                changed: false,
                reverse_repaired: true
            }
        );
        assert_eq!(c2_count(&s), before + 1);
        let again = s
            .record_observed_lineage(
                7,
                ("ns/etl", 1),
                ("ns/datasets/out", 1),
                RelationKind::Produces,
                ACTOR,
            )
            .unwrap();
        assert!(!again.changed && !again.reverse_repaired);
        assert_eq!(c2_count(&s), before + 1);
        assert_eq!(s.produced_by("ns/datasets/out", None).unwrap(), got);
    }

    /// The lineage fold keys by execution and source revision, honours
    /// retractions, and drops actor-less and non-observed rows.
    #[test]
    fn the_lineage_fold_keeps_executions_and_revisions_apart() {
        let rel = |from_rev: u32, x: i64, p: Provenance| {
            Relation::new(
                EntityRef::pinned("playbook", "ns/etl", from_rev),
                EntityRef::pinned("dataset", "ns/datasets/out", 1),
                RelationKind::Produces,
                if matches!(p, Provenance::Declared) {
                    p
                } else {
                    Provenance::Observed { execution_id: x }
                },
            )
        };
        let op = |seq: u64, r: Relation, actor: Option<&str>| RelationOp {
            op_seq: seq,
            from_path: "ns/etl".into(),
            op: RelationOpKind::Asserted(Box::new(r)),
            actor: actor.map(str::to_string),
        };
        let observed = Provenance::Observed { execution_id: 0 };
        let ops = vec![
            op(1, rel(1, 1, observed.clone()), Some(ACTOR)),
            op(2, rel(1, 2, observed.clone()), Some(ACTOR)),
            op(3, rel(2, 1, observed.clone()), Some(ACTOR)),
            op(4, rel(1, 1, observed.clone()), Some(ACTOR)),
            op(5, rel(1, 9, observed.clone()), None),
            op(6, rel(1, 8, Provenance::Declared), Some(ACTOR)),
        ];
        let live = trusted_lineage("ns/etl", ops.clone());
        let got: Vec<(u32, i64, u64)> = live.iter().map(|(k, v)| (k.0, k.4, *v)).collect();
        assert_eq!(got, vec![(1, 1, 1), (1, 2, 2), (2, 1, 3)]);
        let mut with_retraction = ops;
        with_retraction.push(RelationOp {
            op_seq: 7,
            from_path: "ns/etl".into(),
            op: RelationOpKind::Retracted {
                to: Box::new(EntityRef::pinned("dataset", "ns/datasets/out", 1)),
                kind: PRODUCES.into(),
            },
            actor: None,
        });
        with_retraction.push(op(8, rel(2, 5, observed), Some(ACTOR)));
        let live = trusted_lineage("ns/etl", with_retraction);
        let got: Vec<(u32, i64, u64)> = live.iter().map(|(k, v)| (k.0, k.4, *v)).collect();
        assert_eq!(got, vec![(2, 5, 8)]);
    }

    /// Forged or malformed `sys.at_uri.*` rows never change the answer: an
    /// actor-less `Set` (an older binary's generic write), a trusted row naming a
    /// revision whose locator hashes elsewhere, a `Ref` to another path, an
    /// unpinned `Ref`, a localized row and a non-pointer target are all ignored,
    /// even when the reverse index names them; an actor-less reverse row is never
    /// healed or touched.
    #[test]
    fn forged_or_malformed_uri_rows_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let uri = "gs://bucket/obj";
        let h = uri_hash(uri);
        s.register_pointer("dataset", "ns/datasets/real", &pointer(uri), ACTOR)
            .unwrap();
        // Another pointer at ANOTHER uri, and a playbook.
        s.register_pointer(
            "dataset",
            "ns/datasets/other",
            &pointer("gs://bucket/x"),
            ACTOR,
        )
        .unwrap();
        s.publish(
            PublishRequest::new("playbook", "ns/pb", "a: 1\n", MEDIA_TYPE_PLAYBOOK, ACTOR).unwrap(),
        )
        .unwrap();
        let set = |path: &str, target: EntityRef, lang: Option<&str>, actor: Option<&str>| {
            let mut a = Attribute::new(1, at_uri_attribute_name(&h), AttributeValue::Ref(target));
            a.lang = lang.map(str::to_string);
            AttributeOp {
                op_seq: 0,
                path: path.to_string(),
                op: AttributeOpKind::Set(Box::new(a)),
                actor: actor.map(str::to_string),
            }
        };
        let forged = [
            // Actor-less, onto a real pointer revision at another uri.
            set(
                "ns/datasets/other",
                EntityRef::pinned("dataset", "ns/datasets/other", 1),
                None,
                None,
            ),
            // Trusted, but the revision's locator hashes elsewhere.
            set(
                "ns/datasets/other",
                EntityRef::pinned("dataset", "ns/datasets/other", 1),
                None,
                Some(ACTOR),
            ),
            // A Ref to another path.
            set(
                "ns/pb",
                EntityRef::pinned("dataset", "ns/datasets/real", 1),
                None,
                Some(ACTOR),
            ),
            // Unpinned.
            set(
                "ns/datasets/x",
                EntityRef::latest("dataset", "ns/datasets/x"),
                None,
                Some(ACTOR),
            ),
            // Localized.
            set(
                "ns/datasets/y",
                EntityRef::pinned("dataset", "ns/datasets/y", 1),
                Some("en"),
                Some(ACTOR),
            ),
            // A non-pointer target.
            set(
                "ns/pb",
                EntityRef::pinned("playbook", "ns/pb", 1),
                None,
                Some(ACTOR),
            ),
        ];
        for op in forged {
            let path = op.path.clone();
            s.append_attribute(op).unwrap();
            // An actor-less reverse row naming every forged path.
            s.append_attribute(AttributeOp {
                op_seq: 0,
                path: path.clone(),
                op: AttributeOpKind::Reverse {
                    index: reverse_key(&at_uri_attribute_name(&h)),
                    path,
                    live: true,
                },
                actor: None,
            })
            .unwrap();
        }
        let got = s.pointers_at_uri(uri).unwrap();
        assert_eq!(got.count, 1, "{got:?}");
        assert_eq!(got.items[0].path, "ns/datasets/real");
        assert_eq!(got.uri_hash, h);
        assert_eq!(got.uri, uri);
        assert!(got.complete);
        // The forged rows never become a reason to "heal" anything.
        let before = c3_count(&s);
        let again = s
            .register_pointer("dataset", "ns/datasets/real", &pointer(uri), ACTOR)
            .unwrap();
        assert!(!again.index_appended && !again.reverse_repaired);
        assert_eq!(c3_count(&s), before);
        assert_eq!(
            s.at_uri_reverse_state(&h, "ns/datasets/other").unwrap(),
            None
        );
    }

    /// **The lineage index is incremental** (round-1 P2): many executions are
    /// recorded, each new one appends exactly its two rows, replays of all of them
    /// append nothing (also after a reopen, when the index is rebuilt by one scan),
    /// the reads are the exact sets, and a crash-dropped reverse row of a later
    /// execution is read correctly and healed by its replay, before and after a
    /// reopen. The index watermark follows the log (no rescan from 0).
    #[test]
    fn the_lineage_index_serves_many_executions_replays_and_reopens() {
        const N: i64 = 150;
        let dir = tempfile::tempdir().unwrap();
        let record = |s: &mut CatalogStore, x: i64, kind: RelationKind| {
            s.record_observed_lineage(x, ("ns/etl", 1), ("ns/datasets/out", 1), kind, ACTOR)
                .unwrap()
        };
        let mut want_p = BTreeSet::new();
        let mut want_c = BTreeSet::new();
        {
            let mut s = open(dir.path());
            s.publish(
                PublishRequest::new("playbook", "ns/etl", "a: 1\n", MEDIA_TYPE_PLAYBOOK, ACTOR)
                    .unwrap(),
            )
            .unwrap();
            s.register_pointer(
                "dataset",
                "ns/datasets/out",
                &pointer("s3://bkt/out"),
                ACTOR,
            )
            .unwrap();
            for x in 1..=N {
                let before = c2_count(&s);
                let kind = if x % 3 == 0 {
                    RelationKind::Consumes
                } else {
                    RelationKind::Produces
                };
                let rec = record(&mut s, x, kind.clone());
                assert!(rec.changed && !rec.reverse_repaired);
                assert_eq!(c2_count(&s), before + 2);
                if x % 3 == 0 {
                    want_c.insert(x);
                } else {
                    want_p.insert(x);
                }
            }
            // The watermark follows this store's own appends: after a read it is
            // the log's last op, so later calls read only what follows it.
            s.produced_by("ns/datasets/out", None).unwrap();
            let last = (0..s.shard_count)
                .flat_map(|sh| s.relations.read_partition_after(sh, 0).unwrap())
                .map(|o| o.op_seq)
                .max()
                .unwrap();
            assert_eq!(s.edge_scan.lock().unwrap().watermark(), last);
            let before = c2_count(&s);
            for x in 1..=N {
                let kind = if x % 3 == 0 {
                    RelationKind::Consumes
                } else {
                    RelationKind::Produces
                };
                let rec = record(&mut s, x, kind);
                assert!(!rec.changed && !rec.reverse_repaired, "{x}");
            }
            assert_eq!(c2_count(&s), before, "replays append nothing");
            // A crash after the forward row of a new execution from another
            // playbook (reverse health is per (target, source, kind)).
            s.publish(
                PublishRequest::new("playbook", "ns/etl2", "b: 1\n", MEDIA_TYPE_PLAYBOOK, ACTOR)
                    .unwrap(),
            )
            .unwrap();
            let rel = Relation::new(
                EntityRef::pinned("playbook", "ns/etl2", 1),
                EntityRef::pinned("dataset", "ns/datasets/out", 1),
                RelationKind::Produces,
                Provenance::Observed {
                    execution_id: N + 1,
                },
            );
            let [forward, _lost] = CatalogStore::lineage_edge_rows(rel, ACTOR);
            s.append_relation(forward).unwrap();
            want_p.insert(N + 1);
        }
        let check = |s: &CatalogStore| {
            let got: BTreeSet<i64> = s
                .produced_by("ns/datasets/out", Some(1))
                .unwrap()
                .execution_ids()
                .into_iter()
                .collect();
            assert_eq!(got, want_p);
            let got: BTreeSet<i64> = s
                .consumed_by("ns/datasets/out", None)
                .unwrap()
                .execution_ids()
                .into_iter()
                .collect();
            assert_eq!(got, want_c);
            assert_eq!(s.outputs_of("ns/etl", 1).unwrap().count, want_p.len() - 1);
            assert_eq!(
                s.outputs_of("ns/etl2", 1).unwrap().execution_ids(),
                vec![N + 1]
            );
            assert_eq!(s.inputs_of("ns/etl", 1).unwrap().count, want_c.len());
        };
        // Reopen: the index is rebuilt by one scan; reads are exact (the missing
        // reverse row does not change them); replays append nothing; the dropped
        // reverse row is the only row healed.
        let mut s = open(dir.path());
        check(&s);
        let before = c2_count(&s);
        let rec = s
            .record_observed_lineage(
                N + 1,
                ("ns/etl2", 1),
                ("ns/datasets/out", 1),
                RelationKind::Produces,
                ACTOR,
            )
            .unwrap();
        assert!(!rec.changed && rec.reverse_repaired);
        assert_eq!(c2_count(&s), before + 1, "only the reverse row");
        for x in 1..=N {
            let kind = if x % 3 == 0 {
                RelationKind::Consumes
            } else {
                RelationKind::Produces
            };
            let rec = record(&mut s, x, kind);
            assert!(!rec.changed && !rec.reverse_repaired, "{x}");
        }
        assert_eq!(c2_count(&s), before + 1, "a second replay appends nothing");
        check(&s);
        drop(s);
        let s = open(dir.path());
        check(&s);
    }

    /// **A higher stale, forged or malformed `sys.at_uri` row never masks a valid
    /// lower one** (round-1 P2): every trusted row's revision is confirmed first,
    /// then the highest confirmed revision per path wins. Here `path@1` is at `A`,
    /// `path@2` at `B`; trusted rows under `A`'s hash then name `@2` (stale: its
    /// locator is `B`) and `@9` (unregistered). `A` still lists `@1`, `B` lists
    /// `@2`, and a replay of `@1` at `A` appends nothing.
    #[test]
    fn a_higher_unconfirmed_uri_row_does_not_mask_a_lower_valid_revision() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let (a, b) = ("s3://bucket/a", "s3://bucket/b");
        let path = "ns/datasets/moved";
        let mut pa = pointer(a);
        pa.version_id = Some("1".into());
        let mut pb = pointer(b);
        pb.version_id = Some("2".into());
        assert_eq!(
            s.register_pointer("dataset", path, &pa, ACTOR)
                .unwrap()
                .revision,
            1
        );
        assert_eq!(
            s.register_pointer("dataset", path, &pb, ACTOR)
                .unwrap()
                .revision,
            2
        );
        let view = s.revision(path, 2).unwrap().unwrap();
        for rev in [2, 9] {
            let [forward, reverse] = CatalogStore::pointer_uri_rows(
                "dataset",
                path,
                &uri_hash(a),
                rev,
                view.entity.entity_id,
                ACTOR,
            );
            s.append_attribute(forward).unwrap();
            s.append_attribute(reverse).unwrap();
        }
        assert_eq!(paths_at(&s, a), vec![(path.into(), 1)]);
        assert_eq!(paths_at(&s, b), vec![(path.into(), 2)]);
        let before = c3_count(&s);
        let replay = s.register_pointer("dataset", path, &pa, ACTOR).unwrap();
        assert!(replay.deduplicated && !replay.index_appended && !replay.reverse_repaired);
        assert_eq!(c3_count(&s), before);
        assert_eq!(paths_at(&s, a), vec![(path.into(), 1)]);
    }

    /// `pointer_revision` (and so every `pointers_at_uri` confirmation) requires
    /// `meta.media_type` = the pointer media type: a trusted row naming an
    /// actor-less v1 registration with byte-identical pointer content is ignored.
    #[test]
    fn a_uri_row_naming_a_v1_registration_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let uri = "s3://bucket/v1";
        let content = pointer(uri).to_canonical_json().unwrap();
        s.register(catalog_model::Entity {
            resource_type: "dataset".into(),
            path: "ns/datasets/v1".into(),
            version: 1,
            entity_id: 5,
            content_sha256: Digest::sha256(content.as_bytes()).hex().to_string(),
            content: Some(content),
            archived_at: None,
            meta: None,
        })
        .unwrap();
        let view = s.revision("ns/datasets/v1", 1).unwrap().unwrap();
        assert!(pointer_content(&view).is_none());
        let [forward, reverse] = CatalogStore::pointer_uri_rows(
            "dataset",
            "ns/datasets/v1",
            &uri_hash(uri),
            1,
            5,
            ACTOR,
        );
        s.append_attribute(forward).unwrap();
        s.append_attribute(reverse).unwrap();
        assert!(paths_at(&s, uri).is_empty());
    }

    /// **Round 3 (P1): the actor-trust rule on the confirmed revision.** A gated
    /// `register()` with a valid pointer `meta` and content writes no envelope
    /// actor: `pointer_content` alone would accept it, but `pointer_revision` (and
    /// so every confirmation) requires the exact `Registered` row to carry the
    /// actor. A trusted URI row naming it is ignored by `pointers_at_uri`, does not
    /// mask a lower real pointer revision, and a `register_pointer` dedup onto it is
    /// refused with nothing appended.
    #[test]
    fn a_uri_row_naming_an_actor_less_gated_registration_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path());
        let uri = "s3://bucket/gated";
        let path = "ns/datasets/gated";
        // Revision 1: a real pointer revision (actor-carrying).
        let mut real = pointer(uri);
        real.version_id = Some("1".into());
        s.register_pointer("dataset", path, &real, ACTOR).unwrap();
        // Revision 2: a valid pointer registered actor-less through `register()`.
        let content = pointer(uri).to_canonical_json().unwrap();
        let digest = Digest::sha256(content.as_bytes());
        s.register(catalog_model::Entity {
            resource_type: "dataset".into(),
            path: path.into(),
            version: 2,
            entity_id: 9,
            content_sha256: digest.hex().to_string(),
            content: Some(content),
            archived_at: None,
            meta: Some(VersionMeta::new(digest, MEDIA_TYPE_POINTER)),
        })
        .unwrap();
        let view = s.revision(path, 2).unwrap().unwrap();
        assert!(
            pointer_content(&view).is_some(),
            "valid in every respect but the actor"
        );
        assert!(s.pointer_revision(path, 2).unwrap().is_none());
        assert!(s.pointer_revision(path, 1).unwrap().is_some());
        // A trusted (actor-carrying) URI row naming revision 2.
        let [forward, reverse] =
            CatalogStore::pointer_uri_rows("dataset", path, &uri_hash(uri), 2, 9, ACTOR);
        s.append_attribute(forward).unwrap();
        s.append_attribute(reverse).unwrap();
        assert_eq!(paths_at(&s, uri), vec![(path.to_string(), 1)]);
        // A `register_pointer` dedup onto revision 2 is refused, nothing appended.
        let (c1, c3) = (
            s.entities.read_partition_after(0, 0).unwrap().len(),
            c3_count(&s),
        );
        let e = s
            .register_pointer("dataset", path, &pointer(uri), ACTOR)
            .unwrap_err();
        assert!(e.to_string().contains("is not a pointer revision"), "{e}");
        assert_eq!(s.entities.read_partition_after(0, 0).unwrap().len(), c1);
        assert_eq!(c3_count(&s), c3);
        assert_eq!(paths_at(&s, uri), vec![(path.to_string(), 1)]);
    }

    #[test]
    fn the_pointer_entity_id_is_deterministic_and_positive() {
        let d = Digest::sha256(b"x");
        let a = pointer_entity_id("ns/datasets/a", &d);
        assert_eq!(a, pointer_entity_id("ns/datasets/a", &d));
        assert_ne!(a, pointer_entity_id("ns/datasets/b", &d));
        assert!(a >= 0);
    }
}
