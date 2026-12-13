//! **v2 read-time views of one revision** (design/unified-catalog.md §2.3, §3.5;
//! roadmap PR 11).
//!
//! Pure and EHDB-free. A [`RevisionView`] is what a v2 reader shows for one
//! `(path, revision)`: the entity, its folded [`Lifecycle`], the legacy `archived`
//! flag (never shown as `Yanked`), and the canonical digest with where it came from.
//!
//! ⚠ **Never persisted.** It is computed from the c1 op stream on every read; the
//! log stays append-only and nothing is rewritten (§3.5 "upcasting is read-time
//! only").
//!
//! # The fold
//!
//! [`RevisionView::fold`] takes the ops of **one revision** in log order (ascending
//! `op_seq`, which is what a single-writer store returns):
//!
//! | op | effect |
//! | :-- | :-- |
//! | `Registered(e)` | the entity is `e` (the latest `Registered` op wins, as in `latest()`); the archive state is reset to `e.archived_at` |
//! | `Archived { at }` | `archived = true`, `archived_at = Some(at)` |
//! | `Restored` | `archived = false`, `archived_at = None` |
//! | `Lifecycle { to, .. }` | the lifecycle is `to` (the latest lifecycle op wins) |
//! | `TypeIndex { .. }` | ignored (a synthetic index row — type listing, or PR 12's `\u{1}digest`/`\u{1}semver` rows — never a revision fact) |
//!
//! **Archive and lifecycle are independent axes**: an archive or restore never
//! changes the lifecycle, and a lifecycle op never archives or restores.
//!
//! # Upcasting (§3.5)
//!
//! A revision with **no** `Lifecycle` op is `Lifecycle::Published` — every v1.0.x
//! registration, and every v2 registration nobody has transitioned yet. The digest:
//!
//! * `meta` present → `meta.canonical_digest`, [`DigestStatus::Meta`]. ⚠ **Shown
//!   as recorded, not re-verified against `content` here**. The store's PR 12
//!   `publish()` / `import()` refuse a `meta.canonical_digest` that does not match
//!   the body; a raw `register` of a meta-carrying entity (gate on, PR 11) still
//!   stores it unverified;
//! * else `content` present and [`crate::canonical_digest`] accepts it →
//!   that digest, [`DigestStatus::Computed`];
//! * else no digest, [`DigestStatus::LegacyRawOnly`] — only the raw-bytes
//!   `content_sha256` identifies the revision. **This includes content that is not
//!   a single YAML document** (`canonical_digest` refuses it): there is no
//!   server-compatible digest to show, and inventing one would be a second digest
//!   definition. The content is still verifiable by `content_sha256`.
//!
//! `content` is absent whenever the body was projected away, so the computed digest
//! is only available on reads that carry bodies; the store's forward rows do.

use serde::Serialize;

use crate::ids::{canonical_digest, Digest};
use crate::lifecycle::Lifecycle;
use crate::ops::EntityOpKind;
use crate::Entity;

/// Where [`RevisionView::canonical_digest`] came from. Serialized as
/// `"meta"`, `"computed"` or `"legacy-raw-only"` (the §3.5 spelling).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DigestStatus {
    /// Recorded at write time in `Entity.meta.canonical_digest`.
    Meta,
    /// Computed at read time from `Entity.content` (a v1 record with a body).
    Computed,
    /// No canonical digest: no `meta`, and no body (or a body that is not one YAML
    /// document). Only `content_sha256` identifies the content.
    LegacyRawOnly,
}

impl DigestStatus {
    /// The wire spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            DigestStatus::Meta => "meta",
            DigestStatus::Computed => "computed",
            DigestStatus::LegacyRawOnly => "legacy-raw-only",
        }
    }
}

/// The v2 view of one revision. See the module docs for the fold and upcast rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RevisionView {
    /// The latest `Registered` entity of the revision, unchanged (including its own
    /// `meta`, when present).
    pub entity: Entity,
    /// The latest lifecycle op's `to`, or `Published` when there is none (upcast).
    pub lifecycle: Lifecycle,
    /// The legacy v1 soft-delete, **distinct** from `Yanked` (§2.3): an archived
    /// revision keeps whatever lifecycle it has.
    pub archived: bool,
    /// When the revision was archived; `None` when not archived.
    pub archived_at: Option<i64>,
    /// See [`DigestStatus`].
    pub canonical_digest: Option<Digest>,
    pub digest_status: DigestStatus,
}

impl RevisionView {
    /// Fold the ops of **one revision**, in log order, into its view. `None` when no
    /// op is a `Registered` record: an archive or lifecycle op with no registration
    /// cannot be turned into an entity, and inventing one would fabricate a record
    /// (the same rule as the store's `versions()`).
    pub fn fold<'a, I>(ops: I) -> Option<RevisionView>
    where
        I: IntoIterator<Item = &'a EntityOpKind>,
    {
        let mut entity: Option<&Entity> = None;
        let mut archived_at: Option<i64> = None;
        let mut lifecycle: Option<&Lifecycle> = None;
        for op in ops {
            match op {
                // A v1 record may carry its own `archived_at`; later Archived /
                // Restored ops override it in op order.
                EntityOpKind::Registered(e) => {
                    entity = Some(e);
                    archived_at = e.archived_at;
                }
                EntityOpKind::Archived { at } => archived_at = Some(*at),
                EntityOpKind::Restored => archived_at = None,
                EntityOpKind::Lifecycle { to, .. } => lifecycle = Some(to),
                EntityOpKind::TypeIndex { .. } => {}
            }
        }
        let entity = entity?.clone();
        let (canonical_digest, digest_status) = digest_of(&entity);
        Some(RevisionView {
            entity,
            lifecycle: lifecycle.cloned().unwrap_or(Lifecycle::Published),
            archived: archived_at.is_some(),
            archived_at,
            canonical_digest,
            digest_status,
        })
    }

    /// The view of a lone entity with no later ops: `Published`, archived iff the
    /// entity's own `archived_at` is set.
    pub fn upcast(entity: Entity) -> RevisionView {
        let (canonical_digest, digest_status) = digest_of(&entity);
        let archived_at = entity.archived_at;
        RevisionView {
            entity,
            lifecycle: Lifecycle::Published,
            archived: archived_at.is_some(),
            archived_at,
            canonical_digest,
            digest_status,
        }
    }
}

/// The canonical digest of an entity and where it came from (module docs).
pub fn digest_of(entity: &Entity) -> (Option<Digest>, DigestStatus) {
    if let Some(m) = &entity.meta {
        return (Some(m.canonical_digest.clone()), DigestStatus::Meta);
    }
    match entity.content.as_deref().map(canonical_digest) {
        Some(Ok(d)) => (Some(d), DigestStatus::Computed),
        Some(Err(_)) | None => (None, DigestStatus::LegacyRawOnly),
    }
}

/// The folded lifecycle of one revision from its ops in log order: the latest
/// `Lifecycle` op's `to`, else `Published`. Ignores every other op kind.
pub fn fold_lifecycle<'a, I>(ops: I) -> Lifecycle
where
    I: IntoIterator<Item = &'a EntityOpKind>,
{
    // Latest lifecycle op wins; every other op kind is skipped explicitly, so an
    // archive/restore/registration can never reset the lifecycle.
    let mut current: Option<&Lifecycle> = None;
    for op in ops {
        match op {
            EntityOpKind::Lifecycle { to, .. } => current = Some(to),
            EntityOpKind::Registered(_)
            | EntityOpKind::Archived { .. }
            | EntityOpKind::Restored
            | EntityOpKind::TypeIndex { .. } => {}
        }
    }
    current.cloned().unwrap_or(Lifecycle::Published)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entity(archived_at: Option<i64>) -> Entity {
        Entity {
            resource_type: "playbook".into(),
            path: "a/b".into(),
            version: 1,
            entity_id: 1,
            content: None,
            content_sha256: "0".repeat(64),
            archived_at,
            meta: None,
        }
    }

    #[test]
    fn a_registered_entitys_own_archived_at_is_shown_and_later_ops_override_it() {
        let reg = EntityOpKind::Registered(Box::new(entity(Some(7))));
        let v = RevisionView::fold([&reg]).expect("view");
        assert!(v.archived);
        assert_eq!(v.archived_at, Some(7));
        assert_eq!(v.lifecycle, Lifecycle::Published);

        let up = RevisionView::upcast(entity(Some(7)));
        assert!(up.archived);
        assert_eq!(up.archived_at, Some(7));
        assert!(!RevisionView::upcast(entity(None)).archived);

        let restored = RevisionView::fold([&reg, &EntityOpKind::Restored]).expect("view");
        assert!(!restored.archived);
        assert_eq!(restored.archived_at, None);

        let rearchived = RevisionView::fold([&reg, &EntityOpKind::Archived { at: 9 }]).unwrap();
        assert_eq!(rearchived.archived_at, Some(9));
    }

    /// PR 12: a revision-index row (the synthetic-index shape carrying a revision in
    /// its envelope) is never a revision fact, round-trips, keeps the
    /// envelope's `deny_unknown_fields`, and is v2 because of its envelope actor.
    #[test]
    fn a_revision_index_row_is_ignored_by_the_fold_and_is_v2_by_its_actor() {
        use crate::ops::EntityOp;
        let row = EntityOpKind::TypeIndex {
            index: "\u{1}digest/00".into(),
            path: "a/b".into(),
            live: true,
        };
        let reg = EntityOpKind::Registered(Box::new(entity(None)));
        let with = RevisionView::fold([&reg, &row]).unwrap();
        assert_eq!(with, RevisionView::fold([&reg]).unwrap());
        assert!(RevisionView::fold([&row]).is_none());
        assert_eq!(fold_lifecycle([&row]), Lifecycle::Published);

        let op = EntityOp {
            op_seq: 4,
            path: "a/b".into(),
            version: 3,
            op: row,
            actor: Some("token:publish".into()),
        };
        assert!(op.is_v2() && !op.op.is_v2());
        let bytes = serde_json::to_string(&op).unwrap();
        assert_eq!(serde_json::from_str::<EntityOp>(&bytes).unwrap(), op);
        // The envelope keeps `deny_unknown_fields` (the internally tagged payload
        // variant never had it, in v1.0.1 either).
        let extra = bytes.replacen("{\"op_seq\"", "{\"revision\":3,\"op_seq\"", 1);
        assert!(serde_json::from_str::<EntityOp>(&extra).is_err());
    }
}
