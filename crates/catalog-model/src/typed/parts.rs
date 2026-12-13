//! [`Parts`], [`ModelError`] and the helpers every facade shares.

use std::collections::BTreeMap;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::ids::{canonical_json, CatalogPath, Digest, IdError, Revision};
use crate::lifecycle::{Lifecycle, LifecycleError, VersionMeta};
use crate::{Attribute, AttributeValue, Entity, Relation};

/// Why a facade refused to build parts, or refused parts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    /// `from_parts` was handed an entity of another resource type.
    #[error("wrong resource type: expected '{expected}', found '{found}'")]
    WrongResourceType {
        expected: &'static str,
        found: String,
    },
    /// The entity's body was projected away (or never set).
    #[error("{resource_type} '{path}' has no content; a facade is built from the body")]
    MissingContent { resource_type: String, path: String },
    /// `content_sha256` does not hash the content.
    #[error("content_sha256 mismatch: entity declares '{declared}', content hashes to '{actual}'")]
    ShaMismatch { declared: String, actual: String },
    /// The content does not parse as, or does not agree with, the facade.
    #[error("invalid content: {0}")]
    Content(String),
    /// A facade field (or the path/revision it implies) breaks an invariant.
    #[error("invalid {field}: {reason}")]
    Invalid { field: String, reason: String },
    /// A facade-owned attribute is missing, different, unexpected or malformed.
    #[error("derived attribute '{name}': {reason}")]
    DerivedAttribute { name: String, reason: String },
    /// `meta` or `lifecycle` is required by this facade and absent.
    #[error("{0} is required for this resource type and is absent")]
    Missing(&'static str),
    #[error(transparent)]
    Id(#[from] IdError),
    #[error(transparent)]
    Lifecycle(#[from] LifecycleError),
}

pub(crate) fn invalid<T>(
    field: impl Into<String>,
    reason: impl Into<String>,
) -> Result<T, ModelError> {
    Err(ModelError::Invalid {
        field: field.into(),
        reason: reason.into(),
    })
}

/// The generic pieces of one typed version.
///
/// `entity`, `attributes` and `relations` are the persisted shapes, unchanged.
///
/// ⚠ **`meta` and `lifecycle` are still carried next to the entity, not inside it.**
/// PR 11 added the persisted homes — `Entity.meta` and the c1 op
/// `EntityOpKind::Lifecycle`, folded at read time by
/// [`crate::revision::RevisionView`] — but deliberately kept this shape: the
/// facades build `entity` with `meta: None`. The store's PR 12 `publish()` /
/// `import()` take a [`crate::PublishRequest`] (resource type, path, content,
/// `meta`) and write `meta` into the entity they append; a caller builds that
/// request from `Parts`. A plain store `register` of `entity` still drops
/// `Parts::meta` and `Parts::lifecycle`. **No initial lifecycle is recorded:**
/// every published revision starts `Published` (the §3.5 upcast); a `Draft` start
/// is deferred (see `catalog_store::CatalogStore::publish`).
#[derive(Debug, Clone, PartialEq)]
pub struct Parts {
    pub entity: Entity,
    pub attributes: Vec<Attribute>,
    pub relations: Vec<Relation>,
    /// Persisted as `Entity.meta` by the store's `publish()`/`import()` (PR 12); not
    /// copied into `entity` here.
    pub meta: Option<VersionMeta>,
    /// The persisted form is the fold of `EntityOpKind::Lifecycle` ops (PR 11).
    /// PR 12's publish records no initial lifecycle (every revision starts
    /// `Published`); a `Draft` start is deferred.
    pub lifecycle: Option<Lifecycle>,
}

/// `Entity.content_sha256` for `content`: lowercase hex sha256 of the UTF-8 bytes,
/// no prefix. The convention `catalog_ingest::sha256_hex` and the API use.
pub fn content_sha256(content: &str) -> String {
    Digest::sha256(content.as_bytes()).hex().to_string()
}

/// An entity for a facade. `entity_id` is 0: the facade has no id of its own, and
/// the store persists `entity_id` as given (it allocates revisions, never ids), so a
/// caller that needs a real id sets it before writing.
pub(crate) fn new_entity(
    resource_type: &str,
    path: &CatalogPath,
    revision: Revision,
    content: String,
) -> Entity {
    Entity {
        resource_type: resource_type.to_string(),
        path: path.as_str().to_string(),
        version: revision.get(),
        entity_id: 0,
        content_sha256: content_sha256(&content),
        content: Some(content),
        archived_at: None,
        // `Parts::meta` rides next to the entity; the store's publish writes it (see `Parts`).
        meta: None,
    }
}

/// What [`check_entity`] proved about the entity.
pub(crate) struct Checked<'a> {
    pub path: CatalogPath,
    pub revision: Revision,
    pub content: &'a str,
}

/// Type, path, revision, content presence and sha, and that every attribute
/// belongs to this entity.
pub(crate) fn check_entity<'a>(
    parts: &'a Parts,
    expected: &'static str,
) -> Result<Checked<'a>, ModelError> {
    let e = &parts.entity;
    if e.resource_type != expected {
        return Err(ModelError::WrongResourceType {
            expected,
            found: e.resource_type.clone(),
        });
    }
    let path = CatalogPath::parse(&e.path)?;
    let revision = Revision::new(e.version)?;
    let content = e
        .content
        .as_deref()
        .ok_or_else(|| ModelError::MissingContent {
            resource_type: e.resource_type.clone(),
            path: e.path.clone(),
        })?;
    let actual = content_sha256(content);
    if actual != e.content_sha256 {
        return Err(ModelError::ShaMismatch {
            declared: e.content_sha256.clone(),
            actual,
        });
    }
    if let Some(a) = parts.attributes.iter().find(|a| a.entity_id != e.entity_id) {
        return Err(ModelError::DerivedAttribute {
            name: a.name.clone(),
            reason: format!(
                "belongs to entity {} but the parts are for entity {}",
                a.entity_id, e.entity_id
            ),
        });
    }
    if let Some(m) = &parts.meta {
        m.validate()?;
    }
    if let Some(l) = &parts.lifecycle {
        l.validate()?;
    }
    Ok(Checked {
        path,
        revision,
        content,
    })
}

/// The attributes in `parts` whose names start with one of `prefixes`, by name.
/// Refuses a duplicate name or a localized value (derived facts have no language).
pub(crate) fn owned_attributes<'a>(
    parts: &'a Parts,
    prefixes: &[&str],
) -> Result<BTreeMap<&'a str, &'a AttributeValue>, ModelError> {
    let mut out = BTreeMap::new();
    for a in &parts.attributes {
        if !prefixes.iter().any(|p| a.name.starts_with(p)) {
            continue;
        }
        let bad = |reason: &str| ModelError::DerivedAttribute {
            name: a.name.clone(),
            reason: reason.to_string(),
        };
        if a.lang.is_some() {
            return Err(bad("a derived fact has no language"));
        }
        if out.insert(a.name.as_str(), &a.value).is_some() {
            return Err(bad("appears more than once"));
        }
    }
    Ok(out)
}

/// Compare the owned attributes in `parts` with the ones the facade derives.
pub(crate) fn check_derived(
    parts: &Parts,
    prefixes: &[&str],
    expected: &[Attribute],
) -> Result<(), ModelError> {
    let actual = owned_attributes(parts, prefixes)?;
    let want: BTreeMap<&str, &AttributeValue> = expected
        .iter()
        .map(|a| (a.name.as_str(), &a.value))
        .collect();
    for (name, v) in &want {
        match actual.get(name) {
            None => {
                return Err(ModelError::DerivedAttribute {
                    name: name.to_string(),
                    reason: "missing".into(),
                })
            }
            Some(a) if a != v => {
                return Err(ModelError::DerivedAttribute {
                    name: name.to_string(),
                    reason: format!("is {a:?}, the content implies {v:?}"),
                })
            }
            Some(_) => {}
        }
    }
    if let Some(extra) = actual.keys().find(|k| !want.contains_key(*k)) {
        return Err(ModelError::DerivedAttribute {
            name: extra.to_string(),
            reason: "not implied by the content (unexpected under a reserved prefix)".into(),
        });
    }
    Ok(())
}

/// A language-neutral attribute for an entity that has no id yet.
pub(crate) fn attr(name: impl Into<String>, value: AttributeValue) -> Attribute {
    Attribute::new(0, name, value)
}

/// Canonical JSON of `facade` with its identity keys removed.
pub(crate) fn json_body<T: Serialize>(facade: &T, identity: &[&str]) -> Result<String, ModelError> {
    let mut v = serde_json::to_value(facade).map_err(|e| ModelError::Content(e.to_string()))?;
    let obj = v
        .as_object_mut()
        .ok_or_else(|| ModelError::Content("a facade serializes to an object".into()))?;
    for k in identity {
        obj.remove(*k);
    }
    Ok(canonical_json(&v))
}

/// Parse canonical-JSON content, put the identity back, and deserialize.
///
/// Refuses content that is not an object, is not in canonical form (so equal
/// facades always have byte-equal content), or carries an identity key itself
/// (identity lives on the entity and in [`Parts`], never twice).
pub(crate) fn from_json_body<T: DeserializeOwned>(
    content: &str,
    identity: Vec<(&'static str, Value)>,
) -> Result<T, ModelError> {
    let v: Value = serde_json::from_str(content).map_err(|e| ModelError::Content(e.to_string()))?;
    if canonical_json(&v) != content {
        return Err(ModelError::Content(
            "content is not canonical JSON (sorted keys, no whitespace)".into(),
        ));
    }
    let Value::Object(mut obj) = v else {
        return Err(ModelError::Content("content is not a JSON object".into()));
    };
    for (k, val) in identity {
        if obj.contains_key(k) {
            return Err(ModelError::Content(format!(
                "content carries the identity field '{k}', which belongs on the entity/parts"
            )));
        }
        if !val.is_null() {
            obj.insert(k.to_string(), val);
        }
    }
    serde_json::from_value(Value::Object(obj)).map_err(|e| ModelError::Content(e.to_string()))
}

/// Refuse content that decodes to `facade` but is not exactly what `to_parts`
/// would write for it (an extra key a unit variant or an adjacently tagged enum
/// let through, …), so `to_parts(from_parts(p)) == p` holds byte for byte.
pub(crate) fn require_canonical<T: Serialize>(
    facade: &T,
    identity: &[&str],
    content: &str,
) -> Result<(), ModelError> {
    if json_body(facade, identity)? != content {
        return Err(ModelError::Content("non-canonical encoding".into()));
    }
    Ok(())
}

/// `serde_json::to_value` for identity values (infallible for our types).
pub(crate) fn to_json<T: Serialize>(v: &T) -> Result<Value, ModelError> {
    serde_json::to_value(v).map_err(|e| ModelError::Content(e.to_string()))
}

/// For a path `<ns>/<segment>/<name>`: `name`, or an error naming the convention.
pub(crate) fn typed_path_name<'a>(
    path: &'a CatalogPath,
    segment: &str,
    what: &str,
) -> Result<&'a str, ModelError> {
    let parts: Vec<&str> = path.as_str().split('/').collect();
    match parts.as_slice() {
        [_, s, name] if *s == segment => Ok(name),
        _ => invalid("path", format!("'{path}' is not '<ns>/{segment}/<{what}>'")),
    }
}
