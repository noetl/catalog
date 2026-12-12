//! Tool definitions (design/unified-catalog.md §2.5).
//!
//! # ⚠ A resource type is not a tool kind (noetl/ai-meta#447)
//!
//! The `tool` *resource type* catalogs a description of a tool *kind*. It never
//! makes a kind admissible: admission is the server's `ToolKind` and its gates.
//! And the resource types `agent` and `mcp` are not tool kinds at all.
//!
//! # Builtins are a parameter, not a list here
//!
//! Builtin `ToolDef`s are seeded from the server's `GET /api/dsl/tools` into
//! `system/tools/<kind>` (§2.5). This crate does not hardcode that set as an
//! authority — `constraints::TOOL_KINDS` is a 25-entry list the design records as
//! able to drift from the server's 27 `ToolKind` variants (§1). The shadowing rule
//! therefore takes the builtin set as an argument:
//! [`ToolDef::check_not_shadowing`].

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::parts::{
    attr, check_derived, check_entity, from_json_body, invalid, json_body, new_entity,
    require_canonical, to_json, typed_path_name, ModelError, Parts,
};
use super::playbook::{is_tool_kind_spelling, CredentialAlias, JsonSchemaRef};
use super::resource_types::TOOL;
use crate::ids::{CatalogPath, CatalogRef, Digest, Revision};
use crate::lifecycle::{Lifecycle, VersionMeta, MEDIA_TYPE_TOOL};
use crate::{Attribute, AttributeValue};

/// The type segment of a tool path: `<ns>/tools/<kind>`.
pub const TOOLS_SEGMENT: &str = "tools";

/// Whether the server admits the kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase", deny_unknown_fields)]
pub enum Admission {
    Enabled,
    /// Admitted only when `env` (e.g. `NOETL_TOOL_KIND_MCP`) is set.
    Gated {
        env: String,
    },
    /// No longer admitted; `since` is the server version or date it retired in.
    Retired {
        since: String,
    },
}

impl Admission {
    fn name(&self) -> &'static str {
        match self {
            Admission::Enabled => "enabled",
            Admission::Gated { .. } => "gated",
            Admission::Retired { .. } => "retired",
        }
    }
}

/// How the kind runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolRuntime {
    Builtin,
    Http,
    Postgres,
    #[serde(rename = "duckdb")]
    DuckDb,
    Python,
    /// Served by the `mcp` entity `server`.
    Mcp {
        server: CatalogRef,
    },
    Cli,
    Container {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image_digest: Option<Digest>,
    },
    /// Runs the `wasm_module` entity `module`.
    Wasm {
        module: CatalogRef,
    },
    Subprocess,
    Agent,
}

impl ToolRuntime {
    fn name(&self) -> &'static str {
        match self {
            ToolRuntime::Builtin => "builtin",
            ToolRuntime::Http => "http",
            ToolRuntime::Postgres => "postgres",
            ToolRuntime::DuckDb => "duckdb",
            ToolRuntime::Python => "python",
            ToolRuntime::Mcp { .. } => "mcp",
            ToolRuntime::Cli => "cli",
            ToolRuntime::Container { .. } => "container",
            ToolRuntime::Wasm { .. } => "wasm",
            ToolRuntime::Subprocess => "subprocess",
            ToolRuntime::Agent => "agent",
        }
    }
}

/// A declared capability. Declared, not granted: the worker decides.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum Capability {
    NetHost(String),
    EventPublish,
    ResultPut,
    ObjectPut,
    Credential(CredentialAlias),
    FsRead(String),
    Env(String),
}

impl Capability {
    pub(crate) fn validate(&self, field: &str) -> Result<(), ModelError> {
        if let Capability::NetHost(s) | Capability::FsRead(s) | Capability::Env(s) = self {
            if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return invalid(
                    field,
                    format!("capability value '{s}' is empty or has whitespace"),
                );
            }
        }
        Ok(())
    }
}

/// Version ranges the definition is known to work with.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compat {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<semver::VersionReq>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<semver::VersionReq>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub noetl_tools: Option<semver::VersionReq>,
}

/// A tool kind's definition (§2.5): resource type `tool`, path
/// `<ns>/tools/<kind>`, builtins at `system/tools/<kind>`.
///
/// `path`, `revision`, `meta` and `lifecycle` are the version identity (on the
/// entity / in [`Parts`]); everything else is the canonical-JSON content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolDef {
    pub path: CatalogPath,
    pub revision: Revision,
    /// When present, `media_type` must be [`MEDIA_TYPE_TOOL`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<VersionMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Lifecycle>,
    /// `ToolKind` serde spelling; equals the last path segment.
    pub kind: String,
    pub admission: Admission,
    pub runtime: ToolRuntime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_schema: Option<JsonSchemaRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<JsonSchemaRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<JsonSchemaRef>,
    pub capabilities: Vec<Capability>,
    pub compat: Compat,
}

const PREFIX: &str = "sys.tool.";
const IDENTITY: [&str; 4] = ["path", "revision", "meta", "lifecycle"];

impl ToolDef {
    /// In-model invariants: path is `<ns>/tools/<kind>` with the last segment equal
    /// to `kind`; `kind` is a `ToolKind` spelling; gate env and retirement are
    /// non-empty; schemas hash to their digests; meta (if any) is a tool's.
    pub fn validate(&self) -> Result<(), ModelError> {
        let name = typed_path_name(&self.path, TOOLS_SEGMENT, "kind")?;
        if !is_tool_kind_spelling(&self.kind) {
            return invalid(
                "kind",
                format!("'{}' is not a tool kind spelling", self.kind),
            );
        }
        if name != self.kind {
            return invalid(
                "path",
                format!("'{}' must end with the kind '{}'", self.path, self.kind),
            );
        }
        match &self.admission {
            Admission::Gated { env } => {
                let ok = env.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
                    && env
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
                if !ok {
                    return invalid("admission.env", format!("'{env}' is not an env var name"));
                }
            }
            Admission::Retired { since } if since.trim().is_empty() => {
                return invalid("admission.since", "must be non-empty");
            }
            _ => {}
        }
        for (f, s) in [
            ("config_schema", &self.config_schema),
            ("input_schema", &self.input_schema),
            ("output_schema", &self.output_schema),
        ] {
            if let Some(s) = s {
                s.validate(f)?;
            }
        }
        for c in &self.capabilities {
            c.validate("capabilities")?;
        }
        if let Some(m) = &self.meta {
            m.validate()?;
            if m.media_type != MEDIA_TYPE_TOOL {
                return invalid(
                    "meta.media_type",
                    format!("a tool is '{MEDIA_TYPE_TOOL}', not '{}'", m.media_type),
                );
            }
        }
        if let Some(l) = &self.lifecycle {
            l.validate()?;
        }
        Ok(())
    }

    /// §2.5: a namespace other than `system` may not define a kind that shadows a
    /// builtin. `builtin_kinds` is the server's builtin set (seeded later from
    /// `GET /api/dsl/tools`); it is a parameter so no list here is mistaken for
    /// the authority.
    pub fn check_not_shadowing(&self, builtin_kinds: &BTreeSet<String>) -> Result<(), ModelError> {
        if !self.path.is_system() && builtin_kinds.contains(&self.kind) {
            return invalid(
                "kind",
                format!(
                    "'{}' is a builtin kind; only the system namespace defines it, \
                     '{}' may not shadow it",
                    self.kind,
                    self.path.namespace()
                ),
            );
        }
        Ok(())
    }

    fn derived(&self) -> Vec<Attribute> {
        let mut v = vec![
            attr("sys.tool.kind", AttributeValue::Text(self.kind.clone())),
            attr(
                "sys.tool.admission",
                AttributeValue::Text(self.admission.name().into()),
            ),
            attr(
                "sys.tool.runtime",
                AttributeValue::Text(self.runtime.name().into()),
            ),
        ];
        if let Admission::Gated { env } = &self.admission {
            v.push(attr("sys.tool.gate_env", AttributeValue::Text(env.clone())));
        }
        v
    }

    pub fn to_parts(&self) -> Result<Parts, ModelError> {
        self.validate()?;
        let content = json_body(self, &IDENTITY)?;
        Ok(Parts {
            entity: new_entity(TOOL, &self.path, self.revision, content),
            attributes: self.derived(),
            relations: Vec::new(),
            meta: self.meta.clone(),
            lifecycle: self.lifecycle.clone(),
        })
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, ModelError> {
        let c = check_entity(parts, TOOL)?;
        let t: ToolDef = from_json_body(
            c.content,
            vec![
                ("path", to_json(&c.path)?),
                ("revision", to_json(&c.revision)?),
                ("meta", to_json(&parts.meta)?),
                ("lifecycle", to_json(&parts.lifecycle)?),
            ],
        )?;
        t.validate()?;
        require_canonical(&t, &IDENTITY, c.content)?;
        check_derived(parts, &[PREFIX], &t.derived())?;
        Ok(t)
    }
}
