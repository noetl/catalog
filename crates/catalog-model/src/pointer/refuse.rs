//! Inline-credential refusal (design/unified-catalog.md §2.7, §6 items 3/4).
//!
//! One shape-based check, shared by [`Locator`](super::Locator),
//! [`SecretRef`](super::SecretRef), [`CredentialRef`](super::CredentialRef) and
//! the free-text fields of [`DatasetPointer`](super::DatasetPointer).
//!
//! # Provenance of the rules
//!
//! * **PEM and private-key markers, and the JWT shape**: noetl/ehdb
//!   `crates/ehdb-l0/src/secret_ref.rs` (`MATERIAL_MARKERS` and the JWT test in
//!   `SecretRef::parse`) at noetl/ehdb@6dbd16d. EHDB's rule is about *shape, not
//!   entropy*, and so is this one: no "looks random" heuristic.
//! * **`@` in the URI authority**: noetl/server `orchestrate-core/src/catalog.rs`
//!   `PlaybookRef::parse` (the `Source` arm, "credentials in a source URI are
//!   refused; use a keychain alias") at noetl/server@d946ad25. The server exempts
//!   `noetl://` because `@` marks a version there; under the noetl-locator grammar
//!   the version is on the last path segment, never in the tenant, so this check
//!   has **no** exemption (see [`super::locator`]).
//! * **Signed-URL and credential-bearing query keys** (`token=`, `sig=`,
//!   `X-Amz-Signature`): §2.7. The lists below are a documented conservative
//!   superset: refusing is the safe direction, and each addition names a real
//!   signing or credential scheme (S3 SigV2/SigV4 presign, GCS V4 signing, Azure
//!   SAS, R2 presign (S3 SigV4), OAuth bearer/`access_token`, API keys).
//!
//!   Keys are also matched after folding `-` to `_`, by suffix
//!   ([`CREDENTIAL_KEY_SUFFIXES`]: `…token`, `…secret`, `…password`, `…passwd`,
//!   `…signature`, so GitLab's `private_token`, `api_token`, `sas_token`,
//!   `x-auth-token`, `client-secret` are refused) and by the extra exact names
//!   [`CREDENTIAL_KEYS_EXACT_EXTRA`] (`authorization`, `auth`, `jwt`).
//!
//! # Deliberately left to the PR 20 publish-time scan
//!
//! * **Known token prefixes** in a path segment or query *value* (`ghp_…`,
//!   `github_pat_…`, `glpat-…`, `xox[abpr]-…`, `AKIA…`/`ASIA…`, `sk_live_…`) are
//!   **not** refused here. They are fixed-prefix patterns, not entropy, but the
//!   list churns with every vendor and belongs with the publish-time
//!   secret-material scan (design/unified-catalog.md §2.7 PR 7 notes, PR 20).
//! * **Bare base64 key bodies** without a `-----BEGIN` / `PRIVATE KEY` marker,
//!   including a PEM body split across several fields, are not detected: every
//!   field is checked on its own and this check judges shape, not entropy. The
//!   per-field length caps and character sets limit, but do not prevent, this.
//!
//! Both gaps are pinned by tests, so closing them is a visible change.
//!
//! # What it never does
//!
//! The result is a fieldless [`InlineCredential`]: **it carries no part of the
//! input**, so no error built from it can echo the material it refused.

use std::fmt;

/// Which inline-credential rule a string tripped. Carries no input text, by
/// construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InlineCredential {
    /// `-----BEGIN …`, `-----END …`, `PRIVATE KEY`.
    PemMaterial,
    /// An S3/GCS signing marker (`X-Amz-Signature`, `X-Goog-Credential`, …).
    SignedUrl,
    /// `user@` / `user:pw@` (or `%40`) in a URI authority, or `user:pw@` in a
    /// string without a scheme.
    Userinfo,
    /// A credential-bearing key (`token=`, `sig=`, `password=`, …) in a query
    /// string or a `key=value` path segment.
    CredentialKey,
    /// Three dot-separated base64url segments starting with `eyJ` (a JWT).
    Jwt,
}

impl fmt::Display for InlineCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            InlineCredential::PemMaterial => {
                "inline secret material refused: PEM key or certificate marker"
            }
            InlineCredential::SignedUrl => {
                "inline secret material refused: signed-URL signature or credential parameter"
            }
            InlineCredential::Userinfo => {
                "inline secret material refused: credentials (userinfo) in the URI authority; \
                 reference them with a CredentialRef"
            }
            InlineCredential::CredentialKey => {
                "inline secret material refused: credential-bearing parameter \
                 (token=, sig=, password=, api_key=, …)"
            }
            InlineCredential::Jwt => "inline secret material refused: what looks like a JWT",
        })
    }
}

impl std::error::Error for InlineCredential {}

/// Substrings (compared ASCII-case-insensitively) that mean PEM material.
pub const PEM_MARKERS: &[&str] = &["-----begin", "-----end", "private key"];

/// Substrings (ASCII-case-insensitive) that mean a signed URL. Matched anywhere,
/// not only as query keys, so `s3://b/k;X-Amz-Signature=…` is refused too.
pub const SIGNED_URL_MARKERS: &[&str] = &[
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "x-goog-signature",
    "x-goog-credential",
    "awsaccesskeyid",
];

/// Keys that carry a credential. Refused as a query key **and** as the key of
/// a `key=value` path segment (Hive-style partitions), compared after
/// percent-decoding and ASCII lowercasing.
pub const CREDENTIAL_KEYS: &[&str] = &[
    // §2.7 named keys.
    "token",
    "sig",
    // OAuth / bearer tokens.
    "access_token",
    "id_token",
    "refresh_token",
    "auth_token",
    "session_token",
    "bearer",
    // Signatures (S3 SigV2 `Signature`, generic).
    "signature",
    // API keys.
    "api_key",
    "apikey",
    "api-key",
    "x-api-key",
    // Passwords and secrets.
    "password",
    "passwd",
    "pwd",
    "secret",
    "client_secret",
    "secret_key",
    "access_key",
    "aws_secret_access_key",
    "private_key",
    "credential",
    "credentials",
];

/// Suffixes that mark a credential-bearing key (compared after `-` → `_`
/// folding): `private_token` (GitLab), `api_token`, `sas_token`, `oauth_token`,
/// `x_auth_token`, `accesstoken`, `client_secret`, `db_password`, `url_signature`, …
/// Matching by suffix, not only by exact name, is the conservative direction:
/// refusing a partition named `…token=` is cheap, accepting a real token is not.
pub const CREDENTIAL_KEY_SUFFIXES: &[&str] =
    &["token", "secret", "password", "passwd", "signature"];

/// Keys (after `-` → `_` folding) refused by exact name in addition to
/// [`CREDENTIAL_KEYS`]: HTTP `Authorization` and generic `auth`/`jwt` parameters.
pub const CREDENTIAL_KEYS_EXACT_EXTRA: &[&str] = &["authorization", "auth", "jwt"];

/// Keys refused **only in a query string**: they mark a signed or keyed URL, but
/// are plausible partition names in a path. `sv` is the Azure SAS version
/// (`sv=…&sig=…`); `key` is the Google API key parameter.
pub const QUERY_ONLY_CREDENTIAL_KEYS: &[&str] = &["sv", "key"];

/// Query-key prefixes refused wholesale (every SigV4 / GCS V4 signing parameter).
pub const SIGNED_QUERY_KEY_PREFIXES: &[&str] = &["x-amz-", "x-goog-"];

/// How many rounds of percent-decoding are inspected (`%2574oken` → `%74oken` →
/// `token`). [`super::Locator`] also refuses an encoded `%` outright.
const DECODE_ROUNDS: usize = 3;

/// Refuse a string that carries credential material inline: PEM markers,
/// signed-URL markers, userinfo in a URI authority, credential-bearing
/// `key=value` pairs, or a JWT. Each rule is applied to the raw string and to
/// each round of its percent-decoding, so `%40`, `%74oken=` or
/// `X%2DAmz%2DSignature` are refused like their plain spellings.
///
/// This is a **shape** check, applied to strings that should hold a *reference*
/// (a locator, a `SecretRef`, a version id). It does not judge entropy.
///
/// The rules are tried in a fixed precedence (PEM, signed URL, userinfo,
/// credential key, JWT), each over **every** view, so the reported rule does
/// not depend on which view tripped it first (`X%2DAmz%2DSignature` is a signed
/// URL, although its raw key also ends in `signature`).
pub fn refuse_inline_credentials(s: &str) -> Result<(), InlineCredential> {
    let views = decoded_views(s);
    let lowers: Vec<String> = views.iter().map(|v| v.to_ascii_lowercase()).collect();
    if lowers
        .iter()
        .any(|l| PEM_MARKERS.iter().any(|m| l.contains(m)))
    {
        return Err(InlineCredential::PemMaterial);
    }
    if lowers
        .iter()
        .any(|l| SIGNED_URL_MARKERS.iter().any(|m| l.contains(m)))
    {
        return Err(InlineCredential::SignedUrl);
    }
    if lowers.iter().any(|l| has_userinfo(l)) {
        return Err(InlineCredential::Userinfo);
    }
    if lowers.iter().any(|l| has_credential_key(l)) {
        return Err(InlineCredential::CredentialKey);
    }
    if views.iter().any(|v| has_jwt(v)) {
        return Err(InlineCredential::Jwt);
    }
    Ok(())
}

/// `s`, then successive percent-decodings of it until a fixpoint (at most
/// [`DECODE_ROUNDS`] extra views).
fn decoded_views(s: &str) -> Vec<String> {
    let mut views = vec![s.to_string()];
    for _ in 0..DECODE_ROUNDS {
        let next = percent_decode_lossy(views.last().expect("non-empty"));
        if &next == views.last().expect("non-empty") {
            break;
        }
        views.push(next);
    }
    views
}

/// Decode every `%XX` (hex) escape; anything else is copied. Invalid UTF-8 is
/// replaced, which is fine for a marker scan.
pub(crate) fn percent_decode_lossy(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push(h << 4 | l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// `scheme://user@…`: an `@` in the authority (up to the first `/`, `?` or `#`).
/// Without a scheme, EHDB's rule: `user:pw@…` (a `:` before the first `@`, with
/// no `/` in between).
fn has_userinfo(lower: &str) -> bool {
    if let Some(i) = lower.find("://") {
        let after = &lower[i + 3..];
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        return after[..end].contains('@');
    }
    match lower.split_once('@') {
        Some((user, _)) => user.contains(':') && !user.contains('/'),
        None => false,
    }
}

/// Whether a (lowercased) key names a credential: the exact lists, or — after
/// folding `-` to `_` — one of [`CREDENTIAL_KEYS_EXACT_EXTRA`] or a key ending
/// in one of [`CREDENTIAL_KEY_SUFFIXES`].
pub(crate) fn is_credential_key(key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    if CREDENTIAL_KEYS.contains(&key) {
        return true;
    }
    let folded = key.replace('-', "_");
    CREDENTIAL_KEYS.contains(&folded.as_str())
        || CREDENTIAL_KEYS_EXACT_EXTRA.contains(&folded.as_str())
        || CREDENTIAL_KEY_SUFFIXES.iter().any(|s| folded.ends_with(s))
}

fn has_credential_key(lower: &str) -> bool {
    let (path, query) = match lower.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (lower, None),
    };
    if let Some(q) = query {
        // '/' too, so a key=value nested in a value (`?next=/token=…`) is seen.
        for pair in q.split(['&', ';', '?', '/']) {
            let key = pair.split('=').next().unwrap_or("");
            if is_credential_key(key)
                || QUERY_ONLY_CREDENTIAL_KEYS.contains(&key)
                || SIGNED_QUERY_KEY_PREFIXES.iter().any(|p| key.starts_with(p))
            {
                return true;
            }
        }
    }
    path.split(['/', ';', '&'])
        .filter_map(|seg| seg.split_once('='))
        .any(|(k, _)| is_credential_key(k))
}

/// EHDB's JWT shape (three dot-separated base64url segments, each longer than
/// 8), narrowed for locators to tokens starting with `eyJ` (base64 of `{"`), so
/// a dotted object name like `customers.orders_2024.parquet123` is not mistaken
/// for one. [`super::SecretRef`] additionally applies EHDB's unnarrowed rule.
fn has_jwt(s: &str) -> bool {
    s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_'))
        .any(|tok| tok.starts_with("eyJ") && is_jwt_shape(tok))
}

/// EHDB `SecretRef::parse`'s JWT test, verbatim in effect.
pub(crate) fn is_jwt_shape(s: &str) -> bool {
    let segs: Vec<&str> = s.split('.').collect();
    segs.len() == 3
        && segs.iter().all(|p| {
            p.len() > 8
                && p.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

/// The first character class a reference-like string must not contain, as a
/// phrase for an error message (never the character's context).
pub(crate) fn char_violation(s: &str) -> Option<&'static str> {
    for c in s.chars() {
        let what = if c == '\0' {
            "a NUL character"
        } else if c.is_control() {
            "a control character"
        } else if c.is_whitespace() {
            "whitespace"
        } else if c == '\\' {
            "a backslash"
        } else if crate::ids::is_format_char(c) {
            "a Unicode format character"
        } else if !c.is_ascii() {
            "a non-ASCII character (percent-encode it)"
        } else {
            continue;
        };
        return Some(what);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoding_reaches_double_encoded_keys() {
        assert_eq!(percent_decode_lossy("%2574oken"), "%74oken");
        assert_eq!(
            refuse_inline_credentials("https://h.example/p?%2574oken=x"),
            Err(InlineCredential::CredentialKey)
        );
    }

    #[test]
    fn trailing_percent_is_copied() {
        assert_eq!(percent_decode_lossy("a%2"), "a%2");
        assert_eq!(percent_decode_lossy("a%"), "a%");
        assert_eq!(percent_decode_lossy("%41"), "A");
    }

    #[test]
    fn each_rule_fires() {
        use InlineCredential::*;
        for (s, want) in [
            ("-----BEGIN RSA PRIVATE KEY-----", PemMaterial),
            ("s3://b/k?X-Amz-Signature=abc", SignedUrl),
            ("https://u:p@h.example/", Userinfo),
            ("https://u%40h.example/", Userinfo),
            ("u:p@h", Userinfo),
            ("https://h.example/p?access_token=x", CredentialKey),
            ("gs://b/password=x/y", CredentialKey),
            (
                "https://gitlab.com/api/v4/projects?private_token=x",
                CredentialKey,
            ),
            ("https://h.example/p?api_token=x", CredentialKey),
            ("https://h.example/p?x-auth-token=x", CredentialKey),
            ("https://h.example/p?access-token=x", CredentialKey),
            ("https://h.example/p?client-secret=x", CredentialKey),
            ("https://h.example/p?authorization=x", CredentialKey),
            ("gs://b/sas_token=x/y", CredentialKey),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz",
                Jwt,
            ),
        ] {
            assert_eq!(refuse_inline_credentials(s), Err(want), "{s}");
        }
        for ok in [
            "s3://b/k",
            "gs://b/date=2024-01-01/part-0.parquet",
            "customers.orders_2024.parquet123",
            "3/L4kqtJlcpXroDTDmJ+rmSpXd3dIbrHY",
            "noetl://t/p/datasets/x@v1",
        ] {
            assert_eq!(refuse_inline_credentials(ok), Ok(()), "{ok}");
        }
    }
}
