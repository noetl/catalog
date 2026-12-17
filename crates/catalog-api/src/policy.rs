//! **The access policy: one table, every route** (design/unified-catalog.md §6; roadmap
//! PR 21).
//!
//! [`POLICY`] maps `(method, route template)` to a [`Rule`] — the scopes a route
//! accepts. It is checked by middleware **before any extractor runs**:
//!
//! * v2 routes ([`v2_edge`], from [`crate::v2::guard`] and [`crate::v2_write::guard`]):
//!   the internal token unset is **503 `unconfigured`** on every v2 route (settled,
//!   unchanged); a bearer whose scope the rule accepts passes, and its [`AuthClass`] is
//!   put in the request's extensions (the idempotency layer keys on it); otherwise
//!   **503 `scope_unconfigured`** when every scope the rule accepts is unconfigured,
//!   else the uniform **403 `forbidden`**. Refusals are marked
//!   [`crate::v2::AuthRefusal`], so no `Allow` header leaks.
//! * v1 routes ([`v1_guard`], stateful): a v1 write, ingest or tick
//!   ([`Rule::V1Write`]) is refused **before its body is extracted** with
//!   [`crate::auth::require_internal_token`]'s byte-identical v1 answer (so an
//!   unauthenticated write with a malformed or oversized body gets the auth refusal,
//!   not a body error); a v1 route **missing from the table is denied** (403). The
//!   query-dependent sensitive `by-attribute` check
//!   ([`crate::auth::require_read_sensitive`]) stays in the handler, before any store
//!   access.
//!
//! A method a matched path does not serve is not in the table and never reaches an
//! inner service: the guard answers axum's own 405 itself ([`method_not_served`]; axum
//! adds `Allow` outside the layers) — on v1 paths for every caller (v1's 405 with
//! `Allow`, unchanged and pinned by a golden), on v2 paths only after the internal
//! token was accepted (a refusal otherwise). A route template that is not in the
//! table at all is denied.
//!
//! Body- and query-dependent decisions are re-checked in the handler right after
//! parsing and before any store access: a `yanked` lifecycle target (admin only),
//! a sensitive `search?attr=` (read-sensitive only), and the namespace of every
//! supplied path for a scoped token ([`crate::namespaces`]).
//!
//! # The scopes (no implication between them)
//!
//! | Rule | Accepted |
//! |---|---|
//! | [`Rule::Open`] | no token: health, metrics, constraints, every other v1 GET |
//! | [`Rule::V1Write`] | internal (checked by [`v1_guard`], v1 bytes) |
//! | [`Rule::V1ByAttribute`] | no token; a sensitive name needs **read-sensitive** only |
//! | [`Rule::V2Read`] | internal; no token when `CATALOG_V2_READS_OPEN=on` |
//! | [`Rule::V2Search`] | as `V2Read`; a sensitive `attr=` needs **read-sensitive** only |
//! | [`Rule::Scopes`] | exactly the listed scopes |
//! | [`Rule::Lifecycle`] | yank: **admin** only; any other target: internal or publish |
//!
//! PR 21b routes `GET /api/catalog/v2/rdeps/{*path}` and `GET /api/catalog/v2/audit/{*path}`
//! as `Rule::Scopes(READ_SENSITIVE)` ([`crate::v2_sensitive`]): read-sensitive only,
//! never the internal token, never opened by `CATALOG_V2_READS_OPEN`. A method they do
//! not serve keeps the settled v2 rule ([`Lookup::MethodNotServed`] accepts the internal
//! token only): the internal token gets axum's 405 with `Allow`, any other bearer the
//! uniform 403 without it — so with the read-sensitive scope unconfigured, a `GET` is
//! 503 `scope_unconfigured` while an unserved method is 403 (the public route list says
//! as much; documented, owner sign-off).

use axum::extract::{MatchedPath, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::auth::{bearer_class, AuthClass};
use crate::v2::{self, AuthRefusal, V2Error};
use crate::{secret_scan, ApiState, StartupError};

/// What a route accepts (module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// No token.
    Open,
    /// A v1 write: the internal token, checked by [`v1_guard`] before any extractor
    /// (v1 bytes unchanged).
    V1Write,
    /// `GET /api/catalog/by-attribute`: open; a sensitive name needs read-sensitive.
    V1ByAttribute,
    /// A plain v2 read: internal, or no token when v2 reads are open.
    V2Read,
    /// `GET /api/catalog/v2/search`: a plain read, or read-sensitive for a sensitive
    /// `attr=`.
    V2Search,
    /// Exactly these scopes.
    Scopes(&'static [AuthClass]),
    /// `POST /api/catalog/v2/lifecycle`: internal, publish or admin at the edge; the
    /// handler then requires admin for `yanked` and internal or publish otherwise.
    Lifecycle,
}

/// One row of [`POLICY`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutePolicy {
    pub method: &'static str,
    pub route: &'static str,
    pub rule: Rule,
}

/// The internal token only.
pub const INTERNAL: &[AuthClass] = &[AuthClass::Internal];
/// The internal or the publish token.
pub const INTERNAL_OR_PUBLISH: &[AuthClass] = &[AuthClass::Internal, AuthClass::Publish];
/// What `/lifecycle` admits at the edge (the handler decides by target).
pub const LIFECYCLE_EDGE: &[AuthClass] =
    &[AuthClass::Internal, AuthClass::Publish, AuthClass::Admin];
/// What a sensitive read accepts: read-sensitive only (internal is **not** accepted).
pub const READ_SENSITIVE: &[AuthClass] = &[AuthClass::ReadSensitive];

const fn row(method: &'static str, route: &'static str, rule: Rule) -> RoutePolicy {
    RoutePolicy {
        method,
        route,
        rule,
    }
}

/// **The policy table: every route the catalog serves** (module docs). A test checks
/// it against the router in both directions.
pub const POLICY: [RoutePolicy; 39] = [
    // --- v1 ---
    row("GET", "/api/catalog/health", Rule::Open),
    row("POST", "/api/catalog/types", Rule::V1Write),
    row("GET", "/api/catalog/types", Rule::Open),
    row("GET", "/api/catalog/types/{name}", Rule::Open),
    row("POST", "/api/catalog/objects", Rule::V1Write),
    row("GET", "/api/catalog/objects", Rule::Open),
    row("GET", "/api/catalog/objects/{*path}", Rule::Open),
    row("DELETE", "/api/catalog/objects/{*path}", Rule::V1Write),
    row("POST", "/api/catalog/restore", Rule::V1Write),
    row("POST", "/api/catalog/attributes", Rule::V1Write),
    row("GET", "/api/catalog/attributes/{*path}", Rule::Open),
    row("DELETE", "/api/catalog/attributes/{*path}", Rule::V1Write),
    row("GET", "/api/catalog/by-attribute", Rule::V1ByAttribute),
    row("POST", "/api/catalog/relations", Rule::V1Write),
    row("DELETE", "/api/catalog/relations", Rule::V1Write),
    row("GET", "/api/catalog/relations/{*path}", Rule::Open),
    row("GET", "/api/catalog/relations-to/{*path}", Rule::Open),
    row("POST", "/api/catalog/ingest", Rule::V1Write),
    row("GET", "/api/catalog/constraints", Rule::Open),
    row("POST", "/api/catalog/tick", Rule::V1Write),
    row("GET", "/metrics", Rule::Open),
    // --- v2 reads (PR 19) ---
    row("POST", "/api/catalog/v2/resolve", Rule::V2Read),
    row("POST", "/api/catalog/v2/resolve/batch", Rule::V2Read),
    row("GET", "/api/catalog/v2/versions/{*path}", Rule::V2Read),
    row("GET", "/api/catalog/v2/blob/{digest}", Rule::V2Read),
    row("GET", "/api/catalog/v2/deps/{*path}", Rule::V2Read),
    row("GET", "/api/catalog/v2/locks/{digest}", Rule::V2Read),
    row("GET", "/api/catalog/v2/pointers", Rule::V2Read),
    row("GET", "/api/catalog/v2/lineage/{*path}", Rule::V2Read),
    row("GET", "/api/catalog/v2/search", Rule::V2Search),
    // --- v2 sensitive reads (PR 21b) ---
    row(
        "GET",
        "/api/catalog/v2/rdeps/{*path}",
        Rule::Scopes(READ_SENSITIVE),
    ),
    row(
        "GET",
        "/api/catalog/v2/audit/{*path}",
        Rule::Scopes(READ_SENSITIVE),
    ),
    // --- v2 writes (PR 20a) ---
    row(
        "POST",
        "/api/catalog/v2/publish",
        Rule::Scopes(INTERNAL_OR_PUBLISH),
    ),
    row("POST", "/api/catalog/v2/import", Rule::Scopes(INTERNAL)),
    row(
        "PUT",
        "/api/catalog/v2/tags/{*path}",
        Rule::Scopes(INTERNAL_OR_PUBLISH),
    ),
    row(
        "DELETE",
        "/api/catalog/v2/tags/{*path}",
        Rule::Scopes(INTERNAL_OR_PUBLISH),
    ),
    row("POST", "/api/catalog/v2/lifecycle", Rule::Lifecycle),
    row(
        "POST",
        "/api/catalog/v2/pointers",
        Rule::Scopes(INTERNAL_OR_PUBLISH),
    ),
    row(
        "POST",
        "/api/catalog/v2/lineage/observed",
        Rule::Scopes(INTERNAL),
    ),
];

/// What [`lookup`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    /// The route's rule.
    Rule(Rule),
    /// The template is in the table, but not with this method.
    MethodNotServed,
    /// The template is not in the table: denied.
    Unknown,
}

/// The rule of `(method, route template)`. `HEAD` is looked up as `GET` (axum serves
/// an implicit `HEAD` on every `GET` route).
pub fn lookup(method: &str, route: &str) -> Lookup {
    let method = if method == "HEAD" { "GET" } else { method };
    if let Some(p) = POLICY
        .iter()
        .find(|p| p.method == method && p.route == route)
    {
        return Lookup::Rule(p.rule);
    }
    if POLICY.iter().any(|p| p.route == route) {
        Lookup::MethodNotServed
    } else {
        Lookup::Unknown
    }
}

/// The matched route template of a request (set by the router before any
/// `route_layer` runs); empty when there is none.
pub(crate) fn matched_route(req: &Request) -> String {
    req.extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_string())
        .unwrap_or_default()
}

/// The refusal for a bearer none of `accepted` matched: **503 `scope_unconfigured`**
/// when every accepted scope is unconfigured, else the uniform **403**.
pub(crate) fn refusal(state: &ApiState, accepted: &[AuthClass]) -> V2Error {
    if accepted.iter().all(|c| !state.configured(*c)) {
        v2::scope_unconfigured()
    } else {
        v2::forbidden()
    }
}

/// **The v2 edge check** (module docs): `Ok(class)` to pass the request on — `None`
/// only for an open v2 read with no recognised bearer.
pub(crate) fn v2_edge(
    state: &ApiState,
    method: &Method,
    route: &str,
    headers: &HeaderMap,
) -> Result<Option<AuthClass>, V2Error> {
    if state.token.is_none() {
        return Err(v2::unconfigured());
    }
    let presented = bearer_class(state, headers);
    let accepted: &[AuthClass] = match lookup(method.as_str(), route) {
        Lookup::Rule(Rule::V2Read | Rule::V2Search) if state.v2_reads_open => return Ok(presented),
        Lookup::Rule(Rule::V2Read) | Lookup::MethodNotServed => INTERNAL,
        Lookup::Rule(Rule::V2Search) => &[AuthClass::Internal, AuthClass::ReadSensitive],
        Lookup::Rule(Rule::Scopes(scopes)) => scopes,
        Lookup::Rule(Rule::Lifecycle) => LIFECYCLE_EDGE,
        Lookup::Rule(Rule::Open | Rule::V1Write | Rule::V1ByAttribute) | Lookup::Unknown => {
            return Err(v2::forbidden())
        }
    };
    match presented {
        Some(class) if accepted.contains(&class) => Ok(Some(class)),
        _ => Err(refusal(state, accepted)),
    }
}

/// The handlers' defensive re-check of the scopes a route accepts (the edge already
/// ran it): 503 `unconfigured` without the internal token, then [`refusal`].
pub(crate) fn check_scopes(
    state: &ApiState,
    headers: &HeaderMap,
    accepted: &[AuthClass],
) -> Result<AuthClass, V2Error> {
    if state.token.is_none() {
        return Err(v2::unconfigured());
    }
    match bearer_class(state, headers) {
        Some(class) if accepted.contains(&class) => Ok(class),
        _ => Err(refusal(state, accepted)),
    }
}

/// The v1 refusal of a route missing from [`POLICY`].
pub const V1_NOT_IN_POLICY: &str = "this catalog route is not in the access policy";

/// The answer to a method a matched path does not serve, produced by a guard itself
/// so the request never reaches any inner service: axum's own method-not-allowed
/// answer (status 405, empty body, no content type). axum's route future adds the
/// path's `Allow` header (and `Content-Length`) outside every route layer, exactly as
/// it does for its built-in fallback, so the bytes are unchanged.
pub(crate) fn method_not_served() -> Response {
    StatusCode::METHOD_NOT_ALLOWED.into_response()
}

/// **The v1 edge check** (module docs), before any extractor runs:
///
/// * [`Rule::V1Write`] (every v1 write, ingest and tick):
///   [`crate::auth::require_internal_token`] runs **here**, before the body is read, and
///   its refusal is returned as is — the same status, body and headers the handler
///   answered before PR 21 (the handler keeps its own call as a defensive re-check);
/// * [`Rule::Open`] and [`Rule::V1ByAttribute`] pass on (the sensitive-name check is
///   query-dependent, so it stays in the handler, before any store access);
/// * a method the template does not serve is answered here with axum's own 405
///   ([`method_not_served`]; pinned by the v1 golden `types_method_not_allowed_405`),
///   never passed on, so a handler added without a table row is unreachable;
/// * anything else — a template missing from the table, or a v2 rule on a v1 path —
///   is denied (403, plain text, marked [`AuthRefusal`]).
pub async fn v1_guard(State(state): State<ApiState>, req: Request, next: Next) -> Response {
    let route = matched_route(&req);
    match lookup(req.method().as_str(), &route) {
        Lookup::Rule(Rule::Open | Rule::V1ByAttribute) => next.run(req).await,
        Lookup::Rule(Rule::V1Write) => {
            match crate::auth::require_internal_token(&state, req.headers()) {
                Ok(()) => next.run(req).await,
                Err(refusal) => refusal.into_response(),
            }
        }
        Lookup::MethodNotServed => method_not_served(),
        Lookup::Rule(_) | Lookup::Unknown => {
            let mut res = (StatusCode::FORBIDDEN, V1_NOT_IN_POLICY).into_response();
            res.extensions_mut().insert(AuthRefusal);
            res
        }
    }
}

/// **Whether an attribute name is sensitive** (PR 21; shared by v1 `by-attribute` and
/// v2 `search?attr=`). The name is trimmed and ASCII-lowercased; it is sensitive when
/// it is `uses_credential` or `uses_credential.<x>`, when it starts with `sys.` (the
/// reserved index namespace), or when **any** `.`-separated component contains
/// `credential` or `secret` or is a credential-named key
/// ([`secret_scan::is_credential_named_key`]: `password`, `token`, `*_password`, …).
pub fn is_sensitive_attribute(name: &str) -> bool {
    let n = name.trim().to_ascii_lowercase();
    if n == "uses_credential" || n.starts_with("uses_credential.") || n.starts_with("sys.") {
        return true;
    }
    n.split('.').any(|component| {
        component.contains("credential")
            || component.contains("secret")
            || secret_scan::is_credential_named_key(component)
    })
}

/// Parse [`crate::V2_READS_OPEN_ENV`] strictly: unset or blank and `off` are off,
/// `on` is on, anything else fails startup (the value is never echoed).
pub fn v2_reads_open_from_env_value(value: Option<&str>) -> Result<bool, StartupError> {
    match value.map(str::trim) {
        None | Some("") | Some("off") => Ok(false),
        Some("on") => Ok(true),
        Some(_) => Err(StartupError::new(
            crate::V2_READS_OPEN_ENV,
            "must be \"on\" or \"off\"",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_has_no_duplicate_rows_and_covers_every_v2_route() {
        let mut seen = std::collections::BTreeSet::new();
        for p in POLICY {
            assert!(seen.insert((p.method, p.route)), "{} {}", p.method, p.route);
        }
        for (method, route) in v2::ROUTES.iter().chain(crate::v2_write::ROUTES.iter()) {
            assert!(
                matches!(lookup(method, route), Lookup::Rule(_)),
                "{method} {route}"
            );
        }
        for route in [
            "/api/catalog/v2/rdeps/{*path}",
            "/api/catalog/v2/audit/{*path}",
        ] {
            assert_eq!(
                lookup("GET", route),
                Lookup::Rule(Rule::Scopes(READ_SENSITIVE))
            );
            assert_eq!(lookup("POST", route), Lookup::MethodNotServed);
        }
    }

    #[test]
    fn a_route_missing_from_the_table_is_denied() {
        assert_eq!(lookup("GET", "/api/catalog/v2/nope"), Lookup::Unknown);
        assert_eq!(lookup("GET", ""), Lookup::Unknown);
        assert_eq!(
            lookup("PATCH", "/api/catalog/v2/publish"),
            Lookup::MethodNotServed
        );
        assert_eq!(
            lookup("HEAD", "/api/catalog/v2/search"),
            Lookup::Rule(Rule::V2Search)
        );
    }

    #[test]
    fn sensitive_attribute_names() {
        for s in [
            "uses_credential",
            "uses_credential.pg_main",
            " USES_CREDENTIAL.X ",
            "Uses_Credential.x",
            "labels.credential_owner",
            "spec.secret_name",
            "secret.x",
            "x.secret",
            "db_password",
            "spec.db_password",
            "auth.api_key",
            "token",
            "a.github_token",
            "sys.tag.prod",
            "SYS.semver.1.0.0",
            " sys.at_uri.abc",
        ] {
            assert!(is_sensitive_attribute(s), "{s:?}");
        }
        for s in [
            "uses_tool.postgres",
            "uses_tool.agent",
            "labels.team",
            "spec.kind",
            "nothing.here",
            "sys",
            "system.x",
        ] {
            assert!(!is_sensitive_attribute(s), "{s:?}");
        }
    }

    #[test]
    fn reads_open_parses_strictly() {
        assert_eq!(v2_reads_open_from_env_value(None), Ok(false));
        assert_eq!(v2_reads_open_from_env_value(Some("")), Ok(false));
        assert_eq!(v2_reads_open_from_env_value(Some("off")), Ok(false));
        assert_eq!(v2_reads_open_from_env_value(Some(" on ")), Ok(true));
        for bad in ["ON", "true", "1", "yes", "onn"] {
            let e = v2_reads_open_from_env_value(Some(bad)).expect_err(bad);
            assert!(!e.to_string().contains(bad), "{e}");
        }
    }
}
