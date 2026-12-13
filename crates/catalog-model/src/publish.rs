//! **v2 publish / import requests and results** (design/unified-catalog.md §3.4,
//! §4.3; roadmap PR 12).
//!
//! Pure, EHDB-free DTOs. `catalog_store::CatalogStore::publish` and
//! `CatalogStore::import` take a [`PublishRequest`] and return a [`Published`]; the
//! semantics (gate, validation, dedup by canonical digest per path, semver
//! uniqueness, revision allocation, crash ordering) are documented there, on the
//! reference implementation. They live here so a consumer (the PR 20 API, the PR 22
//! server client) can name them without linking EHDB.
//!
//! Neither type is persisted: the store writes an ordinary `Entity` (with
//! [`crate::Entity::meta`]) and the c1 index rows.

use crate::ids::{canonical_digest, Digest, IdError};
use crate::lifecycle::VersionMeta;

/// One version to publish (store-allocated revision) or import (caller-supplied
/// revision, internal scope only, ADR-2).
///
/// There is no revision field: `publish` allocates it, and `import` takes it as a
/// separate argument, so a publish can never carry a caller-chosen revision (§4.3).
/// There is no timestamp either: none of the rows a publish writes (`Registered`, the
/// type-index row, the `\u{1}digest` / `\u{1}semver` rows) has an `at` field, and
/// §2.1 adds none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishRequest {
    /// The resource type, in the store's canonical form: non-empty, lowercase, no
    /// surrounding whitespace. Not normalised by the store: a non-canonical type is
    /// refused rather than silently rewritten.
    pub resource_type: String,
    /// A canonical [`crate::CatalogPath`] (§2.2, ADR-5).
    pub path: String,
    /// The body. Required: the canonical digest is computed from it, and a revision
    /// without a body could never be deduplicated or verified.
    pub content: String,
    /// `Entity.entity_id` of the new revision (the caller's snowflake, as for a v1
    /// registration). ⚠ **The caller must set it** ([`Self::with_entity_id`]): the
    /// store allocates the revision, never the id, and persists this value as given
    /// — [`PublishRequest::new`] defaults it to 0, which is stored as 0. Ignored by a
    /// deduplicated call: the recorded entity wins.
    pub entity_id: i64,
    /// Written as `Entity.meta`. `canonical_digest` **must** equal
    /// [`canonical_digest`] of `content`; [`PublishRequest::new`] fills it in.
    pub meta: VersionMeta,
    /// The audit actor (`X-NoETL-Actor`, default `token:<scope>`, §6), written in the
    /// envelope of every row this call appends (§2.1).
    pub actor: String,
}

impl PublishRequest {
    /// A request whose `meta` is just the content's canonical digest and
    /// `media_type`; `entity_id` 0 (set the real id with [`Self::with_entity_id`]:
    /// the store persists it as given and allocates none). Fails when `content` is not one YAML (or JSON)
    /// document — such content can never be published (no canonical digest exists).
    pub fn new(
        resource_type: impl Into<String>,
        path: impl Into<String>,
        content: impl Into<String>,
        media_type: impl Into<String>,
        actor: impl Into<String>,
    ) -> Result<Self, IdError> {
        let content = content.into();
        let digest = canonical_digest(&content)?;
        Ok(PublishRequest {
            resource_type: resource_type.into(),
            path: path.into(),
            content,
            entity_id: 0,
            meta: VersionMeta::new(digest, media_type),
            actor: actor.into(),
        })
    }

    /// Request a semver label for the revision (ADR-2: at most once per revision,
    /// unique per path).
    pub fn with_semver(mut self, semver: semver::Version) -> Self {
        self.meta.semver = Some(semver);
        self
    }

    /// Set `entity_id`.
    pub fn with_entity_id(mut self, entity_id: i64) -> Self {
        self.entity_id = entity_id;
        self
    }
}

/// What one publish or import did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The revision that holds the content: newly appended, or the existing one on a
    /// deduplicated call.
    pub revision: u32,
    /// The forward `Registered` op's sequence — the **original** one when
    /// `deduplicated` (as a PR 9 same-hash replay returns it).
    pub op_seq: u64,
    /// `true` when nothing was appended because the path already holds this
    /// content (§2.3 idempotency, §3.4 import replay).
    pub deduplicated: bool,
    /// The content's canonical digest (computed by the store).
    pub canonical_digest: Digest,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_fills_the_canonical_digest_and_refuses_undigestable_content() {
        let r = PublishRequest::new("playbook", "a/b", "k: v\n", "application/json", "t")
            .expect("digestable");
        assert_eq!(r.meta.canonical_digest, canonical_digest("k: v\n").unwrap());
        assert_eq!(r.meta.semver, None);
        assert_eq!(r.entity_id, 0);
        let r = r
            .with_semver(semver::Version::new(1, 2, 3))
            .with_entity_id(7);
        assert_eq!(r.meta.semver, Some(semver::Version::new(1, 2, 3)));
        assert_eq!(r.entity_id, 7);
        // Two YAML documents have no canonical digest.
        assert!(PublishRequest::new("playbook", "a/b", "a: 1\n---\nb: 2\n", "x/y", "t").is_err());
    }
}
