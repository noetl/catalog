//! **The v2 write API, over HTTP** (roadmap PR 20a; design/unified-catalog.md §4.3, §6).
//!
//! Across routes: the auth matrix (every write route × {none, wrong, internal, admin},
//! with the admin token configured, unset, and equal to the internal token; the
//! internal token unset), no `Allow` on any refusal, the token checked and the v2
//! gate (off: 503, nothing appended to c1–c4) applied before the body is read, the
//! `system` namespace refused on every route, the route list checked against what the
//! router serves. Per route: publish (dedup, `expect_digest`, draft, a caller
//! revision, managed types, base64 strictness, the secret corpus never echoed),
//! import (the full matrix), tag compare-and-swap, lifecycle (illegal transitions,
//! the admin-only yank), pointers (the URI never echoed), lineage (all-or-nothing
//! preflight, the 100/101 cap), and `Idempotency-Key` (replay, 422, errors not
//! cached, 409 for a concurrent request with an in-flight key, one entry for
//! equivalent query spellings). The cache's eviction, TTL and reservation rules are
//! unit tests in `src/idempotency.rs`
//! (they take the clock as an argument); the strict base64 decoder's vectors are in
//! `src/b64.rs`; each secret detector is in `src/secret_scan.rs`.

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Request, StatusCode};
use catalog_api::v2::MAX_BODY_BYTES;
use catalog_api::v2_write::ROUTES;
use catalog_api::{router, ApiState, NamespaceGrants, SharedRepository};
use catalog_model::lifecycle::{MEDIA_TYPE_LOCK, MEDIA_TYPE_PLAYBOOK};
use catalog_model::{
    Attribute, AttributeValue, DatasetPointer, Entity, EntityRef, Lifecycle, Locator, Provenance,
    PublishRequest, Relation, RelationKind, ResourceType,
};
use catalog_store::{CatalogStore, StoreConfig, MANAGED_RESOURCE_TYPES};
use http_body_util::{BodyExt, Full};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

const TOKEN: &str = "v2-write-test-token";
const ADMIN: &str = "v2-write-admin-token";
const ACTOR: &str = "token:seed";

const OK: StatusCode = StatusCode::OK;
const CREATED: StatusCode = StatusCode::CREATED;
const BAD: StatusCode = StatusCode::BAD_REQUEST;
const FORBIDDEN: StatusCode = StatusCode::FORBIDDEN;
const NOT_FOUND: StatusCode = StatusCode::NOT_FOUND;
const CONFLICT: StatusCode = StatusCode::CONFLICT;
const UNAVAILABLE: StatusCode = StatusCode::SERVICE_UNAVAILABLE;

const GH_TOKEN: &str = "ghp_0123456789abcdefghijABCDEFGHIJ0123";
const ORDERS_URI: &str = "s3://bucket/ns/datasets/orders";

// ---------------------------------------------------------------------------
// fixture
// ---------------------------------------------------------------------------

fn open(dir: &Path, v2_writes: bool) -> CatalogStore {
    let cfg = StoreConfig::new(dir).with_v2_writes(v2_writes);
    CatalogStore::open(&cfg).expect("open store")
}

fn seed_publish(s: &mut CatalogStore, path: &str, content: &str) -> u32 {
    let req = PublishRequest::new("playbook", path, content, MEDIA_TYPE_PLAYBOOK, ACTOR)
        .expect("digestable");
    s.publish(req).expect("publish").revision
}

fn dataset_pointer(uri: &str) -> DatasetPointer {
    let mut p = DatasetPointer::new(Locator::parse(uri).expect("locator"));
    p.version_id = Some("1".into());
    p
}

/// The seed (gate on): `ns/app` r1, r2 (r2 **yanked**), `ns/job` r1, pointer
/// `ns/datasets/orders` r1, and a playbook at `ns/datasets/clash` (a pointer path
/// already holding another type).
fn seed(s: &mut CatalogStore) {
    assert_eq!(seed_publish(s, "ns/app", "name: app\nv: 1\n"), 1);
    assert_eq!(seed_publish(s, "ns/app", "name: app\nv: 2\n"), 2);
    let yanked = Lifecycle::Yanked {
        reason: "cve".into(),
    };
    s.transition_lifecycle("ns/app", 2, yanked, None, ACTOR.into(), 1)
        .expect("yank");
    seed_publish(s, "ns/job", "name: job\n");
    seed_publish(s, "ns/datasets/clash", "name: clash\n");
    let p = dataset_pointer(ORDERS_URI);
    s.register_pointer("dataset", "ns/datasets/orders", &p, ACTOR)
        .expect("pointer");
}

/// How the admin token is configured.
#[derive(Clone, Copy, Debug)]
enum AdminConfig {
    Distinct,
    Unset,
    EqualToInternal,
}

struct Fixture {
    app: axum::Router,
    store: SharedRepository,
    _dir: tempfile::TempDir,
}

fn build(v2_writes: bool, token: Option<&str>, admin: AdminConfig) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    seed(&mut s);
    drop(s);
    let s = open(dir.path(), v2_writes);
    let admin = match admin {
        AdminConfig::Distinct => Some(ADMIN.to_string()),
        AdminConfig::Unset => None,
        AdminConfig::EqualToInternal => token.map(str::to_string),
    };
    // PR 21: a scoped token touches no namespace unless `CATALOG_TOKEN_NAMESPACES`
    // grants it one; the admin yanks below are on `ns/...`, so the admin scope holds
    // every namespace here (tests/namespace_authz.rs covers the narrower grants).
    let every = NamespaceGrants::parse(r#"{"admin":["*"]}"#).expect("grants");
    let state = ApiState::with_token(s, token.map(str::to_string))
        .with_admin_token(admin)
        .with_token_namespaces(every);
    Fixture {
        store: state.store.clone(),
        app: router(state),
        _dir: dir,
    }
}

/// Gate on, internal and (distinct) admin tokens configured.
fn fixture() -> Fixture {
    build(true, Some(TOKEN), AdminConfig::Distinct)
}

// ---------------------------------------------------------------------------
// requests
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Auth {
    None,
    Wrong,
    Internal,
    Admin,
}

const EVERY_AUTH: [Auth; 4] = [Auth::None, Auth::Wrong, Auth::Internal, Auth::Admin];

fn with_auth(b: axum::http::request::Builder, auth: Auth) -> axum::http::request::Builder {
    match auth {
        Auth::None => b,
        Auth::Wrong => b.header(header::AUTHORIZATION, "Bearer not-the-token"),
        Auth::Internal => b.header(header::AUTHORIZATION, format!("Bearer {TOKEN}")),
        Auth::Admin => b.header(header::AUTHORIZATION, format!("Bearer {ADMIN}")),
    }
}

fn request_with(
    method: &str,
    uri: &str,
    auth: Auth,
    body: Option<String>,
    headers: &[(&str, &str)],
) -> Request<Body> {
    let mut b = with_auth(Request::builder().method(method).uri(uri), auth);
    for (name, value) in headers {
        b = b.header(*name, *value);
    }
    let Some(text) = body else {
        return b.body(Body::empty()).expect("request");
    };
    b = b.header(header::CONTENT_TYPE, "application/json");
    b.body(Body::from(text)).expect("request")
}

fn request(method: &str, uri: &str, auth: Auth, body: Option<String>) -> Request<Body> {
    request_with(method, uri, auth, body, &[])
}

fn post(uri: &str, auth: Auth, body: Value) -> Request<Body> {
    request("POST", uri, auth, Some(body.to_string()))
}

fn put(uri: &str, auth: Auth, body: Value) -> Request<Body> {
    request("PUT", uri, auth, Some(body.to_string()))
}

fn delete(uri: &str, auth: Auth) -> Request<Body> {
    request("DELETE", uri, auth, None)
}

const PUBLISH: &str = "/api/catalog/v2/publish";
const IMPORT: &str = "/api/catalog/v2/import";
const LIFECYCLE: &str = "/api/catalog/v2/lifecycle";
const POINTERS: &str = "/api/catalog/v2/pointers";
const LINEAGE: &str = "/api/catalog/v2/lineage/observed";

fn tags(path: &str) -> String {
    format!("/api/catalog/v2/tags/{path}")
}

/// Strict standard base64 (RFC 4648, padded): the test's own encoder.
fn b64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        let n = (u32::from(chunk[0]) << 16) | (u32::from(b1) << 8) | u32::from(b2);
        for i in 0..4u32 {
            if i as usize <= chunk.len() {
                let sextet = (n >> (18 - 6 * i)) & 63;
                out.push(char::from(ALPHABET[sextet as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn publish_body(path: &str, content: &str) -> Value {
    json!({
        "resource_type": "playbook",
        "path": path,
        "content_b64": b64(content.as_bytes()),
    })
}

fn import_body(path: &str, revision: u32, content: &str) -> Value {
    json!({
        "resource_type": "playbook",
        "path": path,
        "revision": revision,
        "content_b64": b64(content.as_bytes()),
        "source": "server:42",
    })
}

fn lineage_item(execution: i64, playbook: &str, pointer: &str, rev: u32) -> Value {
    json!({
        "execution_id": execution,
        "playbook": {"path": playbook, "revision": 1},
        "pointer": {"path": pointer, "revision": rev},
        "kind": "produces",
    })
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

    /// A v2 error: the status, the JSON `{error:{code,message}}` shape, and the code.
    fn error(&self, status: StatusCode, code: &str) -> Value {
        assert_eq!(self.status, status, "{}", self.text());
        let v = self.json();
        assert_eq!(v["error"]["code"], code, "{}", self.text());
        assert!(v["error"]["message"].is_string(), "{}", self.text());
        v
    }

    fn never_echoes(&self, needle: &str) {
        let text = self.text();
        assert!(!text.contains(needle), "{needle} echoed: {text}");
        for (name, value) in &self.headers {
            let v = String::from_utf8_lossy(value.as_bytes());
            assert!(!v.contains(needle), "{needle} echoed in {name}");
        }
    }
}

async fn call(app: &axum::Router, req: Request<Body>) -> Answer {
    let res = app.clone().oneshot(req).await.expect("response");
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    Answer {
        status,
        headers,
        bytes: bytes.to_vec(),
    }
}

/// This status and the JSON body.
async fn answers(app: &axum::Router, req: Request<Body>, status: StatusCode) -> Value {
    let a = call(app, req).await;
    assert_eq!(a.status, status, "{}", a.text());
    a.json()
}

/// A v2 error with this status and code.
async fn fails(app: &axum::Router, req: Request<Body>, st: StatusCode, code: &str) -> Answer {
    let a = call(app, req).await;
    a.error(st, code);
    a
}

/// `GET /api/catalog/v2/versions/{path}` (the PR 19 read), or `None` when the path
/// holds nothing.
async fn versions(app: &axum::Router, path: &str) -> Option<Value> {
    let uri = format!("/api/catalog/v2/versions/{path}");
    let a = call(app, request("GET", &uri, Auth::Internal, None)).await;
    match a.status {
        StatusCode::NOT_FOUND => None,
        StatusCode::OK => Some(a.json()),
        other => panic!("versions {path}: {other} {}", a.text()),
    }
}

/// One request per write route, with a body each route parses far enough to reach
/// its handler (`{}` is refused there, after auth and the gate).
fn one_request_per_route(auth: Auth) -> Vec<(String, Request<Body>)> {
    let empty = || Some("{}".to_string());
    vec![
        ("publish".into(), request("POST", PUBLISH, auth, empty())),
        ("import".into(), request("POST", IMPORT, auth, empty())),
        (
            "tag move".into(),
            request("PUT", &tags("ns/app"), auth, empty()),
        ),
        (
            "tag removal".into(),
            delete(&format!("{}?tag=prod&expected=none", tags("ns/app")), auth),
        ),
        (
            "lifecycle".into(),
            request("POST", LIFECYCLE, auth, empty()),
        ),
        ("pointers".into(), request("POST", POINTERS, auth, empty())),
        ("lineage".into(), request("POST", LINEAGE, auth, empty())),
    ]
}

/// The v2 read guard's 403 body, for byte comparison.
async fn read_refusal(app: &axum::Router) -> Vec<u8> {
    let uri = "/api/catalog/v2/resolve";
    let a = call(app, request("POST", uri, Auth::None, Some("{}".into()))).await;
    a.error(FORBIDDEN, "forbidden");
    a.bytes
}

// ---------------------------------------------------------------------------
// auth
// ---------------------------------------------------------------------------

/// Every write route × {none, wrong, internal, admin} with a distinct admin token:
/// none / wrong / admin are the v2 read guard's 403, byte for byte, with no `Allow`;
/// the internal token reaches the handler. (`/lifecycle` with the admin token is
/// reached too — the action decides, see the lifecycle tests.)
#[tokio::test]
async fn every_write_route_is_behind_the_internal_token() {
    let f = fixture();
    let refusal = read_refusal(&f.app).await;
    for auth in EVERY_AUTH {
        for (name, req) in one_request_per_route(auth) {
            let a = call(&f.app, req).await;
            let what = format!("{name} {auth:?}: {} {}", a.status, a.text());
            assert!(a.headers.get(header::ALLOW).is_none(), "{what}");
            let reached = auth == Auth::Internal || (auth == Auth::Admin && name == "lifecycle");
            if reached {
                assert!(
                    ![FORBIDDEN, UNAVAILABLE, NOT_FOUND].contains(&a.status),
                    "{what}"
                );
                assert_ne!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{what}");
            } else {
                assert_eq!(a.status, FORBIDDEN, "{what}");
                assert_eq!(a.bytes, refusal, "{what}: not the uniform refusal");
            }
        }
    }
}

/// **Deliberate (settled, owner decision):** the internal token
/// (`NOETL_INTERNAL_API_TOKEN`) unset means the deployment is unconfigured, and an
/// unconfigured deployment refuses **everything**: every write route is 503
/// `unconfigured` whatever the bearer — **the admin token included, even for an
/// admin yank with a correctly configured `CATALOG_TOKEN_ADMIN`** (there is no
/// admin-only fallback). Both the `{}` probes and fully valid bodies are refused,
/// and nothing is written.
#[tokio::test]
async fn an_unset_internal_token_refuses_every_write_with_503() {
    let f = build(true, None, AdminConfig::Distinct);
    for auth in EVERY_AUTH {
        for (name, req) in one_request_per_route(auth) {
            let a = call(&f.app, req).await;
            let what = format!("{name} {auth:?}");
            a.error(UNAVAILABLE, "unconfigured");
            assert!(a.headers.get(header::ALLOW).is_none(), "{what}");
        }
        for (method, uri, _, body) in valid_writes(Auth::Admin) {
            let req = request(method, &uri, auth, body.map(|b| b.to_string()));
            let a = call(&f.app, req).await;
            let what = format!("{method} {uri} {auth:?}: {}", a.text());
            assert_eq!(a.status, UNAVAILABLE, "{what}");
            a.error(UNAVAILABLE, "unconfigured");
        }
    }
    // The admin yank specifically: a configured admin token does not open it.
    let yank = json!({"path": "ns/app", "revision": 1, "to": "yanked", "reason": "x"});
    fails(
        &f.app,
        post(LIFECYCLE, Auth::Admin, yank),
        UNAVAILABLE,
        "unconfigured",
    )
    .await;
    // Nothing was written (checked on the store: the v2 reads are 503 here too).
    let s = f.store.lock().expect("lock");
    for path in ["ns/new", "ns/imp", "ns/datasets/new"] {
        assert!(
            s.latest(path).expect("read").is_none(),
            "{path} was written"
        );
    }
}

/// **PR 19 read change (sign-off note):** `/api/catalog/v2/lineage/observed` is a
/// write route now, so `GET` on it — which PR 19's `GET /lineage/{*path}` read
/// served as the lineage of a path named `observed` — is the router's empty **405**
/// (with `Allow: POST`) for an authenticated caller, and the uniform 403 without a
/// token. `observed` is a single segment, so it was never a canonical
/// `<namespace>/<name>` catalog path; any other single-segment lineage read is
/// unchanged.
#[tokio::test]
async fn get_lineage_observed_is_405_now() {
    let f = fixture();
    let a = call(&f.app, request("GET", LINEAGE, Auth::Internal, None)).await;
    assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{}", a.text());
    assert!(a.bytes.is_empty(), "{}", a.text());
    let allow = a
        .headers
        .get(header::ALLOW)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    assert!(allow.contains("POST"), "{allow}");
    assert!(!allow.contains("GET"), "{allow}");
    let a = call(&f.app, request("GET", LINEAGE, Auth::None, None)).await;
    a.error(FORBIDDEN, "forbidden");
    assert!(a.headers.get(header::ALLOW).is_none());
    // The PR 19 lineage read on a real path is unaffected.
    let uri = "/api/catalog/v2/lineage/ns/job?rev=1&direction=down";
    let a = call(&f.app, request("GET", uri, Auth::Internal, None)).await;
    assert_eq!(a.status, OK, "{}", a.text());
}

/// The admin token unset, or equal to the internal token: the admin action (a yank)
/// is 503 `admin_unconfigured` for every bearer that passes auth; the would-be admin
/// bearer is an ordinary wrong token everywhere (unset) or the internal token
/// (equal), never an admin.
#[tokio::test]
async fn an_unconfigured_admin_token_makes_the_yank_503() {
    let yank = || json!({"path": "ns/app", "revision": 1, "to": "yanked", "reason": "cve"});
    let deprecate = || json!({"path": "ns/app", "revision": 1, "to": "deprecated"});

    let f = build(true, Some(TOKEN), AdminConfig::Unset);
    let refusal = read_refusal(&f.app).await;
    let req = post(LIFECYCLE, Auth::Internal, yank());
    fails(&f.app, req, UNAVAILABLE, "admin_unconfigured").await;
    // The would-be admin bearer is just a wrong token, on every route.
    for (name, req) in one_request_per_route(Auth::Admin) {
        let a = call(&f.app, req).await;
        assert_eq!(a.status, FORBIDDEN, "{name}");
        assert_eq!(a.bytes, refusal, "{name}");
    }
    // Every other transition still works with the internal token.
    let a = answers(&f.app, post(LIFECYCLE, Auth::Internal, deprecate()), OK).await;
    assert_eq!(a["state"], "deprecated");

    let f = build(true, Some(TOKEN), AdminConfig::EqualToInternal);
    let req = post(LIFECYCLE, Auth::Internal, yank());
    fails(&f.app, req, UNAVAILABLE, "admin_unconfigured").await;
    let a = answers(&f.app, post(LIFECYCLE, Auth::Internal, deprecate()), OK).await;
    assert_eq!(a["state"], "deprecated");
    let v = versions(&f.app, "ns/app").await.expect("ns/app");
    assert_eq!(v["items"][0]["lifecycle"]["state"], "deprecated", "{v}");
}

/// On every write path, every method: an unauthenticated request is the guard's 403
/// with **no `Allow`** and one body whether the method is served or not; with the
/// token, an unserved method is axum's empty 405 (with `Allow`).
#[tokio::test]
async fn no_write_auth_refusal_carries_an_allow_header() {
    let f = fixture();
    let unconfigured = build(true, None, AdminConfig::Distinct);
    let methods = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
    let cases = [
        (&f.app, Auth::None, FORBIDDEN),
        (&f.app, Auth::Wrong, FORBIDDEN),
        (&unconfigured.app, Auth::None, UNAVAILABLE),
        (&unconfigured.app, Auth::Internal, UNAVAILABLE),
    ];
    let paths: BTreeSet<&str> = ROUTES.iter().map(|(_, p)| *p).collect();
    for path in paths {
        let uri = path.replace("{*path}", "ns/app");
        for (svc, auth, status) in cases {
            let mut first: Option<Vec<u8>> = None;
            for method in methods {
                let has_body = !matches!(method, "GET" | "HEAD" | "OPTIONS");
                let body = has_body.then(|| "{}".to_string());
                let a = call(svc, request(method, &uri, auth, body)).await;
                let what = format!("{method} {uri} {auth:?}: {} {}", a.status, a.text());
                assert_eq!(a.status, status, "{what}");
                assert!(a.headers.get(header::ALLOW).is_none(), "{what}");
                if method == "HEAD" {
                    continue;
                }
                let one = first.get_or_insert_with(|| a.bytes.clone());
                assert_eq!(&a.bytes, one, "{what}");
            }
        }
        let a = call(
            &f.app,
            request("PATCH", &uri, Auth::Internal, Some("{}".into())),
        )
        .await;
        assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "PATCH {uri}");
        assert!(a.bytes.is_empty(), "PATCH {uri}");
        assert!(a.headers.get(header::ALLOW).is_some(), "PATCH {uri}");
    }
}

/// A body that records whether anything ever polled a frame out of it.
fn tripwire(method: &str, uri: &str, auth: Auth, text: String) -> (Request<Body>, Arc<AtomicBool>) {
    let read = Arc::new(AtomicBool::new(false));
    let flag = read.clone();
    let body = Full::<Bytes>::from(text).map_frame(move |frame| {
        flag.store(true, Ordering::SeqCst);
        frame
    });
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    let req = with_auth(b, auth).body(Body::new(body)).expect("request");
    (req, read)
}

fn body_routes() -> Vec<(&'static str, String)> {
    vec![
        ("POST", PUBLISH.to_string()),
        ("POST", IMPORT.to_string()),
        ("PUT", tags("ns/app")),
        ("POST", LIFECYCLE.to_string()),
        ("POST", POINTERS.to_string()),
        ("POST", LINEAGE.to_string()),
    ]
}

/// Unauthenticated (and the admin token off `/lifecycle`): refused without the body
/// being read, an oversized one included.
#[tokio::test]
async fn the_token_is_checked_before_any_body_is_read() {
    let f = fixture();
    let huge = || "x".repeat(MAX_BODY_BYTES * 2);
    for auth in [Auth::None, Auth::Wrong, Auth::Admin] {
        for (method, uri) in body_routes() {
            if auth == Auth::Admin && uri == LIFECYCLE {
                continue;
            }
            let (req, read) = tripwire(method, &uri, auth, huge());
            let a = call(&f.app, req).await;
            a.error(FORBIDDEN, "forbidden");
            assert!(
                !read.load(Ordering::SeqCst),
                "{method} {uri}: body read before auth"
            );
        }
    }
    // The tripwire works: with the token the body is read (and capped).
    let (req, read) = tripwire("POST", PUBLISH, Auth::Internal, huge());
    fails(&f.app, req, StatusCode::PAYLOAD_TOO_LARGE, "body_too_large").await;
    assert!(read.load(Ordering::SeqCst));
}

// ---------------------------------------------------------------------------
// the gate
// ---------------------------------------------------------------------------

/// One probe op per dataset (c1, c2, c3, c4) through the v1 repository view; returns
/// each op's sequence (the same shape as the PR 19 probe; works with the gate off).
fn probe(store: &SharedRepository, n: &mut u32) -> [u64; 4] {
    *n += 1;
    let path = format!("probe/p{n}");
    let mut s = store.lock().expect("lock");
    let entity = Entity {
        resource_type: "probe".into(),
        path: path.clone(),
        version: 1,
        entity_id: 1,
        content: None,
        content_sha256: "0".repeat(64),
        archived_at: None,
        meta: None,
    };
    let edge = Relation::new(
        EntityRef::pinned("probe", &path, 1),
        EntityRef::latest("probe", "probe/target"),
        RelationKind::Invokes,
        Provenance::Declared,
    );
    let label = AttributeValue::Text("p".into());
    let attr = Attribute::new(1, "labels.probe", label);
    let ty = ResourceType::new(format!("probe_t{n}"), false, true);
    [
        s.register(entity).expect("c1"),
        s.assert_relation(edge).expect("c2"),
        s.set_attribute(&path, attr).expect("c3"),
        s.declare_type(ty).expect("c4"),
    ]
}

/// Valid requests, one per write route (each would append with the gate on).
fn valid_writes(auth_for_yank: Auth) -> Vec<(&'static str, String, Auth, Option<Value>)> {
    let pointer =
        serde_json::to_value(dataset_pointer("s3://bucket/ns/datasets/new")).expect("pointer json");
    vec![
        (
            "POST",
            PUBLISH.into(),
            Auth::Internal,
            Some(publish_body("ns/new", "a: 1\n")),
        ),
        (
            "POST",
            IMPORT.into(),
            Auth::Internal,
            Some(import_body("ns/imp", 1, "b: 1\n")),
        ),
        (
            "PUT",
            tags("ns/app"),
            Auth::Internal,
            Some(json!({"tag": "prod", "revision": 1, "expected": null})),
        ),
        // Removes the tag the PUT above created (gate on).
        (
            "DELETE",
            format!("{}?tag=prod&expected=1", tags("ns/app")),
            Auth::Internal,
            None,
        ),
        (
            "POST",
            LIFECYCLE.into(),
            Auth::Internal,
            Some(json!({"path": "ns/app", "revision": 1, "to": "deprecated"})),
        ),
        (
            "POST",
            LIFECYCLE.into(),
            auth_for_yank,
            Some(json!({"path": "ns/app", "revision": 1, "to": "yanked", "reason": "cve"})),
        ),
        (
            "POST",
            POINTERS.into(),
            Auth::Internal,
            Some(json!({
                "resource_type": "dataset",
                "path": "ns/datasets/new",
                "pointer": pointer,
            })),
        ),
        (
            "POST",
            LINEAGE.into(),
            Auth::Internal,
            Some(json!({"items": [lineage_item(7, "ns/job", "ns/datasets/orders", 1)]})),
        ),
    ]
}

/// Gate off: every write — valid, authenticated (the yank with the admin token) — is
/// 503 `v2_writes_disabled` **before its body is read**, and nothing is appended to
/// any dataset (c1–c4 probe sequences advance exactly as without the calls).
#[tokio::test]
async fn gate_off_refuses_every_write_before_the_body_and_appends_nothing() {
    let f = build(false, Some(TOKEN), AdminConfig::Distinct);
    let mut n = 0;
    let a = probe(&f.store, &mut n);
    let b = probe(&f.store, &mut n);
    for (method, uri, auth, body) in valid_writes(Auth::Admin) {
        let what = format!("{method} {uri}");
        match body {
            Some(body) => {
                let (req, read) = tripwire(method, &uri, auth, body.to_string());
                let a = call(&f.app, req).await;
                a.error(UNAVAILABLE, "v2_writes_disabled");
                assert!(
                    !read.load(Ordering::SeqCst),
                    "{what}: body read with the gate off"
                );
            }
            None => {
                let req = request(method, &uri, auth, None);
                fails(&f.app, req, UNAVAILABLE, "v2_writes_disabled").await;
            }
        }
    }
    // Auth still comes first: unauthenticated is 403, not the gate's 503.
    for (name, req) in one_request_per_route(Auth::None) {
        let a = call(&f.app, req).await;
        assert_eq!(a.status, FORBIDDEN, "{name}");
    }
    let c = probe(&f.store, &mut n);
    for i in 0..4 {
        assert_eq!(
            c[i] - b[i],
            b[i] - a[i],
            "a gated write appended to dataset {i}"
        );
    }
}

/// Gate on: the same valid writes succeed (the counterpart of the gate-off test).
#[tokio::test]
async fn gate_on_the_same_writes_succeed() {
    let f = fixture();
    for (method, uri, auth, body) in valid_writes(Auth::Admin) {
        let req = request(method, &uri, auth, body.map(|b| b.to_string()));
        let a = call(&f.app, req).await;
        let what = format!("{method} {uri}: {} {}", a.status, a.text());
        assert!(a.status.is_success(), "{what}");
    }
}

// ---------------------------------------------------------------------------
// refusals on every route
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_system_namespace_is_refused_on_every_write() {
    let f = fixture();
    let content = b64(b"name: x\n");
    let pointer = serde_json::to_value(dataset_pointer("s3://bucket/system/datasets/x"))
        .expect("pointer json");
    let reqs = vec![
        post(
            PUBLISH,
            Auth::Internal,
            json!({"resource_type": "playbook", "path": "system/x", "content_b64": content}),
        ),
        post(
            IMPORT,
            Auth::Internal,
            json!({"resource_type": "playbook", "path": "system/x", "revision": 1,
                   "content_b64": content, "source": "server:1"}),
        ),
        put(
            &tags("system/x"),
            Auth::Internal,
            json!({"tag": "prod", "revision": 1, "expected": null}),
        ),
        delete(
            &format!("{}?tag=prod&expected=none", tags("system/x")),
            Auth::Internal,
        ),
        post(
            LIFECYCLE,
            Auth::Internal,
            json!({"path": "system/x", "revision": 1, "to": "deprecated"}),
        ),
        post(
            LIFECYCLE,
            Auth::Admin,
            json!({"path": "system/x", "revision": 1, "to": "yanked", "reason": "x"}),
        ),
        post(
            POINTERS,
            Auth::Internal,
            json!({"resource_type": "dataset", "path": "system/datasets/x", "pointer": pointer}),
        ),
        post(
            LINEAGE,
            Auth::Internal,
            json!({"items": [lineage_item(1, "system/x", "ns/datasets/orders", 1)]}),
        ),
        post(
            LINEAGE,
            Auth::Internal,
            json!({"items": [lineage_item(1, "ns/job", "system/datasets/x", 1)]}),
        ),
    ];
    for req in reqs {
        let what = format!("{} {}", req.method(), req.uri());
        let a = call(&f.app, req).await;
        assert_eq!(a.status, BAD, "{what}: {}", a.text());
        assert_eq!(a.json()["error"]["code"], "system_namespace", "{what}");
    }
    assert!(versions(&f.app, "system/x").await.is_none());
}

#[tokio::test]
async fn managed_types_are_never_published_or_imported_generically() {
    let f = fixture();
    let content = b64(b"name: managed\n");
    for ty in MANAGED_RESOURCE_TYPES {
        let path = format!("ns/managed_{ty}");
        let body = json!({"resource_type": ty, "path": path, "content_b64": content});
        fails(
            &f.app,
            post(PUBLISH, Auth::Internal, body),
            BAD,
            "type_not_publishable",
        )
        .await;
        let body = json!({"resource_type": ty, "path": path, "content_b64": content,
                          "media_type": "application/json"});
        fails(
            &f.app,
            post(PUBLISH, Auth::Internal, body),
            BAD,
            "type_not_publishable",
        )
        .await;
        let body = json!({"resource_type": ty, "path": path, "revision": 1,
                          "content_b64": content, "source": "server:1"});
        fails(
            &f.app,
            post(IMPORT, Auth::Internal, body),
            BAD,
            "type_not_publishable",
        )
        .await;
        assert!(versions(&f.app, &path).await.is_none(), "{ty} was written");
    }
    // A managed media type under an ordinary resource type.
    let body = json!({"resource_type": "playbook", "path": "ns/lockish",
                      "content_b64": content, "media_type": MEDIA_TYPE_LOCK});
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "type_not_publishable",
    )
    .await;
}

/// The secret corpus: each is refused with 400 `inline_secret` before anything is
/// written, and no part of it comes back.
#[tokio::test]
async fn inline_secrets_are_refused_and_never_echoed() {
    let f = fixture();
    let long = "Q".repeat(300);
    let corpus: Vec<(String, &str)> = vec![
        (format!("note: {GH_TOKEN}\n"), GH_TOKEN),
        ("aws: ASIAIOSFODNN7EXAMPLE\n".into(), "ASIAIOSFODNN7EXAMPLE"),
        ("aws: AKIAIOSFODNN7EXAMPLE\n".into(), "AKIAIOSFODNN7EXAMPLE"),
        (
            "pat: github_pat_11ABCDEFG0123456789_abcdefghijklmnop\n".into(),
            "github_pat_11ABCDEFG",
        ),
        (
            "slack: xoxb-1234567890-abcdefghij\n".into(),
            "xoxb-1234567890",
        ),
        ("db:\n  password: hunter2\n".into(), "hunter2"),
        ("url: https://u:hunter2@h.example/x\n".into(), "hunter2"),
        (
            "url: https://h.example/x?X-Amz-Signature=deadbeefcafe\n".into(),
            "deadbeefcafe",
        ),
        (
            "key: \"-----BEGIN PRIVATE KEY-----\"\n".into(),
            "BEGIN PRIVATE",
        ),
        (format!("blob: {long}\n"), &long[..64]),
        // YAML comments: dropped by the parser, but stored verbatim, so scanned raw.
        (format!("name: app\n# token {GH_TOKEN}\n"), GH_TOKEN),
        (
            "name: app\n# -----BEGIN RSA PRIVATE KEY-----\n# MIIEowIBAAKCAQEA\n".into(),
            "MIIEowIBAAKCAQEA",
        ),
        // A credential-named key holding a list or a map of literals.
        ("password: [hunter2]\n".into(), "hunter2"),
        ("api_key: {v: zq-literal}\n".into(), "zq-literal"),
        // A long base64 run followed by other text inside one scalar.
        (format!("note: \"{long} trailing words\"\n"), &long[..64]),
    ];
    for (i, (content, needle)) in corpus.iter().enumerate() {
        let path = format!("ns/secret{i}");
        let req = post(PUBLISH, Auth::Internal, publish_body(&path, content));
        let a = fails(&f.app, req, BAD, "inline_secret").await;
        a.never_echoes(needle);
        let req = post(IMPORT, Auth::Internal, import_body(&path, 1, content));
        let a = fails(&f.app, req, BAD, "inline_secret").await;
        a.never_echoes(needle);
        assert!(
            versions(&f.app, &path).await.is_none(),
            "{path} was written"
        );
    }
    // Templates and references are not secrets.
    let fine = "password: \"{{ secret.pg }}\"\nclient_secret: vault://kv/app#v3\n";
    let req = post(PUBLISH, Auth::Internal, publish_body("ns/fine", fine));
    answers(&f.app, req, CREATED).await;

    // A commented-out credential assignment (the raw text is stored and served).
    let commented = "name: app\n# password: hunter2\n";
    let req = post(PUBLISH, Auth::Internal, publish_body("ns/cmt", commented));
    fails(&f.app, req, BAD, "inline_secret")
        .await
        .never_echoes("hunter2");
    let fine = "name: app\n# password: {{ keychain.x }}\n";
    let req = post(PUBLISH, Auth::Internal, publish_body("ns/cmt", fine));
    answers(&f.app, req, CREATED).await;

    // The publish `media_type` and the publish / import `semver`, stored verbatim.
    let aws = "AKIAIOSFODNN7EXAMPLE";
    let mut body = publish_body("ns/label1", "l: 1\n");
    body["semver"] = json!(format!("1.0.0-{aws}"));
    let a = fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "inline_secret",
    )
    .await;
    a.never_echoes(aws);
    let mut body = publish_body("ns/label2", "l: 2\n");
    body["resource_type"] = json!("schema");
    body["media_type"] = json!(format!("application/x.{GH_TOKEN}"));
    let a = fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "inline_secret",
    )
    .await;
    a.never_echoes(GH_TOKEN);
    let mut body = import_body("ns/label3", 1, "l: 3\n");
    body["semver"] = json!(format!("1.0.0+{aws}"));
    let a = fails(
        &f.app,
        post(IMPORT, Auth::Internal, body),
        BAD,
        "inline_secret",
    )
    .await;
    a.never_echoes(aws);
    for path in ["ns/label1", "ns/label2", "ns/label3"] {
        assert!(versions(&f.app, path).await.is_none(), "{path} was written");
    }
    let mut body = publish_body("ns/label1", "l: 1\n");
    body["semver"] = json!("1.0.0-rc.1");
    answers(&f.app, post(PUBLISH, Auth::Internal, body), CREATED).await;

    // A lifecycle reason.
    let reason = format!("leaked {GH_TOKEN}");
    let body = json!({"path": "ns/app", "revision": 1, "to": "yanked", "reason": reason});
    let a = fails(
        &f.app,
        post(LIFECYCLE, Auth::Admin, body),
        BAD,
        "inline_secret",
    )
    .await;
    a.never_echoes(GH_TOKEN);
    let v = versions(&f.app, "ns/app").await.expect("ns/app");
    assert_eq!(v["items"][0]["lifecycle"]["state"], "published", "{v}");

    // The actor header, on every route.
    for (method, uri, auth, body) in valid_writes(Auth::Admin) {
        let headers = [("x-noetl-actor", GH_TOKEN)];
        let req = request_with(method, &uri, auth, body.map(|b| b.to_string()), &headers);
        let a = call(&f.app, req).await;
        a.error(BAD, "inline_secret");
        a.never_echoes(GH_TOKEN);
    }

    // A string-form lineage execution id.
    let mut item = lineage_item(1, "ns/job", "ns/datasets/orders", 1);
    item["execution_id"] = json!(GH_TOKEN);
    let req = post(LINEAGE, Auth::Internal, json!({"items": [item]}));
    let a = fails(&f.app, req, BAD, "inline_secret").await;
    assert_eq!(a.json()["error"]["index"], 0);
    a.never_echoes(GH_TOKEN);
}

#[tokio::test]
async fn the_actor_header_is_validated() {
    let f = fixture();
    for bad in ["system:me", "SYSTEM:x", "   "] {
        let headers = [("x-noetl-actor", bad)];
        let body = Some(publish_body("ns/actor", "a: 1\n").to_string());
        let req = request_with("POST", PUBLISH, Auth::Internal, body, &headers);
        fails(&f.app, req, BAD, "invalid_actor").await;
    }
    // Over-long: `invalid_actor`, both for a value the base64 rule would also match
    // (the structural checks come first) and for one it would not.
    let long = "a".repeat(257);
    let long_mixed = format!("user:{}", "a-".repeat(126));
    assert_eq!(long_mixed.len(), 257);
    for value in [long.as_str(), long_mixed.as_str()] {
        let headers = [("x-noetl-actor", value)];
        let body = Some(publish_body("ns/actor", "a: 1\n").to_string());
        let req = request_with("POST", PUBLISH, Auth::Internal, body, &headers);
        fails(&f.app, req, BAD, "invalid_actor").await;
    }
    // Exactly 256 bytes is well formed, so the secret scan decides: a 256-character
    // base64 run is a bare key body (`inline_secret`).
    let key_body = "A".repeat(256);
    let headers = [("x-noetl-actor", key_body.as_str())];
    let body = Some(publish_body("ns/actor", "a: 1\n").to_string());
    let req = request_with("POST", PUBLISH, Auth::Internal, body, &headers);
    fails(&f.app, req, BAD, "inline_secret").await;
    assert!(versions(&f.app, "ns/actor").await.is_none());
    let headers = [("x-noetl-actor", "user:alice")];
    let body = Some(publish_body("ns/actor", "a: 1\n").to_string());
    let req = request_with("POST", PUBLISH, Auth::Internal, body, &headers);
    answers(&f.app, req, CREATED).await;
}

// ---------------------------------------------------------------------------
// publish
// ---------------------------------------------------------------------------

#[tokio::test]
async fn publish_allocates_dedups_and_checks_expect_digest() {
    let f = fixture();
    let content = "name: pub\nv: 1\n";
    let req = post(PUBLISH, Auth::Internal, publish_body("ns/pub", content));
    let first = answers(&f.app, req, CREATED).await;
    assert_eq!(first["path"], "ns/pub");
    assert_eq!(first["revision"], 1);
    assert_eq!(first["deduplicated"], false);
    let digest = first["digest"].as_str().expect("digest").to_string();
    assert!(digest.starts_with("sha256:"), "{digest}");

    // The same content again: the recorded revision, 200, deduplicated.
    let req = post(PUBLISH, Auth::Internal, publish_body("ns/pub", content));
    let again = answers(&f.app, req, OK).await;
    assert_eq!(again["revision"], 1);
    assert_eq!(again["deduplicated"], true);
    assert_eq!(again["digest"], digest.as_str());

    // expect_digest: a match publishes; a mismatch is 409 and writes nothing.
    let mut body = publish_body("ns/pub", "name: pub\nv: 2\n");
    body["expect_digest"] = json!(digest);
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        CONFLICT,
        "digest_mismatch",
    )
    .await;
    let v = versions(&f.app, "ns/pub").await.expect("ns/pub");
    assert_eq!(v["count"], 1, "{v}");
    let mut body = publish_body("ns/pub2", content);
    body["expect_digest"] = json!(digest);
    answers(&f.app, post(PUBLISH, Auth::Internal, body), CREATED).await;
    let mut body = publish_body("ns/pub3", content);
    body["expect_digest"] = json!("sha256:XYZ");
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "invalid_digest",
    )
    .await;

    // A semver label is recorded.
    let mut body = publish_body("ns/pub", "name: pub\nv: 3\n");
    body["semver"] = json!("1.4.2");
    let r = answers(&f.app, post(PUBLISH, Auth::Internal, body), CREATED).await;
    assert_eq!(r["revision"], 2);
    let v = versions(&f.app, "ns/pub").await.expect("ns/pub");
    assert_eq!(v["items"][1]["semver"], "1.4.2", "{v}");
    let mut body = publish_body("ns/pub", "name: pub\nv: 4\n");
    body["semver"] = json!("^1.4");
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "invalid_semver",
    )
    .await;
}

#[tokio::test]
async fn publish_refuses_draft_a_caller_revision_and_unknown_fields() {
    let f = fixture();
    let mut body = publish_body("ns/draft", "a: 1\n");
    body["lifecycle"] = json!("draft");
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "unsupported_lifecycle",
    )
    .await;
    let mut body = publish_body("ns/draft", "a: 1\n");
    body["revision"] = json!(3);
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "invalid_body",
    )
    .await;
    let mut body = publish_body("ns/draft", "a: 1\n");
    body["source"] = json!("server:1");
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "invalid_body",
    )
    .await;
    assert!(versions(&f.app, "ns/draft").await.is_none());
    let mut body = publish_body("ns/draft", "a: 1\n");
    body["lifecycle"] = json!("published");
    answers(&f.app, post(PUBLISH, Auth::Internal, body), CREATED).await;
    // A type without a default media type needs one.
    let body = json!({"resource_type": "custom", "path": "ns/custom",
                      "content_b64": b64(b"a: 1\n")});
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "missing_media_type",
    )
    .await;
}

#[tokio::test]
async fn content_b64_is_strict_and_the_content_utf8() {
    let f = fixture();
    let good = b64(b"a: 1\n");
    let bad = [
        good.trim_end_matches('=').to_string(),
        format!(" {good}"),
        format!("{}\n{}", &good[..4], &good[4..]),
        good.replace('+', "-").replace('/', "_") + "-_",
        "YQ=".to_string(),
        "YR==".to_string(),
        "Y===".to_string(),
        "!!!!".to_string(),
    ];
    for content_b64 in bad {
        let body = json!({"resource_type": "playbook", "path": "ns/b64",
                          "content_b64": content_b64});
        fails(
            &f.app,
            post(PUBLISH, Auth::Internal, body),
            BAD,
            "invalid_content_b64",
        )
        .await;
    }
    let body = json!({"resource_type": "playbook", "path": "ns/b64", "content_b64": "/w=="});
    fails(
        &f.app,
        post(PUBLISH, Auth::Internal, body),
        BAD,
        "invalid_content",
    )
    .await;
    assert!(versions(&f.app, "ns/b64").await.is_none());
    let body = json!({"resource_type": "playbook", "path": "ns/b64", "content_b64": good});
    answers(&f.app, post(PUBLISH, Auth::Internal, body), CREATED).await;
}

// ---------------------------------------------------------------------------
// import
// ---------------------------------------------------------------------------

#[tokio::test]
async fn import_matrix() {
    let f = fixture();
    let req = post(IMPORT, Auth::Internal, import_body("ns/imp", 1, "v: 1\n"));
    let a = answers(&f.app, req, CREATED).await;
    assert_eq!(
        (a["revision"].clone(), a["deduplicated"].clone()),
        (json!(1), json!(false))
    );
    // Replay: the same content at the same revision.
    let req = post(IMPORT, Auth::Internal, import_body("ns/imp", 1, "v: 1\n"));
    let a = answers(&f.app, req, OK).await;
    assert_eq!(a["deduplicated"], true);
    // Collision: other content at a recorded revision.
    let req = post(
        IMPORT,
        Auth::Internal,
        import_body("ns/imp", 1, "v: zq-collide\n"),
    );
    let a = fails(&f.app, req, CONFLICT, "revision_collision").await;
    a.never_echoes("zq-collide");
    // Gap: past the next expected revision; the expected one is a number.
    let req = post(IMPORT, Auth::Internal, import_body("ns/imp", 3, "v: 3\n"));
    let a = fails(&f.app, req, CONFLICT, "import_gap").await;
    assert_eq!(a.json()["error"]["expected_revision"], 2);
    // In order: accepted.
    let req = post(IMPORT, Auth::Internal, import_body("ns/imp", 2, "v: 2\n"));
    answers(&f.app, req, CREATED).await;
    let v = versions(&f.app, "ns/imp").await.expect("ns/imp");
    assert_eq!(v["count"], 2, "{v}");

    // Refused shapes.
    let req = post(IMPORT, Auth::Internal, import_body("ns/imp0", 0, "v: 0\n"));
    fails(&f.app, req, BAD, "invalid_revision").await;
    for source in ["api", "server:0", "server:abc", "server:", "git:x", " "] {
        let mut body = import_body("ns/imp2", 1, "v: 1\n");
        body["source"] = json!(source);
        fails(
            &f.app,
            post(IMPORT, Auth::Internal, body),
            BAD,
            "invalid_source",
        )
        .await;
    }
    // Any presence of `archived_at` is refused, an explicit `null` included.
    for archived_at in [json!(5), Value::Null, json!("2026-01-01T00:00:00Z")] {
        let mut body = import_body("ns/imp2", 1, "v: 1\n");
        body["archived_at"] = archived_at;
        let req = post(IMPORT, Auth::Internal, body);
        fails(&f.app, req, BAD, "archived_import_not_supported").await;
    }
    // `lifecycle`: absent or exactly "published"; `null`, `draft` and non-strings
    // are refused.
    for lifecycle in [json!("draft"), Value::Null, json!(1), json!("yanked")] {
        let mut body = import_body("ns/imp2", 1, "v: 1\n");
        body["lifecycle"] = lifecycle;
        fails(
            &f.app,
            post(IMPORT, Auth::Internal, body),
            BAD,
            "unsupported_lifecycle",
        )
        .await;
    }
    // Only playbook and tool can be imported (the body has no `media_type`).
    let mut body = import_body("ns/imp_custom", 1, "v: 1\n");
    body["resource_type"] = json!("custom");
    fails(
        &f.app,
        post(IMPORT, Auth::Internal, body),
        BAD,
        "missing_media_type",
    )
    .await;
    let mut body = import_body("ns/imp2", 1, "v: 1\n");
    body.as_object_mut().expect("object").remove("source");
    fails(
        &f.app,
        post(IMPORT, Auth::Internal, body),
        BAD,
        "invalid_body",
    )
    .await;
    assert!(versions(&f.app, "ns/imp2").await.is_none());
    // The admin token is not an import token.
    let req = post(IMPORT, Auth::Admin, import_body("ns/imp3", 1, "v: 1\n"));
    fails(&f.app, req, FORBIDDEN, "forbidden").await;
}

// ---------------------------------------------------------------------------
// tags
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tags_are_compare_and_swap() {
    let f = fixture();
    let app_tags = tags("ns/app");
    let move_to = |rev: u32, expected: Value| {
        let body = json!({"tag": "prod", "revision": rev, "expected": expected});
        put(&app_tags, Auth::Internal, body)
    };

    // Create-only.
    let a = answers(&f.app, move_to(1, Value::Null), OK).await;
    assert_eq!(a, json!({"previous": null, "current": 1, "changed": true}));
    fails(&f.app, move_to(1, Value::Null), CONFLICT, "tag_conflict").await;
    // The no-op with a matching `expected`.
    let a = answers(&f.app, move_to(1, json!(1)), OK).await;
    assert_eq!(a["changed"], false);
    // A stale `expected`.
    fails(&f.app, move_to(1, json!(7)), CONFLICT, "tag_conflict").await;
    // Onto a yanked revision: refused as such.
    fails(&f.app, move_to(2, json!(1)), CONFLICT, "invalid_target").await;
    // `expected` is required; bad values are 400.
    let body = json!({"tag": "prod", "revision": 1});
    fails(
        &f.app,
        put(&app_tags, Auth::Internal, body),
        BAD,
        "invalid_body",
    )
    .await;
    fails(&f.app, move_to(1, json!("1")), BAD, "invalid_expected").await;
    fails(&f.app, move_to(0, json!(1)), BAD, "invalid_revision").await;
    // Unknown path or revision.
    let body = json!({"tag": "prod", "revision": 1, "expected": null});
    let req = put(&tags("ns/nothing"), Auth::Internal, body);
    fails(&f.app, req, NOT_FOUND, "not_found").await;
    fails(&f.app, move_to(9, json!(1)), NOT_FOUND, "not_found").await;
    let v = versions(&f.app, "ns/app").await.expect("ns/app");
    assert_eq!(v["tags"], json!({"prod": 1}), "{v}");

    // Removal.
    let rm = |q: &str| delete(&format!("{app_tags}?{q}"), Auth::Internal);
    fails(
        &f.app,
        rm("tag=prod&expected=none"),
        CONFLICT,
        "tag_conflict",
    )
    .await;
    fails(&f.app, rm("tag=prod"), BAD, "invalid_expected").await;
    fails(&f.app, rm("tag=prod&expected=01"), BAD, "invalid_expected").await;
    fails(&f.app, rm("expected=1"), BAD, "missing_tag").await;
    fails(
        &f.app,
        rm("tag=prod&expected=1&force=1"),
        BAD,
        "invalid_query",
    )
    .await;
    let a = answers(&f.app, rm("tag=prod&expected=1"), OK).await;
    assert_eq!(a, json!({"previous": 1, "current": null, "changed": true}));
    fails(&f.app, rm("tag=prod&expected=1"), CONFLICT, "tag_conflict").await;
    let a = answers(&f.app, rm("tag=prod&expected=none"), OK).await;
    assert_eq!(a["changed"], false);
    let v = versions(&f.app, "ns/app").await.expect("ns/app");
    assert_eq!(v["tags"], json!({}), "{v}");
}

// ---------------------------------------------------------------------------
// lifecycle
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lifecycle_transitions_and_the_admin_only_yank() {
    let f = fixture();
    let to = |state: &str| json!({"path": "ns/app", "revision": 1, "to": state});
    let a = answers(
        &f.app,
        post(LIFECYCLE, Auth::Internal, to("deprecated")),
        OK,
    )
    .await;
    assert_eq!(
        a,
        json!({"path": "ns/app", "revision": 1, "state": "deprecated"})
    );
    let req = post(LIFECYCLE, Auth::Internal, to("deprecated"));
    fails(&f.app, req, CONFLICT, "illegal_transition").await;
    answers(&f.app, post(LIFECYCLE, Auth::Internal, to("published")), OK).await;
    let req = post(LIFECYCLE, Auth::Internal, to("draft"));
    fails(&f.app, req, BAD, "unsupported_lifecycle").await;
    fails(
        &f.app,
        post(LIFECYCLE, Auth::Internal, to("gone")),
        BAD,
        "invalid_lifecycle",
    )
    .await;
    // The admin token is for the yank only.
    let req = post(LIFECYCLE, Auth::Admin, to("deprecated"));
    fails(&f.app, req, FORBIDDEN, "forbidden").await;
    // An unknown revision; `at` is the server's (a caller `at` is an unknown field).
    let body = json!({"path": "ns/app", "revision": 9, "to": "deprecated"});
    fails(
        &f.app,
        post(LIFECYCLE, Auth::Internal, body),
        NOT_FOUND,
        "not_found",
    )
    .await;
    let body = json!({"path": "ns/app", "revision": 1, "to": "deprecated", "at": 5});
    fails(
        &f.app,
        post(LIFECYCLE, Auth::Internal, body),
        BAD,
        "invalid_body",
    )
    .await;

    // The yank: the internal token is 403 (the uniform auth body) before any store
    // work, even for an unknown revision; the admin token yanks.
    let refusal = read_refusal(&f.app).await;
    let yank = |rev: u32| json!({"path": "ns/app", "revision": rev, "to": "yanked", "reason": "CVE-2026-1"});
    for rev in [1, 99] {
        let a = call(&f.app, post(LIFECYCLE, Auth::Internal, yank(rev))).await;
        assert_eq!(a.status, FORBIDDEN, "{}", a.text());
        assert_eq!(a.bytes, refusal);
    }
    let v = versions(&f.app, "ns/app").await.expect("ns/app");
    assert_eq!(v["items"][0]["lifecycle"]["state"], "published", "{v}");
    let body = json!({"path": "ns/app", "revision": 1, "to": "yanked"});
    fails(
        &f.app,
        post(LIFECYCLE, Auth::Admin, body),
        BAD,
        "missing_reason",
    )
    .await;
    let a = answers(&f.app, post(LIFECYCLE, Auth::Admin, yank(1)), OK).await;
    assert_eq!(a["state"], "yanked");
    assert!(a.get("reason").is_none(), "the reason is echoed: {a}");
    let v = versions(&f.app, "ns/app").await.expect("ns/app");
    assert_eq!(v["items"][0]["lifecycle"]["state"], "yanked", "{v}");
    // Yanked is terminal.
    let req = post(LIFECYCLE, Auth::Admin, yank(1));
    fails(&f.app, req, CONFLICT, "illegal_transition").await;
    let req = post(LIFECYCLE, Auth::Internal, to("published"));
    fails(&f.app, req, CONFLICT, "illegal_transition").await;
}

// ---------------------------------------------------------------------------
// pointers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pointer_registration_never_echoes_the_uri() {
    let f = fixture();
    let uri = "s3://bucket-zq9/ns/datasets/fresh";
    let pointer = serde_json::to_value(dataset_pointer(uri)).expect("pointer json");
    let body = json!({"resource_type": "dataset", "path": "ns/datasets/fresh",
                      "pointer": pointer});
    let a = call(&f.app, post(POINTERS, Auth::Internal, body.clone())).await;
    assert_eq!(a.status, CREATED, "{}", a.text());
    a.never_echoes("bucket-zq9");
    let v = a.json();
    assert_eq!(v["revision"], 1);
    assert_eq!(v["deduplicated"], false);
    assert!(v["uri_hash"].is_string(), "{v}");
    assert!(v.get("uri").is_none() && v.get("pointer").is_none(), "{v}");
    let a = call(&f.app, post(POINTERS, Auth::Internal, body)).await;
    assert_eq!(a.status, OK, "{}", a.text());
    assert_eq!(a.json()["deduplicated"], true);
    a.never_echoes("bucket-zq9");

    // Inline credentials in the pointer: refused on decode, never echoed.
    let mut pointer = pointer_json("s3://bucket-zq9/ns/datasets/x");
    pointer["version_id"] = json!("https://alice:hunter2@h.example/v");
    let body = json!({"resource_type": "dataset", "path": "ns/datasets/x", "pointer": pointer});
    let a = fails(
        &f.app,
        post(POINTERS, Auth::Internal, body),
        BAD,
        "invalid_pointer",
    )
    .await;
    a.never_echoes("hunter2");
    a.never_echoes("bucket-zq9");
    // A pointer at a path that already holds another type.
    let pointer = pointer_json("s3://bucket-zq9/ns/datasets/clash");
    let body = json!({"resource_type": "dataset", "path": "ns/datasets/clash",
                      "pointer": pointer});
    let a = call(&f.app, post(POINTERS, Auth::Internal, body)).await;
    assert_eq!(a.status, CONFLICT, "{}", a.text());
    a.never_echoes("bucket-zq9");
    // A pointer type at a non-pointer path.
    let pointer = pointer_json("s3://bucket-zq9/ns/x");
    let body = json!({"resource_type": "dataset", "path": "ns/plain", "pointer": pointer});
    fails(
        &f.app,
        post(POINTERS, Auth::Internal, body),
        BAD,
        "invalid_pointer",
    )
    .await;
}

fn pointer_json(uri: &str) -> Value {
    serde_json::to_value(dataset_pointer(uri)).expect("pointer json")
}

// ---------------------------------------------------------------------------
// lineage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lineage_batches_are_validated_all_or_nothing() {
    let f = fixture();
    let good = lineage_item(8, "ns/job", "ns/datasets/orders", 1);
    // Item 1 names an unregistered pointer revision: refused with its index, and item
    // 0 is not appended either.
    let bad = lineage_item(8, "ns/job", "ns/datasets/orders", 9);
    let req = post(LINEAGE, Auth::Internal, json!({"items": [good, bad]}));
    let a = call(&f.app, req).await;
    assert!([BAD, NOT_FOUND].contains(&a.status), "{}", a.text());
    assert_eq!(a.json()["error"]["index"], 1, "{}", a.text());
    // A source that is not a playbook (the pointer itself): also refused whole.
    let wrong_source = lineage_item(8, "ns/datasets/orders", "ns/datasets/orders", 1);
    let req = post(
        LINEAGE,
        Auth::Internal,
        json!({"items": [good, wrong_source]}),
    );
    let a = call(&f.app, req).await;
    assert!(a.status.is_client_error(), "{}", a.text());
    assert_eq!(a.json()["error"]["index"], 1);
    // Item 0 alone now: changed (so nothing was appended above), then a replay.
    let req = post(LINEAGE, Auth::Internal, json!({"items": [good]}));
    let a = answers(&f.app, req, OK).await;
    assert_eq!(a["count"], 1);
    assert_eq!(a["items"][0]["changed"], true, "{a}");
    let req = post(LINEAGE, Auth::Internal, json!({"items": [good, good]}));
    let a = answers(&f.app, req, OK).await;
    assert_eq!(
        a["items"],
        json!([{"changed": false, "reverse_repaired": false},
                                  {"changed": false, "reverse_repaired": false}])
    );
    // The edge is readable through the PR 19 lineage read.
    let uri = "/api/catalog/v2/lineage/ns/job?rev=1&direction=down";
    let a = call(&f.app, request("GET", uri, Auth::Internal, None)).await;
    assert_eq!(a.status, OK, "{}", a.text());

    // Shape refusals, with the index.
    let mut item = good.clone();
    item["kind"] = json!("invokes");
    let req = post(LINEAGE, Auth::Internal, json!({"items": [good, item]}));
    let a = fails(&f.app, req, BAD, "invalid_kind").await;
    assert_eq!(a.json()["error"]["index"], 1);
    for id in [json!(0), json!(-1), json!("007"), json!(1.5), json!(null)] {
        let mut item = good.clone();
        item["execution_id"] = id;
        let req = post(LINEAGE, Auth::Internal, json!({"items": [item]}));
        let a = fails(&f.app, req, BAD, "invalid_execution_id").await;
        assert_eq!(a.json()["error"]["index"], 0);
    }
    let mut item = good.clone();
    item["execution_id"] = json!("12");
    answers(
        &f.app,
        post(LINEAGE, Auth::Internal, json!({"items": [item]})),
        OK,
    )
    .await;
}

#[tokio::test]
async fn lineage_batches_take_1_to_100_items() {
    let f = fixture();
    let items = |n: i64| -> Vec<Value> {
        (0..n)
            .map(|i| lineage_item(1000 + i, "ns/job", "ns/datasets/orders", 1))
            .collect()
    };
    let req = post(LINEAGE, Auth::Internal, json!({"items": []}));
    fails(&f.app, req, BAD, "empty_batch").await;
    let req = post(LINEAGE, Auth::Internal, json!({"items": items(101)}));
    fails(&f.app, req, BAD, "batch_too_large").await;
    // 101 refused whole: the first 100 are still new.
    let a = answers(
        &f.app,
        post(LINEAGE, Auth::Internal, json!({"items": items(100)})),
        OK,
    )
    .await;
    assert_eq!(a["count"], 100);
    let changed = a["items"].as_array().expect("items");
    assert!(changed.iter().all(|i| i["changed"] == true), "{a}");
}

// ---------------------------------------------------------------------------
// Idempotency-Key
// ---------------------------------------------------------------------------

fn keyed(method: &str, uri: &str, auth: Auth, body: Value, key: &str) -> Request<Body> {
    let headers = [("idempotency-key", key)];
    request_with(method, uri, auth, Some(body.to_string()), &headers)
}

#[tokio::test]
async fn idempotency_keys_replay_refuse_reuse_and_never_cache_errors() {
    let f = fixture();
    let body = publish_body("ns/idem", "i: 1\n");
    let first = call(
        &f.app,
        keyed("POST", PUBLISH, Auth::Internal, body.clone(), "k-1"),
    )
    .await;
    assert_eq!(first.status, CREATED, "{}", first.text());
    // A replay is the stored answer exactly (without the key it would be a 200 dedup).
    let again = call(
        &f.app,
        keyed("POST", PUBLISH, Auth::Internal, body.clone(), "k-1"),
    )
    .await;
    assert_eq!(again.status, CREATED);
    assert_eq!(again.bytes, first.bytes);
    assert_eq!(
        again.headers.get(header::CONTENT_TYPE),
        first.headers.get(header::CONTENT_TYPE)
    );
    let plain = call(&f.app, post(PUBLISH, Auth::Internal, body.clone())).await;
    assert_eq!(plain.status, OK);
    // The same key with another body (or another actor) is 422.
    let other = publish_body("ns/idem", "i: 2\n");
    let req = keyed("POST", PUBLISH, Auth::Internal, other, "k-1");
    fails(
        &f.app,
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "idempotency_key_reused",
    )
    .await;
    let headers = [("idempotency-key", "k-1"), ("x-noetl-actor", "user:bob")];
    let req = request_with(
        "POST",
        PUBLISH,
        Auth::Internal,
        Some(body.to_string()),
        &headers,
    );
    fails(
        &f.app,
        req,
        StatusCode::UNPROCESSABLE_ENTITY,
        "idempotency_key_reused",
    )
    .await;
    let v = versions(&f.app, "ns/idem").await.expect("ns/idem");
    assert_eq!(v["count"], 1, "{v}");

    // Errors are not cached: a refused request, then a valid one under the same key.
    let mut draft = publish_body("ns/idem2", "j: 1\n");
    draft["lifecycle"] = json!("draft");
    let req = keyed("POST", PUBLISH, Auth::Internal, draft, "k-2");
    fails(&f.app, req, BAD, "unsupported_lifecycle").await;
    let req = keyed(
        "POST",
        PUBLISH,
        Auth::Internal,
        publish_body("ns/idem2", "j: 1\n"),
        "k-2",
    );
    answers(&f.app, req, CREATED).await;

    // A retried tag move replays its 200 instead of a CAS 409.
    let set = json!({"tag": "prod", "revision": 1, "expected": null});
    let a = call(
        &f.app,
        keyed("PUT", &tags("ns/app"), Auth::Internal, set.clone(), "t-1"),
    )
    .await;
    assert_eq!(a.status, OK, "{}", a.text());
    let b = call(
        &f.app,
        keyed("PUT", &tags("ns/app"), Auth::Internal, set.clone(), "t-1"),
    )
    .await;
    assert_eq!((b.status, b.bytes), (OK, a.bytes));
    fails(
        &f.app,
        put(&tags("ns/app"), Auth::Internal, set),
        CONFLICT,
        "tag_conflict",
    )
    .await;

    // The key is scoped by route: `k-1` on another route is a fresh key.
    let body = json!({"path": "ns/app", "revision": 1, "to": "deprecated"});
    answers(
        &f.app,
        keyed("POST", LIFECYCLE, Auth::Internal, body, "k-1"),
        OK,
    )
    .await;
}

#[tokio::test]
async fn malformed_idempotency_keys_are_400() {
    let f = fixture();
    let max = "k".repeat(128);
    let over = "k".repeat(129);
    for bad in ["", "has space", "slash/no", "semi;colon", over.as_str()] {
        let body = publish_body("ns/idk", "a: 1\n");
        let a = call(&f.app, keyed("POST", PUBLISH, Auth::Internal, body, bad)).await;
        a.error(BAD, "invalid_idempotency_key");
        a.never_echoes("has space");
    }
    assert!(versions(&f.app, "ns/idk").await.is_none());
    let body = publish_body("ns/idk", "a: 1\n");
    let req = keyed("POST", PUBLISH, Auth::Internal, body, &max);
    answers(&f.app, req, CREATED).await;
    let body = publish_body("ns/idk2", "a: 2\n");
    let req = keyed("POST", PUBLISH, Auth::Internal, body, "A.b_c:d-9");
    answers(&f.app, req, CREATED).await;
}

/// A keyed request whose body, when first polled, flags `reached` and then **blocks
/// that worker thread** until `release` is sent: the request is then provably inside
/// the idempotency layer (its reservation taken, its body being read) and not done.
fn held_request(
    method: &str,
    uri: &str,
    body: Value,
    key: &str,
) -> (Request<Body>, Arc<AtomicBool>, std::sync::mpsc::Sender<()>) {
    let reached = Arc::new(AtomicBool::new(false));
    let flag = reached.clone();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let wait = std::sync::Mutex::new(wait);
    let body = Full::<Bytes>::from(body.to_string()).map_frame(move |frame| {
        flag.store(true, Ordering::SeqCst);
        let _ = wait.lock().expect("receiver").recv();
        frame
    });
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .header("idempotency-key", key);
    let req = with_auth(b, Auth::Internal)
        .body(Body::new(body))
        .expect("request");
    (req, reached, release)
}

/// While a keyed request is in flight, another request with the same entry key —
/// same body or not — is **409 `idempotency_key_in_flight`** and is not run; the
/// same key on another target is independent; once the first answers, its answer
/// is replayed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_concurrent_request_with_an_in_flight_key_is_409_and_not_run() {
    let f = fixture();
    let set = json!({"tag": "prod", "revision": 1, "expected": null});
    let (req, reached, release) = held_request("PUT", &tags("ns/app"), set.clone(), "c-1");
    let app = f.app.clone();
    let first = tokio::spawn(async move { call(&app, req).await });
    while !reached.load(Ordering::SeqCst) {
        tokio::task::yield_now().await;
    }
    // Same key, same request: in flight, not run.
    let req = keyed("PUT", &tags("ns/app"), Auth::Internal, set.clone(), "c-1");
    let a = fails(&f.app, req, CONFLICT, "idempotency_key_in_flight").await;
    a.never_echoes("c-1");
    // Same key, another body: still in flight (not 422, not run).
    let other = json!({"tag": "prod", "revision": 1, "expected": 1});
    let req = keyed("PUT", &tags("ns/app"), Auth::Internal, other, "c-1");
    fails(&f.app, req, CONFLICT, "idempotency_key_in_flight").await;
    let v = versions(&f.app, "ns/app").await.expect("ns/app");
    assert_eq!(v["tags"], json!({}), "a refused duplicate ran: {v}");
    // The same key on another target is a different entry.
    let req = keyed("PUT", &tags("ns/job"), Auth::Internal, set.clone(), "c-1");
    answers(&f.app, req, OK).await;

    release.send(()).expect("release");
    let first = first.await.expect("first request");
    assert_eq!(first.status, OK, "{}", first.text());
    assert_eq!(first.json()["changed"], true);
    // Done: the same request replays the stored answer (not a CAS 409).
    let req = keyed("PUT", &tags("ns/app"), Auth::Internal, set, "c-1");
    let again = call(&f.app, req).await;
    assert_eq!((again.status, &again.bytes), (OK, &first.bytes));
}

/// Many identical keyed publishes at once: exactly one runs. Every 2xx answer is
/// that one's `201` (byte-identical, never a `200` dedup from a second run), every
/// other answer is the in-flight 409, and the path holds one revision.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_identical_keyed_requests_run_once() {
    let f = fixture();
    let body = publish_body("ns/race", "race: 1\n");
    let mut tasks = Vec::new();
    for _ in 0..16 {
        let app = f.app.clone();
        let req = keyed("POST", PUBLISH, Auth::Internal, body.clone(), "race-1");
        tasks.push(tokio::spawn(async move { call(&app, req).await }));
    }
    let mut created: Option<Vec<u8>> = None;
    for t in tasks {
        let a = t.await.expect("task");
        if a.status == CREATED {
            let one = created.get_or_insert_with(|| a.bytes.clone());
            assert_eq!(&a.bytes, one, "two different 201s");
        } else {
            a.error(CONFLICT, "idempotency_key_in_flight");
        }
    }
    assert!(created.is_some(), "no request ran");
    let v = versions(&f.app, "ns/race").await.expect("ns/race");
    assert_eq!(v["count"], 1, "{v}");
}

/// The entry is keyed on the **decoded, name-sorted** query: a reordered or
/// percent-encoded spelling of one request replays its answer instead of running
/// again (which would be a CAS 409 here).
#[tokio::test]
async fn equivalent_query_spellings_share_one_idempotency_entry() {
    let f = fixture();
    let set = json!({"tag": "prod", "revision": 1, "expected": null});
    answers(&f.app, put(&tags("ns/app"), Auth::Internal, set), OK).await;
    let app_tags = tags("ns/app");
    let rm = |q: &str| {
        let uri = format!("{app_tags}?{q}");
        request_with(
            "DELETE",
            &uri,
            Auth::Internal,
            None,
            &[("idempotency-key", "q-1")],
        )
    };
    let first = call(&f.app, rm("tag=prod&expected=1")).await;
    assert_eq!(first.status, OK, "{}", first.text());
    assert_eq!(first.json()["changed"], true);
    for q in [
        "expected=1&tag=prod",
        "tag=%70rod&expected=%31",
        "expected=%31&tag=pro%64",
    ] {
        let a = call(&f.app, rm(q)).await;
        assert_eq!(
            (a.status, &a.bytes),
            (OK, &first.bytes),
            "{q}: {}",
            a.text()
        );
    }
    // Without the key the same request runs again: the tag is gone, a CAS 409.
    let uri = format!("{app_tags}?tag=prod&expected=1");
    fails(
        &f.app,
        delete(&uri, Auth::Internal),
        CONFLICT,
        "tag_conflict",
    )
    .await;
    // Another value is another target, so another entry: it runs.
    let a = call(&f.app, rm("tag=prod&expected=none")).await;
    assert_eq!(a.status, OK, "{}", a.text());
    assert_eq!(a.json()["changed"], false);
}

// ---------------------------------------------------------------------------
// the route list
// ---------------------------------------------------------------------------

/// The `(method, path)` pairs [`catalog_api::v2_write::routes`] registers, read from
/// its source (whitespace-insensitive). A routing call this parser does not
/// understand fails the test instead of being skipped.
fn write_routes_in_source() -> BTreeSet<(String, String)> {
    let src: String = include_str!("../src/v2_write.rs")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let start = src
        .find("pubfnroutes(")
        .expect("v2_write::routes in source");
    let body = &src[start..];
    let end = body
        .find(".route_layer(")
        .expect("routes() ends with route_layer");
    let body = &body[..end];
    let mut found = BTreeSet::new();
    for call in body.split(".route(").skip(1) {
        let rest = call.strip_prefix('"').expect("a literal route path");
        let (path, rest) = rest.split_once("\",").expect("path, method router");
        for seg in rest.split('.') {
            let method = seg.split('(').next().unwrap_or_default();
            let known = ["get", "post", "put", "patch", "delete"];
            assert!(
                known.contains(&method),
                "unparsed routing in v2_write::routes: {seg}"
            );
            found.insert((method.to_uppercase(), path.to_string()));
        }
    }
    found
}

/// [`ROUTES`] is exactly what `v2_write::routes` registers, every pair reaches its
/// handler with the token, nothing in it is a read method, and PR 20b's paths are
/// not routed (the router's empty 404 for every method, token or not).
#[tokio::test]
async fn write_routes_const_is_exactly_what_the_router_serves() {
    let declared: BTreeSet<(String, String)> = ROUTES
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    assert_eq!(declared.len(), ROUTES.len(), "ROUTES has a duplicate");
    assert_eq!(
        write_routes_in_source(),
        declared,
        "ROUTES drifted from v2_write::routes"
    );
    let reads: BTreeSet<(String, String)> = catalog_api::v2::ROUTES
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    assert!(
        reads.is_disjoint(&declared),
        "a route is both a read and a write"
    );

    let f = fixture();
    for (method, path) in ROUTES {
        assert!(
            ["POST", "PUT", "DELETE"].contains(&method),
            "{method} {path}"
        );
        let uri = path.replace("{*path}", "ns/app");
        let body = (method != "DELETE").then(|| "{}".to_string());
        let a = call(&f.app, request(method, &uri, Auth::Internal, body)).await;
        let what = format!("{method} {uri}: {} {}", a.status, a.text());
        assert_ne!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{what}");
        assert!(!a.bytes.is_empty(), "{what}: the handler was not reached");
    }
    let deferred = [
        "/api/catalog/v2/publish/bundle",
        "/api/catalog/v2/keys",
        "/api/catalog/v2/keys/k1",
        "/api/catalog/v2/trust",
        "/api/catalog/v2/trust/policy",
        "/api/catalog/v2/bundles",
    ];
    for uri in deferred {
        for method in ["GET", "POST", "PUT", "DELETE"] {
            for auth in [Auth::None, Auth::Internal, Auth::Admin] {
                let body = (method != "GET").then(|| "{}".to_string());
                let a = call(&f.app, request(method, uri, auth, body)).await;
                let what = format!("{method} {uri} {auth:?}: {}", a.status);
                assert_eq!(a.status, NOT_FOUND, "{what}");
                assert!(a.bytes.is_empty(), "{what}");
            }
        }
    }
}
