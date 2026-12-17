//! Bearer tokens and scopes (design/unified-catalog.md §6; roadmap PR 21).
//!
//! * [`require_internal_token`] — the internal-token check, mirroring `noetl/server`'s
//!   `/api/internal/*` semantics. Every v1 write calls it, **byte-identical** to before
//!   PR 21.
//! * [`AuthClass`] — the four scopes a bearer can authenticate as, and
//!   [`bearer_class`], which compares the presented bearer against **every**
//!   configured token in constant time, without short-circuiting.
//! * [`ScopedTokens`] — the three scoped tokens (`read-sensitive`, `publish`,
//!   `admin`), normalised once: a scoped token that is blank, equal to the internal
//!   token or equal to another scoped token is **unconfigured** (a warning names the
//!   variable once per process; the value is never logged).
//!
//! There is no implication between scopes: a scope is accepted exactly where the
//! route policy ([`crate::policy::POLICY`]) lists it, and the internal token keeps
//! exactly the capabilities it had before PR 21.

use axum::http::{header, HeaderMap, StatusCode};

use crate::ApiState;

/// Verify the bearer token against the token in state.
///
/// Failure modes, identical to the server's:
///
/// * **503** when the expected token is unconfigured. ⚠ Deliberate: a privileged surface
///   gets **no permissive default**. An unset token must not mean "allow", because that
///   is the shape in which a misconfigured deploy silently opens a write path.
/// * **403** when the `Authorization` header is missing, is not `Bearer`, or the token
///   does not match.
pub fn require_internal_token(
    state: &ApiState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, String)> {
    let Some(expected) = state.token.as_deref() else {
        tracing::warn!("catalog write called but no internal token is configured; 503");
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "catalog write API not configured: {} is unset on the server",
                crate::TOKEN_ENV
            ),
        ));
    };
    let Some(header) = headers.get("authorization") else {
        return Err((
            StatusCode::FORBIDDEN,
            "catalog write API requires an Authorization: Bearer header".into(),
        ));
    };
    let Ok(value) = header.to_str() else {
        return Err((
            StatusCode::FORBIDDEN,
            "Authorization header is not valid UTF-8".into(),
        ));
    };
    let Some(token) = value.strip_prefix("Bearer ") else {
        return Err((
            StatusCode::FORBIDDEN,
            "Authorization header must use the Bearer scheme".into(),
        ));
    };
    if !constant_time_eq(token.trim().as_bytes(), expected.trim().as_bytes()) {
        return Err((StatusCode::FORBIDDEN, "invalid internal API token".into()));
    }
    Ok(())
}

/// The v1 plain-text refusal when the read-sensitive scope is unconfigured.
pub const V1_READ_SENSITIVE_UNCONFIGURED: &str = "catalog sensitive reads not configured: \
     CATALOG_TOKEN_READ_SENSITIVE is unset on the server";

/// The v1 plain-text refusal of a sensitive read without the read-sensitive bearer.
pub const V1_READ_SENSITIVE_FORBIDDEN: &str =
    "this attribute lookup requires the read-sensitive bearer token";

/// **The v1 sensitive-read check** (PR 21): `GET /api/catalog/by-attribute` for a
/// sensitive attribute name ([`crate::policy::is_sensitive_attribute`]). Only the
/// **read-sensitive** bearer is accepted — the internal token is not (no implication
/// between scopes). v1 plain-text, fixed messages: **503** when the scope is
/// unconfigured, **403** for any other header (missing, not `Bearer`, wrong, or
/// another scope's token). Never echoes the header.
///
/// **Namespaces (PR 21b; replaces PR 21's temporary `"*"`-only rule).** `ns` is the
/// request's optional `ns=` parameter, which confines the answer to one namespace:
///
/// * the read-sensitive grant ([`crate::TOKEN_NAMESPACES_ENV`]) is `"*"`: `ns` is
///   optional; when present it must be a canonical namespace
///   ([`crate::namespaces::is_canonical_namespace`]: exact, no trimming, no case
///   folding);
/// * any narrower grant: `ns` is **required** and must be, exactly, a canonical
///   namespace the scope is granted;
/// * no entry: refused.
///
/// Every refusal is the same uniform v1 **403** ([`V1_READ_SENSITIVE_FORBIDDEN`]),
/// whether the bearer, a missing `ns`, a non-canonical `ns` (`muno/x`, a full-width
/// or zero-width spelling, surrounding spaces) or an ungranted one — `MUNO` is
/// canonical but a **different** namespace from `muno`, so under a `["muno"]` grant
/// it is ungranted (and under `"*"` it matches only paths in `MUNO`); it names
/// neither the namespace nor the grant. The handler then answers only paths
/// whose canonical `namespace()` equals `ns`.
pub fn require_read_sensitive(
    state: &ApiState,
    headers: &HeaderMap,
    ns: Option<&str>,
) -> Result<(), (StatusCode, String)> {
    if !state.configured(AuthClass::ReadSensitive) {
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            V1_READ_SENSITIVE_UNCONFIGURED.into(),
        ));
    }
    let is_read_sensitive = bearer_class(state, headers) == Some(AuthClass::ReadSensitive);
    let grants = &state.namespaces;
    let namespace_ok = match ns {
        None => grants.has_every(AuthClass::ReadSensitive),
        Some(ns) => {
            crate::namespaces::is_canonical_namespace(ns)
                && grants.allows(AuthClass::ReadSensitive, ns)
        }
    };
    if !(is_read_sensitive && namespace_ok) {
        return Err((StatusCode::FORBIDDEN, V1_READ_SENSITIVE_FORBIDDEN.into()));
    }
    Ok(())
}

/// ⚠ Length-independent compare, so failure time does not reveal how much of the token
/// matched. The early length check leaks only the length, which the header already does.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// scopes
// ---------------------------------------------------------------------------

/// Who a request authenticated as: the scope of the configured token its bearer
/// matched. The idempotency layer keys entries by it, so one scope's token can never
/// replay another's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AuthClass {
    /// The internal token ([`crate::TOKEN_ENV`]).
    Internal,
    /// [`crate::READ_SENSITIVE_TOKEN_ENV`]: sensitive reads only.
    ReadSensitive,
    /// [`crate::PUBLISH_TOKEN_ENV`]: publish, tags, pointers, non-yank lifecycle.
    Publish,
    /// [`crate::ADMIN_TOKEN_ENV`]: the yank only.
    Admin,
}

impl AuthClass {
    /// Every scope, in a fixed order.
    pub const ALL: [AuthClass; 4] = [
        AuthClass::Internal,
        AuthClass::ReadSensitive,
        AuthClass::Publish,
        AuthClass::Admin,
    ];

    /// The scoped (non-internal) classes, in [`ScopedTokens`] slot order.
    pub const SCOPED: [AuthClass; 3] = [
        AuthClass::ReadSensitive,
        AuthClass::Publish,
        AuthClass::Admin,
    ];

    /// The scope's name: `internal`, `read-sensitive`, `publish`, `admin` (the keys of
    /// [`crate::TOKEN_NAMESPACES_ENV`] for the three scoped classes).
    pub fn label(self) -> &'static str {
        match self {
            AuthClass::Internal => "internal",
            AuthClass::ReadSensitive => "read-sensitive",
            AuthClass::Publish => "publish",
            AuthClass::Admin => "admin",
        }
    }

    /// The default audit actor (§6 `token:<scope>`).
    pub fn default_actor(self) -> &'static str {
        match self {
            AuthClass::Internal => "token:internal",
            AuthClass::ReadSensitive => "token:read-sensitive",
            AuthClass::Publish => "token:publish",
            AuthClass::Admin => "token:admin",
        }
    }

    /// The environment variable carrying the scope's token.
    pub fn env(self) -> &'static str {
        match self {
            AuthClass::Internal => crate::TOKEN_ENV,
            AuthClass::ReadSensitive => crate::READ_SENSITIVE_TOKEN_ENV,
            AuthClass::Publish => crate::PUBLISH_TOKEN_ENV,
            AuthClass::Admin => crate::ADMIN_TOKEN_ENV,
        }
    }

    fn slot(self) -> Option<usize> {
        match self {
            AuthClass::Internal => None,
            AuthClass::ReadSensitive => Some(0),
            AuthClass::Publish => Some(1),
            AuthClass::Admin => Some(2),
        }
    }
}

/// The three scoped tokens: as given (`raw`) and as effective (`effective`, the
/// normalised view every check uses). Recomputed by [`ScopedTokens::normalize`]
/// whenever one of them (or the internal token) changes.
#[derive(Clone, Default)]
pub(crate) struct ScopedTokens {
    raw: [Option<String>; 3],
    effective: [Option<String>; 3],
}

impl std::fmt::Debug for ScopedTokens {
    /// Never prints a token: only which scopes are configured.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let configured: Vec<&str> = AuthClass::SCOPED
            .iter()
            .filter(|c| c.slot().is_some_and(|i| self.effective[i].is_some()))
            .map(|c| c.label())
            .collect();
        f.debug_struct("ScopedTokens")
            .field("configured", &configured)
            .finish()
    }
}

impl ScopedTokens {
    /// Set one scoped token (raw) and renormalise against `internal`. Setting the
    /// internal class is a no-op (the internal token lives in [`ApiState::token`]).
    pub(crate) fn set(&mut self, class: AuthClass, value: Option<String>, internal: Option<&str>) {
        if let Some(i) = class.slot() {
            self.raw[i] = value;
            self.normalize(internal);
        }
    }

    /// The effective token of a scoped class; `None` when unconfigured.
    pub(crate) fn get(&self, class: AuthClass) -> Option<&str> {
        class.slot().and_then(|i| self.effective[i].as_deref())
    }

    /// A raw value is effective unless it is blank, equals the internal token, or
    /// equals any **other** scoped raw value (then both are unconfigured: a shared
    /// value could not tell the scopes apart). Comparisons are trimmed and constant
    /// time. A configured-but-ineffective value is warned about once per variable per
    /// process, naming the variable only.
    pub(crate) fn normalize(&mut self, internal: Option<&str>) {
        let trimmed: Vec<Option<&str>> = self
            .raw
            .iter()
            .map(|v| v.as_deref().map(str::trim))
            .collect();
        let mut next: [Option<String>; 3] = Default::default();
        for (i, value) in trimmed.iter().enumerate() {
            let Some(value) = *value else {
                continue;
            };
            let blank = value.is_empty();
            let equals_internal =
                internal.is_some_and(|t| constant_time_eq(value.as_bytes(), t.trim().as_bytes()));
            // Every other slot is compared, whatever an earlier comparison found.
            let equals_other = trimmed.iter().enumerate().filter(|(j, _)| *j != i).fold(
                false,
                |acc, (_, other)| {
                    let hit =
                        other.is_some_and(|o| constant_time_eq(value.as_bytes(), o.as_bytes()));
                    acc | hit
                },
            );
            if blank || equals_internal || equals_other {
                warn_unconfigured(AuthClass::SCOPED[i]);
            } else {
                next[i] = self.raw[i].clone();
            }
        }
        self.effective = next;
    }
}

/// Warn once per variable that a configured scoped token is treated as unset.
fn warn_unconfigured(class: AuthClass) {
    static WARNED: [std::sync::Once; 3] = [
        std::sync::Once::new(),
        std::sync::Once::new(),
        std::sync::Once::new(),
    ];
    let Some(i) = class.slot() else {
        return;
    };
    let var = class.env();
    WARNED[i].call_once(|| {
        tracing::warn!(
            "{var} is blank, equals {} or equals another catalog scoped token; treating \
             it as unconfigured, so the routes that accept only it answer 503",
            crate::TOKEN_ENV
        );
    });
}

/// The bearer token of `headers`, trimmed, when there is a `Bearer` one.
pub(crate) fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    value.strip_prefix("Bearer ").map(str::trim)
}

/// **Which configured token the bearer is**, if any. The presented value is compared
/// with **every** configured token (internal and the three scoped ones) in constant
/// time, and every comparison runs whatever the earlier ones found (no
/// short-circuit). Configured tokens are pairwise distinct after normalisation, so at
/// most one can match; should more than one ever match, the answer is `None` (fail
/// closed). Nothing is logged.
pub fn bearer_class(state: &ApiState, headers: &HeaderMap) -> Option<AuthClass> {
    let given = bearer(headers)?;
    let mut found: Option<AuthClass> = None;
    let mut matches = 0u8;
    for class in AuthClass::ALL {
        let hit = match state.expected(class) {
            Some(expected) => constant_time_eq(given.as_bytes(), expected.trim().as_bytes()),
            None => false,
        };
        if hit {
            matches = matches.saturating_add(1);
            found = Some(class);
        }
    }
    if matches == 1 {
        found
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_is_still_correct() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert!(constant_time_eq(b"", b""));
    }

    fn scoped(rs: Option<&str>, publish: Option<&str>, admin: Option<&str>) -> ScopedTokens {
        let mut t = ScopedTokens::default();
        let internal = Some("internal-token");
        t.set(AuthClass::ReadSensitive, rs.map(String::from), internal);
        t.set(AuthClass::Publish, publish.map(String::from), internal);
        t.set(AuthClass::Admin, admin.map(String::from), internal);
        t
    }

    #[test]
    fn scoped_tokens_default_unset_and_normalise_collisions_to_unconfigured() {
        let t = ScopedTokens::default();
        for c in AuthClass::SCOPED {
            assert_eq!(t.get(c), None, "{c:?}");
        }
        let t = scoped(Some("rs"), Some("pub"), Some("adm"));
        assert_eq!(t.get(AuthClass::ReadSensitive), Some("rs"));
        assert_eq!(t.get(AuthClass::Publish), Some("pub"));
        assert_eq!(t.get(AuthClass::Admin), Some("adm"));
        assert_eq!(t.get(AuthClass::Internal), None);
        // Blank, equal to the internal token, equal to another scope.
        let t = scoped(Some("  "), Some(" internal-token "), Some("adm"));
        assert_eq!(t.get(AuthClass::ReadSensitive), None);
        assert_eq!(t.get(AuthClass::Publish), None);
        assert_eq!(t.get(AuthClass::Admin), Some("adm"));
        let t = scoped(Some("same"), Some("same "), Some("adm"));
        assert_eq!(t.get(AuthClass::ReadSensitive), None);
        assert_eq!(t.get(AuthClass::Publish), None);
        assert_eq!(t.get(AuthClass::Admin), Some("adm"));
    }

    #[test]
    fn debug_never_prints_a_token() {
        let t = scoped(Some("rs-secret"), None, Some("adm-secret"));
        let shown = format!("{t:?}");
        assert!(!shown.contains("secret"), "{shown}");
        assert!(
            shown.contains("read-sensitive") && shown.contains("admin"),
            "{shown}"
        );
    }

    #[test]
    fn labels_and_actors_are_fixed() {
        let labels: Vec<&str> = AuthClass::ALL.iter().map(|c| c.label()).collect();
        assert_eq!(labels, ["internal", "read-sensitive", "publish", "admin"]);
        assert_eq!(AuthClass::Publish.default_actor(), "token:publish");
        assert_eq!(AuthClass::Admin.env(), "CATALOG_TOKEN_ADMIN");
    }
}
