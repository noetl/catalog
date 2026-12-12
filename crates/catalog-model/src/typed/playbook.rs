//! Playbook versions and their execution contract (design/unified-catalog.md §2.4).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::parts::{
    attr, check_derived, check_entity, invalid, new_entity, owned_attributes, ModelError, Parts,
};
use super::resource_types::PLAYBOOK;
use crate::ids::{
    canonical_digest, canonical_json, canonical_value, digest_of_value, CatalogPath, Digest,
    Revision,
};
use crate::lifecycle::{Lifecycle, VersionMeta, MEDIA_TYPE_PLAYBOOK};
use crate::{Attribute, AttributeValue};

const MAX_ALIAS_BYTES: usize = 256;

/// A credential alias: the name of a keychain entry, never a secret (§2.7, §6).
///
/// Non-empty, at most 256 bytes, no whitespace, control or Unicode format
/// characters. The alias *set* is deployment-specific, so no list is checked
/// (same decision as `constraints.rs` for `uses_credential.*`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CredentialAlias(String);

impl CredentialAlias {
    pub fn new(s: impl Into<String>) -> Result<Self, ModelError> {
        let s = s.into();
        if s.is_empty()
            || s.len() > MAX_ALIAS_BYTES
            || s.chars()
                .any(|c| c.is_whitespace() || c.is_control() || crate::ids::is_format_char(c))
        {
            return invalid(
                "credential alias",
                format!("'{s}' must be 1..={MAX_ALIAS_BYTES} bytes without whitespace or control characters"),
            );
        }
        Ok(CredentialAlias(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for CredentialAlias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for CredentialAlias {
    type Error = ModelError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl From<CredentialAlias> for String {
    fn from(a: CredentialAlias) -> Self {
        a.0
    }
}

/// A contract schema (§2.4): the JSON Schema of a playbook's inputs/outputs or a
/// tool's config/input/output — **never** a business-data schema (ADR-1).
///
/// `digest` is [`digest_of_value`] (sha256 of canonical JSON) of the schema.
/// When `inline` is present it must hash to `digest`; when absent, the body is
/// held as the content of a `schema` entity found by digest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JsonSchemaRef {
    pub digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inline: Option<Value>,
}

impl JsonSchemaRef {
    /// An inline schema with its digest computed.
    pub fn inline(schema: Value) -> Self {
        JsonSchemaRef {
            digest: digest_of_value(&schema),
            inline: Some(schema),
        }
    }

    pub fn validate(&self, field: &str) -> Result<(), ModelError> {
        if let Some(v) = &self.inline {
            let actual = digest_of_value(v);
            if actual != self.digest {
                return invalid(
                    field,
                    format!("inline schema hashes to {actual}, not {}", self.digest),
                );
            }
        }
        Ok(())
    }
}

/// Where a playbook offers itself (`metadata.expose.mcp` / `.agent`).
///
/// Modelled minimally: the surface and an optional exposed name. No authority in
/// the fleet defines more of `metadata.expose` yet; fields are added when one
/// does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "surface", rename_all = "lowercase", deny_unknown_fields)]
pub enum Exposure {
    Mcp {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Agent {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

/// What a playbook needs to run (§2.4). Derived at extraction; **not
/// authoritative for admission** — the server is.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionContract {
    /// `ToolKind` serde spellings (`[a-z][a-z0-9_]*`).
    pub tool_kinds: BTreeSet<String>,
    /// The subset needing `NOETL_TOOL_KIND_MCP` / `_AGENT`. Must be ⊆ `tool_kinds`.
    pub gated_kinds: BTreeSet<String>,
    pub credentials: BTreeSet<CredentialAlias>,
    /// From the resource type.
    pub executable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_server: Option<semver::VersionReq>,
    pub exposes: Vec<Exposure>,
}

/// Whether `k` is a `ToolKind` serde spelling: `[a-z][a-z0-9_]*`, ≤ 64 bytes.
pub(crate) fn is_tool_kind_spelling(k: &str) -> bool {
    let mut b = k.bytes();
    matches!(b.next(), Some(c) if c.is_ascii_lowercase())
        && k.len() <= 64
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

impl ExecutionContract {
    pub fn validate(&self) -> Result<(), ModelError> {
        if let Some(k) = self.tool_kinds.iter().find(|k| !is_tool_kind_spelling(k)) {
            return invalid(
                "contract.tool_kinds",
                format!("'{k}' is not a tool kind spelling"),
            );
        }
        if let Some(k) = self.gated_kinds.difference(&self.tool_kinds).next() {
            return invalid(
                "contract.gated_kinds",
                format!("'{k}' is gated but not among the tool kinds (gated ⊆ tool_kinds)"),
            );
        }
        for e in &self.exposes {
            let (Exposure::Mcp { name } | Exposure::Agent { name }) = e;
            if let Some(n) = name {
                if n.trim().is_empty() || n.chars().any(char::is_control) {
                    return invalid("contract.exposes", format!("exposed name '{n}' is blank"));
                }
            }
        }
        Ok(())
    }
}

/// One playbook version (§2.4).
///
/// `body` is the playbook YAML — the entity's content, as every playbook entity
/// already stores it — and `meta.canonical_digest` must be
/// [`canonical_digest`]`(body)`. It is an addition to the §2.4 field list: the
/// derived facts cannot reproduce the source, and a facade that dropped it would
/// not round-trip. If the YAML has a string `metadata.path`, it must equal `path`,
/// and its `kind` must be `Playbook` (case-insensitive, as `catalog-extract` reads it).
///
/// `labels` is **derived from the body**, never carried: it must equal the YAML's
/// `metadata.labels` stringified by [`body_labels`]. The `labels.*` attributes are
/// owned by `catalog-extract` (with typed values: `Flag`, `Integer`, `Measure`,
/// `Text`), so `to_parts` does not emit them and `from_parts` ignores them.
///
/// `params`, `outputs` and `contract` are carried as `sys.contract.*` attributes,
/// not inside the content, plus `sys.contract.digest` — the [`digest_of_value`]
/// of all three — because the
/// attributes are their only carrier and a dropped `sys.contract.tool_kind.*`
/// would otherwise read back as "not declared".
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybookVersion {
    pub path: CatalogPath,
    pub revision: Revision,
    /// `media_type` must be [`MEDIA_TYPE_PLAYBOOK`].
    pub meta: VersionMeta,
    pub lifecycle: Lifecycle,
    pub params: Option<JsonSchemaRef>,
    pub outputs: Option<JsonSchemaRef>,
    pub contract: ExecutionContract,
    /// `metadata.labels` of `body`, stringified by [`body_labels`]. Must match the
    /// body; not persisted as attributes (`labels.*` belongs to `catalog-extract`).
    pub labels: BTreeMap<String, String>,
    /// The playbook YAML.
    pub body: String,
}

const CONTRACT: &str = "sys.contract.";
const TOOL_KIND: &str = "sys.contract.tool_kind.";
const GATED_KIND: &str = "sys.contract.gated_kind.";
const CREDENTIAL: &str = "sys.contract.credential.";
const EXECUTABLE: &str = "sys.contract.executable";
const MIN_SERVER: &str = "sys.contract.min_server";
const EXPOSES: &str = "sys.contract.exposes";
const PARAMS: &str = "sys.contract.params";
const DIGEST: &str = "sys.contract.digest";
const OUTPUTS: &str = "sys.contract.outputs";

impl PlaybookVersion {
    pub fn validate(&self) -> Result<(), ModelError> {
        self.meta.validate()?;
        self.lifecycle.validate()?;
        if self.meta.media_type != MEDIA_TYPE_PLAYBOOK {
            return invalid(
                "meta.media_type",
                format!(
                    "a playbook is '{MEDIA_TYPE_PLAYBOOK}', not '{}'",
                    self.meta.media_type
                ),
            );
        }
        let actual = canonical_digest(&self.body)?;
        if actual != self.meta.canonical_digest {
            return Err(ModelError::Content(format!(
                "the YAML's canonical digest is {actual}, meta says {}",
                self.meta.canonical_digest
            )));
        }
        let doc = canonical_value(&self.body)?;
        let kind = doc.get("kind").and_then(Value::as_str).unwrap_or_default();
        if !kind.eq_ignore_ascii_case("playbook") {
            return invalid(
                "body",
                format!("the YAML's kind is '{kind}', a playbook version needs 'Playbook'"),
            );
        }
        let from_body = body_labels(&doc);
        if from_body != self.labels {
            return invalid(
                "labels",
                format!(
                    "{:?} differ from the YAML's metadata.labels {from_body:?}",
                    self.labels
                ),
            );
        }
        if let Some(p) = doc.pointer("/metadata/path").and_then(Value::as_str) {
            if p != self.path.as_str() {
                return invalid(
                    "path",
                    format!(
                        "the YAML's metadata.path is '{p}', the version's path is '{}'",
                        self.path
                    ),
                );
            }
        }
        if let Some(p) = &self.params {
            p.validate("params")?;
        }
        if let Some(o) = &self.outputs {
            o.validate("outputs")?;
        }
        self.contract.validate()?;
        if let Some(k) = self
            .labels
            .keys()
            .find(|k| k.is_empty() || k.chars().any(char::is_control))
        {
            return invalid(
                "labels",
                format!("label key {k:?} is empty or has control characters"),
            );
        }
        Ok(())
    }

    fn derived(&self) -> Result<Vec<Attribute>, ModelError> {
        let c = &self.contract;
        let mut v = Vec::new();
        let flag = |p: &str, k: &str| attr(format!("{p}{k}"), AttributeValue::Flag(true));
        v.extend(c.tool_kinds.iter().map(|k| flag(TOOL_KIND, k)));
        v.extend(c.gated_kinds.iter().map(|k| flag(GATED_KIND, k)));
        v.extend(c.credentials.iter().map(|a| flag(CREDENTIAL, a.as_str())));
        v.push(attr(EXECUTABLE, AttributeValue::Flag(c.executable)));
        if let Some(r) = &c.min_server {
            v.push(attr(MIN_SERVER, AttributeValue::Text(r.to_string())));
        }
        if !c.exposes.is_empty() {
            v.push(attr(EXPOSES, AttributeValue::Json(json(&c.exposes)?)));
        }
        if let Some(p) = &self.params {
            v.push(attr(PARAMS, AttributeValue::Json(json(p)?)));
        }
        if let Some(o) = &self.outputs {
            v.push(attr(OUTPUTS, AttributeValue::Json(json(o)?)));
        }
        // The attributes are the only carrier of these facts, so a dropped one would
        // otherwise read back as "not declared". The digest makes a missing,
        // added or altered fact detectable.
        let whole = serde_json::json!({
            "contract": c,
            "params": self.params,
            "outputs": self.outputs,
        });
        v.push(attr(
            DIGEST,
            AttributeValue::Text(digest_of_value(&whole).to_string()),
        ));
        Ok(v)
    }

    pub fn to_parts(&self) -> Result<Parts, ModelError> {
        self.validate()?;
        Ok(Parts {
            entity: new_entity(PLAYBOOK, &self.path, self.revision, self.body.clone()),
            attributes: self.derived()?,
            relations: Vec::new(),
            meta: Some(self.meta.clone()),
            lifecycle: Some(self.lifecycle.clone()),
        })
    }

    /// Requires `meta` and `lifecycle` in the parts; reads the contract from the
    /// `sys.contract.*` attributes and refuses any it does not recognize or that is
    /// not in canonical form. `labels` comes from the body; `labels.*` attributes
    /// (written by `catalog-extract`, any value type) are ignored.
    pub fn from_parts(parts: &Parts) -> Result<Self, ModelError> {
        let c = check_entity(parts, PLAYBOOK)?;
        let meta = parts.meta.clone().ok_or(ModelError::Missing("meta"))?;
        let lifecycle = parts
            .lifecycle
            .clone()
            .ok_or(ModelError::Missing("lifecycle"))?;

        let mut contract = ExecutionContract::default();
        let mut executable = None;
        let mut params = None;
        let mut outputs = None;
        for (name, value) in owned_attributes(parts, &[CONTRACT])? {
            let bad = |reason: String| ModelError::DerivedAttribute {
                name: name.to_string(),
                reason,
            };
            let want_flag = || match value {
                AttributeValue::Flag(true) => Ok(()),
                other => Err(bad(format!("must be Flag(true), is {other:?}"))),
            };
            let want_json = || match value {
                AttributeValue::Json(j) => Ok(j.clone()),
                other => Err(bad(format!("must be Json, is {other:?}"))),
            };
            if let Some(k) = name.strip_prefix(TOOL_KIND) {
                want_flag()?;
                contract.tool_kinds.insert(k.to_string());
            } else if let Some(k) = name.strip_prefix(GATED_KIND) {
                want_flag()?;
                contract.gated_kinds.insert(k.to_string());
            } else if let Some(a) = name.strip_prefix(CREDENTIAL) {
                want_flag()?;
                contract.credentials.insert(CredentialAlias::new(a)?);
            } else if name == EXECUTABLE {
                match value {
                    AttributeValue::Flag(b) => executable = Some(*b),
                    other => return Err(bad(format!("must be a Flag, is {other:?}"))),
                }
            } else if name == MIN_SERVER {
                match value {
                    AttributeValue::Text(t) => {
                        contract.min_server =
                            Some(semver::VersionReq::parse(t).map_err(|e| bad(e.to_string()))?)
                    }
                    other => return Err(bad(format!("must be Text, is {other:?}"))),
                }
            } else if name == DIGEST {
                // Checked against the re-derived value by `check_derived` below.
            } else if name == EXPOSES {
                contract.exposes = de(name, want_json()?)?;
            } else if name == PARAMS {
                params = Some(de(name, want_json()?)?);
            } else if name == OUTPUTS {
                outputs = Some(de(name, want_json()?)?);
            } else {
                return Err(bad("not a sys.contract attribute this model knows".into()));
            }
        }
        contract.executable = executable.ok_or_else(|| ModelError::DerivedAttribute {
            name: EXECUTABLE.into(),
            reason: "missing".into(),
        })?;

        let labels = body_labels(&canonical_value(c.content)?);
        let p = PlaybookVersion {
            path: c.path,
            revision: c.revision,
            meta,
            lifecycle,
            params,
            outputs,
            contract,
            labels,
            body: c.content.to_string(),
        };
        p.validate()?;
        // Catches non-canonical encodings (an empty `exposes` array, …).
        check_derived(parts, &[CONTRACT], &p.derived()?)?;
        Ok(p)
    }
}

/// A playbook document's `metadata.labels`, each value stringified: a string as
/// itself, a bool or number as its JSON text (`true`, `1`, `1.5`), anything else
/// (null, sequence, mapping) as its canonical JSON. The same scalars
/// `catalog-extract::find_attributes` types as `Text`/`Flag`/`Integer`/`Measure`.
pub fn body_labels(doc: &Value) -> BTreeMap<String, String> {
    doc.pointer("/metadata/labels")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let s = match v {
                        Value::String(s) => s.clone(),
                        other => canonical_json(other),
                    };
                    (k.clone(), s)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn de<T: serde::de::DeserializeOwned>(name: &str, j: Value) -> Result<T, ModelError> {
    serde_json::from_value(j).map_err(|e| ModelError::DerivedAttribute {
        name: name.to_string(),
        reason: e.to_string(),
    })
}

fn json<T: Serialize>(v: &T) -> Result<Value, ModelError> {
    serde_json::to_value(v).map_err(|e| ModelError::Content(e.to_string()))
}
