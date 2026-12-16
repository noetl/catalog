//! `signature.json` verification, byte-compatible with noetl/cli
//! `src/bundle/sign.rs` (`verify`).
//!
//! The envelope is `{alg, publisher, public_key, signature}` (deny unknown fields),
//! and must be **byte-canonical**: `serde_json::to_vec` of the parsed envelope plus
//! `\n`, exactly what `PublisherKey::sign_manifest` writes. The signature is pure
//! ML-DSA-87 (FIPS 204) with context [`CONTEXT`] over the **exact raw**
//! `manifest.json` bytes — never a re-serialization. The publisher id is
//! self-certifying: [`PublisherId::from_public_key`] of the embedded key must equal
//! the envelope's `publisher`.
//!
//! Verification establishes only *which key signed*; whether that key may publish
//! into a namespace is the trust policy's question (`super::trust`).

use base64::Engine as _;
use catalog_model::typed::{PublisherId, BUNDLE_SIGNATURE_CONTEXT, ML_DSA_87};
use ml_dsa::{EncodedSignature, EncodedVerifyingKey, MlDsa87, Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

use super::BundleError;

/// The FIPS 204 context noetl/cli signs bundles with (`sign.rs` `CONTEXT`).
pub const CONTEXT: &[u8] = BUNDLE_SIGNATURE_CONTEXT.as_bytes();
/// An encoded ML-DSA-87 verifying key (FIPS 204 Table 2).
pub const PUBLIC_KEY_LEN: usize = 2592;
/// An encoded ML-DSA-87 signature (FIPS 204 Table 2).
pub const SIGNATURE_LEN: usize = 4627;

/// Standard, padded base64, as the CLI encodes (`general_purpose::STANDARD`).
const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

/// noetl/cli `BundleSignature`; field order is its serialized order.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    alg: String,
    publisher: String,
    public_key: String,
    signature: String,
}

/// A signature that verified over the manifest.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedSignature {
    /// The self-certifying publisher id of the signing key.
    pub publisher: PublisherId,
    /// The decoded ML-DSA-87 verifying key.
    pub public_key: Vec<u8>,
    /// The signature as carried (standard base64), for the bundle's `SignatureRef`.
    pub signature_b64: String,
}

impl std::fmt::Debug for VerifiedSignature {
    /// The publisher only: key and signature bytes are never rendered.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedSignature")
            .field("publisher", &self.publisher)
            .finish_non_exhaustive()
    }
}

/// Strict standard base64: decodes, and re-encodes to the same text (so one byte
/// string has one accepted spelling).
pub(crate) fn decode_b64(text: &str) -> Option<Vec<u8>> {
    let bytes = B64.decode(text).ok()?;
    (B64.encode(&bytes) == text).then_some(bytes)
}

/// Verify the `signature.json` member against the exact manifest bytes.
///
/// Every failure is [`BundleError::BadSignature`] with a fixed reason: a present
/// signature that is malformed or does not verify always refuses the bundle, under
/// every trust mode.
pub(crate) fn verify(member: &[u8], manifest: &[u8]) -> Result<VerifiedSignature, BundleError> {
    let bad = BundleError::BadSignature;
    let env: Envelope = serde_json::from_slice(member)
        .map_err(|_| bad("signature.json is not a signature envelope"))?;
    let mut canonical =
        serde_json::to_vec(&env).map_err(|_| bad("signature.json is not a signature envelope"))?;
    canonical.push(b'\n');
    if canonical != member {
        return Err(bad("signature.json is not in canonical form"));
    }
    if env.alg != ML_DSA_87 {
        return Err(bad("unsupported signature algorithm"));
    }
    let public_key =
        decode_b64(&env.public_key).ok_or(bad("the public key is not canonical base64"))?;
    if public_key.len() != PUBLIC_KEY_LEN {
        return Err(bad("the public key has the wrong length"));
    }
    let claimed = PublisherId::parse(&env.publisher).map_err(|_| bad("malformed publisher id"))?;
    if PublisherId::from_public_key(&public_key) != claimed {
        return Err(bad("the publisher id does not match the public key"));
    }
    let sig = decode_b64(&env.signature).ok_or(bad("the signature is not canonical base64"))?;
    if sig.len() != SIGNATURE_LEN {
        return Err(bad("the signature has the wrong length"));
    }
    let pk_arr = EncodedVerifyingKey::<MlDsa87>::try_from(public_key.as_slice())
        .map_err(|_| bad("the public key has the wrong length"))?;
    let sig_arr = EncodedSignature::<MlDsa87>::try_from(sig.as_slice())
        .map_err(|_| bad("the signature has the wrong length"))?;
    let sig = Signature::<MlDsa87>::decode(&sig_arr).ok_or(bad("the signature does not decode"))?;
    let vk = VerifyingKey::<MlDsa87>::decode(&pk_arr);
    if !vk.verify_with_context(manifest, CONTEXT, &sig) {
        return Err(bad("the signature does not verify over the manifest"));
    }
    Ok(VerifiedSignature {
        publisher: claimed,
        public_key,
        signature_b64: env.signature,
    })
}
