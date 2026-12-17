//! **The v2 read API, over HTTP** (roadmap PR 19; design/unified-catalog.md §4.3, §6).
//!
//! Per route: a happy path and its error matrix. Across routes: the auth matrix (503
//! unset, 403 missing / wrong / not-bearer, checked before anything else), redaction
//! (blobs of non-allow-listed types are a uniform 404, no content in metadata answers,
//! errors never echo a reference, a URI, a signed URL, userinfo or a PEM block; stored
//! credential-bearing free text in `deps` is `<redacted>`, and a lock holding such text
//! is the uniform 404 on `locks` and `blob`; no auth refusal carries `Allow`; a batch of
//! bare digests answers like single resolves; lineage on an unsupported
//! type is the uniform 404; non-ASCII paths percent-encoded are reachable), the
//! limits (batch 100/101, depth 33, lineage depth 2, blob cap, search cap, body cap),
//! the same canonical digest with different raw bodies (409), the v2 gate off and on,
//! a route list with no write method (checked against what the router serves), unknown
//! paths untouched by the v2 guard, and a proof that no v2 read appends anything.
//!
//! The store is seeded directly (the v2 write API is PR 20) with the gate on, then
//! handed to the router; the gate-off case reopens the same directory with writes off.

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderMap, Request, StatusCode};
use catalog_api::v2::{MAX_BATCH_REFS, MAX_BLOB_BYTES, MAX_BODY_BYTES, MAX_SEARCH_RESULTS, ROUTES};
use catalog_api::{router, ApiState, SharedRepository};
use catalog_model::lifecycle::{MEDIA_TYPE_BUNDLE, MEDIA_TYPE_PLAYBOOK};
use catalog_model::{
    Attribute, AttributeValue, CatalogRef, Constraint, DatasetPointer, DepRole, DependencySpec,
    Digest, Entity, EntityRef, Lifecycle, Locator, Provenance, PublishRequest, Relation,
    RelationKind, ResolveLimits, ResourceType, VersionMeta, VersionSelector,
};
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::{BodyExt, Full};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tower::ServiceExt;

const TOKEN: &str = "v2-read-test-token";
const ACTOR: &str = "token:publish";

const OK: StatusCode = StatusCode::OK;
const BAD: StatusCode = StatusCode::BAD_REQUEST;
const NOT_FOUND: StatusCode = StatusCode::NOT_FOUND;
const CONFLICT: StatusCode = StatusCode::CONFLICT;
const TOO_LARGE: StatusCode = StatusCode::PAYLOAD_TOO_LARGE;

/// Substrings that must never come back in a response to a request carrying them.
const NEVER_ECHOED: [&str; 5] = [
    "hunter2",
    "deadbeefcafe",
    "BEGIN",
    "MIIEvQ",
    "secret-token-abc123",
];

// ---------------------------------------------------------------------------
// fixture
// ---------------------------------------------------------------------------

fn open(dir: &Path, v2_writes: bool) -> CatalogStore {
    let cfg = StoreConfig::new(dir).with_v2_writes(v2_writes);
    CatalogStore::open(&cfg).expect("open store")
}

fn app(store: CatalogStore, token: Option<&str>) -> axum::Router {
    router(ApiState::with_token(store, token.map(str::to_string)))
}

fn publish(s: &mut CatalogStore, ty: &str, path: &str, content: &str) -> (u32, Digest) {
    let media = if ty == "bundle" {
        MEDIA_TYPE_BUNDLE
    } else {
        MEDIA_TYPE_PLAYBOOK
    };
    let req = PublishRequest::new(ty, path, content, media, ACTOR).expect("digestable");
    let p = s.publish(req).expect("publish");
    (p.revision, p.canonical_digest)
}

/// Publish a playbook with an exact semver label. The `semver::Version` comes out of
/// [`VersionSelector::parse`], so this test needs no `semver` dependency of its own.
fn publish_semver(s: &mut CatalogStore, path: &str, content: &str, label: &str) -> u32 {
    let VersionSelector::Semver(v) = VersionSelector::parse(label).expect("selector") else {
        panic!("{label} is not an exact semver");
    };
    let req = PublishRequest::new("playbook", path, content, MEDIA_TYPE_PLAYBOOK, ACTOR)
        .expect("digestable")
        .with_semver(v);
    s.publish(req).expect("publish").revision
}

fn yank(s: &mut CatalogStore, path: &str, revision: u32) {
    let to = Lifecycle::Yanked {
        reason: "cve".into(),
    };
    let actor = ACTOR.to_string();
    s.transition_lifecycle(path, revision, to, None, actor, 1)
        .expect("yank");
}

fn pointer(s: &mut CatalogStore, path: &str, uri: &str) -> Digest {
    let mut p = DatasetPointer::new(Locator::parse(uri).expect("locator"));
    p.version_id = Some("1".into());
    let registered = s.register_pointer("dataset", path, &p, ACTOR);
    registered.expect("pointer").digest
}

/// Observed lineage between `playbook@1` and `ns/datasets/orders@1`.
fn observe(s: &mut CatalogStore, execution: i64, playbook: &str, kind: RelationKind) {
    let orders = ("ns/datasets/orders", 1);
    let recorded = s.record_observed_lineage(execution, (playbook, 1), orders, kind, ACTOR);
    recorded.expect("observed lineage");
}

fn digest_of(s: &CatalogStore, path: &str, revision: u32) -> Digest {
    let view = s
        .revision(path, revision)
        .expect("read")
        .expect("registered");
    view.canonical_digest.expect("a digest")
}

/// Digests the tests address directly.
struct Seeded {
    app_r1: Digest,
    app_r2: Digest,
    shared: Digest,
    credential: Digest,
    publisher_key: Digest,
    trust_policy: Digest,
    pointer: Digest,
    lock: Digest,
    raw_differs: Digest,
    cross_type: Digest,
    poisoned: Digest,
}

const CREDENTIAL_BODY: &str = "alias: pg_main\nref: vault://kv/pg#v3\n";
const ORDERS_URI: &str = "s3://bucket/ns/datasets/orders";

/// The shared fixture (gate on):
///
/// * `ns/app` playbook r1 (1.0.0, tag `prod`), r2 (1.1.0), r3 (2.0.0, **yanked**);
///   attribute `labels.team`.
/// * `ns/onlyyanked` r1 yanked. `ns/a`, `ns/b`: the same bytes (a bare digest that is
///   ambiguous for resolve, one body for blob).
/// * `ns/raw1` / `ns/raw2`: one canonical digest, different raw bytes.
/// * `ns/xplay` (playbook) / `ns/xbundle` (bundle): one digest, two servable types.
/// * `ns/poison` (playbook) / `ns/poisoncred` (credential): one digest.
/// * `ns/cred` credential, `ns/keys/k1` publisher_key, `ns/trust/t1` trust_policy.
/// * `ns/root` → `ns/dep` (`depends_on`), with a recorded lock.
/// * pointer `ns/datasets/orders`; `ns/job` produced it (exec 7), `ns/report`
///   consumed it (exec 8).
fn seed(s: &mut CatalogStore) -> Seeded {
    let r1 = publish_semver(s, "ns/app", "name: app\nv: 1\n", "1.0.0");
    let r2 = publish_semver(s, "ns/app", "name: app\nv: 2\n", "1.1.0");
    let r3 = publish_semver(s, "ns/app", "name: app\nv: 3\n", "2.0.0");
    assert_eq!((r1, r2, r3), (1, 2, 3));
    yank(s, "ns/app", 3);
    s.move_tag("ns/app", "prod", 1, None, ACTOR).expect("tag");
    let team = AttributeValue::Text("core".into());
    let attr = Attribute::new(0, "labels.team", team);
    s.set_attribute("ns/app", attr).expect("attribute");
    let app_r1 = digest_of(s, "ns/app", 1);
    let app_r2 = digest_of(s, "ns/app", 2);

    publish(s, "playbook", "ns/onlyyanked", "name: gone\n");
    yank(s, "ns/onlyyanked", 1);

    let (_, shared) = publish(s, "playbook", "ns/a", "shared: true\n");
    let (_, shared_b) = publish(s, "playbook", "ns/b", "shared: true\n");
    assert_eq!(shared, shared_b);

    let (_, raw1) = publish(s, "playbook", "ns/raw1", "k: 1\n");
    let (_, raw2) = publish(s, "playbook", "ns/raw2", "k:   1   # a comment\n");
    assert_eq!(raw1, raw2, "one canonical digest, two raw bodies");

    let (_, x1) = publish(s, "playbook", "ns/xplay", "cross: type\n");
    let (_, x2) = publish(s, "bundle", "ns/xbundle", "cross: type\n");
    assert_eq!(x1, x2);

    let (_, p1) = publish(s, "playbook", "ns/poison", CREDENTIAL_BODY);
    let (_, p2) = publish(s, "credential", "ns/poisoncred", CREDENTIAL_BODY);
    assert_eq!(p1, p2);

    let (_, credential) = publish(s, "credential", "ns/cred", "alias: other\n");
    let (_, publisher_key) = publish(s, "publisher_key", "ns/keys/k1", "key: abc\n");
    let (_, trust_policy) = publish(s, "trust_policy", "ns/trust/t1", "policy: x\n");

    publish(s, "playbook", "ns/root", "name: root\n");
    publish(s, "playbook", "ns/dep", "name: dep\n");
    let spec = DependencySpec {
        constraint: Constraint::Any,
        role: DepRole::ChildPlaybook,
        optional: false,
        templated: false,
        via: "step call".into(),
    };
    let edge = Relation::new(
        EntityRef::pinned("playbook", "ns/root", 1),
        EntityRef::latest("playbook", "ns/dep"),
        RelationKind::DependsOn(spec),
        Provenance::Declared,
    );
    s.assert_relation(edge).expect("depends_on");
    let root = CatalogRef::parse("ns/root@1").expect("ref");
    let recorded = s.record_lock(&root, 1_000, ACTOR, ResolveLimits::default());
    let lock = recorded.expect("lock").digest;

    let pointer = pointer(s, "ns/datasets/orders", ORDERS_URI);
    publish(s, "playbook", "ns/job", "name: job\n");
    publish(s, "playbook", "ns/report", "name: report\n");
    observe(s, 7, "ns/job", RelationKind::Produces);
    observe(s, 8, "ns/report", RelationKind::Consumes);

    Seeded {
        app_r1,
        app_r2,
        shared,
        credential,
        publisher_key,
        trust_policy,
        pointer,
        lock,
        raw_differs: raw1,
        cross_type: x1,
        poisoned: p1,
    }
}

struct Fixture {
    app: axum::Router,
    store: SharedRepository,
    seeded: Seeded,
    _dir: tempfile::TempDir,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let seeded = seed(&mut s);
    let state = ApiState::with_token(s, Some(TOKEN.to_string()));
    Fixture {
        store: state.store.clone(),
        app: router(state),
        seeded,
        _dir: dir,
    }
}

// ---------------------------------------------------------------------------
// requests
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Auth {
    Valid,
    Absent,
    Wrong,
    NotBearer,
}

fn request(method: &str, uri: &str, auth: Auth, body: Option<String>) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    let bearer = format!("Bearer {TOKEN}");
    let not_bearer = format!("Token {TOKEN}");
    b = match auth {
        Auth::Valid => b.header(header::AUTHORIZATION, bearer),
        Auth::Absent => b,
        Auth::Wrong => b.header(header::AUTHORIZATION, "Bearer not-the-token"),
        Auth::NotBearer => b.header(header::AUTHORIZATION, not_bearer),
    };
    let Some(text) = body else {
        return b.body(Body::empty()).expect("request");
    };
    b = b.header(header::CONTENT_TYPE, "application/json");
    b.body(Body::from(text)).expect("request")
}

fn get(uri: &str) -> Request<Body> {
    request("GET", uri, Auth::Valid, None)
}

fn post(uri: &str, body: Value) -> Request<Body> {
    request("POST", uri, Auth::Valid, Some(body.to_string()))
}

fn resolve_ref(r: &str) -> Request<Body> {
    post("/api/catalog/v2/resolve", json!({ "ref": r }))
}

fn batch(refs: Value) -> Request<Body> {
    post("/api/catalog/v2/resolve/batch", json!({ "refs": refs }))
}

fn blob(d: &Digest) -> Request<Body> {
    get(&format!("/api/catalog/v2/blob/{d}"))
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

    fn header(&self, name: header::HeaderName) -> String {
        let value = self.headers.get(name).expect("header present");
        value.to_str().expect("visible ASCII").to_string()
    }

    /// None of [`NEVER_ECHOED`] is in the body.
    fn echoes_nothing(&self) {
        let text = self.text();
        for needle in NEVER_ECHOED {
            assert!(!text.contains(needle), "{needle} echoed: {text}");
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

/// A 200 and its JSON body.
async fn ok(app: &axum::Router, req: Request<Body>) -> Value {
    let a = call(app, req).await;
    assert_eq!(a.status, OK, "{}", a.text());
    a.json()
}

/// A v2 error with this status and code.
async fn fails(app: &axum::Router, req: Request<Body>, st: StatusCode, code: &str) -> Answer {
    let a = call(app, req).await;
    a.error(st, code);
    a
}

/// Percent-encode a query value (every byte outside the unreserved set).
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn paths_of(items: &Value) -> Vec<String> {
    let items = items.as_array().expect("items");
    let path = |i: &Value| i["path"].as_str().expect("path").to_string();
    items.iter().map(path).collect()
}

// ---------------------------------------------------------------------------
// resolve
// ---------------------------------------------------------------------------

#[tokio::test]
async fn resolve_selects_by_every_selector_and_never_selects_yanked_by_latest_or_range() {
    let f = fixture();
    let r1 = f.seeded.app_r1.to_string();
    let by_digest = format!("ns/app@{r1}");
    let cases: [(&str, u32, &str, &str); 9] = [
        ("ns/app", 2, "latest", "published"),
        ("ns/app@latest", 2, "latest", "published"),
        ("ns/app@1", 1, "revision", "published"),
        ("ns/app@3", 3, "revision", "yanked"),
        ("ns/app@1.0.0", 1, "semver", "published"),
        ("ns/app@2.0.0", 3, "semver", "yanked"),
        // `>=1.0.0` matches 2.0.0 too, but r3 is yanked: the range picks 1.1.0.
        ("ns/app@>=1.0.0", 2, "range", "published"),
        ("ns/app@prod", 1, "tag", "published"),
        (&by_digest, 1, "digest", "published"),
    ];
    for (r, revision, reason, state) in cases {
        let v = ok(&f.app, resolve_ref(r)).await;
        assert_eq!(v["pin"]["path"], "ns/app", "{r}");
        assert_eq!(v["pin"]["revision"], revision, "{r}");
        assert_eq!(v["pin"]["resource_type"], "playbook", "{r}");
        assert_eq!(v["reason"], reason, "{r}");
        assert_eq!(v["lifecycle"]["state"], state, "{r}");
        let digest = v["pin"]["digest"].as_str().expect("digest");
        assert!(digest.starts_with("sha256:"), "{r}");
        assert!(v.get("content").is_none(), "{r}: no content in resolve");
    }

    // A bare digest that names one path resolves there.
    let v = ok(&f.app, resolve_ref(&r1)).await;
    assert_eq!(v["pin"]["path"], "ns/app");
    assert_eq!(v["pin"]["revision"], 1);
    assert_eq!(v["pin"]["digest"], r1.as_str());
    assert_eq!(v["reason"], "digest");

    // A ref whose `expect` holds is resolved; a mismatched one is 409.
    let expected = format!("ns/app@1#{r1}");
    let v = ok(&f.app, resolve_ref(&expected)).await;
    assert_eq!(v["pin"]["revision"], 1);
    let mismatch = format!("ns/app@1#{}", f.seeded.app_r2);
    fails(&f.app, resolve_ref(&mismatch), CONFLICT, "digest_mismatch").await;
}

#[tokio::test]
async fn resolve_error_matrix() {
    let f = fixture();
    // A bare digest matching two paths is 409, and the paths are not listed.
    let shared = f.seeded.shared.to_string();
    let a = fails(&f.app, resolve_ref(&shared), CONFLICT, "ambiguous_digest").await;
    assert!(!a.text().contains("ns/a"), "{}", a.text());
    assert!(!a.text().contains("ns/b"), "{}", a.text());
    // Qualified, it resolves.
    let qualified = format!("ns/b@{shared}");
    let v = ok(&f.app, resolve_ref(&qualified)).await;
    assert_eq!(v["pin"]["path"], "ns/b");

    // Only a yanked revision: latest selects nothing.
    fails(&f.app, resolve_ref("ns/onlyyanked"), NOT_FOUND, "no_match").await;
    fails(&f.app, resolve_ref("ns/app@9"), NOT_FOUND, "no_match").await;
    fails(&f.app, resolve_ref("ns/app@^9"), NOT_FOUND, "no_match").await;
    fails(&f.app, resolve_ref("ns/nothing"), NOT_FOUND, "not_found").await;
    let unknown = format!("sha256:{}", "0".repeat(64));
    fails(&f.app, resolve_ref(&unknown), NOT_FOUND, "not_found").await;

    // Malformed references: 400, never echoed.
    for r in ["single", "ns/app@2.0", "", "ns//x", "sha256:XYZ"] {
        fails(&f.app, resolve_ref(r), BAD, "invalid_ref").await;
    }

    // `as_of` and every other unknown field: 400.
    let bodies = [
        json!({ "ref": "ns/app", "as_of": "2026-01-01T00:00:00Z" }),
        json!({ "ref": "ns/app", "extra": 1 }),
        json!({ "reference": "ns/app" }),
        json!({}),
        json!("ns/app"),
    ];
    for body in bodies {
        let req = post("/api/catalog/v2/resolve", body);
        fails(&f.app, req, BAD, "invalid_body").await;
    }
    // Not JSON, and JSON without its content type.
    let req = request(
        "POST",
        "/api/catalog/v2/resolve",
        Auth::Valid,
        Some("{".into()),
    );
    fails(&f.app, req, BAD, "invalid_body").await;
    let no_content_type = Request::builder()
        .method("POST")
        .uri("/api/catalog/v2/resolve")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::from(r#"{"ref":"ns/app"}"#))
        .expect("request");
    fails(&f.app, no_content_type, BAD, "invalid_body").await;
}

#[tokio::test]
async fn resolve_never_echoes_a_reference_a_url_or_a_pem_block() {
    let f = fixture();
    let secrets = [
        "https://user:hunter2-pass@example.com/x",
        "https://bucket.s3.amazonaws.com/k?X-Amz-Signature=deadbeefcafe",
        "-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBg\n-----END PRIVATE KEY-----",
        "ns/secret-token-abc123@nope!",
        "ns/secret-token-abc123",
    ];
    for r in secrets {
        let a = call(&f.app, resolve_ref(r)).await;
        assert!(a.status.is_client_error(), "{r}: {}", a.text());
        a.echoes_nothing();
        let a = call(&f.app, batch(json!(["ns/app", r]))).await;
        assert_eq!(a.json()["error"]["index"], 1, "{}", a.text());
        a.echoes_nothing();
    }
}

#[tokio::test]
async fn resolve_batch_preserves_order_and_is_all_or_nothing() {
    let f = fixture();
    let refs = json!(["ns/app", "ns/app@1", "ns/app@prod", "ns/dep"]);
    let v = ok(&f.app, batch(refs)).await;
    assert_eq!(v["count"], 4);
    assert_eq!(v["complete"], true);
    let pins: Vec<(String, u64)> = v["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|i| {
            (
                i["pin"]["path"].to_string(),
                i["pin"]["revision"].as_u64().unwrap(),
            )
        })
        .collect();
    let want = [
        ("\"ns/app\"", 2),
        ("\"ns/app\"", 1),
        ("\"ns/app\"", 1),
        ("\"ns/dep\"", 1),
    ];
    let want: Vec<(String, u64)> = want.iter().map(|(p, r)| (p.to_string(), *r)).collect();
    assert_eq!(pins, want);

    // The first failing index decides the error, whatever fails later.
    let refs = json!(["ns/app", "ns/nothing", "not a ref", "ns/app"]);
    let a = fails(&f.app, batch(refs), NOT_FOUND, "not_found").await;
    assert_eq!(a.json()["error"]["index"], 1);
    assert!(a.json().get("items").is_none(), "nothing partial");
    assert!(!a.text().contains("ns/nothing"), "{}", a.text());
    let refs = json!(["ns/app", "single", "ns/nothing"]);
    let a = fails(&f.app, batch(refs), BAD, "invalid_ref").await;
    assert_eq!(a.json()["error"]["index"], 1);
    let refs = json!(["ns/app", f.seeded.shared.to_string()]);
    let a = fails(&f.app, batch(refs), CONFLICT, "ambiguous_digest").await;
    assert_eq!(a.json()["error"]["index"], 1);
}

/// Claude round-4 P3: a batch of bare digests shares one forward scan (computed at the
/// first bare digest, for all of them) and answers exactly as per-reference resolves:
/// every pin, in order, the ambiguous one refused at its own index, and an unparsable
/// reference after a bare digest still refused at its index.
#[tokio::test]
async fn a_batch_of_bare_digests_resolves_like_single_resolves() {
    let f = fixture();
    let r1 = f.seeded.app_r1.to_string();
    let r2 = f.seeded.app_r2.to_string();
    let mut refs: Vec<String> = Vec::new();
    for i in 0..MAX_BATCH_REFS {
        refs.push(if i % 2 == 0 { r1.clone() } else { r2.clone() });
    }
    let v = ok(&f.app, batch(json!(refs))).await;
    assert_eq!(v["count"], MAX_BATCH_REFS);
    let items = v["items"].as_array().expect("items");
    for (i, item) in items.iter().enumerate() {
        let single = ok(&f.app, resolve_ref(&refs[i])).await;
        assert_eq!(item, &single, "item {i}");
        assert_eq!(item["reason"], "digest", "item {i}");
    }
    let refs = json!([r1, "ns/app", f.seeded.shared.to_string(), r2]);
    let a = fails(&f.app, batch(refs), CONFLICT, "ambiguous_digest").await;
    assert_eq!(a.json()["error"]["index"], 2);
    let refs = json!([r1, "not a ref", r2]);
    let a = fails(&f.app, batch(refs), BAD, "invalid_ref").await;
    assert_eq!(a.json()["error"]["index"], 1);
}

#[tokio::test]
async fn resolve_batch_and_body_limits() {
    let f = fixture();
    let v = ok(&f.app, batch(json!(vec!["ns/app"; MAX_BATCH_REFS]))).await;
    assert_eq!(v["count"], MAX_BATCH_REFS);
    let over = json!(vec!["ns/app"; MAX_BATCH_REFS + 1]);
    fails(&f.app, batch(over), BAD, "batch_too_large").await;
    fails(&f.app, batch(json!([])), BAD, "empty_batch").await;
    let body = json!({ "refs": ["ns/app"], "as_of": 1 });
    let req = post("/api/catalog/v2/resolve/batch", body);
    fails(&f.app, req, BAD, "invalid_body").await;

    // The 1 MiB body cap: 413 on both POST routes.
    let huge = "x".repeat(MAX_BODY_BYTES + 1);
    fails(&f.app, resolve_ref(&huge), TOO_LARGE, "body_too_large").await;
    fails(&f.app, batch(json!([huge])), TOO_LARGE, "body_too_large").await;
}

// ---------------------------------------------------------------------------
// versions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn versions_lists_every_revision_with_metadata_and_never_content() {
    let f = fixture();
    let a = call(&f.app, get("/api/catalog/v2/versions/ns/app")).await;
    assert_eq!(a.status, OK, "{}", a.text());
    let v = a.json();
    assert_eq!(v["path"], "ns/app");
    assert_eq!(v["count"], 3);
    assert_eq!(v["complete"], true);
    assert_eq!(v["tags"], json!({ "prod": 1 }));
    let items = v["items"].as_array().expect("items");
    let revisions: Vec<&Value> = items.iter().map(|i| &i["revision"]).collect();
    assert_eq!(revisions, [&json!(1), &json!(2), &json!(3)]);
    assert_eq!(items[0]["semver"], "1.0.0");
    assert_eq!(items[0]["tags"], json!(["prod"]));
    assert_eq!(items[0]["digest"], f.seeded.app_r1.to_string());
    assert_eq!(items[0]["digest_status"], "meta");
    assert_eq!(items[0]["resource_type"], "playbook");
    assert_eq!(items[0]["archived"], false);
    assert_eq!(items[0]["archived_at"], Value::Null);
    assert_eq!(items[1]["tags"], json!([]));
    let yanked = json!({ "state": "yanked", "reason": "cve" });
    assert_eq!(items[2]["lifecycle"], yanked);
    assert_eq!(items[2]["semver"], "2.0.0");
    let text = a.text();
    assert!(!text.contains("\"content\""), "{text}");
    assert!(!text.contains("name: app"), "{text}");

    // A credential's metadata is listed; its content never is.
    let a = call(&f.app, get("/api/catalog/v2/versions/ns/poisoncred")).await;
    assert_eq!(a.json()["items"][0]["resource_type"], "credential");
    assert!(!a.text().contains("vault://"), "{}", a.text());
    assert!(!a.text().contains("pg_main"), "{}", a.text());

    // Errors: unknown path 404 (not echoed), non-canonical path 400.
    let req = get("/api/catalog/v2/versions/ns/secret-token-abc123");
    fails(&f.app, req, NOT_FOUND, "not_found")
        .await
        .echoes_nothing();
    let req = get("/api/catalog/v2/versions/single");
    fails(&f.app, req, BAD, "invalid_path").await;
    let req = get("/api/catalog/v2/versions/ns/./x");
    fails(&f.app, req, BAD, "invalid_path").await;
}

// ---------------------------------------------------------------------------
// blob
// ---------------------------------------------------------------------------

#[tokio::test]
async fn blob_serves_allow_listed_bytes_with_immutable_cache_headers() {
    let f = fixture();
    let a = call(&f.app, blob(&f.seeded.app_r1)).await;
    assert_eq!(a.status, OK, "{}", a.text());
    assert_eq!(a.bytes, b"name: app\nv: 1\n");
    let etag = format!("\"{}\"", f.seeded.app_r1);
    assert_eq!(a.header(header::ETAG), etag);
    let cache = a.header(header::CACHE_CONTROL);
    assert!(cache.contains("private"), "{cache}");
    assert!(cache.contains("immutable"), "{cache}");
    let content_type = a.header(header::CONTENT_TYPE);
    assert_eq!(content_type, "application/octet-stream");

    // One digest at two paths with identical bytes: one body, never ambiguous here.
    let a = call(&f.app, blob(&f.seeded.shared)).await;
    assert_eq!(a.status, OK, "{}", a.text());
    assert_eq!(a.bytes, b"shared: true\n");

    // A lock document is servable too.
    let a = call(&f.app, blob(&f.seeded.lock)).await;
    assert_eq!(a.status, OK, "{}", a.text());
}

#[tokio::test]
async fn blob_refuses_everything_off_the_allow_list_with_a_uniform_404() {
    let f = fixture();
    let unknown = Digest::sha256(b"never published");
    let not_found = fails(&f.app, blob(&unknown), NOT_FOUND, "not_found").await;
    let refused = [
        ("credential", &f.seeded.credential),
        ("publisher_key", &f.seeded.publisher_key),
        ("trust_policy", &f.seeded.trust_policy),
        ("dataset pointer", &f.seeded.pointer),
        // Shared by a playbook and a credential: never served, and never a 409
        // that would reveal the credential.
        ("playbook + credential", &f.seeded.poisoned),
    ];
    for (what, d) in refused {
        let a = call(&f.app, blob(d)).await;
        assert_eq!(a.status, NOT_FOUND, "{what}: {}", a.text());
        assert_eq!(a.bytes, not_found.bytes, "{what}: the same 404 body");
    }
    let req = get("/api/catalog/v2/blob/sha256:XYZ");
    fails(&f.app, req, BAD, "invalid_digest").await;
    let req = get("/api/catalog/v2/blob/ns-app");
    fails(&f.app, req, BAD, "invalid_digest").await;
}

#[tokio::test]
async fn blob_refuses_ambiguity_instead_of_picking_one() {
    let f = fixture();
    // One canonical digest, different raw bytes: 409, neither body served.
    let req = blob(&f.seeded.raw_differs);
    let a = fails(&f.app, req, CONFLICT, "raw_bodies_differ").await;
    assert!(!a.text().contains("a comment"), "{}", a.text());
    // One digest under two servable types: 409.
    let req = blob(&f.seeded.cross_type);
    fails(&f.app, req, CONFLICT, "ambiguous_digest").await;
}

/// Codex round-1 P1: `ns/forge` r1 is published (so the digest index names the path);
/// r2 is a raw gate-on `register` whose `meta.canonical_digest` **claims** r1's digest
/// over different bytes (raw `register` does not verify meta); r1 is then archived, so
/// r2 is the only live candidate. Its body must never be served under that digest.
#[tokio::test]
async fn blob_never_serves_a_body_whose_recorded_digest_is_forged() {
    const REAL: &str = "name: real\n";
    const FORGED: &str = "name: forged-unrelated-bytes\n";
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let (r1, claimed) = publish(&mut s, "playbook", "ns/forge", REAL);
    assert_eq!(r1, 1);
    let forged = Entity {
        resource_type: "playbook".into(),
        path: "ns/forge".into(),
        version: 2,
        entity_id: 2,
        content: Some(FORGED.into()),
        // An honest raw hash: only the claimed canonical digest is a lie.
        content_sha256: Digest::sha256(FORGED.as_bytes()).hex().to_string(),
        archived_at: None,
        meta: Some(VersionMeta::new(claimed.clone(), MEDIA_TYPE_PLAYBOOK)),
    };
    s.register(forged)
        .expect("raw meta-carrying registration (gate on)");
    s.archive("ns/forge", 1, 1).expect("archive r1");
    let app = app(s, Some(TOKEN));

    let a = fails(&app, blob(&claimed), CONFLICT, "integrity_mismatch").await;
    assert!(!a.text().contains("forged"), "{}", a.text());
    assert!(!a.text().contains("real"), "{}", a.text());
    assert!(
        a.headers.get(header::ETAG).is_none(),
        "no digest-addressed body"
    );
}

/// A revision written by `register`, so the `\u{1}digest` index has **no row** for
/// it: a legacy v1 registration (`meta: None`, digest computed from the body) or a
/// raw gate-on meta-carrying one (`meta` given, honest digest of `body`).
fn register_unindexed(
    s: &mut CatalogStore,
    ty: &str,
    path: &str,
    version: u32,
    body: &str,
    meta: Option<Digest>,
) {
    let entity = Entity {
        resource_type: ty.into(),
        path: path.into(),
        version,
        entity_id: version.into(),
        content: Some(body.into()),
        content_sha256: Digest::sha256(body.as_bytes()).hex().to_string(),
        archived_at: None,
        meta: meta.map(|d| VersionMeta::new(d, MEDIA_TYPE_PLAYBOOK)),
    };
    s.register(entity).expect("raw registration");
}

/// Codex round-3 P1: `blob` and a bare-digest `resolve` see revisions the digest
/// index never named (a legacy v1 `register`, a raw meta-carrying `register`),
/// through the read-time forward scan, and still leave archived ones out.
#[tokio::test]
async fn digest_lookups_find_legacy_and_raw_registered_revisions_with_no_index_row() {
    const LEGACY: &str = "name: legacy\n";
    const RAW: &str = "name: raw-with-meta\n";
    const GONE: &str = "name: archived-legacy\n";
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    register_unindexed(&mut s, "playbook", "ns/legacy", 1, LEGACY, None);
    let legacy = digest_of(&s, "ns/legacy", 1);
    // The raw registration's meta is honest: the canonical digest of its own body.
    let raw = catalog_model::canonical_digest(RAW).expect("canonical");
    register_unindexed(&mut s, "playbook", "ns/rawmeta", 1, RAW, Some(raw.clone()));
    register_unindexed(&mut s, "playbook", "ns/gone", 1, GONE, None);
    let gone = digest_of(&s, "ns/gone", 1);
    s.archive("ns/gone", 1, 1).expect("archive");
    for d in [&legacy, &raw, &gone] {
        let indexed = s.paths_with_digest(d).expect("index read");
        assert!(indexed.is_empty(), "no index row for {d}: {indexed:?}");
    }
    let app = app(s, Some(TOKEN));

    for (d, body, path) in [(&legacy, LEGACY, "ns/legacy"), (&raw, RAW, "ns/rawmeta")] {
        let a = call(&app, blob(d)).await;
        assert_eq!(a.status, OK, "{path}: {}", a.text());
        assert_eq!(a.bytes, body.as_bytes(), "{path}");
        let v = ok(&app, resolve_ref(&d.to_string())).await;
        assert_eq!(v["pin"]["path"], path);
        assert_eq!(v["pin"]["revision"], 1, "{path}");
        assert_eq!(v["pin"]["digest"], d.to_string().as_str(), "{path}");
        assert_eq!(v["reason"], "digest", "{path}");
    }
    // An archived unindexed revision is not a candidate.
    fails(&app, blob(&gone), NOT_FOUND, "not_found").await;
    fails(&app, resolve_ref(&gone.to_string()), NOT_FOUND, "not_found").await;
}

/// An unindexed (legacy-registered) credential sharing a published playbook's digest
/// still poisons the digest: the uniform 404, never the playbook's bytes; and a bare
/// resolve sees both paths (409, paths not listed).
#[tokio::test]
async fn an_unindexed_credential_sharing_a_digest_makes_blob_404() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let (_, d) = publish(&mut s, "playbook", "ns/pb", CREDENTIAL_BODY);
    register_unindexed(
        &mut s,
        "credential",
        "ns/legacycred",
        1,
        CREDENTIAL_BODY,
        None,
    );
    assert_eq!(digest_of(&s, "ns/legacycred", 1), d);
    let indexed = s.paths_with_digest(&d).expect("index read");
    let indexed: Vec<&str> = indexed.iter().map(|(p, _)| p.as_str()).collect();
    assert_eq!(indexed, ["ns/pb"], "only the playbook is indexed");
    let app = app(s, Some(TOKEN));

    let unknown = Digest::sha256(b"never published");
    let not_found = fails(&app, blob(&unknown), NOT_FOUND, "not_found").await;
    let a = call(&app, blob(&d)).await;
    assert_eq!(a.status, NOT_FOUND, "{}", a.text());
    assert_eq!(a.bytes, not_found.bytes, "the same 404 body");
    assert!(!a.text().contains("vault"), "{}", a.text());

    let a = fails(
        &app,
        resolve_ref(&d.to_string()),
        CONFLICT,
        "ambiguous_digest",
    )
    .await;
    assert!(!a.text().contains("legacycred"), "{}", a.text());
}

/// One canonical digest, different raw bytes, one side unindexed: still 409.
#[tokio::test]
async fn unindexed_differing_raw_bytes_are_409() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let (_, d) = publish(&mut s, "playbook", "ns/r1", "k: 1\n");
    register_unindexed(
        &mut s,
        "playbook",
        "ns/r2",
        1,
        "k:   1   # unindexed\n",
        None,
    );
    assert_eq!(digest_of(&s, "ns/r2", 1), d, "one canonical digest");
    assert_eq!(s.paths_with_digest(&d).expect("index read").len(), 1);
    let app = app(s, Some(TOKEN));

    let a = fails(&app, blob(&d), CONFLICT, "raw_bodies_differ").await;
    assert!(!a.text().contains("unindexed"), "{}", a.text());
}

#[tokio::test]
async fn blob_over_the_cap_is_413() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let big = format!("big: {}\n", "a".repeat(MAX_BLOB_BYTES));
    let (_, big) = publish(&mut s, "playbook", "ns/big", &big);
    let (_, small) = publish(&mut s, "playbook", "ns/small", "small: 1\n");
    let app = app(s, Some(TOKEN));
    let a = fails(&app, blob(&big), TOO_LARGE, "blob_too_large").await;
    assert!(a.bytes.len() < 1024, "the refusal carries no content");
    assert_eq!(call(&app, blob(&small)).await.status, OK);
}

// ---------------------------------------------------------------------------
// deps + locks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn deps_returns_the_closure_in_both_modes() {
    let f = fixture();
    let v = ok(&f.app, get("/api/catalog/v2/deps/ns/root?rev=1")).await;
    assert_eq!(v["complete"], true);
    assert_eq!(v["truncated"], false);
    assert_eq!(v["depth_limit"], 32);
    assert_eq!(paths_of(&v["nodes"]), ["ns/root", "ns/dep"]);
    let uri = "/api/catalog/v2/deps/ns/root?rev=1&depth=32&mode=declared";
    let v = ok(&f.app, get(uri)).await;
    assert_eq!(v["count"], 2);
    let lock = &f.seeded.lock;
    let uri = format!("/api/catalog/v2/deps/ns/root?rev=1&mode=locked&lock_digest={lock}");
    let v = ok(&f.app, get(&uri)).await;
    assert_eq!(v["count"], 2);
    assert_eq!(v["complete"], true);
}

#[tokio::test]
async fn deps_error_matrix() {
    let f = fixture();
    let cases = [
        ("ns/root?rev=1&depth=33", "depth_too_large"),
        ("ns/root", "missing_revision"),
        ("ns/root?rev=0", "invalid_revision"),
        ("ns/root?rev=x", "invalid_query"),
        ("ns/root?rev=1&foo=1", "invalid_query"),
        ("ns/root?rev=1&mode=locked", "missing_lock_digest"),
        ("ns/root?rev=1&mode=sideways", "invalid_mode"),
        (
            "ns/root?rev=1&mode=locked&lock_digest=sha256:1",
            "invalid_digest",
        ),
        ("single?rev=1", "invalid_path"),
    ];
    for (rest, code) in cases {
        let req = get(&format!("/api/catalog/v2/deps/{rest}"));
        fails(&f.app, req, BAD, code).await;
    }
    let lock = &f.seeded.lock;
    let req = get(&format!(
        "/api/catalog/v2/deps/ns/root?rev=1&lock_digest={lock}"
    ));
    fails(&f.app, req, BAD, "unexpected_lock_digest").await;
    let req = get("/api/catalog/v2/deps/ns/root?rev=9");
    fails(&f.app, req, NOT_FOUND, "not_found").await;
    let not_a_lock = &f.seeded.app_r1;
    let uri = format!("/api/catalog/v2/deps/ns/root?rev=1&mode=locked&lock_digest={not_a_lock}");
    fails(&f.app, get(&uri), NOT_FOUND, "not_found").await;
}

/// Codex round-3 P1: a malformed `invokes` target (any string: `assert_relation` does
/// not parse it) is listed as an `invalid_target` leaf with the target as written, and
/// a `via` is free text too. A userinfo URL, a `?token=` URL and a credential in `via`
/// never reach the `deps` answer: each such field is replaced with `<redacted>`, the
/// leaves stay listed (so the counts and `complete` are exact), and a plain target is
/// left as written.
#[tokio::test]
async fn deps_redacts_credential_bearing_free_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    publish(&mut s, "playbook", "ns/top", "name: top\n");
    let invokes = |to: &str| {
        Relation::new(
            EntityRef::pinned("playbook", "ns/top", 1),
            EntityRef::latest("playbook", to),
            RelationKind::Invokes,
            Provenance::Declared,
        )
    };
    let userinfo = "https://user:hunter2@example.com/x";
    let token = "https://example.com/x?token=secret-token-abc123";
    let encoded = "https%3A%2F%2Fuser%3Ahunter2%40example.com%2Fx";
    for to in [userinfo, token, encoded, "ns/nowhere"] {
        s.assert_relation(invokes(to)).expect("invokes");
    }
    let spec = DependencySpec {
        constraint: Constraint::Any,
        role: DepRole::ChildPlaybook,
        optional: false,
        templated: false,
        via: "step https://u:hunter2@example.com/y?sig=deadbeefcafe".into(),
    };
    let dep = Relation::new(
        EntityRef::pinned("playbook", "ns/top", 1),
        EntityRef::latest("playbook", "ns/missing"),
        RelationKind::DependsOn(spec),
        Provenance::Declared,
    );
    s.assert_relation(dep).expect("depends_on");
    let app = app(s, Some(TOKEN));

    let a = call(&app, get("/api/catalog/v2/deps/ns/top?rev=1")).await;
    assert_eq!(a.status, OK, "{}", a.text());
    a.echoes_nothing();
    let text = a.text();
    for needle in ["user:", "token=", "%40", "sig=", "example.com"] {
        assert!(!text.contains(needle), "{needle} leaked: {text}");
    }
    let v = a.json();
    assert_eq!(v["count"], 1, "{text}");
    assert_eq!(v["complete"], true, "{text}");
    let leaves = v["unresolved"].as_array().expect("unresolved");
    assert_eq!(leaves.len(), 5, "no leaf dropped: {text}");
    let targets: Vec<&str> = leaves
        .iter()
        .map(|l| l["target"].as_str().expect("target"))
        .collect();
    let redacted = targets.iter().filter(|t| **t == "<redacted>").count();
    assert_eq!(redacted, 3, "{text}");
    assert!(
        targets.contains(&"ns/nowhere"),
        "a plain target is kept: {text}"
    );
    let missing = leaves
        .iter()
        .find(|l| l["target"] == "ns/missing")
        .expect("the depends_on leaf, its plain target kept");
    assert_eq!(missing["location"], "<redacted>", "{text}");
}

#[tokio::test]
async fn locks_serves_the_canonical_lock_document_and_nothing_else() {
    let f = fixture();
    let uri = format!("/api/catalog/v2/locks/{}", f.seeded.lock);
    let a = call(&f.app, get(&uri)).await;
    assert_eq!(a.status, OK, "{}", a.text());
    assert_eq!(a.json()["root"]["path"], "ns/root");
    assert_eq!(
        Digest::sha256(&a.bytes),
        f.seeded.lock,
        "the exact canonical bytes"
    );
    assert_eq!(a.header(header::ETAG), format!("\"{}\"", f.seeded.lock));
    // A playbook's digest is not a lock: 404.
    let uri = format!("/api/catalog/v2/locks/{}", f.seeded.app_r1);
    fails(&f.app, get(&uri), NOT_FOUND, "not_found").await;
    let uri = format!("/api/catalog/v2/locks/{}", Digest::sha256(b"no such lock"));
    fails(&f.app, get(&uri), NOT_FOUND, "not_found").await;
    let req = get("/api/catalog/v2/locks/not-a-digest");
    fails(&f.app, req, BAD, "invalid_digest").await;
}

/// Codex round-4 P1: a lock's `unresolvable[].location` (the `via`) and `.constraint`
/// are free text recorded verbatim. A lock carrying a credential-shaped string fails
/// closed: `locks/{digest}` and `blob/{digest}` are the uniform 404 (the same bytes as
/// for an unknown digest), never the lock and never altered bytes; a clean lock with
/// an unresolvable entry is still served byte-for-byte.
#[tokio::test]
async fn a_lock_with_credential_bearing_free_text_is_never_served() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let mut record = |root: &str, via: &str| {
        publish(&mut s, "playbook", root, &format!("name: {root}\n"));
        let spec = DependencySpec {
            constraint: Constraint::Any,
            role: DepRole::ChildPlaybook,
            optional: true,
            templated: false,
            via: via.into(),
        };
        let edge = Relation::new(
            EntityRef::pinned("playbook", root, 1),
            EntityRef::latest("playbook", "ns/absent"),
            RelationKind::DependsOn(spec),
            Provenance::Declared,
        );
        s.assert_relation(edge).expect("depends_on");
        let r = CatalogRef::parse(&format!("{root}@1")).expect("ref");
        let recorded = s.record_lock(&r, 1_000, ACTOR, ResolveLimits::default());
        recorded.expect("lock").digest
    };
    const USERINFO: &str = "step https://u:hunter2@example.com/y?sig=deadbeefcafe";
    const SIGNED: &str = "tool https://example.com/x?token=secret-token-abc123";
    const CLEAN: &str = "workflow step \"s\", tool \"t1\"";
    let leaky = record("ns/leaky", USERINFO);
    let signed = record("ns/signed", SIGNED);
    let clean = record("ns/clean", CLEAN);
    let app = app(s, Some(TOKEN));

    let unknown = Digest::sha256(b"no such lock");
    let locks = |d: &Digest| get(&format!("/api/catalog/v2/locks/{d}"));
    let not_found = fails(&app, locks(&unknown), NOT_FOUND, "not_found").await;
    let blob_not_found = fails(&app, blob(&unknown), NOT_FOUND, "not_found").await;
    for d in [&leaky, &signed] {
        let a = call(&app, locks(d)).await;
        assert_eq!(a.status, NOT_FOUND, "{d}: {}", a.text());
        assert_eq!(a.bytes, not_found.bytes, "{d}: the uniform 404");
        assert!(a.headers.get(header::ETAG).is_none(), "{d}");
        a.echoes_nothing();
        let a = call(&app, blob(d)).await;
        assert_eq!(a.status, NOT_FOUND, "{d}: {}", a.text());
        assert_eq!(a.bytes, blob_not_found.bytes, "{d}: the uniform 404");
        a.echoes_nothing();
    }

    let a = call(&app, locks(&clean)).await;
    assert_eq!(a.status, OK, "{}", a.text());
    assert_eq!(Digest::sha256(&a.bytes), clean, "the exact canonical bytes");
    let v = a.json();
    assert_eq!(v["unresolvable"][0]["location"], CLEAN);
    let b = call(&app, blob(&clean)).await;
    assert_eq!(b.status, OK, "{}", b.text());
    assert_eq!(b.bytes, a.bytes, "the same bytes, unaltered");
}

// ---------------------------------------------------------------------------
// pointers + lineage
// ---------------------------------------------------------------------------

fn pointers_at(uri: &str) -> Request<Body> {
    get(&format!("/api/catalog/v2/pointers?uri={}", enc(uri)))
}

#[tokio::test]
async fn pointers_answers_metadata_only_and_never_echoes_a_uri() {
    let f = fixture();
    let a = call(&f.app, pointers_at(ORDERS_URI)).await;
    assert_eq!(a.status, OK, "{}", a.text());
    let v = a.json();
    assert_eq!(v["count"], 1);
    assert_eq!(v["complete"], true);
    assert_eq!(paths_of(&v["items"]), ["ns/datasets/orders"]);
    assert_eq!(v["items"][0]["resource_type"], "dataset");
    assert!(v.get("uri").is_none(), "the URI is never echoed");
    let text = a.text();
    assert!(!text.contains("s3://"), "{text}");
    assert!(!text.contains("\"content\""), "{text}");
    assert!(!text.contains("\"auth\""), "{text}");
    assert!(!text.contains("version_id"), "{text}");

    let v = ok(&f.app, pointers_at("s3://bucket/none")).await;
    assert_eq!(v["count"], 0);

    let refused = [
        "https://user:hunter2-pass@example.com/x",
        "https://bucket.s3.amazonaws.com/k?X-Amz-Signature=deadbeefcafe",
        "s3://b/-----BEGIN PRIVATE KEY-----MIIEvQ",
        "gopher://secret-token-abc123/x",
    ];
    for uri in refused {
        let a = fails(&f.app, pointers_at(uri), BAD, "invalid_uri").await;
        a.echoes_nothing();
    }
    let req = get("/api/catalog/v2/pointers");
    fails(&f.app, req, BAD, "missing_uri").await;
    let req = get("/api/catalog/v2/pointers?uri=s3%3A%2F%2Fb%2Fk&x=1");
    fails(&f.app, req, BAD, "invalid_query").await;
}

/// Codex round-5 P1: a yank reason is free text, so a credential-bearing one is shown
/// as `<redacted>` in **every** v2 answer that carries a lifecycle — `resolve` (path
/// and bare-digest refs), `resolve/batch`, `versions` and `pointers` — with the state
/// kept and the persisted reason unchanged. A userinfo URL and a signed URL.
#[tokio::test]
async fn a_credential_bearing_yank_reason_is_redacted_in_every_answer() {
    let reasons = [
        "leaked: https://deploy:hunter2-pass@example.com/x",
        "see https://bucket.s3.amazonaws.com/k?X-Amz-Signature=deadbeefcafe",
    ];
    let shown = json!({ "state": "yanked", "reason": "<redacted>" });
    for reason in reasons {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = open(dir.path(), true);
        publish(&mut s, "playbook", "ns/app", "name: app\n");
        publish(&mut s, "playbook", "ns/clean", "name: clean\n");
        pointer(&mut s, "ns/datasets/orders", ORDERS_URI);
        let yanked = Lifecycle::Yanked {
            reason: reason.into(),
        };
        for path in ["ns/app", "ns/datasets/orders"] {
            let to = yanked.clone();
            s.transition_lifecycle(path, 1, to, None, ACTOR.to_string(), 1)
                .expect("yank");
        }
        // A harmless reason is shown as is.
        let fine = Lifecycle::Yanked {
            reason: "superseded".into(),
        };
        s.transition_lifecycle("ns/clean", 1, fine, None, ACTOR.to_string(), 1)
            .expect("yank");
        let digest = digest_of(&s, "ns/app", 1).to_string();
        // Persisted data is untouched: the projection redacts, the store does not.
        let stored = s.revision("ns/app", 1).expect("read").expect("registered");
        assert_eq!(stored.lifecycle, yanked);
        let app = app(s, Some(TOKEN));

        let clean_of = |a: &Answer| {
            a.echoes_nothing();
            let text = a.text();
            for leak in ["example.com", "X-Amz-Signature", "amazonaws"] {
                assert!(!text.contains(leak), "{leak} leaked: {text}");
            }
        };
        let answers = [
            ("resolve path", resolve_ref("ns/app@1"), "/lifecycle"),
            ("resolve digest", resolve_ref(&digest), "/lifecycle"),
            (
                "batch",
                batch(json!(["ns/app@1", digest])),
                "/items/0/lifecycle",
            ),
            (
                "versions",
                get("/api/catalog/v2/versions/ns/app"),
                "/items/0/lifecycle",
            ),
            ("pointers", pointers_at(ORDERS_URI), "/items/0/lifecycle"),
        ];
        for (what, req, at) in answers {
            let a = call(&app, req).await;
            assert_eq!(a.status, OK, "{what}: {}", a.text());
            clean_of(&a);
            let v = a.json();
            assert_eq!(v.pointer(at), Some(&shown), "{what}: {v}");
            if what == "batch" {
                assert_eq!(v["items"][1]["lifecycle"], shown, "{what}: {v}");
            }
        }
        let v = ok(&app, resolve_ref("ns/clean@1")).await;
        let fine = json!({ "state": "yanked", "reason": "superseded" });
        assert_eq!(v["lifecycle"], fine);
    }
}

/// The round-5 `Allow` wrapper changes nothing for v1: a v1 path's wrong method is
/// still axum's empty 405 **with** `Allow`, token or not, and a v1 GET still answers.
#[tokio::test]
async fn v1_method_not_allowed_still_carries_allow() {
    let f = fixture();
    for auth in [Auth::Absent, Auth::Valid] {
        let a = call(&f.app, request("PUT", "/api/catalog/health", auth, None)).await;
        assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{}", a.text());
        assert!(a.bytes.is_empty(), "{}", a.text());
        assert_eq!(a.header(header::ALLOW), "GET,HEAD");
        let a = call(&f.app, request("PATCH", "/api/catalog/types", auth, None)).await;
        assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{}", a.text());
        assert!(a.headers.get(header::ALLOW).is_some());
    }
    let a = call(
        &f.app,
        request("GET", "/api/catalog/health", Auth::Absent, None),
    )
    .await;
    assert_eq!(a.status, OK, "{}", a.text());
}

fn lineage(rest: &str) -> Request<Body> {
    get(&format!("/api/catalog/v2/lineage/{rest}"))
}

#[tokio::test]
async fn lineage_is_one_hop_in_both_directions() {
    let f = fixture();
    let v = ok(&f.app, lineage("ns/datasets/orders?direction=up")).await;
    assert_eq!(v["count"], 1);
    assert_eq!(v["complete"], true);
    assert_eq!(v["depth"], 1);
    assert_eq!(v["items"][0]["playbook_path"], "ns/job");
    assert_eq!(v["items"][0]["kind"], "produces");
    assert_eq!(v["items"][0]["execution_id"], 7);
    let req = lineage("ns/datasets/orders?direction=down&rev=1&depth=1");
    let v = ok(&f.app, req).await;
    assert_eq!(v["items"][0]["playbook_path"], "ns/report");
    assert_eq!(v["items"][0]["kind"], "consumes");
    let v = ok(&f.app, lineage("ns/job?rev=1&direction=down")).await;
    assert_eq!(v["items"][0]["pointer_path"], "ns/datasets/orders");
    let v = ok(&f.app, lineage("ns/job?rev=1&direction=up")).await;
    assert_eq!(v["count"], 0);
    assert_eq!(v["complete"], true);
    let v = ok(&f.app, lineage("ns/report?rev=1&direction=up")).await;
    assert_eq!(v["count"], 1);

    let cases = [
        (
            "ns/datasets/orders?direction=up&depth=2",
            "depth_not_supported",
        ),
        (
            "ns/datasets/orders?direction=up&depth=0",
            "depth_not_supported",
        ),
        ("ns/datasets/orders", "invalid_direction"),
        ("ns/datasets/orders?direction=sideways", "invalid_direction"),
        ("ns/datasets/orders?direction=up&rev=0", "invalid_revision"),
        ("ns/datasets/orders?direction=up&as_of=1", "invalid_query"),
        ("ns/job?direction=up", "missing_revision"),
        ("single?direction=up", "invalid_path"),
    ];
    for (rest, code) in cases {
        fails(&f.app, lineage(rest), BAD, code).await;
    }
    let req = lineage("ns/nothing?direction=up");
    fails(&f.app, req, NOT_FOUND, "not_found").await;
    let req = lineage("ns/datasets/orders?direction=up&rev=5");
    fails(&f.app, req, NOT_FOUND, "not_found").await;
}

/// Claude round-3 P3: an existing path of a type lineage is not recorded for (a
/// credential, a publisher key, a trust policy, a bundle) answers exactly like a path
/// that does not exist: the uniform 404, never a type-revealing 400.
#[tokio::test]
async fn lineage_on_an_unsupported_type_is_the_uniform_404() {
    let f = fixture();
    let nothing = fails(
        &f.app,
        lineage("ns/nothing?direction=up"),
        NOT_FOUND,
        "not_found",
    )
    .await;
    for rest in [
        "ns/cred?direction=up",
        "ns/cred?direction=down&rev=1",
        "ns/keys/k1?direction=up",
        "ns/trust/t1?direction=down",
        "ns/xbundle?direction=up&rev=1",
    ] {
        let a = fails(&f.app, lineage(rest), NOT_FOUND, "not_found").await;
        assert_eq!(a.bytes, nothing.bytes, "{rest}: the same 404 body");
    }
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

fn search(query: &str) -> Request<Body> {
    get(&format!("/api/catalog/v2/search?{query}"))
}

#[tokio::test]
async fn search_and_combines_its_filters() {
    let f = fixture();
    let v = ok(&f.app, search("tag=prod")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/app"]);
    assert_eq!(v["items"][0]["resource_type"], "playbook");
    assert_eq!(v["complete"], true);
    assert_eq!(v["truncated_at"], Value::Null);
    let all_four = "type=playbook&tag=prod&attr=labels.team&q=ns";
    let v = ok(&f.app, search(all_four)).await;
    assert_eq!(paths_of(&v["items"]), ["ns/app"]);
    let v = ok(&f.app, search("type=credential&tag=prod")).await;
    assert_eq!(v["count"], 0);
    let v = ok(&f.app, search("type=credential")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/cred", "ns/poisoncred"]);
    let v = ok(&f.app, search("attr=labels.team")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/app"]);
    // `q` is a prefix at a segment boundary, narrowing another filter.
    let v = ok(&f.app, search("type=dataset&q=ns/datasets")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/datasets/orders"]);
    assert_eq!(v["items"][0]["resource_type"], "dataset");
    let v = ok(&f.app, search("type=dataset&q=ns/datasets/")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/datasets/orders"]);
    let v = ok(&f.app, search("type=dataset&q=ns/dat")).await;
    assert_eq!(v["count"], 0);
    let v = ok(&f.app, search("type=playbook&q=ns/app")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/app"]);
    // Blank values count as absent.
    let v = ok(&f.app, search("type=&attr=&tag=prod&q=")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/app"]);
    // Metadata only.
    let a = call(&f.app, search("type=credential")).await;
    assert!(!a.text().contains("vault://"), "{}", a.text());
    assert!(!a.text().contains("\"content\""), "{}", a.text());

    let cases = [
        ("", "no_filter"),
        ("type=&q=", "no_filter"),
        // A prefix alone is refused: no complete universe to search it in.
        ("q=ns", "prefix_needs_filter"),
        ("q=ns/datasets", "prefix_needs_filter"),
        ("type=&attr=&tag=&q=ns", "prefix_needs_filter"),
        ("tag=V1", "invalid_tag"),
        ("type=playbook&q=/", "invalid_prefix"),
        ("type=playbook&limit=10", "invalid_query"),
        ("type=playbook&cursor=abc", "invalid_query"),
    ];
    for (query, code) in cases {
        fails(&f.app, search(query), BAD, code).await;
    }
    // PR 21: a sensitive attribute search needs the read-sensitive token (the internal
    // token is not accepted); this fixture configures none, so the route is unconfigured
    // for it (tests/scoped_auth.rs covers the configured cases).
    let sensitive = [
        "attr=uses_credential.pg_main",
        "attr=uses_credential",
        "attr=labels.credential_owner",
        "attr=sys.tag.prod",
    ];
    for query in sensitive {
        let unavailable = StatusCode::SERVICE_UNAVAILABLE;
        fails(&f.app, search(query), unavailable, "scope_unconfigured").await;
    }
}

#[tokio::test]
async fn search_past_the_cap_says_so_instead_of_truncating_silently() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    for i in 0..=MAX_SEARCH_RESULTS {
        let path = format!("many/p{i:04}");
        publish(&mut s, "playbook", &path, &format!("n: {i}\n"));
    }
    publish(&mut s, "playbook", "other/x", "n: other\n");
    let app = app(s, Some(TOKEN));
    fails(&app, search("q=many"), BAD, "prefix_needs_filter").await;
    for query in ["type=playbook&q=many", "q=many&type=playbook"] {
        let v = ok(&app, search(query)).await;
        assert_eq!(v["count"], MAX_SEARCH_RESULTS, "{query}");
        assert_eq!(v["complete"], false, "{query}");
        assert_eq!(v["truncated_at"], MAX_SEARCH_RESULTS, "{query}");
        let paths = paths_of(&v["items"]);
        assert_eq!(paths.first().map(String::as_str), Some("many/p0000"));
        assert_eq!(paths.last().map(String::as_str), Some("many/p0499"));
    }
    let v = ok(&app, search("type=playbook&q=other")).await;
    assert_eq!(v["count"], 1);
    assert_eq!(v["complete"], true);
}

/// `publish` accepts a type declared nowhere (not a noetl type, not in c4). Such a path
/// is never silently missing: a prefix-only search (which could not see it) is refused,
/// and every accepted filter finds it, with its real type.
#[tokio::test]
async fn search_finds_paths_of_undeclared_custom_types() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    publish(&mut s, "widget", "ns/w1", "widget: 1\n");
    publish(&mut s, "playbook", "ns/p1", "name: p1\n");
    for path in ["ns/w1", "ns/p1"] {
        let team = AttributeValue::Text("core".into());
        let attr = Attribute::new(0, "labels.team", team);
        s.set_attribute(path, attr).expect("attribute");
    }
    let app = app(s, Some(TOKEN));

    fails(&app, search("q=ns"), BAD, "prefix_needs_filter").await;
    let v = ok(&app, search("type=widget&q=ns")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/w1"]);
    assert_eq!(v["items"][0]["resource_type"], "widget");
    assert_eq!(v["complete"], true);
    // Without `type=`, the type is read per returned path, undeclared types included.
    let v = ok(&app, search("attr=labels.team&q=ns")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/p1", "ns/w1"]);
    assert_eq!(v["items"][0]["resource_type"], "playbook");
    assert_eq!(v["items"][1]["resource_type"], "widget");
    assert_eq!(v["complete"], true);
    assert_eq!(v["truncated_at"], Value::Null);
}

/// A raw v1 `register` of a `widget` revision, with its own `archived_at`.
fn register_widget(s: &mut CatalogStore, path: &str, version: u32, archived_at: Option<i64>) {
    let body = format!("widget: {version}\n");
    let entity = Entity {
        resource_type: "widget".into(),
        path: path.into(),
        version,
        entity_id: version.into(),
        content_sha256: Digest::sha256(body.as_bytes()).hex().to_string(),
        content: Some(body),
        archived_at,
        meta: None,
    };
    s.register(entity).expect("raw registration");
}

/// Codex round-6 P2: without `type=`, an `attr=`/`tag=` match reports the type `type=`
/// would find it under (the highest unarchived revision, the `RevisionView` fold), not
/// v1 `latest`'s, which ignores a registration's own `archived_at`: such a path is
/// `null`, where v1 `latest` would name a type. (A same-revision re-registration
/// resetting an archive needs raw c1 ops; `catalog-store`'s `reads.rs` tests it.)
#[tokio::test]
async fn search_reports_the_live_type_honouring_a_registrations_own_archived_at() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    // Its only revision registered already archived.
    register_widget(&mut s, "ns/born_archived", 1, Some(1));
    // r1 tagged then archived (the tag survives), r2 registered already archived: no
    // live revision, but v1 `latest` returns r2.
    register_widget(&mut s, "ns/all_archived", 1, None);
    let tagged = s.move_tag("ns/all_archived", "prod", 1, None, ACTOR);
    tagged.expect("tag");
    register_widget(&mut s, "ns/all_archived", 2, Some(2));
    s.archive("ns/all_archived", 1, 3).expect("archive");
    // Live and tagged.
    register_widget(&mut s, "ns/live", 1, None);
    let tagged = s.move_tag("ns/live", "prod", 1, None, ACTOR);
    tagged.expect("tag");
    for path in ["ns/born_archived", "ns/all_archived", "ns/live"] {
        let team = AttributeValue::Text("core".into());
        let attr = Attribute::new(0, "labels.team", team);
        s.set_attribute(path, attr).expect("attribute");
    }
    assert!(s.latest("ns/born_archived").expect("latest").is_some());
    assert!(s.latest("ns/all_archived").expect("latest").is_some());
    let app = app(s, Some(TOKEN));

    let v = ok(&app, search("type=widget")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/live"]);
    let v = ok(&app, search("attr=labels.team")).await;
    let expected = ["ns/all_archived", "ns/born_archived", "ns/live"];
    assert_eq!(paths_of(&v["items"]), expected);
    assert_eq!(v["items"][0]["resource_type"], Value::Null);
    assert_eq!(v["items"][1]["resource_type"], Value::Null);
    assert_eq!(v["items"][2]["resource_type"], "widget");
    let v = ok(&app, search("tag=prod")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/all_archived", "ns/live"]);
    assert_eq!(v["items"][0]["resource_type"], Value::Null);
    assert_eq!(v["items"][1]["resource_type"], "widget");
    // Consistent with `type=`: exactly the paths reported as `widget` match it.
    let v = ok(&app, search("type=widget&attr=labels.team")).await;
    assert_eq!(paths_of(&v["items"]), ["ns/live"]);
}

// ---------------------------------------------------------------------------
// auth, surface, writes, gate
// ---------------------------------------------------------------------------

/// One representative request per route, some of them invalid on purpose: the token
/// is checked before the path, query or body is.
fn one_request_per_route(auth: Auth) -> Vec<Request<Body>> {
    let d = format!("sha256:{}", "a".repeat(64));
    let blob = format!("/api/catalog/v2/blob/{d}");
    let lock = format!("/api/catalog/v2/locks/{d}");
    let resolve = r#"{"ref":"ns/app"}"#.to_string();
    let refs = r#"{"refs":["ns/app"]}"#.to_string();
    let p = |method: &str, uri: &str, body: String| request(method, uri, auth, Some(body));
    let g = |uri: &str| request("GET", uri, auth, None);
    vec![
        p("POST", "/api/catalog/v2/resolve", resolve),
        p("POST", "/api/catalog/v2/resolve", "not json".to_string()),
        p("POST", "/api/catalog/v2/resolve/batch", refs),
        g("/api/catalog/v2/versions/ns/app"),
        g("/api/catalog/v2/versions/single"),
        g(&blob),
        g("/api/catalog/v2/blob/not-a-digest"),
        g("/api/catalog/v2/deps/ns/root?rev=1"),
        g("/api/catalog/v2/deps/ns/root?depth=99"),
        g(&lock),
        g("/api/catalog/v2/pointers?uri=s3%3A%2F%2Fb%2Fk"),
        g("/api/catalog/v2/lineage/ns/job?rev=1&direction=up"),
        g("/api/catalog/v2/lineage/ns/job?depth=5"),
        g("/api/catalog/v2/search?tag=prod"),
        g("/api/catalog/v2/search"),
    ]
}

#[tokio::test]
async fn every_v2_route_is_behind_the_internal_token() {
    // Unconfigured: 503 on every route, whatever the header says.
    let dir = tempfile::tempdir().expect("tempdir");
    let unconfigured = app(open(dir.path(), false), None);
    for auth in [Auth::Valid, Auth::Absent, Auth::Wrong] {
        for req in one_request_per_route(auth) {
            let what = format!("{} {}", req.method(), req.uri());
            let a = call(&unconfigured, req).await;
            let code = &a.error(StatusCode::SERVICE_UNAVAILABLE, "unconfigured");
            assert_eq!(code["error"]["code"], "unconfigured", "{what}");
        }
    }
    drop(unconfigured);

    // Configured: 403 without a valid bearer token.
    let f = fixture();
    for auth in [Auth::Absent, Auth::Wrong, Auth::NotBearer] {
        for req in one_request_per_route(auth) {
            let what = format!("{} {}", req.method(), req.uri());
            let a = call(&f.app, req).await;
            let code = &a.error(StatusCode::FORBIDDEN, "forbidden");
            assert_eq!(code["error"]["code"], "forbidden", "{what}");
            assert!(!a.text().contains(TOKEN), "{what}");
        }
    }
    // With it, never 403 or 503.
    for req in one_request_per_route(Auth::Valid) {
        let what = format!("{} {}", req.method(), req.uri());
        let status = call(&f.app, req).await.status;
        assert_ne!(status, StatusCode::FORBIDDEN, "{what}");
        assert_ne!(status, StatusCode::SERVICE_UNAVAILABLE, "{what}");
    }
}

/// A body that records whether anything ever polled a frame out of it.
fn tripwire_body(text: String) -> (Body, Arc<AtomicBool>) {
    let read = Arc::new(AtomicBool::new(false));
    let flag = read.clone();
    let body = Full::<Bytes>::from(text).map_frame(move |frame| {
        flag.store(true, Ordering::SeqCst);
        frame
    });
    (Body::new(body), read)
}

fn tripwire_post(uri: &str, auth: Auth, text: String) -> (Request<Body>, Arc<AtomicBool>) {
    let (body, read) = tripwire_body(text);
    let mut b = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json");
    match auth {
        Auth::Valid => b = b.header(header::AUTHORIZATION, format!("Bearer {TOKEN}")),
        Auth::Wrong => b = b.header(header::AUTHORIZATION, "Bearer not-the-token"),
        Auth::NotBearer => b = b.header(header::AUTHORIZATION, format!("Token {TOKEN}")),
        Auth::Absent => {}
    }
    (b.body(body).expect("request"), read)
}

/// Round-1 (both reviewers): the token is enforced by a layer **before** any
/// `Path`/`Query`/`Json` extraction, so an unauthenticated request — with an oversized
/// or malformed body, a malformed query, or a percent-encoded path — is 503/403 and its
/// body is never read.
#[tokio::test]
async fn the_token_is_checked_before_any_body_query_or_path_is_read() {
    let huge = || format!(r#"{{"ref":"{}"}}"#, "x".repeat(MAX_BODY_BYTES * 2));
    let bodies = || {
        [
            ("/api/catalog/v2/resolve", huge()),
            ("/api/catalog/v2/resolve/batch", huge()),
            ("/api/catalog/v2/resolve", "{not json".to_string()),
            (
                "/api/catalog/v2/resolve",
                r#"{"ref":"ns/app","as_of":1}"#.to_string(),
            ),
        ]
    };
    let gets = [
        "/api/catalog/v2/deps/ns/root?rev=x&depth=-1&unknown=1",
        "/api/catalog/v2/search?q=ns&limit=1",
        "/api/catalog/v2/versions/n%73/app",
        "/api/catalog/v2/blob/sha256%3A0000",
        "/api/catalog/v2/lineage/ns%2Fjob?direction=up",
    ];

    // Unconfigured: 503, body unread.
    let dir = tempfile::tempdir().expect("tempdir");
    let unconfigured = app(open(dir.path(), false), None);
    for (uri, text) in bodies() {
        let (req, read) = tripwire_post(uri, Auth::Valid, text);
        let a = call(&unconfigured, req).await;
        a.error(StatusCode::SERVICE_UNAVAILABLE, "unconfigured");
        assert!(!read.load(Ordering::SeqCst), "{uri}: body read before auth");
    }
    for uri in gets {
        let a = call(&unconfigured, request("GET", uri, Auth::Absent, None)).await;
        a.error(StatusCode::SERVICE_UNAVAILABLE, "unconfigured");
    }
    drop(unconfigured);

    // Configured, no valid token: 403, body unread.
    let f = fixture();
    for auth in [Auth::Absent, Auth::Wrong, Auth::NotBearer] {
        for (uri, text) in bodies() {
            let (req, read) = tripwire_post(uri, auth, text);
            let a = call(&f.app, req).await;
            a.error(StatusCode::FORBIDDEN, "forbidden");
            assert!(!read.load(Ordering::SeqCst), "{uri}: body read before auth");
        }
        for uri in gets {
            let a = call(&f.app, request("GET", uri, auth, None)).await;
            a.error(StatusCode::FORBIDDEN, "forbidden");
        }
    }

    // The tripwire works: with the token, the body is read (and the cap still applies).
    let (req, read) = tripwire_post("/api/catalog/v2/resolve", Auth::Valid, huge());
    fails(&f.app, req, TOO_LARGE, "body_too_large").await;
    assert!(read.load(Ordering::SeqCst), "an authenticated body is read");
    let body = r#"{"ref":"ns/app"}"#.to_string();
    let (req, read) = tripwire_post("/api/catalog/v2/resolve", Auth::Valid, body);
    assert_eq!(call(&f.app, req).await.status, OK);
    assert!(read.load(Ordering::SeqCst));
}

/// Codex round-1 P2: axum percent-decodes `Path` parameters, so `n%73/app` would reach
/// `CatalogPath::parse` as `ns/app`. A v2 request path with an escape of an ASCII byte,
/// a malformed escape, or escapes that are not valid UTF-8 is a fixed 400 (after the
/// token check), and never echoes the path. (Escapes of non-ASCII UTF-8 are accepted:
/// `non_ascii_paths_are_reachable_percent_encoded`.)
#[tokio::test]
async fn percent_encoded_path_parameters_are_refused() {
    let f = fixture();
    let d = f.seeded.app_r1.hex().to_string();
    let uris = [
        "/api/catalog/v2/versions/n%73/app".to_string(),
        "/api/catalog/v2/versions/ns%2Fapp".to_string(),
        "/api/catalog/v2/versions/ns/secret-token-abc123%20".to_string(),
        "/api/catalog/v2/versions/ns/app%2525".to_string(),
        "/api/catalog/v2/versions/ns/app%40latest".to_string(),
        "/api/catalog/v2/versions/ns/app%".to_string(),
        "/api/catalog/v2/versions/ns/app%zz".to_string(),
        "/api/catalog/v2/versions/ns/caf%C3".to_string(),
        "/api/catalog/v2/versions/ns/caf%C0%AF".to_string(),
        "/api/catalog/v2/versions/ns/caf%C3%A9%2F".to_string(),
        "/api/catalog/v2/deps/n%73/root?rev=1".to_string(),
        "/api/catalog/v2/lineage/ns/j%6Fb?rev=1&direction=up".to_string(),
        format!("/api/catalog/v2/blob/sha256%3A{d}"),
        format!("/api/catalog/v2/blob/sha256:{}%61", &d[..63]),
        format!("/api/catalog/v2/locks/sha256%3A{d}"),
    ];
    for uri in &uris {
        let a = fails(&f.app, get(uri), BAD, "percent_encoded_path").await;
        a.echoes_nothing();
        assert!(!a.text().contains("n%73"), "{uri}: {}", a.text());
    }
    // The canonical forms still answer.
    ok(&f.app, get("/api/catalog/v2/versions/ns/app")).await;
    assert_eq!(call(&f.app, blob(&f.seeded.app_r1)).await.status, OK);
    // Percent-encoding in the query string is unaffected (`uri=` needs it).
    ok(&f.app, pointers_at(ORDERS_URI)).await;
}

/// Codex round-3 P1: `CatalogPath` allows non-ASCII text after the namespace, and an
/// HTTP client must percent-encode it, so escapes of non-ASCII UTF-8 bytes are
/// accepted (upper or lower hex) and reach the path they spell. The token is still
/// checked first.
#[tokio::test]
async fn non_ascii_paths_are_reachable_percent_encoded() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    publish(&mut s, "playbook", "ns/café", "name: cafe\n");
    publish(&mut s, "playbook", "ns/データ/x", "name: data\n");
    let app = app(s, Some(TOKEN));

    for (uri, path) in [
        ("/api/catalog/v2/versions/ns/caf%C3%A9", "ns/café"),
        ("/api/catalog/v2/versions/ns/caf%c3%a9", "ns/café"),
        (
            "/api/catalog/v2/versions/ns/%E3%83%87%E3%83%BC%E3%82%BF/x",
            "ns/データ/x",
        ),
    ] {
        let v = ok(&app, get(uri)).await;
        assert_eq!(v["path"], path, "{uri}");
        assert_eq!(v["count"], 1, "{uri}");
        let a = call(&app, request("GET", uri, Auth::Absent, None)).await;
        a.error(StatusCode::FORBIDDEN, "forbidden");
    }
    let v = ok(&app, get("/api/catalog/v2/deps/ns/caf%C3%A9?rev=1")).await;
    assert_eq!(v["root"]["path"], "ns/café");
    let v = ok(
        &app,
        get("/api/catalog/v2/lineage/ns/caf%C3%A9?rev=1&direction=up"),
    )
    .await;
    assert_eq!(v["path"], "ns/café");
    // An unpublished non-ASCII path is an ordinary 404; a non-ASCII namespace is
    // refused by `CatalogPath` itself.
    let req = get("/api/catalog/v2/versions/ns/th%C3%A9");
    fails(&app, req, NOT_FOUND, "not_found").await;
    let req = get("/api/catalog/v2/versions/n%C3%A9/app");
    fails(&app, req, BAD, "invalid_path").await;
}

#[tokio::test]
async fn the_v2_surface_has_no_write_method() {
    let f = fixture();
    // PR 21b: + the read-sensitive `rdeps` and `audit` (both GET).
    assert_eq!(ROUTES.len(), 11);
    let digest = f.seeded.app_r1.to_string();
    for (method, path) in ROUTES {
        assert!(method == "GET" || method == "POST", "{method} {path}");
        let path = path.replace("{*path}", "ns/app");
        let path = path.replace("{digest}", &digest);
        for other in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            if other == method {
                continue;
            }
            // PR 20a: a method a read path serves as a **write** is one of the
            // declared write routes (tests/v2_write_api.rs covers it); every other
            // method on a read path is still not routed.
            if is_declared_write(other, &path) {
                continue;
            }
            let body = (other != "GET").then(|| "{}".to_string());
            let a = call(&f.app, request(other, &path, Auth::Valid, body)).await;
            let routed = format!("{other} {path} must not be routed");
            assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "{routed}");
        }
    }
    // PR 20a: the §4.3 writes exist now, each exactly a declared write route
    // (`v2_write::ROUTES`; tests/v2_write_api.rs checks that list against the router).
    let writes = [
        ("POST", "/api/catalog/v2/publish"),
        ("POST", "/api/catalog/v2/import"),
        ("PUT", "/api/catalog/v2/tags/ns/app"),
        ("DELETE", "/api/catalog/v2/tags/ns/app"),
        ("POST", "/api/catalog/v2/lifecycle"),
        ("POST", "/api/catalog/v2/pointers"),
        ("POST", "/api/catalog/v2/lineage/observed"),
    ];
    for (method, uri) in writes {
        assert!(is_declared_write(method, uri), "{method} {uri}");
    }
    // PR 20b's bundle / key / trust writes do not exist. (PR 21b routed `rdeps` and
    // `audit`: read-sensitive GETs, in `ROUTES`; tests/rdeps_audit.rs.)
    let absent = [
        ("POST", "/api/catalog/v2/publish/bundle"),
        ("POST", "/api/catalog/v2/keys"),
        ("POST", "/api/catalog/v2/trust"),
    ];
    for (method, uri) in absent {
        let body = (method != "GET").then(|| "{}".to_string());
        let status = call(&f.app, request(method, uri, Auth::Valid, body))
            .await
            .status;
        let refused = [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED];
        assert!(refused.contains(&status), "{method} {uri}: {status}");
    }
}

/// Round-2 (both reviewers, P1): the guard is a `route_layer`, so it wraps matched v2
/// routes only. An unknown path — v1 or under `/api/catalog/v2/` — is the app's plain
/// empty 404 (the v1 golden `route_unknown_404`), whatever the token says and whether
/// or not the token is configured; never the guard's 403/503 JSON.
#[tokio::test]
async fn unknown_paths_are_untouched_by_the_v2_guard() {
    let dir = tempfile::tempdir().expect("tempdir");
    let unconfigured = app(open(dir.path(), false), None);
    let f = fixture();
    let unknown = [
        "/api/catalog/nope",
        "/api/catalog/v2/nope",
        "/api/catalog/v2/resolve/nope",
        "/api/catalog/v2/blob/a/b",
        "/nope",
    ];
    for (name, svc) in [("unconfigured", &unconfigured), ("configured", &f.app)] {
        for auth in [Auth::Absent, Auth::Wrong, Auth::NotBearer, Auth::Valid] {
            for uri in unknown {
                for method in ["GET", "POST"] {
                    let body = (method == "POST").then(|| "{}".to_string());
                    let a = call(svc, request(method, uri, auth, body)).await;
                    let what = format!("{name} {method} {uri}: {}", a.text());
                    assert_eq!(a.status, StatusCode::NOT_FOUND, "{what}");
                    assert!(a.bytes.is_empty(), "{what}");
                }
            }
        }
    }
}

/// Whether `(method, uri)` is one of the PR 20a write routes
/// ([`catalog_api::v2_write::ROUTES`]); a `{*path}` template matches any non-empty
/// rest of the URI.
fn is_declared_write(method: &str, uri: &str) -> bool {
    catalog_api::v2_write::ROUTES.iter().any(|(m, template)| {
        let path_matches = match template.strip_suffix("{*path}") {
            Some(prefix) => uri
                .strip_prefix(prefix)
                .is_some_and(|rest| !rest.is_empty()),
            None => uri == *template,
        };
        *m == method && path_matches
    })
}

/// The `Allow` methods of a v2 path: every method the read and write route lists
/// declare for it (`get` also serves `HEAD`), as a set (axum's merge order is not
/// part of the contract).
fn allowed_methods(template: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let all = ROUTES.iter().chain(catalog_api::v2_write::ROUTES.iter());
    for (m, p) in all {
        if *p == template {
            out.insert(m.to_string());
            if *m == "GET" {
                out.insert("HEAD".to_string());
            }
        }
    }
    out
}

/// PR 21b: whether `(method, template)` is a read-sensitive-only route (`rdeps`,
/// `audit`). This file's fixture configures no read-sensitive token, so such a route's
/// own method is refused 503 `scope_unconfigured` for every bearer; the routes are
/// covered with the scope configured in tests/rdeps_audit.rs.
fn is_read_sensitive_route(method: &str, template: &str) -> bool {
    use catalog_api::policy::{lookup, Lookup, Rule, READ_SENSITIVE};
    lookup(method, template) == Lookup::Rule(Rule::Scopes(READ_SENSITIVE))
}

fn method_set(allow: &str) -> BTreeSet<String> {
    allow.split(',').map(|m| m.trim().to_string()).collect()
}

/// The `(method, path)` pairs [`catalog_api::v2::routes`] registers, read from its
/// source (whitespace-insensitive, so a rustfmt re-wrap does not matter). A routing
/// call this parser does not understand fails the test instead of being skipped.
fn routes_in_source() -> BTreeSet<(String, String)> {
    let src: String = include_str!("../src/v2.rs")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let start = src.find("pubfnroutes(").expect("v2::routes in source");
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
                "unparsed routing in v2::routes: {seg}"
            );
            found.insert((method.to_uppercase(), path.to_string()));
        }
    }
    found
}

/// Claude round-2 P3 / round-3 P1: [`ROUTES`] is hand-written, and the no-write check
/// walks it, so it must be exactly what the router serves. 1. it matches the
/// `.route(…)` calls in `v2::routes`; 2. behaviourally: `route_layer` wraps a matched
/// path's method endpoints **and its method-not-allowed fallback** (axum 0.8), so
/// without a token **every** method on a `ROUTES` path is the guard's 403 (never the
/// 405), while with a valid token a method the path does not serve is the router's
/// empty 405; ⚠ (Codex round-4 P1) an unauthenticated answer **never** carries
/// `Allow` (axum adds it outside every layer of the app router; `router()` serves
/// the app as the fallback of an outer route-less router whose
/// `strip_allow_from_auth_refusals` layer removes it from guard refusals — Claude /
/// Codex round-5 P1: round 4's app-level `Router::layer` ran too early), while with a
/// valid token the 405 is axum's own, `Allow` included; 3. with the token, every `ROUTES`
/// pair reaches its handler (a non-empty answer, never the router's empty 404/405);
/// 4. implicit `HEAD`: on a `GET` route it is the `GET` handler with the body stripped
/// (403 without a token; the `GET` status and an empty body with one), on a `POST`-only
/// route it is a method the path does not serve (403 without a token, empty 405 with
/// one); 5. plausible v2 paths outside `ROUTES` are the router's empty 404 for every
/// method, `HEAD` included, token or not (the guard never runs for them).
#[tokio::test]
async fn routes_const_is_exactly_what_the_router_serves() {
    let declared: BTreeSet<(String, String)> = ROUTES
        .iter()
        .map(|(m, p)| (m.to_string(), p.to_string()))
        .collect();
    assert_eq!(declared.len(), ROUTES.len(), "ROUTES has a duplicate");
    assert_eq!(
        routes_in_source(),
        declared,
        "ROUTES drifted from v2::routes"
    );

    let f = fixture();
    let digest = f.seeded.app_r1.to_string();
    let concrete = |p: &str| p.replace("{*path}", "ns/app").replace("{digest}", &digest);
    let allow_of = |a: &Answer| {
        a.headers
            .get(header::ALLOW)
            .map(|v| v.to_str().expect("visible ASCII").to_string())
    };
    for (method, path) in ROUTES {
        let uri = concrete(path);
        // What axum advertises for the path: `get` also serves HEAD; PR 20a: a read
        // path that also serves a write (`/pointers`: GET read, POST write) advertises
        // both (compared as a set).
        let allow = allowed_methods(path);
        let read_allow = if method == "GET" { "GET,HEAD" } else { "POST" };
        assert!(method_set(read_allow).is_subset(&allow), "{path}");
        for other in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
            let body = (other != "GET").then(|| "{}".to_string());
            let a = call(&f.app, request(other, &uri, Auth::Absent, body)).await;
            let what = format!("{other} {uri} (no token)");
            // route_layer wraps the matched path's whole method router, its 405
            // fallback included, so an unauthenticated wrong method is refused by
            // the guard too (403, the guard's JSON, never the 405), and never with
            // the `Allow` axum adds outside the app router (stripped by `router()`'s
            // outer wrapper). PR 21b: a read-sensitive route's own method with that
            // scope unconfigured (this fixture) is 503 `scope_unconfigured`; any method
            // it does not serve keeps the internal-token rule (403).
            if other == method && is_read_sensitive_route(method, path) {
                a.error(StatusCode::SERVICE_UNAVAILABLE, "scope_unconfigured");
            } else {
                a.error(StatusCode::FORBIDDEN, "forbidden");
            }
            assert_eq!(allow_of(&a), None, "{what}");
            if other == method {
                continue;
            }
            // PR 20a: a write this path serves (tests/v2_write_api.rs).
            if is_declared_write(other, &uri) {
                continue;
            }
            // With a valid token: axum's own 405, its `Allow` included.
            let ob = (other != "GET").then(|| "{}".to_string());
            let v = call(&f.app, request(other, &uri, Auth::Valid, ob)).await;
            let vwhat = format!("{other} {uri} (token): {} {}", v.status, v.text());
            assert_eq!(v.status, StatusCode::METHOD_NOT_ALLOWED, "{vwhat}");
            assert!(v.bytes.is_empty(), "{vwhat}");
            let advertised = allow_of(&v).map(|a| method_set(&a));
            assert_eq!(advertised.as_ref(), Some(&allow), "{vwhat}");
        }
        let body = (method != "GET").then(|| "{}".to_string());
        let served = call(&f.app, request(method, &uri, Auth::Valid, body)).await;
        let what = format!("{method} {uri}: {} {}", served.status, served.text());
        assert_ne!(served.status, StatusCode::METHOD_NOT_ALLOWED, "{what}");
        assert!(
            !served.bytes.is_empty(),
            "{what}: the handler was not reached"
        );
        let sensitive = is_read_sensitive_route(method, path);
        if sensitive {
            // PR 21b: the internal token is not accepted; the scope is unconfigured
            // here. tests/rdeps_audit.rs reaches these handlers with the scope set.
            served.error(StatusCode::SERVICE_UNAVAILABLE, "scope_unconfigured");
        }

        // Implicit HEAD. Without a token: the guard's 403 (body may be stripped),
        // never `Allow` (HEAD is a method a POST-only path does not serve).
        let h = call(&f.app, request("HEAD", &uri, Auth::Absent, None)).await;
        let refused = if sensitive {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(h.status, refused, "HEAD {uri} (no token)");
        assert_eq!(allow_of(&h), None, "HEAD {uri} (no token)");
        let h = call(&f.app, request("HEAD", &uri, Auth::Valid, None)).await;
        let hwhat = format!("HEAD {uri} (token): {} {}", h.status, h.text());
        if method == "GET" {
            // The GET handler ran: its status, never a body.
            assert_eq!(h.status, served.status, "{hwhat}");
        } else {
            // A POST-only path does not serve HEAD: axum's 405 with its `Allow`.
            assert_eq!(h.status, StatusCode::METHOD_NOT_ALLOWED, "{hwhat}");
            let advertised = allow_of(&h).map(|a| method_set(&a));
            assert_eq!(advertised.as_ref(), Some(&allow), "{hwhat}");
        }
        assert!(h.bytes.is_empty(), "{hwhat}");
    }

    // PR 20a routed these four §4.3 write paths (and only with their declared
    // methods: tests/v2_write_api.rs); they are no longer "unrouted".
    for (method, uri) in [
        ("POST", "/api/catalog/v2/publish"),
        ("POST", "/api/catalog/v2/import"),
        ("PUT", "/api/catalog/v2/tags/ns/app"),
        ("POST", "/api/catalog/v2/lifecycle"),
    ] {
        assert!(is_declared_write(method, uri), "{method} {uri}");
    }
    // Paths a later PR might add (§4.3, PR 20b) or a typo might serve: not routed.
    let unrouted = [
        "/api/catalog/v2/publish/bundle",
        "/api/catalog/v2/keys",
        "/api/catalog/v2/keys/k1",
        "/api/catalog/v2/trust",
        "/api/catalog/v2/import/x",
        "/api/catalog/v2/tags",
        "/api/catalog/v2/lifecycle/x",
        "/api/catalog/v2/rdeps",
        "/api/catalog/v2/audit",
        "/api/catalog/v2/resolve/ns/app",
        "/api/catalog/v2/pointers/x",
        "/api/catalog/v2/search/x",
        "/api/catalog/v2/locks/a/b",
        "/api/catalog/v2/versions",
        "/api/catalog/v2/deps",
        "/api/catalog/v2/lineage",
    ];
    for uri in unrouted {
        for method in ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE"] {
            for auth in [Auth::Absent, Auth::Valid] {
                let has_body = !matches!(method, "GET" | "HEAD");
                let body = has_body.then(|| "{}".to_string());
                let a = call(&f.app, request(method, uri, auth, body)).await;
                let what = format!("{method} {uri}: {} {}", a.status, a.text());
                assert_eq!(a.status, StatusCode::NOT_FOUND, "{what}");
                assert!(a.bytes.is_empty(), "{what}");
            }
        }
    }
}

/// Codex round-4 P1: an unauthenticated request learns nothing about routing. On
/// every `ROUTES` path, for **every** method (`HEAD` and `OPTIONS` included), every
/// auth failure (missing, wrong, not bearer → 403; token unconfigured → 503) is the
/// guard's refusal with **no `Allow` header**, and — `HEAD` aside, whose body axum
/// strips — the same status and body bytes whether the path serves the method or not.
/// With a valid token, a method the path does not serve is axum's empty 405 **with**
/// `Allow` (the documented authenticated behaviour).
#[tokio::test]
async fn no_auth_refusal_carries_an_allow_header() {
    let f = fixture();
    let dir = tempfile::tempdir().expect("tempdir");
    let unconfigured = app(open(dir.path(), false), None);
    let digest = f.seeded.app_r1.to_string();
    let methods = ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"];
    let refused = StatusCode::FORBIDDEN;
    let unset = StatusCode::SERVICE_UNAVAILABLE;
    let cases = [
        (&f.app, Auth::Absent, refused),
        (&f.app, Auth::Wrong, refused),
        (&f.app, Auth::NotBearer, refused),
        (&unconfigured, Auth::Absent, unset),
        (&unconfigured, Auth::Valid, unset),
    ];
    for (route_method, path) in ROUTES {
        let uri = path.replace("{*path}", "ns/app");
        let uri = uri.replace("{digest}", &digest);
        // PR 21b: with the read-sensitive scope unconfigured (this fixture), a
        // read-sensitive route's GET/HEAD is 503 `scope_unconfigured` while an unserved
        // method is 403 (the documented, settled method-not-served rule), so the
        // one-body-for-every-method check does not apply there; tests/rdeps_audit.rs
        // checks those routes, `Allow` included, with the scope configured and not.
        let sensitive = is_read_sensitive_route(route_method, path);
        for (svc, auth, status) in cases {
            if sensitive && status == refused {
                continue;
            }
            let mut first: Option<Vec<u8>> = None;
            for method in methods {
                let has_body = !matches!(method, "GET" | "HEAD" | "OPTIONS");
                let body = has_body.then(|| "{}".to_string());
                let a = call(svc, request(method, &uri, auth, body)).await;
                let what = format!("{method} {uri}: {} {}", a.status, a.text());
                assert_eq!(a.status, status, "{what}");
                assert!(a.headers.get(header::ALLOW).is_none(), "{what}");
                if method == "HEAD" {
                    assert!(a.bytes.is_empty(), "{what}");
                    continue;
                }
                // One body for every method, served or not.
                let one = first.get_or_insert_with(|| a.bytes.clone());
                assert_eq!(&a.bytes, one, "{what}");
            }
        }
        // Authenticated: axum's 405 for an unserved method, `Allow` included.
        let put = request("PUT", &uri, Auth::Valid, Some("{}".into()));
        let a = call(&f.app, put).await;
        assert_eq!(a.status, StatusCode::METHOD_NOT_ALLOWED, "PUT {uri}");
        assert!(a.headers.get(header::ALLOW).is_some(), "PUT {uri} (token)");
    }
}

/// One probe op per dataset (c1, c2, c3, c4) through the v1 repository view; returns
/// each op's sequence. The c4 probe declares a fresh type (two rows: the type and its
/// registry entry, the same count every time).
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

#[tokio::test]
async fn no_v2_read_appends_anything() {
    let f = fixture();
    let mut n = 0;
    let a = probe(&f.store, &mut n);
    let b = probe(&f.store, &mut n);
    exercise_every_route(&f.app, &f.seeded).await;
    for req in one_request_per_route(Auth::Valid) {
        call(&f.app, req).await;
    }
    let c = probe(&f.store, &mut n);
    for i in 0..4 {
        assert_eq!(
            c[i] - b[i],
            b[i] - a[i],
            "the v2 reads appended to dataset {i}"
        );
    }
}

/// A successful call on every route.
async fn exercise_every_route(app: &axum::Router, seeded: &Seeded) {
    let lock = &seeded.lock;
    let r1 = seeded.app_r1.to_string();
    let locked = format!("/api/catalog/v2/deps/ns/root?rev=1&mode=locked&lock_digest={lock}");
    let reqs = vec![
        resolve_ref("ns/app"),
        batch(json!(["ns/app", r1])),
        get("/api/catalog/v2/versions/ns/app"),
        blob(&seeded.app_r1),
        get("/api/catalog/v2/deps/ns/root?rev=1"),
        get(&locked),
        get(&format!("/api/catalog/v2/locks/{lock}")),
        pointers_at(ORDERS_URI),
        lineage("ns/datasets/orders?direction=up"),
        lineage("ns/job?rev=1&direction=down"),
        search("type=playbook&tag=prod"),
    ];
    for req in reqs {
        let what = format!("{} {}", req.method(), req.uri());
        let a = call(app, req).await;
        assert_eq!(a.status, OK, "{what}: {}", a.text());
    }
}

#[tokio::test]
async fn every_route_reads_with_the_v2_gate_on_and_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    let seeded = seed(&mut open(dir.path(), true));
    // Gate on (a fresh open of the seeded store).
    let on = app(open(dir.path(), true), Some(TOKEN));
    exercise_every_route(&on, &seeded).await;
    drop(on);
    // Gate off: CATALOG_V2_WRITES's default. Reads answer the same.
    let off = app(open(dir.path(), false), Some(TOKEN));
    exercise_every_route(&off, &seeded).await;
    let v = ok(&off, resolve_ref("ns/app")).await;
    assert_eq!(v["pin"]["revision"], 2);
    let v = ok(&off, get("/api/catalog/v2/versions/ns/app")).await;
    assert_eq!(v["count"], 3);
}
