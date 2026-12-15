//! The lock facade (design/unified-catalog.md §2.1, §2.6).

use super::parts::{attr, check_derived, check_entity, invalid, new_entity, ModelError, Parts};
use super::resource_types::LOCK;
use crate::deps::Lock;
use crate::ids::Revision;
use crate::lifecycle::{Lifecycle, VersionMeta, MEDIA_TYPE_LOCK};
use crate::{Attribute, AttributeValue};

/// One catalogued version of a [`Lock`]: resource type `lock`, path
/// [`Lock::path`] (`<ns>/locks/<root path without its ns>`), content
/// [`Lock::to_canonical_json`].
///
/// Unlike the other JSON facades, the content is the **whole** lock document:
/// a [`Lock`] has no path or revision field of its own, and the content must be
/// exactly the bytes whose sha256 is the lock digest (§2.6), so the entity's
/// `content_sha256` is the hex of [`Lock::digest`]. The path is derived from
/// `lock.root`, never stored separately; `from_parts` refuses an entity at any
/// other path.
///
/// When `meta` is present, its `media_type` is [`MEDIA_TYPE_LOCK`] and its
/// `canonical_digest` is the lock digest (the content is already canonical JSON,
/// so the two digests coincide). Pure and in-memory: the store records a lock
/// (`CatalogStore::record_lock`, PR 14).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockVersion {
    pub revision: Revision,
    pub meta: Option<VersionMeta>,
    pub lifecycle: Option<Lifecycle>,
    pub lock: Lock,
}

const PREFIX: &str = "sys.lock.";

impl LockVersion {
    pub fn validate(&self) -> Result<(), ModelError> {
        Revision::new(self.revision.get())?;
        let digest = self.lock.digest()?;
        self.lock.path()?;
        if let Some(l) = &self.lifecycle {
            l.validate()?;
        }
        if let Some(m) = &self.meta {
            m.validate()?;
            if m.media_type != MEDIA_TYPE_LOCK {
                return invalid(
                    "meta.media_type",
                    format!("a lock is '{MEDIA_TYPE_LOCK}', not '{}'", m.media_type),
                );
            }
            if m.canonical_digest != digest {
                return invalid(
                    "meta.canonical_digest",
                    format!("is {} but the lock digest is {digest}", m.canonical_digest),
                );
            }
        }
        Ok(())
    }

    fn derived(&self) -> Vec<Attribute> {
        let l = &self.lock;
        vec![
            attr("sys.lock.root", AttributeValue::Text(l.root.to_string())),
            attr(
                "sys.lock.root_digest",
                AttributeValue::Text(l.root.digest.to_string()),
            ),
            attr(
                "sys.lock.entries",
                AttributeValue::Integer(l.entries.len() as i64),
            ),
            attr(
                "sys.lock.unresolvable",
                AttributeValue::Integer(l.unresolvable.len() as i64),
            ),
            attr("sys.lock.complete", AttributeValue::Flag(l.is_complete())),
        ]
    }

    pub fn to_parts(&self) -> Result<Parts, ModelError> {
        self.validate()?;
        let content = self.lock.to_canonical_json()?;
        let path = self.lock.path()?;
        Ok(Parts {
            entity: new_entity(LOCK, &path, self.revision, content),
            attributes: self.derived(),
            relations: Vec::new(),
            meta: self.meta.clone(),
            lifecycle: self.lifecycle.clone(),
        })
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, ModelError> {
        let c = check_entity(parts, LOCK)?;
        let lock = Lock::from_canonical_json(c.content)?;
        let want = lock.path()?;
        if c.path != want {
            return invalid(
                "path",
                format!(
                    "a lock of {} lives at '{want}', not '{}'",
                    lock.root, c.path
                ),
            );
        }
        let v = LockVersion {
            revision: c.revision,
            meta: parts.meta.clone(),
            lifecycle: parts.lifecycle.clone(),
            lock,
        };
        v.validate()?;
        check_derived(parts, &[PREFIX], &v.derived())?;
        Ok(v)
    }
}
