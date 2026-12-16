//! [`DatasetPointer`] (design/unified-catalog.md §2.7, ADR-1): metadata about where
//! a dataset/object/artifact lives, never its rows, columns or payload.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::credential::CredentialRef;
use super::locator::Locator;
use super::refuse::{char_violation, refuse_inline_credentials};
use crate::ids::{canonical_json, Digest};
use crate::lifecycle::is_valid_media_type;
use crate::typed::ModelError;

/// ADR-1: pointer content is capped at 64 KiB. Checked here on the canonical
/// JSON; the **store** enforces it on write since PR 15 (`register_pointer`, the
/// only v2 write path of a pointer type).
pub const MAX_POINTER_CONTENT_BYTES: usize = 64 * 1024;

/// Longest `version_id` (S3 version ids are ~32–64 bytes, GCS generations and
/// Iceberg snapshot ids are 64-bit integers).
pub const MAX_VERSION_ID_BYTES: usize = 256;

/// Longest `freshness.sla`.
pub const MAX_SLA_BYTES: usize = 128;

fn refuse<T>(field: &str, reason: impl Into<String>) -> Result<T, ModelError> {
    Err(ModelError::Invalid {
        field: field.into(),
        reason: reason.into(),
    })
}

/// Which kind of schema a [`SchemaFingerprint`] digests. Wire spellings:
/// `arrow`, `jsonschema`, `sql-ddl-digest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SchemaFormat {
    Arrow,
    Jsonschema,
    SqlDdlDigest,
}

/// The shape of the pointed-to data, as a digest and an optional column
/// **count** only (ADR-1: no schema bodies, no column names).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SchemaFingerprint {
    pub digest: Digest,
    pub format: SchemaFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub columns: Option<u32>,
}

/// How fresh the pointed-to data is. All instants are epoch micros.
///
/// Deserialization runs [`Freshness::validate`] (through `FreshnessWire`), so
/// plain `serde_json::from_str` cannot bypass the checks; its errors are
/// redacted like [`DatasetPointer`]'s.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Freshness {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_micros: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<i64>,
    /// A short policy label (`hourly`, `P1D`). Not free text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sla: Option<String>,
}

/// The unchecked wire form of [`Freshness`]; only ever turned into one through
/// `TryFrom`, which validates.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FreshnessWire {
    #[serde(default)]
    ttl_micros: Option<i64>,
    #[serde(default)]
    expires_at: Option<i64>,
    #[serde(default)]
    observed_at: Option<i64>,
    #[serde(default)]
    sla: Option<String>,
}

impl TryFrom<FreshnessWire> for Freshness {
    type Error = ModelError;
    fn try_from(w: FreshnessWire) -> Result<Self, Self::Error> {
        let f = Freshness {
            ttl_micros: w.ttl_micros,
            expires_at: w.expires_at,
            observed_at: w.observed_at,
            sla: w.sla,
        };
        f.validate()?;
        Ok(f)
    }
}

impl<'de> Deserialize<'de> for Freshness {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        decode_checked::<FreshnessWire, Freshness, D>(d)
    }
}

/// Deserialize through an unchecked wire type `W` and its validating
/// `TryFrom`, with every error passed through [`redact_serde`] (so `unknown
/// field` never quotes a key and `invalid type` never quotes a value). Pointer
/// content is small (ADR-1), so the `Value` detour is cheap.
fn decode_checked<'de, W, T, D>(d: D) -> Result<T, D::Error>
where
    W: serde::de::DeserializeOwned,
    T: TryFrom<W, Error = ModelError>,
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let v = Value::deserialize(d)?;
    let w: W = serde_json::from_value(v).map_err(|e| D::Error::custom(redact_serde(&e)))?;
    T::try_from(w).map_err(D::Error::custom)
}

impl Freshness {
    pub fn is_empty(&self) -> bool {
        *self == Freshness::default()
    }

    /// Every instant and the TTL are non-negative; `expires_at ≥ observed_at`;
    /// when all three are set, `expires_at == observed_at + ttl_micros` (one fact,
    /// one spelling); `sla` passes the reference-string rules.
    pub fn validate(&self) -> Result<(), ModelError> {
        for (field, v) in [
            ("freshness.ttl_micros", self.ttl_micros),
            ("freshness.expires_at", self.expires_at),
            ("freshness.observed_at", self.observed_at),
        ] {
            if v.is_some_and(|v| v < 0) {
                return refuse(field, "must not be negative");
            }
        }
        if let (Some(obs), Some(exp)) = (self.observed_at, self.expires_at) {
            if exp < obs {
                return refuse("freshness.expires_at", "is before observed_at");
            }
            if let Some(ttl) = self.ttl_micros {
                if obs.checked_add(ttl) != Some(exp) {
                    return refuse(
                        "freshness.expires_at",
                        "must equal observed_at + ttl_micros when all three are set",
                    );
                }
            }
        }
        if let Some(sla) = &self.sla {
            check_text("freshness.sla", sla, MAX_SLA_BYTES)?;
        }
        Ok(())
    }
}

/// Lifetime of the pointed-to data (docs `result_storage.md`). Wire spellings:
/// `step`, `execution`, `workflow`, `permanent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerScope {
    Step,
    Execution,
    Workflow,
    Permanent,
}

/// A metadata-only pointer to a dataset, object or artifact (§2.7, ADR-1) —
/// the content of a future `dataset` / `artifact` / `model` entity.
///
/// Every struct here refuses unknown fields, so no rows, column lists or payload
/// can ride along in the content. `scope` is a closed enum (§2.7's `Option<String>`
/// restricted to the four values it names).
///
/// No typed facade (`to_parts`/`from_parts`): its derived attribute would be
/// `sys.at_uri.<hash>`, a store-owned reverse index the store writes itself
/// (`register_pointer`, PR 15). [`Self::to_canonical_json`] /
/// [`Self::from_canonical_json`] are the content encoding the store persists.
///
/// **Deserialization validates.** `Deserialize` goes through
/// `DatasetPointerWire` and runs [`DatasetPointer::validate`], so plain
/// `serde_json::from_str` / `from_value` (the path a server consuming these DTOs
/// takes) refuses exactly what [`Self::to_canonical_json`] refuses: inline
/// credentials in `version_id`/`freshness.sla`, a bad `media_type`, inconsistent
/// freshness and content over the 64 KiB cap. Its errors are redacted
/// (`redact_serde`), so they never echo field values or unknown keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DatasetPointer {
    pub locator: Locator,
    /// S3 versionId / GCS generation / Iceberg snapshot-id / EHDB op_seq / a
    /// table watermark.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// Set when the pointed-to bytes are immutable (objects, result refs).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_digest: Option<Digest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<SchemaFingerprint>,
    /// e.g. `application/vnd.apache.arrow.file`; lowercase, no parameters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    /// A reference only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<CredentialRef>,
    #[serde(skip_serializing_if = "Freshness::is_empty")]
    pub freshness: Freshness,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<PointerScope>,
}

/// The unchecked wire form of [`DatasetPointer`]: unknown fields refused (the
/// no-rows guard), and only ever turned into a pointer through `TryFrom`,
/// which runs [`DatasetPointer::validate`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DatasetPointerWire {
    locator: Locator,
    #[serde(default)]
    version_id: Option<String>,
    #[serde(default)]
    content_digest: Option<Digest>,
    #[serde(default)]
    schema: Option<SchemaFingerprint>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    auth: Option<CredentialRef>,
    #[serde(default)]
    freshness: Freshness,
    #[serde(default)]
    scope: Option<PointerScope>,
}

impl TryFrom<DatasetPointerWire> for DatasetPointer {
    type Error = ModelError;
    fn try_from(w: DatasetPointerWire) -> Result<Self, Self::Error> {
        let p = DatasetPointer {
            locator: w.locator,
            version_id: w.version_id,
            content_digest: w.content_digest,
            schema: w.schema,
            media_type: w.media_type,
            auth: w.auth,
            freshness: w.freshness,
            scope: w.scope,
        };
        p.validate()?;
        Ok(p)
    }
}

impl<'de> Deserialize<'de> for DatasetPointer {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        decode_checked::<DatasetPointerWire, DatasetPointer, D>(d)
    }
}

/// Non-empty, at most `max` bytes, printable ASCII without whitespace, quotes or
/// backslash, and no inline credential. Errors never echo the value.
fn check_text(field: &str, s: &str, max: usize) -> Result<(), ModelError> {
    if s.is_empty() || s.len() > max {
        return refuse(field, format!("must be 1..={max} bytes"));
    }
    if let Some(what) = char_violation(s) {
        return refuse(field, format!("contains {what}"));
    }
    if s.contains(['"', '\'', '<', '>', '`', '{', '}', '|', '^']) {
        return refuse(
            field,
            "contains a quote or another character outside the reference set",
        );
    }
    refuse_inline_credentials(s).map_err(|e| ModelError::Invalid {
        field: field.into(),
        reason: e.to_string(),
    })
}

impl DatasetPointer {
    /// A pointer with only a locator.
    pub fn new(locator: Locator) -> Self {
        DatasetPointer {
            locator,
            version_id: None,
            content_digest: None,
            schema: None,
            media_type: None,
            auth: None,
            freshness: Freshness::default(),
            scope: None,
        }
    }

    /// The locator is valid by construction; the free-text fields
    /// (`version_id`, `freshness.sla`) pass the reference-string rules and
    /// [`super::refuse_inline_credentials`]; `media_type` is a lowercase
    /// `type/subtype` ([`is_valid_media_type`]); `auth` passes
    /// [`CredentialRef::validate`]; `freshness` is consistent; and the
    /// canonical JSON fits [`MAX_POINTER_CONTENT_BYTES`].
    pub fn validate(&self) -> Result<(), ModelError> {
        if let Some(v) = &self.version_id {
            check_text("version_id", v, MAX_VERSION_ID_BYTES)?;
        }
        if let Some(m) = &self.media_type {
            if !is_valid_media_type(m) {
                return refuse(
                    "media_type",
                    "must be a lowercase type/subtype without parameters",
                );
            }
        }
        if let Some(a) = &self.auth {
            a.validate()?;
        }
        self.freshness.validate()?;
        let len = canonical_json(&self.to_value()?).len();
        check_content_size(len)
    }

    fn to_value(&self) -> Result<Value, ModelError> {
        serde_json::to_value(self).map_err(|e| ModelError::Content(e.to_string()))
    }

    /// Validate, then the canonical JSON (sorted keys, no whitespace) — the
    /// pointer's entity content.
    pub fn to_canonical_json(&self) -> Result<String, ModelError> {
        self.validate()?;
        Ok(canonical_json(&self.to_value()?))
    }

    /// The inverse of [`Self::to_canonical_json`]. Refuses, in order: content
    /// over the 64 KiB cap (before parsing), content that is not JSON or not
    /// canonical, unknown fields anywhere (no rows/columns/payload smuggling), an
    /// invalid field, and content that is not exactly what `to_canonical_json`
    /// writes. Errors never echo field values.
    pub fn from_canonical_json(content: &str) -> Result<Self, ModelError> {
        check_content_size(content.len())?;
        let v: Value =
            serde_json::from_str(content).map_err(|e| ModelError::Content(redact_serde(&e)))?;
        if canonical_json(&v) != content {
            return Err(ModelError::Content(
                "pointer content is not canonical JSON (sorted keys, no whitespace)".into(),
            ));
        }
        let p: DatasetPointer =
            serde_json::from_value(v).map_err(|e| ModelError::Content(redact_serde(&e)))?;
        if p.to_canonical_json()? != content {
            return Err(ModelError::Content("non-canonical encoding".into()));
        }
        Ok(p)
    }
}

/// ADR-1's 64 KiB cap on pointer content, as a pure check on a byte length.
pub fn check_content_size(len: usize) -> Result<(), ModelError> {
    if len > MAX_POINTER_CONTENT_BYTES {
        return Err(ModelError::Content(format!(
            "pointer content is {len} bytes; the cap is {MAX_POINTER_CONTENT_BYTES} (ADR-1: \
             metadata only)"
        )));
    }
    Ok(())
}

const DECODE_PREFIX: &str = "pointer content does not decode: ";

/// A serde error message that cannot echo a value from the input.
///
/// Our own checked types produce `invalid <field>: <rule>` messages, which never
/// contain input. serde's `missing field` / `duplicate field` messages name one
/// of *our* fields and are kept. `unknown field` would quote a key from the
/// input (which could itself be material), so it is replaced by a fixed
/// message. Anything else (serde's `invalid type: string "…"`, `unknown variant
/// `…``, syntax errors) may quote input and is reduced to its category and
/// position.
fn redact_serde(e: &serde_json::Error) -> String {
    let msg = e.to_string();
    // Already redacted by a nested `decode_checked` (e.g. `Freshness` inside a
    // pointer).
    if msg.starts_with(DECODE_PREFIX) {
        return msg;
    }
    // Every message our own checks produce (`DatasetPointer::validate`,
    // `Freshness::validate`, the locator/credential parsers) names a rule, never
    // a value. serde's own `invalid type:` / `invalid value:` / `invalid length`
    // are *not* in this list: they may quote input.
    let ours = [
        "invalid locator:",
        "invalid secret ref:",
        "invalid credential alias:",
        "invalid version_id:",
        "invalid media_type:",
        "invalid freshness.",
        "invalid content: pointer content is",
        "missing field",
        "duplicate field",
    ];
    if ours.iter().any(|p| msg.starts_with(p)) {
        return format!("{DECODE_PREFIX}{msg}");
    }
    if msg.starts_with("unknown field") {
        return "pointer content does not decode: unknown field (a pointer is metadata only; \
                rows, columns and payload are refused)"
            .into();
    }
    let what = match e.classify() {
        serde_json::error::Category::Io => "an I/O error",
        serde_json::error::Category::Syntax => "a JSON syntax error",
        serde_json::error::Category::Data => "a value of the wrong type or an unknown variant",
        serde_json::error::Category::Eof => "truncated JSON",
    };
    if e.line() > 0 {
        format!(
            "pointer content does not decode: {what} at line {} column {}",
            e.line(),
            e.column()
        )
    } else {
        format!("pointer content does not decode: {what}")
    }
}
