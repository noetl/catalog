//! **Scoped tokens, over HTTP** (roadmap PR 21; design/unified-catalog.md §6).
//!
//! The full matrix: every row of [`policy::POLICY`] × {no header, wrong bearer, not
//! `Bearer`, internal, read-sensitive, publish, admin} × {internal token set, unset} ×
//! {scoped tokens set, unset}, each answer checked against the rule the table states
//! (an exact refusal, or "passed auth"), and no refusal carrying `Allow`. Then: the
//! open-reads mode (`CATALOG_V2_READS_OPEN=on`), the sensitive-attribute predicate on
//! v1 `by-attribute` and v2 `search`, scoped-token normalisation (blank / equal to the
//! internal token / equal to another scope), a route missing from the table denied
//! (v1 and v2), the table checked against what the router serves, and idempotency
//! entries kept apart per scope.
//!
//! Namespace grants are in `tests/namespace_authz.rs`; ingest roots in
//! `tests/ingest_roots.rs`.

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use axum::routing::get;
use catalog_api::auth::{V1_READ_SENSITIVE_FORBIDDEN, V1_READ_SENSITIVE_UNCONFIGURED};
use catalog_api::policy::{self, RoutePolicy, Rule, LIFECYCLE_EDGE, POLICY};
use catalog_api::{router, ApiState, AuthClass, NamespaceGrants};
use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{Attribute, AttributeValue, PublishRequest};
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::path::Path;
use tower::ServiceExt;

const INTERNAL: &str = "scoped-auth-internal-token";
const READ_SENSITIVE: &str = "scoped-auth-read-sensitive-token";
const PUBLISH: &str = "scoped-auth-publish-token";
const ADMIN: &str = "scoped-auth-admin-token";
const ACTOR: &str = "token:seed";

const ZERO_DIGEST: &str = concat!(
    "sha256:",
    "00000000000000000000000000000000",
    "00000000000000000000000000000000",
);

const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

// The v1 internal-token refusals (unchanged since before PR 21).
const V1_UNSET: &str = "catalog write API not configured: NOETL_INTERNAL_API_TOKEN is unset \
                        on the server";
const V1_NO_HEADER: &str = "catalog write API requires an Authorization: Bearer header";
const V1_NOT_BEARER: &str = "Authorization header must use the Bearer scheme";
const V1_WRONG: &str = "invalid internal API token";

/// Every v2 auth refusal code.
const V2_AUTH_CODES: [&str; 5] = [
    "forbidden",
    "unconfigured",
    "scope_unconfigured",
    "namespace_forbidden",
    "admin_unconfigured",
];

// ---------------------------------------------------------------------------
// fixture
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Config {
    internal: bool,
    scoped: bool,
    reads_open: bool,
}

fn open(dir: &Path) -> CatalogStore {
    let cfg = StoreConfig::new(dir).with_v2_writes(true);
    CatalogStore::open(&cfg).expect("open store")
}

/// `ns/app` r1 (tag `prod`), with `uses_credential.pg_main` and `labels.team`.
fn seed(s: &mut CatalogStore) {
    let content = "name: app\n";
    let req = PublishRequest::new("playbook", "ns/app", content, MEDIA_TYPE_PLAYBOOK, ACTOR)
        .expect("digestable");
    s.publish(req).expect("publish");
    s.move_tag("ns/app", "prod", 1, None, ACTOR).expect("tag");
    let cred = Attribute::new(0, "uses_credential.pg_main", AttributeValue::Flag(true));
    s.set_attribute("ns/app", cred).expect("attribute");
    let team = Attribute::new(0, "labels.team", AttributeValue::Text("core".into()));
    s.set_attribute("ns/app", team).expect("attribute");
}

fn every_namespace() -> NamespaceGrants {
    let text = r#"{"read-sensitive":["*"],"publish":["*"],"admin":["*"]}"#;
    NamespaceGrants::parse(text).expect("grants")
}

struct Fixture {
    app: axum::Router,
    state: ApiState,
    _dir: tempfile::TempDir,
}

fn fixture(cfg: Config) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path());
    seed(&mut s);
    let internal = cfg.internal.then(|| INTERNAL.to_string());
    let scoped = |t: &str| cfg.scoped.then(|| t.to_string());
    let state = ApiState::with_token(s, internal)
        .with_read_sensitive_token(scoped(READ_SENSITIVE))
        .with_publish_token(scoped(PUBLISH))
        .with_admin_token(scoped(ADMIN))
        .with_v2_reads_open(cfg.reads_open)
        .with_token_namespaces(every_namespace());
    Fixture {
        app: router(state.clone()),
        state,
        _dir: dir,
    }
}

// ---------------------------------------------------------------------------
// requests
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    Nobody,
    Wrong,
    NotBearer,
    Internal,
    ReadSensitive,
    Publish,
    Admin,
}

const EVERY_WHO: [Who; 7] = [
    Who::Nobody,
    Who::Wrong,
    Who::NotBearer,
    Who::Internal,
    Who::ReadSensitive,
    Who::Publish,
    Who::Admin,
];

impl Who {
    fn authorization(self) -> Option<String> {
        match self {
            Who::Nobody => None,
            Who::Wrong => Some("Bearer not-a-configured-token".into()),
            Who::NotBearer => Some(format!("Token {INTERNAL}")),
            Who::Internal => Some(format!("Bearer {INTERNAL}")),
            Who::ReadSensitive => Some(format!("Bearer {READ_SENSITIVE}")),
            Who::Publish => Some(format!("Bearer {PUBLISH}")),
            Who::Admin => Some(format!("Bearer {ADMIN}")),
        }
    }

    /// The scope this bearer authenticates as under `cfg` (an unconfigured scope's
    /// token is just a wrong token).
    fn presented(self, cfg: Config) -> Option<AuthClass> {
        match self {
            Who::Internal if cfg.internal => Some(AuthClass::Internal),
            Who::ReadSensitive if cfg.scoped => Some(AuthClass::ReadSensitive),
            Who::Publish if cfg.scoped => Some(AuthClass::Publish),
            Who::Admin if cfg.scoped => Some(AuthClass::Admin),
            _ => None,
        }
    }
}

fn request(method: &str, uri: &str, who: Who, body: Option<String>) -> Request<Body> {
    request_with(method, uri, who, body, &[])
}

fn request_with(
    method: &str,
    uri: &str,
    who: Who,
    body: Option<String>,
    headers: &[(&str, &str)],
) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(value) = who.authorization() {
        b = b.header(header::AUTHORIZATION, value);
    }
    for (name, value) in headers {
        b = b.header(*name, *value);
    }
    let Some(text) = body else {
        return b.body(Body::empty()).expect("request");
    };
    b = b.header(header::CONTENT_TYPE, "application/json");
    b.body(Body::from(text)).expect("request")
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Answer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    fn code(&self) -> Option<String> {
        let v: Value = serde_json::from_slice(&self.bytes).ok()?;
        v["error"]["code"].as_str().map(str::to_string)
    }

    fn json(&self) -> Value {
        let text = self.text();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
    }

    /// An auth refusal of any kind (v1 plain text or v2 JSON).
    fn is_auth_refusal(&self) -> bool {
        if ![FORBIDDEN, UNAVAILABLE].contains(&self.status) {
            return false;
        }
        let text = self.text();
        let v1 = [
            V1_UNSET,
            V1_NO_HEADER,
            V1_NOT_BEARER,
            V1_WRONG,
            V1_READ_SENSITIVE_FORBIDDEN,
            V1_READ_SENSITIVE_UNCONFIGURED,
            policy::V1_NOT_IN_POLICY,
        ];
        v1.contains(&text.as_str())
            || self
                .code()
                .is_some_and(|c| V2_AUTH_CODES.contains(&c.as_str()))
    }
}

async fn call(app: &axum::Router, req: Request<Body>) -> Answer {
    let res = app.clone().oneshot(req).await.expect("infallible");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    Answer {
        status,
        headers,
        bytes: bytes.to_vec(),
    }
}

/// A request for `row` that every handler parses far enough to get past its own
/// extractors (so only auth decides whether it is refused).
fn sample(row: &RoutePolicy) -> (String, Option<String>) {
    let relation = json!({"from_type": "playbook", "from_path": "ns/app",
        "to_type": "playbook", "to_path": "ns/other", "kind": "invokes"});
    let body = |v: Value| Some(v.to_string());
    match (row.method, row.route) {
        ("POST", "/api/catalog/types") => (row.route.into(), body(json!({"name": "probe"}))),
        ("POST", "/api/catalog/objects") => (
            row.route.into(),
            body(json!({"resource_type": "playbook", "path": "ns/probe"})),
        ),
        ("DELETE", "/api/catalog/objects/{*path}") => {
            ("/api/catalog/objects/ns/nothing?version=1".into(), None)
        }
        ("POST", "/api/catalog/restore") => (
            row.route.into(),
            body(json!({"path": "ns/nothing", "version": 1})),
        ),
        ("POST", "/api/catalog/attributes") => (
            row.route.into(),
            body(json!({"path": "ns/app", "name": "labels.probe", "value": "x"})),
        ),
        ("DELETE", "/api/catalog/attributes/{*path}") => (
            "/api/catalog/attributes/ns/app?name=labels.probe".into(),
            None,
        ),
        ("POST" | "DELETE", "/api/catalog/relations") => (row.route.into(), body(relation)),
        ("POST", "/api/catalog/ingest") => (
            row.route.into(),
            body(json!({"source": "dir:/nonexistent-scoped-auth-probe"})),
        ),
        ("GET", "/api/catalog/by-attribute") => {
            ("/api/catalog/by-attribute?name=labels.team".into(), None)
        }
        ("POST", "/api/catalog/v2/resolve") => (row.route.into(), body(json!({"ref": "ns/app"}))),
        ("POST", "/api/catalog/v2/resolve/batch") => {
            (row.route.into(), body(json!({"refs": ["ns/app"]})))
        }
        ("GET", "/api/catalog/v2/search") => ("/api/catalog/v2/search?type=playbook".into(), None),
        ("DELETE", "/api/catalog/v2/tags/{*path}") => (
            "/api/catalog/v2/tags/ns/app?tag=gone&expected=none".into(),
            None,
        ),
        (method, route) => {
            let uri = route
                .replace("{*path}", "ns/app")
                .replace("{name}", "playbook")
                .replace("{digest}", ZERO_DIGEST);
            let body = matches!(method, "POST" | "PUT").then(|| "{}".to_string());
            (uri, body)
        }
    }
}

// ---------------------------------------------------------------------------
// the matrix
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expect {
    /// Past auth: whatever the handler answers, it is not an auth refusal.
    Pass,
    /// A v1 plain-text refusal.
    V1(StatusCode, &'static str),
    /// A v2 JSON refusal.
    V2(StatusCode, &'static str),
}

/// What [`POLICY`] says `who` gets on `row` (for the [`sample`] request).
fn expect(row: &RoutePolicy, who: Who, cfg: Config) -> Expect {
    let p = who.presented(cfg);
    let in_scopes = |scopes: &[AuthClass]| p.is_some_and(|c| scopes.contains(&c));
    match row.rule {
        Rule::Open | Rule::V1ByAttribute => Expect::Pass,
        Rule::V1Write if !cfg.internal => Expect::V1(UNAVAILABLE, V1_UNSET),
        Rule::V1Write if p == Some(AuthClass::Internal) => Expect::Pass,
        Rule::V1Write => Expect::V1(
            FORBIDDEN,
            match who {
                Who::Nobody => V1_NO_HEADER,
                Who::NotBearer => V1_NOT_BEARER,
                _ => V1_WRONG,
            },
        ),
        _ if !cfg.internal => Expect::V2(UNAVAILABLE, "unconfigured"),
        Rule::V2Read | Rule::V2Search if cfg.reads_open => Expect::Pass,
        // A plain search: the read-sensitive token passes the edge, and the handler
        // refuses it (it is not a plain reader) with the same uniform 403.
        Rule::V2Read | Rule::V2Search if p == Some(AuthClass::Internal) => Expect::Pass,
        Rule::Scopes(scopes) if in_scopes(scopes) => Expect::Pass,
        Rule::Lifecycle if in_scopes(LIFECYCLE_EDGE) => Expect::Pass,
        // PR 21b: a read-sensitive-only route (`rdeps`, `audit`) with that scope
        // unconfigured: every scope it accepts is unconfigured, so 503.
        Rule::Scopes(scopes) if !cfg.scoped && !scopes.contains(&AuthClass::Internal) => {
            Expect::V2(UNAVAILABLE, "scope_unconfigured")
        }
        // Every other v2 rule accepts a configured scope (the internal token, or
        // read-sensitive with `cfg.scoped`): the uniform 403.
        _ => Expect::V2(FORBIDDEN, "forbidden"),
    }
}

fn check(a: &Answer, expected: Expect, what: &str) {
    let what = format!("{what}: {} {}", a.status, a.text());
    assert!(a.headers.get(header::ALLOW).is_none(), "Allow on {what}");
    match expected {
        Expect::Pass => assert!(!a.is_auth_refusal(), "refused: {what}"),
        Expect::V1(status, text) => {
            assert_eq!(a.status, status, "{what}");
            assert_eq!(a.text(), text, "{what}");
        }
        Expect::V2(status, code) => {
            assert_eq!(a.status, status, "{what}");
            assert_eq!(a.code().as_deref(), Some(code), "{what}");
        }
    }
}

#[tokio::test]
async fn every_route_every_bearer_every_configuration() {
    for internal in [true, false] {
        for scoped in [true, false] {
            let cfg = Config {
                internal,
                scoped,
                reads_open: false,
            };
            let f = fixture(cfg);
            for row in POLICY.iter() {
                for who in EVERY_WHO {
                    let (uri, body) = sample(row);
                    let a = call(&f.app, request(row.method, &uri, who, body)).await;
                    let what = format!("{cfg:?} {} {uri} {who:?}", row.method);
                    check(&a, expect(row, who, cfg), &what);
                }
            }
        }
    }
}

/// The open-reads mode opens the plain v2 reads (any bearer or none) and nothing
/// else: not a write, not a sensitive search, not v1; with the internal token unset
/// every v2 route is still 503.
#[tokio::test]
async fn open_reads_open_only_the_plain_v2_reads() {
    for internal in [true, false] {
        let cfg = Config {
            internal,
            scoped: true,
            reads_open: true,
        };
        let f = fixture(cfg);
        assert!(f.state.v2_reads_open());
        for row in POLICY.iter() {
            for who in EVERY_WHO {
                let (uri, body) = sample(row);
                let a = call(&f.app, request(row.method, &uri, who, body)).await;
                let what = format!("{cfg:?} {} {uri} {who:?}", row.method);
                check(&a, expect(row, who, cfg), &what);
            }
        }
        let sensitive = "/api/catalog/v2/search?attr=uses_credential.pg_main";
        for who in [Who::Nobody, Who::Wrong, Who::Internal, Who::Publish] {
            let a = call(&f.app, request("GET", sensitive, who, None)).await;
            let what = format!("{cfg:?} {who:?}");
            if internal {
                check(&a, Expect::V2(FORBIDDEN, "forbidden"), &what);
            } else {
                check(&a, Expect::V2(UNAVAILABLE, "unconfigured"), &what);
            }
        }
    }
    // A sensitive search with the read-sensitive scope unset stays refused (503).
    let f = fixture(Config {
        internal: true,
        scoped: false,
        reads_open: true,
    });
    let sensitive = "/api/catalog/v2/search?attr=uses_credential.pg_main";
    let a = call(&f.app, request("GET", sensitive, Who::Nobody, None)).await;
    check(
        &a,
        Expect::V2(UNAVAILABLE, "scope_unconfigured"),
        "rs unset",
    );
    // The plain read itself answers.
    let versions = "/api/catalog/v2/versions/ns/app";
    let a = call(&f.app, request("GET", versions, Who::Nobody, None)).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
}

#[test]
fn the_open_reads_flag_is_strict() {
    let parse = policy::v2_reads_open_from_env_value;
    assert_eq!(parse(None), Ok(false));
    assert_eq!(parse(Some("off")), Ok(false));
    assert_eq!(parse(Some("on")), Ok(true));
    for bad in ["On", "TRUE", "1", "yes", "enabled", "on,off"] {
        let e = parse(Some(bad)).expect_err(bad);
        assert_eq!(e.variable, "CATALOG_V2_READS_OPEN");
        assert!(!e.to_string().contains(bad), "{e}");
    }
}

/// (Codex round-1 P2) A PR 21 text variable that is not valid UTF-8 fails startup
/// (naming the variable, never the value); it is never read as unset.
#[cfg(unix)]
#[test]
fn non_utf8_pr21_variables_fail_startup() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let bad = || Some(OsString::from_vec(b"on\xff".to_vec()));
    for variable in [
        catalog_api::V2_READS_OPEN_ENV,
        catalog_api::TOKEN_NAMESPACES_ENV,
        catalog_api::READ_SENSITIVE_TOKEN_ENV,
        catalog_api::PUBLISH_TOKEN_ENV,
        catalog_api::ADMIN_TOKEN_ENV,
    ] {
        let e = catalog_api::env_text(variable, bad()).expect_err(variable);
        assert_eq!(e.variable, variable);
        assert_eq!(e.to_string(), format!("{variable}: is not valid UTF-8"));
        assert_eq!(catalog_api::env_text(variable, None), Ok(None));
        let ok = catalog_api::env_text(variable, Some(OsString::from("off")));
        assert_eq!(ok, Ok(Some("off".to_string())));
    }
    // The ingest roots are paths: a non-UTF-8 entry is validated as a path (here:
    // it does not exist), never treated as unset.
    let roots = catalog_api::IngestRoots::from_env_value(Some(
        OsString::from_vec(b"/nonexistent-\xff-root".to_vec()).as_os_str(),
    ));
    assert!(roots.is_err());
}

/// On a v2 path, a method it does not serve is a refusal (never a 405) for every
/// bearer but the internal token, and no refusal carries `Allow`; the internal token
/// gets axum's 405 with `Allow`, as before PR 21.
#[tokio::test]
async fn unserved_v2_methods_refuse_without_allow() {
    let f = fixture(Config {
        internal: true,
        scoped: true,
        reads_open: false,
    });
    let methods = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
    for row in POLICY
        .iter()
        .filter(|r| r.route.starts_with("/api/catalog/v2/"))
    {
        let uri = row
            .route
            .replace("{*path}", "ns/app")
            .replace("{digest}", ZERO_DIGEST);
        for method in methods {
            let looked_up = if method == "HEAD" { "GET" } else { method };
            let served = POLICY
                .iter()
                .any(|p| p.route == row.route && p.method == looked_up);
            if served {
                continue;
            }
            for who in EVERY_WHO {
                let a = call(&f.app, request(method, &uri, who, None)).await;
                let what = format!("{method} {uri} {who:?}: {} {}", a.status, a.text());
                if who == Who::Internal {
                    assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{what}");
                    assert!(a.headers.get(header::ALLOW).is_some(), "{what}");
                } else {
                    assert_eq!(a.status, FORBIDDEN, "{what}");
                    assert!(a.headers.get(header::ALLOW).is_none(), "{what}");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// the sensitive-attribute predicate, on v1 and v2
// ---------------------------------------------------------------------------

/// `(shown, query-encoded)` sensitive names: the predicate trims and ASCII-lowercases.
const SENSITIVE: [(&str, &str); 12] = [
    ("uses_credential", "uses_credential"),
    ("uses_credential.pg_main", "uses_credential.pg_main"),
    ("USES_CREDENTIAL.pg_main", "USES_CREDENTIAL.pg_main"),
    (" uses_credential.pg_main ", "%20uses_credential.pg_main%20"),
    ("Uses_Credential.x", "Uses_Credential.x"),
    ("labels.credential_owner", "labels.credential_owner"),
    ("spec.client_secret", "spec.client_secret"),
    ("SECRET.x", "SECRET.x"),
    ("auth.api_key", "auth.api_key"),
    ("db_password", "db_password"),
    ("sys.tag.prod", "sys.tag.prod"),
    ("Sys.semver.1.0.0", "Sys.semver.1.0.0"),
];

const NOT_SENSITIVE: [&str; 5] = [
    "labels.team",
    "uses_tool.postgres",
    "spec.kind",
    "system.x",
    "sys",
];

#[test]
fn the_predicate_agrees_with_the_table_of_names() {
    for (shown, _) in SENSITIVE {
        assert!(policy::is_sensitive_attribute(shown), "{shown:?}");
    }
    for name in NOT_SENSITIVE {
        assert!(!policy::is_sensitive_attribute(name), "{name:?}");
    }
}

#[tokio::test]
async fn v1_sensitive_lookups_need_the_read_sensitive_token_only() {
    for internal in [true, false] {
        for scoped in [true, false] {
            let cfg = Config {
                internal,
                scoped,
                reads_open: false,
            };
            let f = fixture(cfg);
            for (shown, encoded) in SENSITIVE {
                let uri = format!("/api/catalog/by-attribute?name={encoded}");
                for who in EVERY_WHO {
                    let a = call(&f.app, request("GET", &uri, who, None)).await;
                    let what = format!("{cfg:?} {shown:?} {who:?}");
                    let expected = if !scoped {
                        Expect::V1(UNAVAILABLE, V1_READ_SENSITIVE_UNCONFIGURED)
                    } else if who == Who::ReadSensitive {
                        Expect::Pass
                    } else {
                        Expect::V1(FORBIDDEN, V1_READ_SENSITIVE_FORBIDDEN)
                    };
                    check(&a, expected, &what);
                    if expected == Expect::Pass {
                        assert_eq!(a.status, StatusCode::OK, "{what}");
                    }
                }
            }
            // The exact name answers its paths to the read-sensitive bearer.
            if scoped {
                let uri = "/api/catalog/by-attribute?name=uses_credential.pg_main";
                let a = call(&f.app, request("GET", uri, Who::ReadSensitive, None)).await;
                assert_eq!(a.json()["paths"], json!(["ns/app"]), "{}", a.text());
            }
            // Every other name is open to anyone, unchanged.
            for name in NOT_SENSITIVE {
                let uri = format!("/api/catalog/by-attribute?name={name}");
                let a = call(&f.app, request("GET", &uri, Who::Nobody, None)).await;
                assert_eq!(a.status, StatusCode::OK, "{name}: {}", a.text());
            }
        }
    }
}

#[tokio::test]
async fn v2_sensitive_searches_need_the_read_sensitive_token_only() {
    for internal in [true, false] {
        for scoped in [true, false] {
            let cfg = Config {
                internal,
                scoped,
                reads_open: false,
            };
            let f = fixture(cfg);
            for (shown, encoded) in SENSITIVE {
                let uri = format!("/api/catalog/v2/search?attr={encoded}");
                for who in EVERY_WHO {
                    let a = call(&f.app, request("GET", &uri, who, None)).await;
                    let what = format!("{cfg:?} {shown:?} {who:?}");
                    let p = who.presented(cfg);
                    // The edge accepts internal or read-sensitive; the handler then
                    // decides by the parsed `attr=`.
                    let passes_edge =
                        matches!(p, Some(AuthClass::Internal | AuthClass::ReadSensitive));
                    let expected = if !internal {
                        Expect::V2(UNAVAILABLE, "unconfigured")
                    } else if !passes_edge {
                        Expect::V2(FORBIDDEN, "forbidden")
                    } else if !scoped {
                        Expect::V2(UNAVAILABLE, "scope_unconfigured")
                    } else if p == Some(AuthClass::ReadSensitive) {
                        Expect::Pass
                    } else {
                        Expect::V2(FORBIDDEN, "forbidden")
                    };
                    check(&a, expected, &what);
                    if expected == Expect::Pass {
                        assert_eq!(a.status, StatusCode::OK, "{what}");
                    }
                }
            }
            if internal && scoped {
                let uri = "/api/catalog/v2/search?attr=uses_credential.pg_main";
                let a = call(&f.app, request("GET", uri, Who::ReadSensitive, None)).await;
                assert_eq!(a.json()["items"][0]["path"], "ns/app", "{}", a.text());
                // The read-sensitive token is not a plain reader.
                let plain = "/api/catalog/v2/search?attr=labels.team";
                let a = call(&f.app, request("GET", plain, Who::ReadSensitive, None)).await;
                check(&a, Expect::V2(FORBIDDEN, "forbidden"), "plain search, rs");
                let a = call(&f.app, request("GET", plain, Who::Internal, None)).await;
                assert_eq!(a.status, StatusCode::OK, "{}", a.text());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// normalisation
// ---------------------------------------------------------------------------

fn bare_state(internal: Option<&str>) -> ApiState {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = open(dir.path());
    // The store's files stay open; the directory is removed when `dir` drops at the
    // end of this function, which the in-memory checks below never read again.
    ApiState::with_token(s, internal.map(str::to_string))
}

#[test]
fn scoped_tokens_default_unset_with_no_fallback() {
    let state = bare_state(Some(INTERNAL));
    assert!(state.configured(AuthClass::Internal));
    for class in [
        AuthClass::ReadSensitive,
        AuthClass::Publish,
        AuthClass::Admin,
    ] {
        assert!(!state.configured(class), "{class:?}");
    }
}

#[test]
fn blank_equal_or_shared_scoped_tokens_are_unconfigured() {
    let some = |s: &str| Some(s.to_string());
    let state = bare_state(Some(INTERNAL))
        .with_read_sensitive_token(some("   "))
        .with_publish_token(some(&format!(" {INTERNAL} ")))
        .with_admin_token(some(ADMIN));
    assert!(!state.configured(AuthClass::ReadSensitive), "blank");
    assert!(!state.configured(AuthClass::Publish), "equal to internal");
    assert!(state.configured(AuthClass::Admin));
    // Two scopes sharing one value: neither can be told apart, so both are off.
    let state = bare_state(Some(INTERNAL))
        .with_read_sensitive_token(some("shared-value"))
        .with_publish_token(some("shared-value "))
        .with_admin_token(some(ADMIN));
    assert!(!state.configured(AuthClass::ReadSensitive));
    assert!(!state.configured(AuthClass::Publish));
    assert!(state.configured(AuthClass::Admin));
    // Distinct values are all configured, the internal token still unrestricted.
    let state = bare_state(Some(INTERNAL))
        .with_read_sensitive_token(some(READ_SENSITIVE))
        .with_publish_token(some(PUBLISH))
        .with_admin_token(some(ADMIN));
    for class in AuthClass::ALL {
        assert!(state.configured(class), "{class:?}");
    }
}

/// A shared value is a wrong token everywhere: the sensitive lookup it would have
/// opened is 503 (its scope is unconfigured).
#[tokio::test]
async fn a_shared_scoped_value_opens_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path());
    seed(&mut s);
    let state = ApiState::with_token(s, Some(INTERNAL.into()))
        .with_read_sensitive_token(Some("shared".into()))
        .with_publish_token(Some("shared".into()));
    let app = router(state);
    let req = Request::builder()
        .uri("/api/catalog/by-attribute?name=uses_credential.pg_main")
        .header(header::AUTHORIZATION, "Bearer shared")
        .body(Body::empty())
        .expect("request");
    let a = call(&app, req).await;
    check(
        &a,
        Expect::V1(UNAVAILABLE, V1_READ_SENSITIVE_UNCONFIGURED),
        "shared",
    );
}

// ---------------------------------------------------------------------------
// the table, the router, and routes missing from the table
// ---------------------------------------------------------------------------

/// Both directions, for every template in the table: each listed method is served
/// (with the internal token, never a 405 or the router's empty 404), and every other
/// method on that template is a 405 (the router serves nothing the table lacks).
#[tokio::test]
async fn the_table_matches_what_the_router_serves() {
    let f = fixture(Config {
        internal: true,
        scoped: true,
        reads_open: false,
    });
    let methods = ["GET", "POST", "PUT", "PATCH", "DELETE"];
    for row in POLICY.iter() {
        let (uri, _) = sample(row);
        for method in methods {
            let listed = POLICY
                .iter()
                .any(|p| p.route == row.route && p.method == method);
            let body = matches!(method, "POST" | "PUT" | "PATCH").then(|| "{}".to_string());
            let a = call(&f.app, request(method, &uri, Who::Internal, body)).await;
            let what = format!("{method} {uri}: {} {}", a.status, a.text());
            if listed {
                assert_ne!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{what}");
                let empty_404 = a.status == StatusCode::NOT_FOUND && a.bytes.is_empty();
                assert!(!empty_404, "not routed: {what}");
            } else {
                assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{what}");
            }
        }
    }
    // PR 21b routed the two read-sensitive reads PR 21 reserved: the read-sensitive
    // bearer reaches their handlers (`ns/app` exists; the grant is `"*"`).
    for uri in [
        "/api/catalog/v2/rdeps/ns/app",
        "/api/catalog/v2/audit/ns/app",
    ] {
        let a = call(&f.app, request("GET", uri, Who::ReadSensitive, None)).await;
        assert_eq!(a.status, StatusCode::OK, "{uri}: {}", a.text());
    }
}

/// A v1 route the table does not list is denied by the v1 guard (403, fixed text, no
/// `Allow`), whatever the bearer.
#[tokio::test]
async fn a_v1_route_missing_from_the_table_is_denied() {
    let state = fixture(Config {
        internal: true,
        scoped: true,
        reads_open: false,
    })
    .state;
    let guard = || axum::middleware::from_fn_with_state(state.clone(), policy::v1_guard);
    let app: axum::Router = axum::Router::new()
        .route("/api/catalog/not-in-the-table", get(|| async { "served" }))
        .route_layer(guard());
    for who in EVERY_WHO {
        let uri = "/api/catalog/not-in-the-table";
        let a = call(&app, request("GET", uri, who, None)).await;
        assert_eq!(a.status, FORBIDDEN, "{who:?}");
        assert_eq!(a.text(), policy::V1_NOT_IN_POLICY, "{who:?}");
    }
    // A listed route passes on to its handler.
    let app: axum::Router = axum::Router::new()
        .route("/api/catalog/health", get(|| async { "served" }))
        .route_layer(guard());
    let a = call(
        &app,
        request("GET", "/api/catalog/health", Who::Nobody, None),
    )
    .await;
    assert_eq!(a.text(), "served");
    // A method the router serves on a listed template but the table does not list
    // never reaches its handler: the guard answers axum's own 405 (`Allow` added by
    // axum), whatever the bearer.
    let app: axum::Router = axum::Router::new()
        .route(
            "/api/catalog/health",
            get(|| async { "served" }).put(|| async { "PUT reached the handler" }),
        )
        .route_layer(guard());
    for who in EVERY_WHO {
        let a = call(&app, request("PUT", "/api/catalog/health", who, None)).await;
        assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{who:?}");
        assert!(a.bytes.is_empty(), "{who:?}: {}", a.text());
    }
}

/// ⚠ (Codex round-1 P1) **The v1 write check runs before any extractor.** An
/// unauthenticated v1 write whose body is malformed, of the wrong content type,
/// missing fields or oversized gets the v1 auth refusal — byte-identical to the
/// handler's (same status, body and content type) — never a body error.
#[tokio::test]
async fn v1_writes_are_refused_before_their_body_is_read() {
    let oversized = format!("{{\"name\": \"{}\"}}", "x".repeat(4 * 1024 * 1024));
    let bodies: [(Option<&str>, String); 5] = [
        (Some("application/json"), "{not json".into()),
        (Some("application/json"), "{}".into()),
        (None, r#"{"name":"probe"}"#.into()),
        (Some("text/plain"), "hello".into()),
        (Some("application/json"), oversized),
    ];
    for internal in [true, false] {
        let f = fixture(Config {
            internal,
            scoped: true,
            reads_open: false,
        });
        for row in POLICY.iter().filter(|r| r.rule == Rule::V1Write) {
            let (uri, _) = sample(row);
            for (content_type, body) in &bodies {
                for who in [Who::Nobody, Who::Wrong, Who::NotBearer, Who::Publish] {
                    let mut b = Request::builder().method(row.method).uri(&uri);
                    if let Some(value) = who.authorization() {
                        b = b.header(header::AUTHORIZATION, value);
                    }
                    if let Some(ct) = content_type {
                        b = b.header(header::CONTENT_TYPE, *ct);
                    }
                    let req = b.body(Body::from(body.clone())).expect("request");
                    let a = call(&f.app, req).await;
                    let what = format!(
                        "internal={internal} {} {uri} {who:?} {content_type:?}",
                        row.method
                    );
                    let expected = expect(row, who, f_cfg(internal));
                    check(&a, expected, &what);
                    assert_eq!(
                        a.headers
                            .get(header::CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok()),
                        Some("text/plain; charset=utf-8"),
                        "{what}"
                    );
                }
            }
        }
    }
}

fn f_cfg(internal: bool) -> Config {
    Config {
        internal,
        scoped: true,
        reads_open: false,
    }
}

/// A v2 route the table does not list is denied by the v2 guard (the uniform 403),
/// the internal token included; the internal token unset is still 503.
#[tokio::test]
async fn a_v2_route_missing_from_the_table_is_denied() {
    for cfg in [
        Config {
            internal: true,
            scoped: true,
            reads_open: true,
        },
        Config {
            internal: false,
            scoped: true,
            reads_open: false,
        },
    ] {
        let state = fixture(cfg).state;
        let app: axum::Router = axum::Router::new()
            .route(
                "/api/catalog/v2/not-in-the-table",
                get(|| async { "served" }),
            )
            .route_layer(axum::middleware::from_fn_with_state(
                state.clone(),
                catalog_api::v2::guard,
            ))
            .with_state(state);
        for who in EVERY_WHO {
            let uri = "/api/catalog/v2/not-in-the-table";
            let a = call(&app, request("GET", uri, who, None)).await;
            let expected = if cfg.internal {
                Expect::V2(FORBIDDEN, "forbidden")
            } else {
                Expect::V2(UNAVAILABLE, "unconfigured")
            };
            check(&a, expected, &format!("{cfg:?} {who:?}"));
        }
    }
}

// ---------------------------------------------------------------------------
// idempotency is keyed by scope
// ---------------------------------------------------------------------------

/// Strict standard base64 (RFC 4648, padded): the test's own encoder.
fn b64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(chunk[0]) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        for i in 0..4u32 {
            if i as usize <= chunk.len() {
                let sextet = (n >> (18 - 6 * i)) & 63;
                out.push(char::from(ABC[sextet as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// One `Idempotency-Key` under two scopes is two entries: the publish token's request
/// runs (a dedup, 200) instead of replaying the internal token's 201.
#[tokio::test]
async fn one_idempotency_key_under_two_scopes_never_replays_across_them() {
    let f = fixture(Config {
        internal: true,
        scoped: true,
        reads_open: false,
    });
    let body = json!({"resource_type": "playbook", "path": "ns/idem",
        "content_b64": b64(b"name: idem\n")})
    .to_string();
    let key = [("idempotency-key", "one-key")];
    let publish = "/api/catalog/v2/publish";
    let first = call(
        &f.app,
        request_with("POST", publish, Who::Internal, Some(body.clone()), &key),
    )
    .await;
    assert_eq!(first.status, StatusCode::CREATED, "{}", first.text());
    let other = call(
        &f.app,
        request_with("POST", publish, Who::Publish, Some(body.clone()), &key),
    )
    .await;
    assert_eq!(other.status, StatusCode::OK, "{}", other.text());
    assert_eq!(other.json()["deduplicated"], true, "{}", other.text());
    // The internal token's own entry still replays its first answer.
    let again = call(
        &f.app,
        request_with("POST", publish, Who::Internal, Some(body), &key),
    )
    .await;
    assert_eq!(again.status, StatusCode::CREATED, "{}", again.text());
    assert_eq!(again.bytes, first.bytes);
}
