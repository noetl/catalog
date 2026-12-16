//! `CATALOG_TRUST_CONFIG`: loading the PR 5 trust types from a file, and enforcing
//! them on a bundle (roadmap PR 18, design §2.8, §6).
//!
//! # The file
//!
//! `CATALOG_TRUST_CONFIG` names a UTF-8 JSON file of at most
//! [`MAX_TRUST_CONFIG_BYTES`]:
//!
//! ```json
//! {
//!   "publisher_keys": [
//!     {"path": "demo/keys/np-…", "revision": 1, "id": "np-…", "alg": "ML-DSA-87",
//!      "public_key_b64": "…", "status": {"status": "active"}}
//!   ],
//!   "trust_policies": [
//!     {"namespace": "demo", "revision": 1,
//!      "mode": {"mode": "trusted", "publishers": ["np-…"]}}
//!   ]
//! }
//! ```
//!
//! Each entry is the PR 5 serde form of [`PublisherKey`] / [`TrustPolicy`]
//! (`{"mode": "open"}`, `{"mode": "deny_all"}`, a revoked key's status
//! `{"status": "revoked", "at": <micros>, "reason": "…"}`). Both top-level keys are
//! required and no other key is allowed — a noetl/cli private key file (which carries
//! `seed`) is refused, not half-read. Every entry must:
//!
//! * deserialize strictly and re-serialize to exactly the JSON it was read from (no
//!   unknown or extra keys, at any level);
//! * pass its `validate()`;
//! * for a key: carry canonical base64 whose [`PublisherId::from_public_key`] is its
//!   `id`, and, for an `ML-DSA-87` key, exactly an ML-DSA-87 key's length;
//! * be unique: one key per path, one policy per namespace.
//!
//! # Fail closed
//!
//! Unset, empty, missing, unreadable, non-UTF-8, oversize, unparseable, invalid or
//! inconsistent → **every namespace is `DenyAll`**, with a category-only
//! [`TrustUnavailable`] reason. A namespace with no policy is `DenyAll`. The file is
//! read **once** per ingest run ([`TrustConfig::from_env`]) and never re-read per
//! bundle.
//!
//! # Enforcement ([`TrustConfig::precheck`], [`TrustConfig::admit`])
//!
//! * `DenyAll` (explicit, no policy, or unavailable) refuses every bundle, **before**
//!   any JSON in it is parsed;
//! * a signer whose id is a configured **revoked** key (in any namespace) is refused
//!   under every mode;
//! * `Trusted(ids)` refuses unsigned bundles and signers not in `ids`, and requires
//!   the signer to have an **active** configured key in the target namespace, with
//!   alg `ML-DSA-87` and exactly the signature's key bytes;
//! * `Open` admits unsigned bundles and valid signatures from unknown publishers. It
//!   is opt-in: it must be configured explicitly.
//!
//! A present signature has already been verified ([`super::sign::verify`]) before
//! [`TrustConfig::admit`] runs; a bad one refuses under every mode.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Read as _;
use std::path::Path;

use catalog_model::typed::{
    KeyStatus, PublisherId, PublisherKey, TrustMode, TrustPolicy, ML_DSA_87,
};
use serde::Deserialize;

use super::sign::{decode_b64, VerifiedSignature, PUBLIC_KEY_LEN};
use super::BundleError;

/// The environment variable naming the trust config file.
pub const TRUST_CONFIG_ENV: &str = "CATALOG_TRUST_CONFIG";
/// The largest trust config file read (1 MiB).
pub const MAX_TRUST_CONFIG_BYTES: u64 = 1024 * 1024;

/// Why the trust configuration is unavailable. Category only: never the path, the
/// file's content or a parser message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustUnavailable {
    /// `CATALOG_TRUST_CONFIG` is unset or empty.
    Unset,
    /// The file does not exist.
    Missing,
    /// The file exists but could not be read (or is not a regular file).
    Unreadable,
    /// Larger than [`MAX_TRUST_CONFIG_BYTES`].
    TooLarge,
    /// Not UTF-8.
    NotUtf8,
    /// Not the config grammar (JSON syntax, an unknown or missing key, a field of the
    /// wrong shape, a non-canonical entry).
    Invalid,
    /// Well-formed, but an entry fails its validation, a key id does not match its
    /// key, or a key path / policy namespace appears twice.
    Inconsistent,
}

impl std::fmt::Display for TrustUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unset => "CATALOG_TRUST_CONFIG is not set",
            Self::Missing => "the trust config file does not exist",
            Self::Unreadable => "the trust config file is unreadable",
            Self::TooLarge => "the trust config file is larger than 1 MiB",
            Self::NotUtf8 => "the trust config file is not UTF-8",
            Self::Invalid => "the trust config file is not valid trust config JSON",
            Self::Inconsistent => "the trust config file is inconsistent",
        })
    }
}

/// The typed grammar: strict, and duplicate fields are refused by the derive.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    publisher_keys: Vec<PublisherKey>,
    trust_policies: Vec<TrustPolicy>,
}

/// The same file as JSON values, for the re-serialization equality check.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigValues {
    publisher_keys: Vec<serde_json::Value>,
    trust_policies: Vec<serde_json::Value>,
}

struct ConfiguredKey {
    namespace: String,
    key: PublisherKey,
    bytes: Vec<u8>,
}

struct Loaded {
    keys: Vec<ConfiguredKey>,
    policies: BTreeMap<String, TrustMode>,
}

/// The trust configuration of one ingest run: loaded, or unavailable (→ `DenyAll`).
pub struct TrustConfig {
    state: Result<Loaded, TrustUnavailable>,
}

impl std::fmt::Debug for TrustConfig {
    /// Counts and the unavailability reason only.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.state {
            Ok(l) => f
                .debug_struct("TrustConfig")
                .field("keys", &l.keys.len())
                .field("policies", &l.policies.len())
                .finish(),
            Err(r) => f.debug_tuple("TrustConfig::Unavailable").field(r).finish(),
        }
    }
}

impl TrustConfig {
    /// Read `CATALOG_TRUST_CONFIG` once ([`Self::from_env_value`]).
    pub fn from_env() -> Self {
        Self::from_env_value(std::env::var_os(TRUST_CONFIG_ENV))
    }

    /// The config for a `CATALOG_TRUST_CONFIG` value: unset or empty is
    /// [`TrustUnavailable::Unset`]; otherwise the file it names ([`Self::load`]).
    pub fn from_env_value(value: Option<OsString>) -> Self {
        match value.filter(|v| !v.is_empty()) {
            None => Self::unavailable(TrustUnavailable::Unset),
            Some(p) => Self::load(Path::new(&p)),
        }
    }

    /// Load the config file at `path`; any failure is a [`TrustUnavailable`].
    pub fn load(path: &Path) -> Self {
        Self {
            state: read_capped(path).and_then(|bytes| parse(&bytes)),
        }
    }

    /// Parse config bytes (the file's content) directly.
    pub fn from_json_bytes(bytes: &[u8]) -> Self {
        Self {
            state: parse(bytes),
        }
    }

    /// A config that refuses everything for `reason`.
    pub fn unavailable(reason: TrustUnavailable) -> Self {
        Self { state: Err(reason) }
    }

    /// Why the config is unavailable, if it is.
    pub fn unavailable_reason(&self) -> Option<TrustUnavailable> {
        self.state.as_ref().err().copied()
    }

    /// `(keys, policies)` loaded; `None` when unavailable.
    pub fn counts(&self) -> Option<(usize, usize)> {
        self.state
            .as_ref()
            .ok()
            .map(|l| (l.keys.len(), l.policies.len()))
    }

    /// The configured mode for `namespace`, `None` when unavailable or unset
    /// (both of which mean `DenyAll`).
    pub fn mode_for(&self, namespace: &str) -> Option<&TrustMode> {
        self.state.as_ref().ok()?.policies.get(namespace)
    }

    /// Refuse the bundle when `namespace` is effectively `DenyAll`. Runs after the
    /// archive structure check and **before** any JSON in the bundle is parsed.
    pub(crate) fn precheck(&self, namespace: &str) -> Result<(), BundleError> {
        let loaded = self
            .state
            .as_ref()
            .map_err(|r| BundleError::TrustUnavailable(*r))?;
        match loaded.policies.get(namespace) {
            None | Some(TrustMode::DenyAll) => Err(BundleError::PolicyDenied),
            Some(_) => Ok(()),
        }
    }

    /// Whether the namespace's policy admits a bundle signed by `signer` (already
    /// verified), or unsigned (`None`). See the module docs.
    pub(crate) fn admit(
        &self,
        namespace: &str,
        signer: Option<&VerifiedSignature>,
    ) -> Result<(), BundleError> {
        self.precheck(namespace)?;
        let loaded = self
            .state
            .as_ref()
            .map_err(|r| BundleError::TrustUnavailable(*r))?;
        if let Some(s) = signer {
            let revoked = loaded.keys.iter().any(|k| {
                k.key.id == s.publisher && matches!(k.key.status, KeyStatus::Revoked { .. })
            });
            if revoked {
                return Err(BundleError::RevokedKey);
            }
        }
        match loaded.policies.get(namespace) {
            None | Some(TrustMode::DenyAll) => Err(BundleError::PolicyDenied),
            Some(TrustMode::Open) => Ok(()),
            Some(TrustMode::Trusted(ids)) => {
                let s = signer.ok_or(BundleError::Unsigned)?;
                if !ids.contains(&s.publisher) {
                    return Err(BundleError::Untrusted(
                        "the publisher is not trusted in the target namespace",
                    ));
                }
                let key = loaded
                    .keys
                    .iter()
                    .find(|k| k.namespace == namespace && k.key.id == s.publisher)
                    .ok_or(BundleError::Untrusted(
                        "the publisher has no configured key in the target namespace",
                    ))?;
                if key.key.status != KeyStatus::Active {
                    return Err(BundleError::RevokedKey);
                }
                if key.key.alg != ML_DSA_87 {
                    return Err(BundleError::Untrusted(
                        "the publisher's configured key is not an ML-DSA-87 key",
                    ));
                }
                if key.bytes != s.public_key {
                    return Err(BundleError::Untrusted(
                        "the publisher's configured key is not the signing key",
                    ));
                }
                Ok(())
            }
        }
    }
}

/// Read at most [`MAX_TRUST_CONFIG_BYTES`] (+1 to detect more) of a regular file.
fn read_capped(path: &Path) -> Result<Vec<u8>, TrustUnavailable> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(TrustUnavailable::Missing)
        }
        Err(_) => return Err(TrustUnavailable::Unreadable),
    };
    if !meta.is_file() {
        return Err(TrustUnavailable::Unreadable);
    }
    if meta.len() > MAX_TRUST_CONFIG_BYTES {
        return Err(TrustUnavailable::TooLarge);
    }
    let file = std::fs::File::open(path).map_err(|_| TrustUnavailable::Unreadable)?;
    let mut bytes = Vec::new();
    file.take(MAX_TRUST_CONFIG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| TrustUnavailable::Unreadable)?;
    if bytes.len() as u64 > MAX_TRUST_CONFIG_BYTES {
        return Err(TrustUnavailable::TooLarge);
    }
    Ok(bytes)
}

fn parse(bytes: &[u8]) -> Result<Loaded, TrustUnavailable> {
    if bytes.len() as u64 > MAX_TRUST_CONFIG_BYTES {
        return Err(TrustUnavailable::TooLarge);
    }
    let text = std::str::from_utf8(bytes).map_err(|_| TrustUnavailable::NotUtf8)?;
    let typed: ConfigFile = serde_json::from_str(text).map_err(|_| TrustUnavailable::Invalid)?;
    let values: ConfigValues = serde_json::from_str(text).map_err(|_| TrustUnavailable::Invalid)?;

    // Every entry re-serializes to exactly what was read: no extra key survives
    // anywhere (an adjacently tagged `mode` would otherwise ignore one).
    let same = |typed: serde_json::Result<serde_json::Value>, read: &serde_json::Value| {
        typed.is_ok_and(|v| v == *read)
    };
    let keys_canonical = typed.publisher_keys.len() == values.publisher_keys.len()
        && typed
            .publisher_keys
            .iter()
            .zip(&values.publisher_keys)
            .all(|(k, v)| same(serde_json::to_value(k), v));
    let policies_canonical = typed.trust_policies.len() == values.trust_policies.len()
        && typed
            .trust_policies
            .iter()
            .zip(&values.trust_policies)
            .all(|(p, v)| same(serde_json::to_value(p), v));
    if !keys_canonical || !policies_canonical {
        return Err(TrustUnavailable::Invalid);
    }

    let mut keys = Vec::with_capacity(typed.publisher_keys.len());
    let mut paths = BTreeSet::new();
    for key in typed.publisher_keys {
        key.validate().map_err(|_| TrustUnavailable::Inconsistent)?;
        let bytes = decode_b64(&key.public_key_b64).ok_or(TrustUnavailable::Inconsistent)?;
        if PublisherId::from_public_key(&bytes) != key.id {
            return Err(TrustUnavailable::Inconsistent);
        }
        if key.alg == ML_DSA_87 && bytes.len() != PUBLIC_KEY_LEN {
            return Err(TrustUnavailable::Inconsistent);
        }
        if !paths.insert(key.path.clone()) {
            return Err(TrustUnavailable::Inconsistent);
        }
        keys.push(ConfiguredKey {
            namespace: key.path.namespace().to_string(),
            key,
            bytes,
        });
    }
    let mut policies = BTreeMap::new();
    for policy in typed.trust_policies {
        policy
            .validate()
            .map_err(|_| TrustUnavailable::Inconsistent)?;
        if policies
            .insert(policy.namespace.clone(), policy.mode)
            .is_some()
        {
            return Err(TrustUnavailable::Inconsistent);
        }
    }
    Ok(Loaded { keys, policies })
}
