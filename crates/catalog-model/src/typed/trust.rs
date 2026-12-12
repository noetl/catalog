//! Publishers, signatures and trust (design/unified-catalog.md §2.8).
//!
//! **In-memory only (roadmap PR 5).** Nothing here verifies a signature, decodes a
//! key, or loads a configuration: ML-DSA-87 verification and loading
//! `CATALOG_TRUST_CONFIG` arrive in PR 18, persisted key and policy administration
//! in PR 20 (which may finalize the path conventions chosen here). The only
//! cryptography is sha256, for the self-certifying [`PublisherId`] — that is
//! identity, not verification, and sha2 is the one crypto crate catalog-model may
//! link (§5).

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::parts::{
    attr, check_derived, check_entity, from_json_body, invalid, json_body, new_entity,
    require_canonical, to_json, typed_path_name, ModelError, Parts,
};
use super::resource_types::{PUBLISHER_KEY, TRUST_POLICY};
use crate::ids::{CatalogPath, Digest, IdError, Revision};
use crate::AttributeValue;

/// The signature algorithm noetl/cli uses (`src/bundle/sign.rs` `ALG`).
pub const ML_DSA_87: &str = "ML-DSA-87";

/// The FIPS 204 context noetl/cli signs bundles with (`sign.rs` `CONTEXT`).
pub const BUNDLE_SIGNATURE_CONTEXT: &str = "noetl-bundle/v1";

/// The type segment of a publisher key path: `<ns>/keys/<publisher id>`.
pub const KEYS_SEGMENT: &str = "keys";

/// What follows the namespace in a trust policy path: `<ns>/trust/policy`.
pub const TRUST_POLICY_SUFFIX: &str = "trust/policy";

const PUBLISHER_ID_PREFIX: &str = "np-";
const PUBLISHER_ID_HEX_LEN: usize = 32;

// ---------------------------------------------------------------------------
// PublisherId
// ---------------------------------------------------------------------------

/// A self-certifying publisher id: `"np-"` + 32 lowercase hex characters, which
/// are the first 16 bytes of `sha256(public_key)` — byte-identical to noetl/cli
/// `src/bundle/sign.rs` `publisher_id_for` / `is_publisher_id`.
///
/// Serialized as its text, validated on deserialize. Uppercase hex is refused
/// (the CLI refuses it too), so one key has one id spelling.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PublisherId(String);

impl PublisherId {
    /// Parse `np-<32 lowercase hex>`.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let ok = s.strip_prefix(PUBLISHER_ID_PREFIX).is_some_and(|h| {
            h.len() == PUBLISHER_ID_HEX_LEN
                && h.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !ok {
            return Err(IdError::InvalidRef {
                input: s.chars().take(96).collect(),
                reason: "a publisher id is 'np-' followed by 32 lowercase hex characters".into(),
            });
        }
        Ok(PublisherId(s.to_string()))
    }

    /// `"np-" + hex(sha256(public_key))[..32]`. Computing an id is identity, not
    /// verification: it says which key a signature *claims*, never that it holds.
    pub fn from_public_key(public_key: &[u8]) -> Self {
        let h = hex::encode(Sha256::digest(public_key));
        PublisherId(format!(
            "{PUBLISHER_ID_PREFIX}{}",
            &h[..PUBLISHER_ID_HEX_LEN]
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PublisherId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PublisherId {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for PublisherId {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<PublisherId> for String {
    fn from(p: PublisherId) -> Self {
        p.0
    }
}

/// Whether `s` is standard-alphabet, padded base64 (RFC 4648 §4): non-empty,
/// length a multiple of 4, `[A-Za-z0-9+/]` with at most two trailing `=`.
///
/// A **syntax** check only. catalog-model links no base64 crate, so key and
/// signature bytes are never decoded here; PR 18 decodes and verifies them.
pub fn is_base64(s: &str) -> bool {
    let body = s.trim_end_matches('=');
    !s.is_empty()
        && s.len().is_multiple_of(4)
        && s.len() - body.len() <= 2
        && body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
}

// ---------------------------------------------------------------------------
// SignatureRef
// ---------------------------------------------------------------------------

/// A signature over a bundle manifest, as recorded — **never verified here**.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignatureRef {
    pub publisher: PublisherId,
    /// The FIPS 204 context, e.g. [`BUNDLE_SIGNATURE_CONTEXT`].
    pub context: String,
    /// The manifest digest the signature covers.
    pub over: Digest,
    pub sig_b64: String,
}

impl SignatureRef {
    /// `context` is non-empty without control characters; `sig_b64` is base64.
    pub fn validate(&self) -> Result<(), ModelError> {
        if self.context.is_empty() || self.context.chars().any(char::is_control) {
            return invalid("signature.context", "must be non-empty text");
        }
        if !is_base64(&self.sig_b64) {
            return invalid("signature.sig_b64", "is not padded standard base64");
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// PublisherKey
// ---------------------------------------------------------------------------

/// Whether a publisher key may still be trusted. Revocation does not exist in the
/// CLI today; it is modelled so PR 20 can persist it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase", deny_unknown_fields)]
pub enum KeyStatus {
    Active,
    /// `at` is epoch micros; `reason` is non-empty.
    Revoked {
        at: i64,
        reason: String,
    },
}

/// A publisher's public key (§2.8): resource type `publisher_key`, path
/// `<ns>/keys/<id>` (PR 5's convention; PR 20 owns persistence and may finalize
/// it). The catalog stores only public keys.
///
/// `public_key_b64` is kept as an **opaque, syntax-checked** string: there is no
/// base64 decoder in this crate, so `id` is *not* re-derived from it here. Callers
/// holding the raw bytes use [`PublisherId::from_public_key`]; PR 18 checks
/// `id == from_public_key(decode(public_key_b64))` when it verifies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublisherKey {
    pub path: CatalogPath,
    pub revision: Revision,
    pub id: PublisherId,
    /// e.g. [`ML_DSA_87`].
    pub alg: String,
    pub public_key_b64: String,
    pub status: KeyStatus,
}

const KEY_PREFIX: &str = "sys.trust.key.";
const KEY_IDENTITY: [&str; 2] = ["path", "revision"];

impl PublisherKey {
    /// Path is `<ns>/keys/<id>`; `alg` non-empty; key is base64; a revocation has a
    /// reason and a non-negative time.
    pub fn validate(&self) -> Result<(), ModelError> {
        let name = typed_path_name(&self.path, KEYS_SEGMENT, "publisher id")?;
        if name != self.id.as_str() {
            return invalid(
                "path",
                format!("'{}' must end with the key's id '{}'", self.path, self.id),
            );
        }
        if self.alg.trim().is_empty() || self.alg.chars().any(char::is_control) {
            return invalid("alg", "must be non-empty");
        }
        if !is_base64(&self.public_key_b64) {
            return invalid("public_key_b64", "is not padded standard base64");
        }
        if let KeyStatus::Revoked { at, reason } = &self.status {
            if reason.trim().is_empty() {
                return invalid("status.reason", "a revocation needs a reason");
            }
            if *at < 0 {
                return invalid("status.at", "is negative");
            }
        }
        Ok(())
    }

    fn derived(&self) -> Vec<crate::Attribute> {
        let mut v = vec![
            attr(
                "sys.trust.key.id",
                AttributeValue::Text(self.id.to_string()),
            ),
            attr("sys.trust.key.alg", AttributeValue::Text(self.alg.clone())),
        ];
        match &self.status {
            KeyStatus::Active => v.push(attr(
                "sys.trust.key.status",
                AttributeValue::Text("active".into()),
            )),
            KeyStatus::Revoked { at, .. } => {
                v.push(attr(
                    "sys.trust.key.status",
                    AttributeValue::Text("revoked".into()),
                ));
                v.push(attr(
                    "sys.trust.key.revoked_at",
                    AttributeValue::Timestamp(*at),
                ));
            }
        }
        v
    }

    pub fn to_parts(&self) -> Result<Parts, ModelError> {
        self.validate()?;
        let content = json_body(self, &KEY_IDENTITY)?;
        Ok(Parts {
            entity: new_entity(PUBLISHER_KEY, &self.path, self.revision, content),
            attributes: self.derived(),
            relations: Vec::new(),
            meta: None,
            lifecycle: None,
        })
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, ModelError> {
        let c = check_entity(parts, PUBLISHER_KEY)?;
        refuse_meta_lifecycle(parts, PUBLISHER_KEY)?;
        let k: PublisherKey = from_json_body(
            c.content,
            vec![
                ("path", to_json(&c.path)?),
                ("revision", to_json(&c.revision)?),
            ],
        )?;
        k.validate()?;
        require_canonical(&k, &KEY_IDENTITY, c.content)?;
        check_derived(parts, &[KEY_PREFIX], &k.derived())?;
        Ok(k)
    }
}

// ---------------------------------------------------------------------------
// TrustPolicy
// ---------------------------------------------------------------------------

/// Which publishers a namespace admits. Mirrors the CLI `Policy` (`sign.rs`),
/// except that `DenyAll` carries no reason (the CLI's reason is a load error,
/// which is not catalog data).
///
/// `Trusted` is kept **canonical**: sorted by id and deduplicated, so equal
/// policies have equal content. Build it with [`TrustMode::trusted`];
/// [`TrustPolicy::validate`] refuses a non-canonical list. An empty `Trusted`
/// list is allowed and admits nobody.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", content = "publishers", rename_all = "snake_case")]
pub enum TrustMode {
    Open,
    Trusted(Vec<PublisherId>),
    DenyAll,
}

impl TrustMode {
    /// A canonical (sorted, deduplicated) `Trusted`.
    pub fn trusted(ids: impl IntoIterator<Item = PublisherId>) -> Self {
        let set: BTreeSet<PublisherId> = ids.into_iter().collect();
        TrustMode::Trusted(set.into_iter().collect())
    }

    fn name(&self) -> &'static str {
        match self {
            TrustMode::Open => "open",
            TrustMode::Trusted(_) => "trusted",
            TrustMode::DenyAll => "deny_all",
        }
    }
}

/// A namespace's trust policy (§2.8): resource type `trust_policy`, path
/// `<namespace>/trust/policy` (one per namespace; PR 5's convention, PR 20 may
/// finalize it).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustPolicy {
    pub namespace: String,
    pub revision: Revision,
    pub mode: TrustMode,
}

const POLICY_PREFIX: &str = "sys.trust.policy.";
const POLICY_IDENTITY: [&str; 2] = ["namespace", "revision"];

impl TrustPolicy {
    /// `<namespace>/trust/policy`, refused when `namespace` is not a valid one.
    pub fn path(&self) -> Result<CatalogPath, ModelError> {
        let p = CatalogPath::parse(&format!("{}/{TRUST_POLICY_SUFFIX}", self.namespace))?;
        if p.namespace() != self.namespace {
            return invalid(
                "namespace",
                format!("'{}' is not one namespace", self.namespace),
            );
        }
        Ok(p)
    }

    /// Whether this policy admits `publisher`. Pure: no key is loaded and no
    /// signature checked (PR 18). `Open` admits everyone, `DenyAll` no one.
    pub fn admits(&self, publisher: &PublisherId) -> bool {
        match &self.mode {
            TrustMode::Open => true,
            TrustMode::Trusted(ids) => ids.contains(publisher),
            TrustMode::DenyAll => false,
        }
    }

    pub fn validate(&self) -> Result<(), ModelError> {
        self.path()?;
        if let TrustMode::Trusted(ids) = &self.mode {
            if ids.windows(2).any(|w| w[0] >= w[1]) {
                return invalid(
                    "mode.publishers",
                    "must be sorted and deduplicated (use TrustMode::trusted)",
                );
            }
        }
        Ok(())
    }

    fn derived(&self) -> Vec<crate::Attribute> {
        let mut v = vec![attr(
            "sys.trust.policy.mode",
            AttributeValue::Text(self.mode.name().into()),
        )];
        if let TrustMode::Trusted(ids) = &self.mode {
            v.extend(ids.iter().map(|id| {
                attr(
                    format!("sys.trust.policy.trusted.{id}"),
                    AttributeValue::Flag(true),
                )
            }));
        }
        v
    }

    pub fn to_parts(&self) -> Result<Parts, ModelError> {
        self.validate()?;
        let content = json_body(self, &POLICY_IDENTITY)?;
        Ok(Parts {
            entity: new_entity(TRUST_POLICY, &self.path()?, self.revision, content),
            attributes: self.derived(),
            relations: Vec::new(),
            meta: None,
            lifecycle: None,
        })
    }

    pub fn from_parts(parts: &Parts) -> Result<Self, ModelError> {
        let c = check_entity(parts, TRUST_POLICY)?;
        refuse_meta_lifecycle(parts, TRUST_POLICY)?;
        if c.path.rest() != TRUST_POLICY_SUFFIX {
            return invalid(
                "path",
                format!("'{}' is not '<ns>/{TRUST_POLICY_SUFFIX}'", c.path),
            );
        }
        let p: TrustPolicy = from_json_body(
            c.content,
            vec![
                ("namespace", to_json(&c.path.namespace())?),
                ("revision", to_json(&c.revision)?),
            ],
        )?;
        p.validate()?;
        require_canonical(&p, &POLICY_IDENTITY, c.content)?;
        check_derived(parts, &[POLICY_PREFIX], &p.derived())?;
        Ok(p)
    }
}

/// Keys and policies carry no `VersionMeta` or lifecycle in PR 5; parts that do
/// would lose them silently on the way through the facade.
fn refuse_meta_lifecycle(parts: &Parts, rt: &str) -> Result<(), ModelError> {
    if parts.meta.is_some() {
        return invalid("meta", format!("a {rt} carries no version meta"));
    }
    if parts.lifecycle.is_some() {
        return invalid(
            "lifecycle",
            format!("a {rt} carries no lifecycle (see KeyStatus)"),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publisher_id_matches_the_cli_derivation() {
        // Independently: sha256("abc") = ba7816bf8f01cfea414140de5dae2223b00361a3…
        let id = PublisherId::from_public_key(b"abc");
        assert_eq!(id.as_str(), "np-ba7816bf8f01cfea414140de5dae2223");
        assert_eq!(PublisherId::parse(id.as_str()).unwrap(), id);
    }

    #[test]
    fn base64_syntax() {
        for ok in ["QQ==", "QUI=", "QUJD", "a+/9"] {
            assert!(is_base64(ok), "{ok}");
        }
        for bad in ["", "Q", "QQ=", "Q===", "QQ==QQ==", "QU-D", "QU D"] {
            assert!(!is_base64(bad), "{bad}");
        }
    }
}
