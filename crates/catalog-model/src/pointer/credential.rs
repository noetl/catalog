//! [`CredentialRef`] and [`SecretRef`] (design/unified-catalog.md §2.7, §6 item 4):
//! a pointer to a credential, **never the credential**. Resolving one to a value
//! is never a catalog operation.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::refuse::{char_violation, is_jwt_shape, refuse_inline_credentials};
use crate::typed::{CredentialAlias, ModelError};

/// Longest accepted secret reference: noetl/ehdb `MAX_SECRET_REF_LEN`
/// (`crates/ehdb-l0/src/secret_ref.rs`, noetl/ehdb@6dbd16d).
pub const MAX_SECRET_REF_BYTES: usize = 512;

/// noetl/ehdb `MATERIAL_MARKERS` (@6dbd16d), verbatim and case-sensitive as
/// there. [`refuse_inline_credentials`] adds the case-insensitive PEM check.
const EHDB_MATERIAL_MARKERS: &[&str] = &[
    "-----BEGIN",
    "PRIVATE KEY",
    "\"password\"",
    "'password'",
    "\"secret\"",
    "\"token\"",
];

fn refuse<T>(field: &str, reason: impl Into<String>) -> Result<T, ModelError> {
    Err(ModelError::Invalid {
        field: field.into(),
        reason: reason.into(),
    })
}

/// A reference to a secret held by a provider: `provider://path[#version]`.
///
/// The grammar and refusals mirror noetl/ehdb `SecretRef::parse`
/// (`crates/ehdb-l0/src/secret_ref.rs`, noetl/ehdb@6dbd16d): at most 512 bytes;
/// EHDB's material markers; EHDB's JWT shape (three dot-separated base64url
/// segments longer than 8, unnarrowed); an explicit lowercase `[a-z-]+`
/// provider (a bare alias is **refused**: it is ambiguous between a reference
/// and a literal, and belongs in [`CredentialRef::Alias`]); a non-empty path;
/// `user:pw@` userinfo refused.
///
/// Stricter than EHDB, so that one value has one spelling and nothing smuggles
/// material: no surrounding or inner whitespace (EHDB trims), no control,
/// format or non-ASCII characters, no quotes; [`refuse_inline_credentials`]
/// (any `@` in the authority, signed-URL markers, credential keys); no `?`
/// query; no `%` anywhere (so `%2e%2e` / `%2F` cannot smuggle traversal past a
/// decoding resolver); no empty, `.` or `..` path segment; an empty `#` version is refused
/// (EHDB reads it as "no version"); the version is `[A-Za-z0-9._-]{1,128}`.
///
/// Serde form: the string. Deserialization parses.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SecretRef {
    provider: String,
    path: String,
    version: Option<String>,
}

impl SecretRef {
    /// Parse `provider://path[#version]`. Errors never contain the input.
    pub fn parse(s: &str) -> Result<Self, ModelError> {
        const F: &str = "secret ref";
        if s.is_empty() {
            return refuse(F, "is empty");
        }
        if s.len() > MAX_SECRET_REF_BYTES {
            return refuse(F, format!("is longer than {MAX_SECRET_REF_BYTES} bytes"));
        }
        if EHDB_MATERIAL_MARKERS.iter().any(|m| s.contains(m)) {
            return refuse(
                F,
                "inline secret material refused: PEM, private-key or inline-credential marker",
            );
        }
        if is_jwt_shape(s) {
            return refuse(F, "inline secret material refused: what looks like a JWT");
        }
        if let Some(what) = char_violation(s) {
            return refuse(F, format!("contains {what}"));
        }
        if s.contains(['"', '\'', '<', '>', '`', '{', '}', '|', '^']) {
            return refuse(
                F,
                "contains a quote or another character outside the reference set",
            );
        }
        refuse_inline_credentials(s).map_err(|e| ModelError::Invalid {
            field: F.into(),
            reason: e.to_string(),
        })?;
        let Some((provider, rest)) = s.split_once("://") else {
            return refuse(
                F,
                "needs an explicit provider scheme (provider://path[#version]); \
                 a bare alias is a CredentialRef::Alias",
            );
        };
        if provider.is_empty()
            || !provider
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c == b'-')
        {
            return refuse(F, "has a provider outside lowercase [a-z-]+");
        }
        let (path, version) = match rest.split_once('#') {
            Some((p, v)) => (p, Some(v)),
            None => (rest, None),
        };
        if path.is_empty() {
            return refuse(F, "needs a path");
        }
        // EHDB's userinfo rule, verbatim: `user:pass@…` anywhere before the first '@'.
        if let Some((userinfo, _)) = path.split_once('@') {
            if userinfo.contains(':') {
                return refuse(
                    F,
                    "inline secret material refused: credentials in the userinfo",
                );
            }
        }
        if path.contains('?') {
            return refuse(F, "has a query string");
        }
        // EHDB's grammar never needs a percent-escape, and a resolver that
        // decodes one would see `%2e%2e` as `..` and `%2F` as `/` (traversal
        // past the segment check below). Refused outright, in the path and the
        // version alike.
        if s.contains('%') {
            return refuse(
                F,
                "contains '%'; percent-escapes are refused (they could hide '..' or '/')",
            );
        }
        for seg in path.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return refuse(F, "has an empty, '.' or '..' path segment");
            }
        }
        if let Some(v) = version {
            if v.is_empty() {
                return refuse(F, "has an empty '#' version; omit the '#'");
            }
            if v.len() > 128
                || !v
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            {
                return refuse(F, "has a version outside [A-Za-z0-9._-]{1,128}");
            }
        }
        Ok(SecretRef {
            provider: provider.to_string(),
            path: path.to_string(),
            version: version.map(str::to_string),
        })
    }

    /// The resolving provider (`gsm`, `keychain`, `vault`, `aws`, …).
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// The provider-relative path.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The pinned version, if any. `None` means "the provider's latest".
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }
}

impl fmt::Display for SecretRef {
    /// The pointer only; the type never holds a value.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}", self.provider, self.path)?;
        if let Some(v) = &self.version {
            write!(f, "#{v}")?;
        }
        Ok(())
    }
}

impl FromStr for SecretRef {
    type Err = ModelError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for SecretRef {
    type Error = ModelError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<SecretRef> for String {
    fn from(s: SecretRef) -> Self {
        s.to_string()
    }
}

/// A non-secret reference to a credential (§2.7, §6 item 4): a keychain alias or
/// a provider [`SecretRef`]. The catalog never resolves it.
///
/// Serde form: **externally tagged**, `{"alias":"pg_main"}` or
/// `{"secret":"gsm://projects/p/secrets/s#3"}`. Tagged rather than a bare string
/// because an alias and a `provider://…` string are not reliably distinguishable
/// (EHDB refuses bare aliases for exactly that reason). Deserialization runs
/// [`CredentialRef::validate`]; unknown or extra keys are refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", try_from = "CredentialRefWire")]
pub enum CredentialRef {
    Alias(CredentialAlias),
    Secret(SecretRef),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum CredentialRefWire {
    /// A string, so a bad alias is refused by [`CredentialRef::alias`], whose
    /// error never echoes it (the PR 5 `CredentialAlias` error does).
    Alias(String),
    Secret(SecretRef),
}

impl TryFrom<CredentialRefWire> for CredentialRef {
    type Error = ModelError;
    fn try_from(w: CredentialRefWire) -> Result<Self, Self::Error> {
        match w {
            CredentialRefWire::Alias(a) => CredentialRef::alias(&a),
            CredentialRefWire::Secret(s) => Ok(CredentialRef::Secret(s)),
        }
    }
}

impl CredentialRef {
    /// A checked alias reference.
    pub fn alias(s: &str) -> Result<Self, ModelError> {
        let a = CredentialAlias::new(s).map_err(|_| ModelError::Invalid {
            field: "credential alias".into(),
            reason: "must be 1..=256 bytes without whitespace, control or format characters".into(),
        })?;
        let r = CredentialRef::Alias(a);
        r.validate()?;
        Ok(r)
    }

    /// A checked provider reference.
    pub fn secret(s: &str) -> Result<Self, ModelError> {
        Ok(CredentialRef::Secret(SecretRef::parse(s)?))
    }

    /// A [`SecretRef`] is valid by construction. An alias (the variant is
    /// public, and [`CredentialAlias`] is the broad PR 5 type) must also not look
    /// like material: EHDB's markers, [`refuse_inline_credentials`], EHDB's JWT
    /// shape, quotes; and must not contain `://` (a provider reference is a
    /// [`CredentialRef::Secret`]).
    pub fn validate(&self) -> Result<(), ModelError> {
        const F: &str = "credential alias";
        let CredentialRef::Alias(a) = self else {
            return Ok(());
        };
        let s = a.as_str();
        if EHDB_MATERIAL_MARKERS.iter().any(|m| s.contains(m)) || is_jwt_shape(s) {
            return refuse(
                F,
                "inline secret material refused: an alias names a credential, it is not one",
            );
        }
        refuse_inline_credentials(s).map_err(|e| ModelError::Invalid {
            field: F.into(),
            reason: e.to_string(),
        })?;
        if let Some(what) = char_violation(s) {
            return refuse(F, format!("contains {what}"));
        }
        if s.contains(['"', '\'', '<', '>', '`', '{', '}', '|', '^']) {
            return refuse(
                F,
                "contains a quote or another character outside the reference set",
            );
        }
        if s.contains("://") {
            return refuse(
                F,
                "contains '://'; a provider reference is a CredentialRef::Secret",
            );
        }
        Ok(())
    }
}
