//! **The PR 20a secret-material scan** (design/unified-catalog.md §6; roadmap PR 20a):
//! what the v2 write routes refuse with `400 inline_secret` before anything is
//! written.
//!
//! Applied to the decoded content of a publish / import, a lifecycle `reason`, the
//! `X-NoETL-Actor` header value and a string-form lineage `execution_id`. Shape
//! rules only — **no entropy scoring** (it false-positives on digests and public
//! keys, and is unstable) — and **fail closed**: a false positive is a refusal.
//!
//! # Detectors ([`SecretKind`])
//!
//! * [`SecretKind::InlineCredential`] — the PR 19 predicate
//!   [`crate::v2::is_credential_bearing`]: everything
//!   [`catalog_model::refuse_inline_credentials`] refuses (PEM / private-key markers,
//!   signed-URL markers, userinfo in a URI authority or `user:pw@`, credential
//!   query / `key=value` keys, a JWT), each over three rounds of percent-decoding,
//!   plus `://` with an `@` in the authority.
//! * [`SecretKind::TokenPrefix`] — a known credential token prefix at a token
//!   boundary (any non-token character, or a `-`) followed by enough token characters: GitHub `ghp_` `gho_` `ghu_`
//!   `ghs_` `ghr_` `github_pat_`, GitLab `glpat-`, Slack `xoxa-` `xoxb-` `xoxp-`
//!   `xoxr-` `xoxs-`, AWS access key ids `AKIA` / `ASIA`, Stripe `sk_live_` /
//!   `rk_live_`.
//! * [`SecretKind::CredentialNamedKey`] — a mapping key that names a credential
//!   ([`is_credential_named_key`]: `password`, `secret`, `token`, `api_key`,
//!   `apikey`, `private_key`, `client_secret`, `access_key`, `secret_key`,
//!   `aws_secret_access_key`, or any key ending in `token`, `secret`, `password`,
//!   `passwd`, `signature` — catalog-model's suffix list; `-` folded to `_`, ASCII
//!   case-insensitive) holding a **literal**: a non-empty string that is neither a
//!   whole template (`{{ … }}`, `${ … }`) nor a secret reference
//!   (`provider://path[#version]`, [`catalog_model::SecretRef`]), or a number.
//!   Booleans and `null` are not literals. A credential-named key holding a **list
//!   or map** is refused when any scalar anywhere beneath it is such a literal
//!   (`password: [hunter2]`, `api_key: {v: abc}`). The raw-text pass applies the
//!   same rule **per line** ([`scan_text`]): an optional comment marker (`#`,
//!   `//`), a credential-named key, `:` or `=` and a literal, so a commented-out
//!   `# password: hunter2` or a `db_password=abc` line is refused too
//!   (`# password: {{ keychain.x }}` is not).
//! * [`SecretKind::LongBase64`] — a scalar, or any whitespace-separated piece of
//!   one, of at least [`LONG_BASE64_MIN`] characters, all of `[A-Za-z0-9+/=]`: a
//!   bare key body without its PEM armour.
//!
//! # Where
//!
//! Content is parsed exactly as a publish parses it
//! ([`catalog_model::ids::canonical_value`], one YAML/JSON document); **every
//! mapping key and every scalar value** at any depth is checked. **The raw text is
//! always scanned too** ([`scan_text`]: the whole text, each line and each
//! whitespace-separated token, with the string detectors), parsed or not: the raw
//! text is what is stored and served, and a YAML comment (`# ghp_…`, a PEM block)
//! is dropped by the parser. Fail closed: the whole-text pass may refuse content
//! whose parsed values are each harmless (for example a `://` authority on one
//! line and an `@` on a later one before any `/`).
//!
//! # What it never does
//!
//! [`SecretKind`] is fieldless: no finding carries, logs or echoes any part of the
//! input.

use catalog_model::ids::canonical_value;
use serde_json::Value;

use crate::v2::is_credential_bearing;

/// A scalar of at least this many base64-alphabet characters is refused.
pub const LONG_BASE64_MIN: usize = 256;

/// Which detector refused. Carries no input, by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretKind {
    InlineCredential,
    TokenPrefix,
    CredentialNamedKey,
    LongBase64,
}

/// `(prefix, minimum token characters after it, extra allowed characters)`.
const TOKEN_PREFIXES: [(&str, usize, &str); 15] = [
    ("ghp_", 20, ""),
    ("gho_", 20, ""),
    ("ghu_", 20, ""),
    ("ghs_", 20, ""),
    ("ghr_", 20, ""),
    ("github_pat_", 20, "_"),
    ("glpat-", 20, "_-"),
    ("xoxa-", 10, "-"),
    ("xoxb-", 10, "-"),
    ("xoxp-", 10, "-"),
    ("xoxr-", 10, "-"),
    ("xoxs-", 10, "-"),
    ("sk_live_", 16, ""),
    ("rk_live_", 16, ""),
    // AWS access key ids: `AKIA`/`ASIA` + 16 upper-case alphanumerics.
    ("AKIA", 16, ""),
];

/// Exact credential key names (after `-` → `_` folding and ASCII lowercasing),
/// in addition to the [`catalog_model::pointer::CREDENTIAL_KEY_SUFFIXES`] rule.
const CREDENTIAL_NAMED_KEYS: [&str; 10] = [
    "password",
    "secret",
    "token",
    "api_key",
    "apikey",
    "private_key",
    "client_secret",
    "access_key",
    "secret_key",
    "aws_secret_access_key",
];

/// Whether a mapping key names a credential (module docs).
pub fn is_credential_named_key(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase().replace('-', "_");
    if k.is_empty() {
        return false;
    }
    CREDENTIAL_NAMED_KEYS.contains(&k.as_str())
        || catalog_model::pointer::CREDENTIAL_KEY_SUFFIXES
            .iter()
            .any(|s| k.ends_with(s))
}

/// Whether `v` is a whole template expression (`{{ … }}` or `${ … }`).
fn is_template(v: &str) -> bool {
    let t = v.trim();
    (t.starts_with("{{") && t.ends_with("}}") && t.len() >= 4)
        || (t.starts_with("${") && t.ends_with('}') && t.len() >= 3)
}

/// Whether `v` is a reference to a secret rather than the secret.
fn is_secret_reference(v: &str) -> bool {
    catalog_model::SecretRef::parse(v.trim()).is_ok()
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// A known token prefix at a token boundary, followed by enough token characters.
/// A `-` inside a token is a boundary too (`1.0.0-AKIA…`, `prefix-ghp_…`).
fn has_token_prefix(s: &str) -> bool {
    let toks = s.split(|c: char| !is_token_char(c));
    let starts = toks.flat_map(|tok| {
        std::iter::once(tok).chain(tok.match_indices('-').map(move |(i, _)| &tok[i + 1..]))
    });
    for tok in starts {
        for (prefix, min, extra) in TOKEN_PREFIXES {
            let Some(rest) = tok.strip_prefix(prefix) else {
                continue;
            };
            let body = rest
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || extra.contains(*c))
                .count();
            if body >= min {
                return true;
            }
        }
        // `ASIA` (temporary AWS credentials) shares `AKIA`'s shape.
        if let Some(rest) = tok.strip_prefix("ASIA") {
            let body = rest
                .chars()
                .take_while(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                .count();
            if body >= 16 {
                return true;
            }
        }
    }
    false
}

/// A run of at least [`LONG_BASE64_MIN`] base64-alphabet characters as the whole of
/// `s` (no whitespace).
fn is_long_base64(s: &str) -> bool {
    s.len() >= LONG_BASE64_MIN
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// The string detectors, on one string (a scalar, a key, a header value, a token).
/// The long-base64 rule applies to the whole string **and** to each of its
/// whitespace-separated pieces, so a key body followed by other text inside one
/// scalar is caught too.
pub fn scan_str(s: &str) -> Result<(), SecretKind> {
    if is_credential_bearing(s) {
        return Err(SecretKind::InlineCredential);
    }
    if has_token_prefix(s) {
        return Err(SecretKind::TokenPrefix);
    }
    if is_long_base64(s) || s.split_whitespace().any(is_long_base64) {
        return Err(SecretKind::LongBase64);
    }
    Ok(())
}

/// Free text (a lifecycle reason, the actor header) and the raw text of content:
/// the whole string, each line and each whitespace-separated token with the string
/// detectors, plus **each line as a credential assignment**
/// ([`is_credential_assignment`]: `# password: hunter2`, `db_password=abc`).
pub fn scan_text(text: &str) -> Result<(), SecretKind> {
    scan_str(text)?;
    for line in text.lines() {
        scan_str(line)?;
        if is_credential_assignment(line) {
            return Err(SecretKind::CredentialNamedKey);
        }
    }
    for tok in text.split_whitespace() {
        scan_str(tok)?;
    }
    Ok(())
}

/// Whether one line of raw text assigns a literal to a credential-named key: an
/// optional comment marker (`#`, `//`) and list dash, a credential-named key
/// ([`is_credential_named_key`], optionally quoted), then `=` or `:` and a
/// **literal** — the same rule as the structured pass ([`holds_literal`]): empty,
/// `null`, booleans, a whole template, a secret reference and a block-scalar
/// indicator (`|`, `>`) are not literals. A bare `key:value` with no whitespace
/// after the `:` (the `token:release` actor shape) is not an assignment unless the
/// line is a comment.
fn is_credential_assignment(line: &str) -> bool {
    let mut rest = line.trim_start();
    let mut commented = false;
    while let Some(r) = rest.strip_prefix('#').or_else(|| rest.strip_prefix("//")) {
        commented = true;
        rest = r.trim_start();
    }
    if let Some(r) = rest.strip_prefix("- ") {
        rest = r.trim_start();
    }
    let quote = rest.chars().next().filter(|c| *c == '"' || *c == '\'');
    if let Some(q) = quote {
        rest = &rest[q.len_utf8()..];
    }
    let key_len = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
        .unwrap_or(rest.len());
    let key = &rest[..key_len];
    rest = &rest[key_len..];
    if let Some(q) = quote {
        let Some(r) = rest.strip_prefix(q) else {
            return false;
        };
        rest = r;
    }
    if !is_credential_named_key(key) {
        return false;
    }
    let rest = rest.trim_start();
    let value = if let Some(v) = rest.strip_prefix('=') {
        v
    } else if let Some(v) = rest.strip_prefix(':') {
        if !commented && !v.is_empty() && !v.starts_with(char::is_whitespace) {
            return false;
        }
        v
    } else {
        return false;
    };
    // A trailing comment and a trailing JSON comma are not part of the value.
    let value = value.find(" #").map_or(value, |i| &value[..i]);
    let value = value.trim();
    let value = value.strip_suffix(',').unwrap_or(value).trim_end();
    if value.is_empty() || value.starts_with('|') || value.starts_with('>') {
        return false;
    }
    let unquoted = ['"', '\'']
        .iter()
        .find_map(|q| value.strip_prefix(*q).and_then(|v| v.strip_suffix(*q)))
        .unwrap_or(value)
        .trim();
    if unquoted.is_empty() || is_template(unquoted) || is_secret_reference(unquoted) {
        return false;
    }
    // A flow collection, `null` or a boolean: the structured rule; anything that
    // does not parse is a literal (fail closed).
    match canonical_value(value) {
        Ok(v) => holds_literal(&v),
        Err(_) => true,
    }
}

/// Published content (module docs, "Where"): the parsed document's keys and
/// scalars when it parses, **and always the raw text** ([`scan_text`]): the raw
/// text is what is stored and served, and the parser drops what a secret may hide
/// in (YAML comments).
pub fn scan_content(content: &str) -> Result<(), SecretKind> {
    if let Ok(v) = canonical_value(content) {
        walk(&v)?;
    }
    scan_text(content)
}

fn walk(v: &Value) -> Result<(), SecretKind> {
    match v {
        Value::String(s) => scan_str(s),
        Value::Array(items) => items.iter().try_for_each(walk),
        Value::Object(map) => {
            for (k, val) in map {
                scan_str(k)?;
                if is_credential_named_key(k) && holds_literal(val) {
                    return Err(SecretKind::CredentialNamedKey);
                }
                walk(val)?;
            }
            Ok(())
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => Ok(()),
    }
}

/// Whether the value of a credential-named key is, or holds, a literal secret: a
/// literal scalar, or a list / map with a literal scalar anywhere beneath it.
fn holds_literal(v: &Value) -> bool {
    match v {
        Value::String(s) => {
            let t = s.trim();
            !t.is_empty() && !is_template(t) && !is_secret_reference(t)
        }
        Value::Number(_) => true,
        Value::Array(items) => items.iter().any(holds_literal),
        Value::Object(map) => map.values().any(holds_literal),
        Value::Null | Value::Bool(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GH: &str = "ghp_0123456789abcdefghijABCDEFGHIJ0123";

    #[test]
    fn each_detector_fires() {
        use SecretKind::*;
        let long = "A".repeat(LONG_BASE64_MIN);
        let cases: Vec<(String, SecretKind)> = vec![
            (
                "key: \"-----BEGIN PRIVATE KEY-----\"\n".into(),
                InlineCredential,
            ),
            (
                "url: https://u:hunter2@h.example/x\n".into(),
                InlineCredential,
            ),
            (
                "url: https://h.example/x?X-Amz-Signature=abc\n".into(),
                InlineCredential,
            ),
            (
                "url: https://h.example/x?token=abc\n".into(),
                InlineCredential,
            ),
            (
                "jwt_here: eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz\n".into(),
                InlineCredential,
            ),
            (format!("note: {GH}\n"), TokenPrefix),
            (
                "note: github_pat_11ABCDEFG0123456789_abcdefghijklmnop\n".into(),
                TokenPrefix,
            ),
            ("note: glpat-abcdefghij0123456789\n".into(), TokenPrefix),
            ("note: xoxb-1234567890-abcdef\n".into(), TokenPrefix),
            ("aws: AKIAIOSFODNN7EXAMPLE\n".into(), TokenPrefix),
            ("aws: ASIAIOSFODNN7EXAMPLE\n".into(), TokenPrefix),
            ("note: sk_live_0123456789abcdefABCD\n".into(), TokenPrefix),
            ("password: hunter2\n".into(), CredentialNamedKey),
            ("db:\n  db_password: hunter2\n".into(), CredentialNamedKey),
            ("api-key: abc\n".into(), CredentialNamedKey),
            ("Client_Secret: abc\n".into(), CredentialNamedKey),
            ("pin_token: 1234\n".into(), CredentialNamedKey),
            ("{\"secret\":\"hunter2\"}".into(), CredentialNamedKey),
            (format!("blob: {long}\n"), LongBase64),
            (format!("list:\n  - {long}\n"), LongBase64),
        ];
        for (content, want) in cases {
            assert_eq!(scan_content(&content), Err(want), "{content}");
        }
    }

    #[test]
    fn yaml_comments_are_scanned_raw() {
        // The parser drops comments, but the raw text is what is stored.
        let comment = format!("name: app\n# token {GH}\n");
        assert_eq!(scan_content(&comment), Err(SecretKind::TokenPrefix));
        let trailing = format!("name: app  # {GH}\n");
        assert_eq!(scan_content(&trailing), Err(SecretKind::TokenPrefix));
        let pem = "name: app\n# -----BEGIN RSA PRIVATE KEY-----\n# MIIEow\n";
        assert_eq!(scan_content(pem), Err(SecretKind::InlineCredential));
        assert_eq!(scan_content("name: app\n# just a note\n"), Ok(()));
    }

    #[test]
    fn credential_assignments_in_raw_lines_are_refused() {
        for bad in [
            "name: app\n# password: hunter2\n",
            "name: app\n#password:hunter2\n",
            "name: app\n  ## db-password = \"hunter2\"  # old\n",
            "name: app\n// api_key: abc\n",
            "name: app\n# - client_secret: 1234\n",
            "name: app\n# \"token\": \"abc\",\n",
            "name: app\n# secret: [hunter2]\n",
        ] {
            assert_eq!(
                scan_content(bad),
                Err(SecretKind::CredentialNamedKey),
                "{bad}"
            );
        }
        // (`key=value` with a credential query key is the PR 19 predicate's already.)
        assert!(scan_text("db_password=hunter2").is_err());
        assert_eq!(
            scan_text("# db_passwd = hunter2"),
            Err(SecretKind::CredentialNamedKey)
        );
        assert_eq!(
            scan_text("rotated\npassword: hunter2"),
            Err(SecretKind::CredentialNamedKey)
        );
        for ok in [
            "name: app\n# password: {{ keychain.x }}\n",
            "name: app\n# password: \"${ env.PW }\"\n",
            "name: app\n# client_secret: vault://kv/app#v3\n",
            "name: app\n# password:\n# password: \"\"\n# password: null\n",
            "name: app\n# use_token: true\n# password: []\n",
            "name: app\n# secret: |\n",
            "name: app\n# the password: is in the keychain\n",
            "name: app\n# max_tokens: 100\n",
        ] {
            assert_eq!(scan_content(ok), Ok(()), "{ok}");
        }
        // The `token:release` actor shape is not an assignment.
        assert_eq!(scan_text("token:release"), Ok(()));
    }

    #[test]
    fn labels_are_scanned_with_a_dash_as_a_token_boundary() {
        for bad in [
            "1.0.0-AKIAIOSFODNN7EXAMPLE",
            "1.0.0+build-ASIAIOSFODNN7EXAMPLE",
            "application/x-ghp_0123456789abcdefghijABCDEFGHIJ0123",
        ] {
            assert_eq!(scan_str(bad), Err(SecretKind::TokenPrefix), "{bad}");
        }
        for ok in [
            "1.0.0-rc.1",
            "1.2.3+build.5",
            "application/vnd.noetl.playbook+yaml",
        ] {
            assert_eq!(scan_str(ok), Ok(()), "{ok}");
        }
    }

    #[test]
    fn credential_named_keys_holding_lists_or_maps() {
        for bad in [
            "password: [hunter2]\n",
            "password:\n  - hunter2\n",
            "api_key: {v: abc}\n",
            "secret:\n  nested:\n    deeper: [1234]\n",
            "token: [\"{{ ok }}\", hunter2]\n",
        ] {
            assert_eq!(
                scan_content(bad),
                Err(SecretKind::CredentialNamedKey),
                "{bad}"
            );
        }
        for ok in [
            "password: []\n",
            "password: {}\n",
            "password: [\"{{ secret.a }}\", vault://kv/app#v1]\n",
            "api_key: {from: \"${ env.KEY }\", enabled: true, x: null}\n",
        ] {
            assert_eq!(scan_content(ok), Ok(()), "{ok}");
        }
    }

    #[test]
    fn a_long_base64_piece_inside_a_scalar_is_caught() {
        let long = "Q".repeat(LONG_BASE64_MIN + 44);
        let content = format!("note: \"{long} and some other text\"\n");
        assert_eq!(scan_content(&content), Err(SecretKind::LongBase64));
        assert_eq!(
            scan_str(&format!("prefix {long} suffix")),
            Err(SecretKind::LongBase64)
        );
    }

    #[test]
    fn keys_are_scanned_too() {
        assert_eq!(
            scan_content("\"https://u:p@h.example/\": 1\n"),
            Err(SecretKind::InlineCredential)
        );
        assert_eq!(
            scan_content(&format!("{GH}: 1\n")),
            Err(SecretKind::TokenPrefix)
        );
    }

    #[test]
    fn references_templates_and_ordinary_content_pass() {
        for ok in [
            "name: app\nsteps:\n  - tool: http\n    url: https://h.example/x\n",
            "password: \"{{ secret.pg_password }}\"\n",
            "token: \"${ env.TOKEN }\"\n",
            "client_secret: vault://kv/app#v3\n",
            "password: \"\"\n",
            "password: null\n",
            "use_token: true\n",
            "auth:\n  credential: pg_main\n",
            "digest: sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
            "max_tokens: 100\n",
            "note: \"AKIA is a prefix\"\n",
        ] {
            assert_eq!(scan_content(ok), Ok(()), "{ok}");
        }
        // Just under the base64 threshold, and a long run with whitespace.
        let short = "A".repeat(LONG_BASE64_MIN - 1);
        assert_eq!(scan_content(&format!("b: {short}\n")), Ok(()));
        let spaced = "AAAA ".repeat(LONG_BASE64_MIN);
        assert_eq!(scan_content(&format!("b: \"{spaced}\"\n")), Ok(()));
    }

    #[test]
    fn unparsable_text_is_scanned_raw() {
        // Two documents: not publishable, still scanned.
        let text = format!("a: 1\n---\nb: {GH}\n");
        assert_eq!(scan_content(&text), Err(SecretKind::TokenPrefix));
        assert_eq!(
            scan_content("{ not yaml: [ -----BEGIN RSA PRIVATE KEY-----"),
            Err(SecretKind::InlineCredential)
        );
        assert_eq!(scan_content("{ not yaml: [ fine"), Ok(()));
    }

    #[test]
    fn free_text_is_scanned_whole_by_line_and_by_token() {
        assert_eq!(scan_text("superseded by 1.2.1"), Ok(()));
        assert_eq!(scan_text("token:release"), Ok(()));
        assert_eq!(
            scan_text(&format!("leaked {GH} in logs")),
            Err(SecretKind::TokenPrefix)
        );
        assert_eq!(
            scan_text("see https://u:hunter2@h.example/x"),
            Err(SecretKind::InlineCredential)
        );
        assert_eq!(
            scan_text("first line\n-----BEGIN PRIVATE KEY-----"),
            Err(SecretKind::InlineCredential)
        );
    }

    #[test]
    fn credential_named_keys() {
        for k in [
            "password",
            "PASSWORD",
            "db-password",
            "api_key",
            "apikey",
            "x_auth_token",
            "url_signature",
            "aws_secret_access_key",
            "passwd",
        ] {
            assert!(is_credential_named_key(k), "{k}");
        }
        for k in [
            "credential",
            "auth",
            "name",
            "token_ttl",
            "tokens",
            "keychain",
            "",
        ] {
            assert!(!is_credential_named_key(k), "{k}");
        }
    }
}
