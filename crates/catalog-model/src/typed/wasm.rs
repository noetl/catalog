//! WASM modules (design/unified-catalog.md §2.5).

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::parts::{
    attr, check_derived, check_entity, from_json_body, invalid, json_body, new_entity,
    require_canonical, to_json, ModelError, Parts,
};
use super::resource_types::WASM_MODULE;
use super::tool::Capability;
use crate::ids::{CatalogPath, Revision};
use crate::lifecycle::{Lifecycle, VersionMeta, MEDIA_TYPE_WASM};
use crate::{Attribute, AttributeValue};

/// The targets a module may be built for.
pub const WASM_TARGETS: [&str; 2] = ["wasm32-wasip1", "wasm32-unknown-unknown"];

const MAX_LOCATION_BYTES: usize = 2048;

/// Where a module's bytes live — **a minimal stand-in for
/// [`crate::pointer::Locator`].**
///
/// Checked: non-empty, at most 2048 bytes, no whitespace or control characters,
/// and [`crate::pointer::refuse_inline_credentials`] (userinfo, signed-URL
/// markers, credential-bearing keys, PEM markers, JWTs), the same inline-
/// credential rule every pointer string passes (§6 item 3). It does **not**
/// parse schemes or normalize; that is [`crate::pointer::Locator`].
///
/// [`ModuleLocation::new`] is the only constructor, and serde goes through it
/// (`try_from = "String"`), so a persisted location carrying a credential no
/// longer decodes. Errors never echo the value.
///
/// Replacing this type by `Locator` is an **open item that needs owner
/// sign-off** (design/unified-catalog.md §2.7 PR 7 notes): `Locator` refuses
/// or normalizes values this type accepts (a `noetl://…/plugins/<path>@<rev>`
/// location uses a kind outside the pointer kinds; a schemeless string has no
/// scheme), so the switch would change or refuse persisted `WasmModule` content.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ModuleLocation(String);

impl ModuleLocation {
    pub fn new(s: impl Into<String>) -> Result<Self, ModelError> {
        let s = s.into();
        if s.is_empty()
            || s.len() > MAX_LOCATION_BYTES
            || s.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return invalid(
                "location",
                format!("must be 1..={MAX_LOCATION_BYTES} bytes without whitespace or control characters"),
            );
        }
        if let Err(e) = crate::pointer::refuse_inline_credentials(&s) {
            return invalid("location", e.to_string());
        }
        Ok(ModuleLocation(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModuleLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for ModuleLocation {
    type Error = ModelError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl From<ModuleLocation> for String {
    fn from(l: ModuleLocation) -> Self {
        l.0
    }
}

/// A WASM plugin module (§2.5): resource type `wasm_module`, path = the plugin
/// path (e.g. `system/orchestrate`). The bytes live in the server's
/// `noetl.plugin_module`, never in the catalog.
///
/// §2.5: *a `wasm_module` version without a `canonical_digest` of its bytes can't
/// be published* — so `meta` is **required** here (not `Option` as on other
/// facades), its `canonical_digest` is the sha256 of the module bytes, and its
/// `media_type` must be [`MEDIA_TYPE_WASM`]. `from_parts` refuses parts without
/// meta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WasmModule {
    pub path: CatalogPath,
    pub revision: Revision,
    pub meta: VersionMeta,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifecycle: Option<Lifecycle>,
    /// e.g. `run`, `run_state`. Non-empty, unique.
    pub entry_points: Vec<String>,
    /// One of [`WASM_TARGETS`].
    pub target: String,
    /// e.g. `noetl-core-abi/1`. Non-empty.
    pub abi: String,
    pub capabilities: Vec<Capability>,
    /// At most `i64::MAX`, so it fits an `Integer` attribute.
    pub byte_len: u64,
    pub location: ModuleLocation,
}

const PREFIX: &str = "sys.wasm.";
const IDENTITY: [&str; 4] = ["path", "revision", "meta", "lifecycle"];

fn is_word(s: &str) -> bool {
    !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl WasmModule {
    pub fn validate(&self) -> Result<(), ModelError> {
        self.meta.validate()?;
        if self.meta.media_type != MEDIA_TYPE_WASM {
            return invalid(
                "meta.media_type",
                format!(
                    "a wasm module is '{MEDIA_TYPE_WASM}', not '{}'",
                    self.meta.media_type
                ),
            );
        }
        if let Some(l) = &self.lifecycle {
            l.validate()?;
        }
        if self.entry_points.is_empty() {
            return invalid("entry_points", "a module needs at least one entry point");
        }
        let mut seen = BTreeSet::new();
        for e in &self.entry_points {
            if !is_word(e) {
                return invalid("entry_points", format!("'{e}' is empty or has whitespace"));
            }
            if !seen.insert(e) {
                return invalid("entry_points", format!("'{e}' appears twice"));
            }
        }
        if !WASM_TARGETS.contains(&self.target.as_str()) {
            return invalid(
                "target",
                format!("'{}' is not one of {WASM_TARGETS:?}", self.target),
            );
        }
        if !is_word(&self.abi) {
            return invalid("abi", "must be non-empty without whitespace");
        }
        if i64::try_from(self.byte_len).is_err() {
            return invalid("byte_len", "exceeds i64::MAX");
        }
        for c in &self.capabilities {
            c.validate("capabilities")?;
        }
        Ok(())
    }

    fn derived(&self) -> Vec<Attribute> {
        let mut v = vec![
            attr("sys.wasm.target", AttributeValue::Text(self.target.clone())),
            attr("sys.wasm.abi", AttributeValue::Text(self.abi.clone())),
            attr(
                "sys.wasm.byte_len",
                AttributeValue::Integer(self.byte_len as i64),
            ),
        ];
        v.extend(self.entry_points.iter().map(|e| {
            attr(
                format!("sys.wasm.entry_point.{e}"),
                AttributeValue::Flag(true),
            )
        }));
        v
    }

    pub fn to_parts(&self) -> Result<Parts, ModelError> {
        self.validate()?;
        let content = json_body(self, &IDENTITY)?;
        Ok(Parts {
            entity: new_entity(WASM_MODULE, &self.path, self.revision, content),
            attributes: self.derived(),
            relations: Vec::new(),
            meta: Some(self.meta.clone()),
            lifecycle: self.lifecycle.clone(),
        })
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, ModelError> {
        let c = check_entity(parts, WASM_MODULE)?;
        let meta = parts.meta.as_ref().ok_or(ModelError::Missing(
            "meta (a wasm_module needs the canonical digest of its bytes)",
        ))?;
        let m: WasmModule = from_json_body(
            c.content,
            vec![
                ("path", to_json(&c.path)?),
                ("revision", to_json(&c.revision)?),
                ("meta", to_json(meta)?),
                ("lifecycle", to_json(&parts.lifecycle)?),
            ],
        )?;
        m.validate()?;
        require_canonical(&m, &IDENTITY, c.content)?;
        check_derived(parts, &[PREFIX], &m.derived())?;
        Ok(m)
    }
}
