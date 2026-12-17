//! **`rdeps` and `audit`, over HTTP** (PR 21b; design/unified-catalog.md §3.2,
//! §4.3, §6).
//!
//! The auth matrix of both routes × {no header, wrong bearer, not `Bearer`, internal,
//! read-sensitive, publish, admin} × {internal token set, unset} × {read-sensitive
//! scope configured, unconfigured} × `CATALOG_V2_READS_OPEN` {on, off}, implicit `HEAD`,
//! no `Allow` on any refusal, and auth before an invalid query or path. Then
//! namespaces (target granted / denied before any store access, a cross-namespace
//! dependent refusing the whole graph — with and without the role filter — `"*"`, and
//! the alias escapes), `rdeps`' parameters, role semantics, depth truncation and
//! constraint redaction, `audit` over a real store (event names, redaction, nullable
//! `at`, ordering, never a value), the uniform 404, and the v2 gate off/on giving
//! identical answers.
//!
//! The audit projection itself (every mapping, the exclusions, forged rows, the
//! 500-item cap) is unit-tested in `src/v2_sensitive.rs`; the role-filtered walk and
//! its node cap in `catalog-store` (`store/graph.rs`).

use axum::body::Body;
use axum::http::{header, HeaderMap, Request, StatusCode};
use catalog_api::{router, ApiState, NamespaceGrants};
use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{Attribute, AttributeValue, Constraint, DepRole, DependencySpec};
use catalog_model::{EntityRef, Lifecycle, Provenance, PublishRequest, Relation, RelationKind};
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use tower::ServiceExt;

const INTERNAL: &str = "rdeps-audit-internal-token";
const READ_SENSITIVE: &str = "rdeps-audit-read-sensitive-token";
const PUBLISH: &str = "rdeps-audit-publish-token";
const ADMIN: &str = "rdeps-audit-admin-token";
const ACTOR: &str = "token:seed";
/// A userinfo URL: credential-bearing free text, redacted on the way out.
const LEAK: &str = "https://user:hunter2@example.com/x";
const SECRET: &str = "hunter2";
/// An attribute value no answer may carry.
const VALUE: &str = "value-never-shown";
const REDACTED: &str = catalog_api::v2::REDACTED;

const OK: StatusCode = StatusCode::OK;
const BAD: StatusCode = StatusCode::BAD_REQUEST;
const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;
const NOT_FOUND: StatusCode = StatusCode::NOT_FOUND;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

/// Every scope granted every namespace.
const EVERY: &str = r#"{"read-sensitive": ["*"], "publish": ["*"], "admin": ["*"]}"#;
/// The read-sensitive scope granted `muno` only.
const MUNO: &str = r#"{"read-sensitive": ["muno"], "publish": ["*"], "admin": ["*"]}"#;

const RDEPS_CRED: &str = "/api/catalog/v2/rdeps/muno/cred";
const AUDIT_APP: &str = "/api/catalog/v2/audit/muno/app";

// ---------------------------------------------------------------------------
// fixture
// ---------------------------------------------------------------------------

fn open(dir: &Path, v2_writes: bool) -> CatalogStore {
    let cfg = StoreConfig::new(dir).with_v2_writes(v2_writes);
    CatalogStore::open(&cfg).expect("open store")
}

fn publish(s: &mut CatalogStore, path: &str, actor: &str) {
    let body = format!("name: {path}\n");
    let req = PublishRequest::new("playbook", path, body, MEDIA_TYPE_PLAYBOOK, actor)
        .expect("digestable");
    s.publish(req).expect("publish");
}

/// A declared, unpinned `depends_on` from `from@1` to `to` with `role`.
fn depends(from: &str, to: &str, role: DepRole) -> Relation {
    let spec = DependencySpec {
        constraint: Constraint::Any,
        role,
        optional: false,
        templated: false,
        via: LEAK.into(),
    };
    Relation::new(
        EntityRef::pinned("playbook", from, 1),
        EntityRef::latest("playbook", to),
        RelationKind::DependsOn(spec),
        Provenance::Declared,
    )
}

/// The same edge with a `tag` constraint that is credential-bearing free text.
fn with_leaky_tag(mut rel: Relation) -> Relation {
    if let RelationKind::DependsOn(spec) = &mut rel.kind {
        spec.constraint = Constraint::Tag(LEAK.into());
    }
    rel
}

const GRAPH: [&str; 6] = [
    "muno/cred",
    "muno/a",
    "muno/b",
    "muno/inv",
    "muno/top",
    "travel/x",
];

/// Seeded once per test (every path r1, gate on):
///
/// * the impact graph of `muno/cred`: `muno/a` uses it as a `credential` (tag
///   constraint = a userinfo URL), `muno/b` as a `child_playbook`, `muno/inv`
///   `invokes` it; upstream, `muno/top` depends on `muno/a` and `travel/x` on `muno/b`
///   (both `child_playbook`);
/// * `muno/app`'s history: published by a userinfo-URL actor, tag `prod` moved and
///   removed, `labels.team` set (v1, no actor), a `dataset` dependency on `travel/lib`
///   with a userinfo-URL tag constraint, yanked (reason and actor userinfo URLs, at
///   7), archived (at 5).
fn seed(dir: &Path) {
    let mut s = open(dir, true);
    for p in GRAPH {
        publish(&mut s, p, ACTOR);
    }
    publish(&mut s, "muno/app", LEAK);
    let edges = [
        with_leaky_tag(depends("muno/a", "muno/cred", DepRole::Credential)),
        depends("muno/b", "muno/cred", DepRole::ChildPlaybook),
        depends("muno/top", "muno/a", DepRole::ChildPlaybook),
        depends("travel/x", "muno/b", DepRole::ChildPlaybook),
        with_leaky_tag(depends("muno/app", "travel/lib", DepRole::Dataset)),
    ];
    for rel in edges {
        s.assert_relation(rel).expect("relation");
    }
    let invokes = Relation::new(
        EntityRef::pinned("playbook", "muno/inv", 1),
        EntityRef::latest("playbook", "muno/cred"),
        RelationKind::Invokes,
        Provenance::Declared,
    );
    s.assert_relation(invokes).expect("invokes");
    s.move_tag("muno/app", "prod", 1, None, ACTOR).expect("tag");
    s.remove_tag("muno/app", "prod", Some(1), ACTOR)
        .expect("untag");
    let team = Attribute::new(0, "labels.team", AttributeValue::Text(VALUE.into()));
    s.set_attribute("muno/app", team).expect("attribute");
    let yanked = Lifecycle::Yanked {
        reason: LEAK.into(),
    };
    let (reason, actor) = (Some(LEAK.to_string()), LEAK.to_string());
    s.transition_lifecycle("muno/app", 1, yanked, reason, actor, 7)
        .expect("yank");
    s.archive("muno/app", 1, 5).expect("archive");
}

#[derive(Clone, Copy, Debug)]
struct Config {
    internal: bool,
    scoped: bool,
    reads_open: bool,
}

const CONFIGURED: Config = Config {
    internal: true,
    scoped: true,
    reads_open: false,
};

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().expect("tempdir");
        seed(dir.path());
        Env { dir }
    }

    /// The app over the seeded store. One at a time: drop it before the next.
    fn app(&self, cfg: Config, grants: &str) -> axum::Router {
        self.app_with_gate(true, cfg, grants)
    }

    fn app_with_gate(&self, v2_writes: bool, cfg: Config, grants: &str) -> axum::Router {
        let s = open(self.dir.path(), v2_writes);
        let internal = cfg.internal.then(|| INTERNAL.to_string());
        let scoped = |t: &str| cfg.scoped.then(|| t.to_string());
        let grants = NamespaceGrants::parse(grants).expect("grants");
        let state = ApiState::with_token(s, internal)
            .with_read_sensitive_token(scoped(READ_SENSITIVE))
            .with_publish_token(scoped(PUBLISH))
            .with_admin_token(scoped(ADMIN))
            .with_v2_reads_open(cfg.reads_open)
            .with_token_namespaces(grants);
        router(state)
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
            Who::NotBearer => Some(format!("Token {READ_SENSITIVE}")),
            Who::Internal => Some(format!("Bearer {INTERNAL}")),
            Who::ReadSensitive => Some(format!("Bearer {READ_SENSITIVE}")),
            Who::Publish => Some(format!("Bearer {PUBLISH}")),
            Who::Admin => Some(format!("Bearer {ADMIN}")),
        }
    }
}

fn request(method: &str, uri: &str, who: Who) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(value) = who.authorization() {
        b = b.header(header::AUTHORIZATION, value);
    }
    b.body(Body::empty()).expect("request")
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

    fn json(&self) -> Value {
        let text = self.text();
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"))
    }

    fn code(&self) -> Option<String> {
        let v: Value = serde_json::from_slice(&self.bytes).ok()?;
        v["error"]["code"].as_str().map(str::to_string)
    }

    /// Assert a v2 error answer (`status`, `code`), never with `Allow`.
    fn error(&self, status: StatusCode, code: &str, what: &str) {
        let what = format!("{what}: {} {}", self.status, self.text());
        assert_eq!(self.status, status, "{what}");
        assert_eq!(self.code().as_deref(), Some(code), "{what}");
        assert!(self.headers.get(header::ALLOW).is_none(), "Allow on {what}");
    }

    fn ok(&self, what: &str) -> Value {
        assert_eq!(self.status, OK, "{what}: {}", self.text());
        self.json()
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

/// `GET uri` with the read-sensitive bearer.
async fn rs_get(app: &axum::Router, uri: &str) -> Answer {
    call(app, request("GET", uri, Who::ReadSensitive)).await
}

/// `GET uri` with the read-sensitive bearer, answered 200: its JSON.
async fn answered(app: &axum::Router, uri: &str) -> Value {
    rs_get(app, uri).await.ok(uri)
}

/// `GET uri` with the read-sensitive bearer, refused with `status` / `code`.
async fn refused(app: &axum::Router, uri: &str, status: StatusCode, code: &str) {
    rs_get(app, uri).await.error(status, code, uri);
}

/// What the alias escapes may be refused with (never an answer).
const ESCAPE_CODES: [&str; 3] = [
    "invalid_path",
    "percent_encoded_path",
    "namespace_forbidden",
];

fn string(v: &Value) -> String {
    v.as_str().expect("a JSON string").to_string()
}

fn node_paths(v: &Value) -> BTreeSet<String> {
    let nodes = v["nodes"].as_array().expect("nodes");
    nodes
        .iter()
        .map(|n| n["path"].as_str().expect("path").to_string())
        .collect()
}

fn set(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|p| p.to_string()).collect()
}

// ---------------------------------------------------------------------------
// auth
// ---------------------------------------------------------------------------

/// What `who` gets on a read-sensitive route's own method (`GET`/`HEAD`).
fn expected_get(who: Who, cfg: Config) -> (StatusCode, &'static str) {
    if !cfg.internal {
        (UNAVAILABLE, "unconfigured")
    } else if who == Who::ReadSensitive && cfg.scoped {
        (OK, "")
    } else if !cfg.scoped {
        (UNAVAILABLE, "scope_unconfigured")
    } else {
        (FORBIDDEN, "forbidden")
    }
}

/// The full matrix. `CATALOG_V2_READS_OPEN` never opens these routes, the internal
/// token is never accepted, and no refusal carries `Allow`. A method the routes do
/// not serve keeps the settled v2 rule: the internal token gets axum's empty 405 with
/// `Allow: GET,HEAD`, every other bearer the uniform 403 (so with the scope
/// unconfigured, `GET` is 503 while `POST` is 403 — documented).
#[tokio::test]
async fn the_auth_matrix_of_both_routes() {
    let env = Env::new();
    for internal in [true, false] {
        for scoped in [true, false] {
            for reads_open in [false, true] {
                let cfg = Config {
                    internal,
                    scoped,
                    reads_open,
                };
                let app = env.app(cfg, EVERY);
                for uri in [RDEPS_CRED, AUDIT_APP] {
                    for who in EVERY_WHO {
                        check_route(&app, uri, who, cfg).await;
                    }
                }
            }
        }
    }
}

async fn check_route(app: &axum::Router, uri: &str, who: Who, cfg: Config) {
    let (status, code) = expected_get(who, cfg);
    for method in ["GET", "HEAD"] {
        let a = call(app, request(method, uri, who)).await;
        let what = format!("{cfg:?} {method} {uri} {who:?}: {}", a.text());
        assert_eq!(a.status, status, "{what}");
        assert!(a.headers.get(header::ALLOW).is_none(), "Allow on {what}");
        if method == "HEAD" {
            assert!(a.bytes.is_empty(), "{what}");
        } else if status != OK {
            a.error(status, code, &what);
        }
    }
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        let a = call(app, request(method, uri, who)).await;
        let what = format!("{cfg:?} {method} {uri} {who:?}");
        if !cfg.internal {
            a.error(UNAVAILABLE, "unconfigured", &what);
        } else if who == Who::Internal {
            assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{what}");
            assert!(a.bytes.is_empty(), "{what}");
            let allow = a.headers.get(header::ALLOW).expect("Allow with a token");
            let allow = allow.to_str().expect("ASCII").replace(' ', "");
            let methods: BTreeSet<&str> = allow.split(',').collect();
            assert_eq!(methods, BTreeSet::from(["GET", "HEAD"]), "{what}");
        } else {
            a.error(FORBIDDEN, "forbidden", &what);
        }
    }
}

/// The edge check runs before any extractor: an invalid query, an escaped path or an
/// unknown target is refused for auth first (the same uniform answer), and only the
/// read-sensitive bearer learns that the request is malformed.
#[tokio::test]
async fn auth_comes_before_the_query_and_the_path() {
    let env = Env::new();
    let app = env.app(CONFIGURED, EVERY);
    let uris = [
        "/api/catalog/v2/rdeps/muno/cred?depth=99",
        "/api/catalog/v2/rdeps/muno/cred?nope=1",
        "/api/catalog/v2/rdeps/muno/cred?role=nonsense",
        "/api/catalog/v2/rdeps/%6duno/cred",
        "/api/catalog/v2/rdeps/muno/nothing",
        "/api/catalog/v2/audit/muno/app?limit=10",
        "/api/catalog/v2/audit/%6duno/app",
        "/api/catalog/v2/audit/muno/nothing",
    ];
    for uri in uris {
        for who in [Who::Nobody, Who::Wrong, Who::Internal, Who::Publish] {
            let a = call(&app, request("GET", uri, who)).await;
            a.error(FORBIDDEN, "forbidden", &format!("{uri} {who:?}"));
        }
    }
    let expected = [
        (BAD, "depth_too_large"),
        (BAD, "invalid_query"),
        (BAD, "invalid_role"),
        (BAD, "percent_encoded_path"),
        (NOT_FOUND, "not_found"),
        (BAD, "invalid_query"),
        (BAD, "percent_encoded_path"),
        (NOT_FOUND, "not_found"),
    ];
    for (uri, (status, code)) in uris.into_iter().zip(expected) {
        rs_get(&app, uri).await.error(status, code, uri);
    }
}

// ---------------------------------------------------------------------------
// rdeps
// ---------------------------------------------------------------------------

#[tokio::test]
async fn rdeps_parameters_are_strict_and_never_clamped() {
    let env = Env::new();
    let app = env.app(CONFIGURED, EVERY);
    let cases = [
        ("depth=33", "depth_too_large"),
        ("depth=0", "invalid_depth"),
        ("depth=x", "invalid_depth"),
        ("depth=-1", "invalid_depth"),
        ("depth=", "invalid_depth"),
        ("rev=0", "invalid_revision"),
        ("rev=x", "invalid_query"),
        ("rev=1&rev=1", "invalid_query"),
        ("depth=1&depth=1", "invalid_query"),
        ("role=", "invalid_role"),
        ("role=%20credential", "invalid_role"),
        ("role=Credential", "invalid_role"),
        ("role=secret", "invalid_role"),
        ("role=invokes", "invalid_role"),
        ("role=credential&role=credential", "invalid_role"),
        ("mode=locked", "invalid_query"),
        ("as_of=1", "invalid_query"),
        ("Depth=1", "invalid_query"),
    ];
    for (q, code) in cases {
        let uri = format!("{RDEPS_CRED}?{q}");
        rs_get(&app, &uri).await.error(BAD, code, &uri);
    }
    // Every role name is accepted.
    for role in DepRole::ALL {
        let uri = format!("{RDEPS_CRED}?role={}", role.as_str());
        rs_get(&app, &uri).await.ok(&uri);
    }
    // Defaults: every revision, depth 32.
    let v = rs_get(&app, RDEPS_CRED).await.ok("default");
    assert_eq!(v["depth_limit"], 32);
    assert_eq!(v["target"], json!({"path": "muno/cred", "revision": null}));
    let v = answered(&app, &format!("{RDEPS_CRED}?rev=1&depth=32")).await;
    assert_eq!(v["target"]["revision"], 1);
    // An unknown target, or an unregistered revision: the uniform 404.
    let missing = rs_get(&app, "/api/catalog/v2/rdeps/muno/nothing").await;
    missing.error(NOT_FOUND, "not_found", "unknown");
    let unregistered = rs_get(&app, &format!("{RDEPS_CRED}?rev=9")).await;
    unregistered.error(NOT_FOUND, "not_found", "rev=9");
    assert_eq!(missing.bytes, unregistered.bytes);
}

/// `role` filters only the edges adjacent to the target, then every upstream edge is
/// walked whatever its role. Constraints are redacted; no `via`, content or attribute
/// is ever in the answer.
#[tokio::test]
async fn rdeps_role_semantics_depth_and_redaction() {
    let env = Env::new();
    let app = env.app(CONFIGURED, EVERY);
    let all = answered(&app, RDEPS_CRED).await;
    assert_eq!(node_paths(&all), set(&GRAPH));
    assert_eq!(all["count"], 6, "{all}");
    assert_eq!(all["complete"], true, "{all}");

    let cred = answered(&app, &format!("{RDEPS_CRED}?role=credential")).await;
    assert_eq!(node_paths(&cred), set(&["muno/cred", "muno/a", "muno/top"]));
    let edges = cred["edges"].as_array().expect("edges");
    assert_eq!(edges.len(), 2, "{cred}");
    let top = edges.iter().find(|e| e["from"]["path"] == "muno/top");
    assert_eq!(
        top.map(|e| e["role"].clone()),
        Some(json!("child_playbook"))
    );

    let child = answered(&app, &format!("{RDEPS_CRED}?role=child_playbook")).await;
    assert_eq!(
        node_paths(&child),
        set(&["muno/cred", "muno/b", "travel/x"])
    );
    for role in ["dataset", "agent_tool", "tool_kind"] {
        let v = answered(&app, &format!("{RDEPS_CRED}?role={role}")).await;
        assert_eq!(v["count"], 1, "{v}");
        assert_eq!(v["edge_count"], 0, "{v}");
    }

    // depth=1: the direct dependents only, and the answer says it is truncated.
    let one = answered(&app, &format!("{RDEPS_CRED}?depth=1")).await;
    let want = set(&["muno/cred", "muno/a", "muno/b", "muno/inv"]);
    assert_eq!(node_paths(&one), want);
    assert_eq!(one["truncated"], true, "{one}");
    assert_eq!(one["complete"], false, "{one}");

    // The `tag` constraint (a userinfo URL) is redacted; `via` never appears.
    for v in [&all, &cred] {
        let text = v.to_string();
        assert!(!text.contains(SECRET), "{text}");
        assert!(text.contains(REDACTED), "{text}");
        assert!(!text.contains("\"via\""), "{text}");
    }
}

/// ADR-5: the target's namespace is checked before any store access, and a graph
/// that reaches outside the grant is refused whole (403, never a partial graph) —
/// with or without the role filter. `"*"` sees everything.
#[tokio::test]
async fn rdeps_namespaces() {
    let env = Env::new();
    let app = env.app(CONFIGURED, MUNO);
    let ns = "namespace_forbidden";
    // `travel/x` depends on `muno/b`: the unfiltered graph leaves the grant.
    refused(&app, RDEPS_CRED, FORBIDDEN, ns).await;
    let child = format!("{RDEPS_CRED}?role=child_playbook");
    refused(&app, &child, FORBIDDEN, ns).await;
    // Filtered (or shallow) so it stays inside: answered.
    let v = answered(&app, &format!("{RDEPS_CRED}?role=credential")).await;
    assert_eq!(node_paths(&v), set(&["muno/cred", "muno/a", "muno/top"]));
    answered(&app, &format!("{RDEPS_CRED}?depth=1")).await;
    // A target outside the grant: 403 before the store is read (an unknown path in
    // that namespace is the same 403, never the 404).
    for uri in [
        "/api/catalog/v2/rdeps/travel/x",
        "/api/catalog/v2/rdeps/travel/nothing",
    ] {
        refused(&app, uri, FORBIDDEN, ns).await;
    }
    drop(app);
    // `"*"`: the whole graph.
    let app = env.app(CONFIGURED, EVERY);
    assert_eq!(answered(&app, RDEPS_CRED).await["count"], 6);
    drop(app);
    // No entry for the scope: nothing.
    let app = env.app(CONFIGURED, r#"{"publish": ["*"]}"#);
    refused(&app, RDEPS_CRED, FORBIDDEN, ns).await;
}

/// The alias escapes, on both routes, for a token granted `muno` only: each is a
/// different namespace (403), an escaped path (400) or not a canonical path (400) —
/// never `muno`, never an answer.
#[tokio::test]
async fn alias_escapes_never_reach_the_granted_namespace() {
    let env = Env::new();
    let app = env.app(CONFIGURED, MUNO);
    for route in ["rdeps", "audit"] {
        let base = format!("/api/catalog/v2/{route}");
        let other_ns = [format!("{base}/MUNO/app"), format!("{base}/Muno/app")];
        for uri in other_ns {
            refused(&app, &uri, FORBIDDEN, "namespace_forbidden").await;
        }
        let escaped = [format!("{base}/%6duno/app"), format!("{base}/muno%20/app")];
        for uri in escaped {
            refused(&app, &uri, BAD, "percent_encoded_path").await;
        }
        let refused = [
            format!("{base}/muno/../travel/x"),
            format!("{base}/muno/app/"),
            format!("{base}/muno//app"),
            format!("{base}/%EF%BD%8D%EF%BD%95%EF%BD%8E%EF%BD%8F/app"),
            format!("{base}/mu%E2%80%8Bno/app"),
        ];
        for uri in refused {
            let a = rs_get(&app, &uri).await;
            let what = format!("{uri}: {} {}", a.status, a.text());
            assert_ne!(a.status, OK, "{what}");
            let code = a.code().unwrap_or_default();
            assert!(ESCAPE_CODES.contains(&code.as_str()), "{what}");
        }
    }
}

// ---------------------------------------------------------------------------
// audit
// ---------------------------------------------------------------------------

fn events(v: &Value) -> Vec<(String, String)> {
    let items = v["items"].as_array().expect("items");
    items
        .iter()
        .map(|i| (string(&i["stream"]), string(&i["event"])))
        .collect()
}

fn item<'a>(v: &'a Value, event: &str) -> &'a Value {
    let items = v["items"].as_array().expect("items");
    items
        .iter()
        .find(|i| i["event"] == event)
        .unwrap_or_else(|| panic!("no {event} in {v}"))
}

#[tokio::test]
async fn audit_maps_the_paths_history_without_values_or_free_text() {
    let env = Env::new();
    let app = env.app(CONFIGURED, EVERY);
    let v = answered(&app, AUDIT_APP).await;
    assert_eq!(v["path"], "muno/app");
    assert_eq!(v["complete"], true);
    assert_eq!(v["truncated_at"], Value::Null);
    let items = v["items"].as_array().expect("items");
    assert_eq!(v["count"], items.len());

    // c1, exactly (type-index, digest and semver rows are never events).
    let c1: Vec<String> = events(&v)
        .into_iter()
        .filter(|(s, _)| s == "c1")
        .map(|(_, e)| e)
        .collect();
    let want = [
        "catalog.registered",
        "catalog.version.lifecycle_changed",
        "catalog.archived",
    ];
    assert_eq!(c1, want);
    let reg = item(&v, "catalog.registered");
    assert_eq!(reg["actor"], REDACTED, "a userinfo-URL actor");
    assert_eq!(
        reg["at"],
        Value::Null,
        "a registration persists no timestamp"
    );
    assert_eq!(reg["revision"], 1);
    assert_eq!(reg["resource_type"], "playbook");
    let digest = reg["digest"].as_str().expect("digest");
    assert!(digest.starts_with("sha256:"), "{digest}");
    let yank = item(&v, "catalog.version.lifecycle_changed");
    assert_eq!(yank["at"], 7);
    assert_eq!(yank["actor"], REDACTED);
    assert_eq!(yank["details"]["from"], json!({"state": "published"}));
    let to = json!({"state": "yanked", "reason": REDACTED});
    assert_eq!(yank["details"]["to"], to);
    assert_eq!(yank["details"]["reason"], REDACTED);
    let archived = item(&v, "catalog.archived");
    assert_eq!(archived["at"], 5);
    assert_eq!(
        archived["actor"],
        Value::Null,
        "a v1 archive carries no actor"
    );

    // c2: the declared dependency, its tag constraint redacted.
    let dep = item(&v, "catalog.dependency.declared");
    assert_eq!(dep["stream"], "c2");
    assert_eq!(dep["revision"], 1);
    assert_eq!(
        dep["at"],
        Value::Null,
        "a declared edge persists no timestamp"
    );
    assert_eq!(dep["details"]["to"], "travel/lib");
    assert_eq!(dep["details"]["role"], "dataset");
    assert!(dep["details"].get("via").is_none(), "{dep}");

    // c3: the tag move and removal (name and revision only), the attribute (name and
    // value type only).
    let moved = item(&v, "catalog.tag.moved");
    assert_eq!(moved["details"], json!({"tag": "prod", "revision": 1}));
    assert_eq!(moved["actor"], ACTOR);
    let removed = item(&v, "catalog.tag.removed");
    assert_eq!(removed["details"], json!({"tag": "prod"}));
    let attr = item(&v, "catalog.attribute.set");
    let want = json!({"name": "labels.team", "lang": null, "value_type": "text"});
    assert_eq!(attr["details"], want);
    assert_eq!(attr["actor"], Value::Null, "a v1 write carries no actor");

    // Order: stream c1, c2, c3, then op_seq ascending within each.
    let keys: Vec<(String, u64)> = items
        .iter()
        .map(|i| (string(&i["stream"]), i["op_seq"].as_u64().expect("op_seq")))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    let text = v.to_string();
    for leaked in [SECRET, VALUE, "\"via\""] {
        assert!(!text.contains(leaked), "{leaked}: {text}");
    }
}

#[tokio::test]
async fn audit_takes_no_parameter_and_404s_uniformly() {
    let env = Env::new();
    let app = env.app(CONFIGURED, EVERY);
    for q in ["limit=10", "cursor=x", "as_of=1", "rev=1"] {
        refused(&app, &format!("{AUDIT_APP}?{q}"), BAD, "invalid_query").await;
    }
    let missing = rs_get(&app, "/api/catalog/v2/audit/muno/nothing").await;
    missing.error(NOT_FOUND, "not_found", "unknown");
    let rdeps_missing = rs_get(&app, "/api/catalog/v2/rdeps/muno/nothing").await;
    assert_eq!(missing.bytes, rdeps_missing.bytes, "one uniform 404");
    // A path seen only as a relation target has no history of its own.
    let target = rs_get(&app, "/api/catalog/v2/audit/travel/lib").await;
    target.error(NOT_FOUND, "not_found", "travel/lib");
}

#[tokio::test]
async fn audit_namespaces() {
    let env = Env::new();
    let app = env.app(CONFIGURED, MUNO);
    answered(&app, AUDIT_APP).await;
    for uri in [
        "/api/catalog/v2/audit/travel/x",
        "/api/catalog/v2/audit/travel/nothing",
    ] {
        refused(&app, uri, FORBIDDEN, "namespace_forbidden").await;
    }
}

/// `CATALOG_V2_WRITES` gates writes only: both reads answer byte-for-byte the same
/// with the gate off and on.
#[tokio::test]
async fn the_v2_gate_does_not_change_either_answer() {
    let env = Env::new();
    let uris = [
        RDEPS_CRED,
        "/api/catalog/v2/rdeps/muno/cred?role=credential&depth=2",
        "/api/catalog/v2/rdeps/muno/cred?rev=1",
        AUDIT_APP,
        "/api/catalog/v2/audit/muno/cred",
        "/api/catalog/v2/audit/muno/nothing",
    ];
    let mut answers: Vec<Vec<(StatusCode, Vec<u8>)>> = Vec::new();
    for gate in [true, false] {
        let app = env.app_with_gate(gate, CONFIGURED, EVERY);
        let mut these = Vec::new();
        for uri in uris {
            let a = rs_get(&app, uri).await;
            these.push((a.status, a.bytes));
        }
        answers.push(these);
    }
    assert_eq!(answers[0], answers[1]);
}
