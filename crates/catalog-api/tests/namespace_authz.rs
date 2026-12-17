//! **Namespace authorization for scoped tokens, over HTTP** (roadmap PR 21; ADR-5;
//! design/unified-catalog.md §6).
//!
//! `CATALOG_TOKEN_NAMESPACES` parsing (every startup refusal, none echoing the value),
//! then each scoped write and the sensitive search allowed in a granted namespace and
//! refused (403 `namespace_forbidden`, nothing written) outside it, the internal token
//! unrestricted, a scoped token with no entry touching nothing, and the alias escapes
//! — `MUNO/x`, `Muno/x`, `muno/../travel/x`, `./muno/x`, `muno//x`, `muno/x/`,
//! `muno /x`, full-width and zero-width spellings, `%6duno` in a URL, `muno%2Fx` in a
//! body, `travel/muno/x` — each a refused path or a different namespace, never `muno`.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use catalog_api::namespaces::{is_canonical_namespace, namespace_of_prefix, Grant};
use catalog_api::{router, ApiState, AuthClass, NamespaceGrants, SharedRepository};
use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{Attribute, AttributeValue, DatasetPointer, Locator, PublishRequest};
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const INTERNAL: &str = "ns-authz-internal-token";
const READ_SENSITIVE: &str = "ns-authz-read-sensitive-token";
const PUBLISH: &str = "ns-authz-publish-token";
const ADMIN: &str = "ns-authz-admin-token";
const ACTOR: &str = "token:seed";

const VARIABLE: &str = "CATALOG_TOKEN_NAMESPACES";

// ---------------------------------------------------------------------------
// parsing
// ---------------------------------------------------------------------------

#[test]
fn unset_or_blank_grants_nothing() {
    for value in [None, Some(""), Some("   ")] {
        let g = NamespaceGrants::from_env_value(value).expect("no grants");
        assert_eq!(g, NamespaceGrants::none());
        for class in [
            AuthClass::ReadSensitive,
            AuthClass::Publish,
            AuthClass::Admin,
        ] {
            assert_eq!(g.grant(class), &Grant::Nothing, "{class:?}");
            assert!(!g.allows(class, "muno"), "{class:?}");
            assert!(!g.has_entry(class), "{class:?}");
        }
        // The internal token is unrestricted.
        assert!(g.allows(AuthClass::Internal, "muno"));
    }
}

#[test]
fn a_valid_map_grants_exactly_what_it_lists() {
    let text = r#"{"publish": ["muno", "travel"], "admin": ["*"], "read-sensitive": []}"#;
    let g = NamespaceGrants::parse(text).expect("valid");
    assert!(g.allows(AuthClass::Publish, "muno"));
    assert!(g.allows(AuthClass::Publish, "travel"));
    for other in ["MUNO", "Muno", "mun", "munox", "muno ", "other", "system"] {
        assert!(!g.allows(AuthClass::Publish, other), "{other:?}");
    }
    assert!(g.has_every(AuthClass::Admin));
    assert!(g.allows(AuthClass::Admin, "anything"));
    // An empty array is an entry that grants nothing.
    assert_eq!(g.grant(AuthClass::ReadSensitive), &Grant::Nothing);
    assert!(!g.allows(AuthClass::ReadSensitive, "muno"));
    // Namespaces of the canonical charset, case preserved.
    let g = NamespaceGrants::parse(r#"{"publish": ["Team-1.a_b"]}"#).expect("valid");
    assert!(g.allows(AuthClass::Publish, "Team-1.a_b"));
    assert!(!g.allows(AuthClass::Publish, "team-1.a_b"));
}

#[test]
fn every_malformed_map_is_a_startup_error_that_never_echoes_it() {
    let bad = [
        // not an object
        "zq-not-json",
        "[\"zq\"]",
        "\"zq\"",
        "{",
        // unknown keys (the internal token is unrestricted: no entry for it)
        r#"{"internal": ["zq"]}"#,
        r#"{"Publish": ["zq"]}"#,
        r#"{"read_sensitive": ["zq"]}"#,
        r#"{"zq": ["muno"]}"#,
        // a scope twice
        r#"{"publish": ["zq"], "publish": ["zqq"]}"#,
        // not an array of strings
        r#"{"publish": "zq"}"#,
        r#"{"publish": [1]}"#,
        r#"{"publish": [null]}"#,
        r#"{"publish": {"zq": true}}"#,
        // the reserved namespace, any case
        r#"{"publish": ["system"]}"#,
        r#"{"admin": ["SYSTEM"]}"#,
        r#"{"read-sensitive": ["System"]}"#,
        // not canonical
        r#"{"publish": [""]}"#,
        r#"{"publish": ["."]}"#,
        r#"{"publish": [".."]}"#,
        r#"{"publish": ["zq/x"]}"#,
        r#"{"publish": [" zq"]}"#,
        r#"{"publish": ["zq "]}"#,
        r#"{"publish": ["z q"]}"#,
        r#"{"publish": ["z%71"]}"#,
        r#"{"publish": ["ｚｑ"]}"#,
        "{\"publish\": [\"z\u{200b}q\"]}",
        r#"{"publish": ["zq@1"]}"#,
        r#"{"publish": ["sha256:zq"]}"#,
        // a namespace twice; "*" with anything else
        r#"{"publish": ["zq", "zq"]}"#,
        r#"{"publish": ["*", "zq"]}"#,
        r#"{"publish": ["*", "*"]}"#,
    ];
    for text in bad {
        let e = NamespaceGrants::parse(text).expect_err(text);
        assert_eq!(e.variable, VARIABLE, "{text}");
        assert_eq!(e.entry, None, "{text}");
        let shown = e.to_string();
        assert!(shown.starts_with("CATALOG_TOKEN_NAMESPACES: "), "{shown}");
        assert!(
            !shown.contains("zq") && !shown.contains("ｚ"),
            "{text}: {shown}"
        );
        let via_env = NamespaceGrants::from_env_value(Some(text)).expect_err(text);
        assert_eq!(via_env, e);
    }
}

#[test]
fn canonical_namespaces_are_what_catalog_path_accepts() {
    for ok in ["muno", "MUNO", "a", "a.b", "a-b_c", "x1"] {
        assert!(is_canonical_namespace(ok), "{ok:?}");
    }
    for bad in [
        "",
        ".",
        "..",
        "mu no",
        " muno",
        "muno/",
        "muno/x",
        "m%75no",
        "ｍｕｎｏ",
        "mu\u{200b}no",
        "mu\\no",
        "mu@no",
        "mu#no",
    ] {
        assert!(!is_canonical_namespace(bad), "{bad:?}");
    }
}

#[test]
fn a_search_prefix_names_a_namespace_only_when_canonical() {
    assert_eq!(namespace_of_prefix("muno").as_deref(), Some("muno"));
    assert_eq!(namespace_of_prefix("muno/app").as_deref(), Some("muno"));
    assert_eq!(
        namespace_of_prefix("travel/muno").as_deref(),
        Some("travel")
    );
    assert_eq!(namespace_of_prefix("MUNO").as_deref(), Some("MUNO"));
    for bad in [
        "muno/../travel",
        "./muno",
        "muno//x",
        "/muno",
        "muno /x",
        "ｍｕｎｏ",
        "mu\u{200b}no",
        "m%75no",
        "",
    ] {
        assert_eq!(namespace_of_prefix(bad), None, "{bad:?}");
    }
}

// ---------------------------------------------------------------------------
// over HTTP
// ---------------------------------------------------------------------------

struct Fixture {
    app: axum::Router,
    store: SharedRepository,
    _dir: tempfile::TempDir,
}

fn publish_seed(s: &mut CatalogStore, path: &str) {
    let req = PublishRequest::new("playbook", path, "name: seed\n", MEDIA_TYPE_PLAYBOOK, ACTOR)
        .expect("digestable");
    s.publish(req).expect("publish");
}

/// `muno/app` and `travel/app` (r1 each, both carrying `uses_credential.pg_main`),
/// every token configured, and the given grants.
fn fixture(grants: &str) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = StoreConfig::new(dir.path()).with_v2_writes(true);
    let mut s = CatalogStore::open(&cfg).expect("open store");
    for path in ["muno/app", "travel/app"] {
        publish_seed(&mut s, path);
        let cred = Attribute::new(0, "uses_credential.pg_main", AttributeValue::Flag(true));
        s.set_attribute(path, cred).expect("attribute");
    }
    let state = ApiState::with_token(s, Some(INTERNAL.into()))
        .with_read_sensitive_token(Some(READ_SENSITIVE.into()))
        .with_publish_token(Some(PUBLISH.into()))
        .with_admin_token(Some(ADMIN.into()))
        .with_token_namespaces(NamespaceGrants::parse(grants).expect("grants"));
    Fixture {
        store: state.store.clone(),
        app: router(state),
        _dir: dir,
    }
}

/// Every scoped token granted `muno` only.
fn muno_only() -> Fixture {
    fixture(r#"{"read-sensitive": ["muno"], "publish": ["muno"], "admin": ["muno"]}"#)
}

fn send(method: &str, uri: &str, token: &str, body: Option<Value>) -> Request<Body> {
    let b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    match body {
        None => b.body(Body::empty()).expect("request"),
        Some(v) => b
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(v.to_string()))
            .expect("request"),
    }
}

struct Answer {
    status: StatusCode,
    bytes: Vec<u8>,
}

impl Answer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }

    fn error(&self, status: StatusCode, code: &str, what: &str) {
        assert_eq!(self.status, status, "{what}: {}", self.text());
        assert_eq!(
            self.json()["error"]["code"],
            code,
            "{what}: {}",
            self.text()
        );
    }
}

async fn call(app: &axum::Router, req: Request<Body>) -> Answer {
    let res = app.clone().oneshot(req).await.expect("infallible");
    let status = res.status();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    Answer {
        status,
        bytes: bytes.to_vec(),
    }
}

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

fn publish_body(path: &str) -> Value {
    json!({
        "resource_type": "playbook",
        "path": path,
        "content_b64": b64(format!("name: {}\n", path.len()).as_bytes()),
    })
}

fn pointer_body(path: &str) -> Value {
    let mut p = DatasetPointer::new(Locator::parse("s3://bucket/ns-authz/x").expect("uri"));
    p.version_id = Some("1".into());
    let pointer = serde_json::to_value(p).expect("pointer json");
    json!({"resource_type": "dataset", "path": path, "pointer": pointer})
}

fn written(f: &Fixture, path: &str) -> bool {
    let s = f.store.lock().expect("lock");
    s.latest(path).expect("read").is_some()
}

const PUBLISH_URI: &str = "/api/catalog/v2/publish";
const LIFECYCLE_URI: &str = "/api/catalog/v2/lifecycle";
const POINTERS_URI: &str = "/api/catalog/v2/pointers";

#[tokio::test]
async fn publish_is_confined_to_the_granted_namespaces() {
    let f = muno_only();
    let req = send("POST", PUBLISH_URI, PUBLISH, Some(publish_body("muno/new")));
    let a = call(&f.app, req).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.text());
    let req = send(
        "POST",
        PUBLISH_URI,
        PUBLISH,
        Some(publish_body("travel/new")),
    );
    let a = call(&f.app, req).await;
    a.error(StatusCode::FORBIDDEN, "namespace_forbidden", "travel/new");
    assert!(!written(&f, "travel/new"));
    // The refusal names neither the namespace nor the path.
    assert!(!a.text().contains("travel"), "{}", a.text());
    // The internal token is unrestricted.
    let req = send(
        "POST",
        PUBLISH_URI,
        INTERNAL,
        Some(publish_body("travel/new")),
    );
    let a = call(&f.app, req).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.text());
}

/// Every alias of `muno` in a body path is a refused path (400 `invalid_path`) or a
/// different namespace (403 `namespace_forbidden`); none is written.
#[tokio::test]
async fn no_alias_of_a_granted_namespace_escapes_it() {
    let f = fixture(r#"{"publish": ["travel"]}"#);
    let forbidden = (StatusCode::FORBIDDEN, "namespace_forbidden");
    let invalid = (StatusCode::BAD_REQUEST, "invalid_path");
    // The publish token is granted `travel` only; each case tries to reach `muno` or
    // to pass as `travel`.
    let cases: [(&str, (StatusCode, &str)); 15] = [
        ("muno/x", forbidden),
        ("MUNO/x", forbidden),
        ("Muno/x", forbidden),
        ("TRAVEL/x", forbidden),
        ("Travel/x", forbidden),
        ("muno/travel/x", forbidden),
        ("travel/../muno/x", invalid),
        ("./travel/x", invalid),
        ("travel//x", invalid),
        ("travel/x/", invalid),
        ("/travel/x", invalid),
        ("travel /x", invalid),
        ("ｔｒａｖｅｌ/x", invalid),
        ("tra\u{200b}vel/x", invalid),
        ("travel%2Fx", invalid),
    ];
    for (path, (status, code)) in cases {
        let req = send("POST", PUBLISH_URI, PUBLISH, Some(publish_body(path)));
        let a = call(&f.app, req).await;
        a.error(status, code, path);
        assert!(!a.text().contains(path), "{path:?} echoed: {}", a.text());
    }
    // The granted namespace itself works, and only exactly it was written.
    let req = send("POST", PUBLISH_URI, PUBLISH, Some(publish_body("travel/x")));
    let a = call(&f.app, req).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.text());
    for other in ["muno/x", "MUNO/x", "Muno/x", "muno/travel/x", "TRAVEL/x"] {
        assert!(!written(&f, other), "{other} was written");
    }
    // The reserved namespace stays refused (by the store's own rule) even under "*".
    let f = fixture(r#"{"publish": ["*"]}"#);
    let req = send("POST", PUBLISH_URI, PUBLISH, Some(publish_body("system/x")));
    call(&f.app, req)
        .await
        .error(StatusCode::BAD_REQUEST, "system_namespace", "system/x");
}

/// The tags catch-all: the namespace of the **decoded, parsed** path parameter. A
/// percent-escaped ASCII byte is refused before the handler (`%6duno`, `muno%2Fapp`).
#[tokio::test]
async fn tag_writes_check_the_namespace_of_the_path_parameter() {
    let f = muno_only();
    let tag = |rev: u32| json!({"tag": "prod", "revision": rev, "expected": null});
    let req = send(
        "PUT",
        "/api/catalog/v2/tags/muno/app",
        PUBLISH,
        Some(tag(1)),
    );
    let a = call(&f.app, req).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    let cases = [
        (
            "/api/catalog/v2/tags/travel/app",
            StatusCode::FORBIDDEN,
            "namespace_forbidden",
        ),
        (
            "/api/catalog/v2/tags/MUNO/app",
            StatusCode::FORBIDDEN,
            "namespace_forbidden",
        ),
        (
            "/api/catalog/v2/tags/muno/../travel/app",
            StatusCode::BAD_REQUEST,
            "invalid_path",
        ),
        (
            "/api/catalog/v2/tags/%6duno/app",
            StatusCode::BAD_REQUEST,
            "percent_encoded_path",
        ),
        (
            "/api/catalog/v2/tags/muno%2Fapp",
            StatusCode::BAD_REQUEST,
            "percent_encoded_path",
        ),
    ];
    for (uri, status, code) in cases {
        let a = call(&f.app, send("PUT", uri, PUBLISH, Some(tag(1)))).await;
        a.error(status, code, uri);
        let removal = format!("{uri}?tag=prod&expected=none");
        let a = call(&f.app, send("DELETE", &removal, PUBLISH, None)).await;
        a.error(status, code, &removal);
    }
    // Nothing moved on travel/app.
    let uri = "/api/catalog/v2/versions/travel/app";
    let a = call(&f.app, send("GET", uri, INTERNAL, None)).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    assert!(!a.text().contains("\"prod\""), "{}", a.text());
}

#[tokio::test]
async fn lifecycle_checks_the_namespace_for_publish_and_for_the_admin_yank() {
    let f = muno_only();
    let to = |path: &str, state: &str| {
        let mut body = json!({"path": path, "revision": 1, "to": state});
        if state == "yanked" {
            body["reason"] = json!("CVE-2026-2");
        }
        body
    };
    let req = send(
        "POST",
        LIFECYCLE_URI,
        PUBLISH,
        Some(to("travel/app", "deprecated")),
    );
    call(&f.app, req).await.error(
        StatusCode::FORBIDDEN,
        "namespace_forbidden",
        "publish travel",
    );
    let req = send(
        "POST",
        LIFECYCLE_URI,
        ADMIN,
        Some(to("travel/app", "yanked")),
    );
    call(&f.app, req)
        .await
        .error(StatusCode::FORBIDDEN, "namespace_forbidden", "admin travel");
    let req = send("POST", LIFECYCLE_URI, ADMIN, Some(to("MUNO/app", "yanked")));
    call(&f.app, req)
        .await
        .error(StatusCode::FORBIDDEN, "namespace_forbidden", "admin MUNO");
    let req = send(
        "POST",
        LIFECYCLE_URI,
        PUBLISH,
        Some(to("muno/app", "deprecated")),
    );
    let a = call(&f.app, req).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    let req = send("POST", LIFECYCLE_URI, ADMIN, Some(to("muno/app", "yanked")));
    let a = call(&f.app, req).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    // travel/app is untouched.
    let uri = "/api/catalog/v2/versions/travel/app";
    let a = call(&f.app, send("GET", uri, INTERNAL, None)).await;
    assert_eq!(
        a.json()["items"][0]["lifecycle"]["state"],
        "published",
        "{}",
        a.text()
    );
}

#[tokio::test]
async fn pointer_registration_checks_the_pointer_path() {
    let f = muno_only();
    let req = send(
        "POST",
        POINTERS_URI,
        PUBLISH,
        Some(pointer_body("travel/datasets/d")),
    );
    call(&f.app, req).await.error(
        StatusCode::FORBIDDEN,
        "namespace_forbidden",
        "travel pointer",
    );
    assert!(!written(&f, "travel/datasets/d"));
    let req = send(
        "POST",
        POINTERS_URI,
        PUBLISH,
        Some(pointer_body("muno/datasets/d")),
    );
    let a = call(&f.app, req).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.text());
}

/// Import and observed lineage are internal-only routes: a scoped token is refused
/// whatever namespace it holds, so the paths they reference are never a scoped
/// token's to choose.
#[tokio::test]
async fn internal_only_writes_refuse_every_scoped_token() {
    let f = fixture(r#"{"read-sensitive": ["*"], "publish": ["*"], "admin": ["*"]}"#);
    let import = json!({"resource_type": "playbook", "path": "muno/imp", "revision": 1,
        "content_b64": b64(b"name: imp\n"), "source": "server:1"});
    let lineage = json!({"items": [{"execution_id": 1,
        "playbook": {"path": "muno/app", "revision": 1},
        "pointer": {"path": "travel/datasets/d", "revision": 1}, "kind": "produces"}]});
    for token in [READ_SENSITIVE, PUBLISH, ADMIN] {
        let req = send(
            "POST",
            "/api/catalog/v2/import",
            token,
            Some(import.clone()),
        );
        call(&f.app, req)
            .await
            .error(StatusCode::FORBIDDEN, "forbidden", "import");
        let uri = "/api/catalog/v2/lineage/observed";
        let req = send("POST", uri, token, Some(lineage.clone()));
        call(&f.app, req)
            .await
            .error(StatusCode::FORBIDDEN, "forbidden", "lineage");
    }
    assert!(!written(&f, "muno/imp"));
}

/// A configured scoped token with no entry in the map may touch no namespace.
#[tokio::test]
async fn a_scoped_token_without_an_entry_touches_nothing() {
    let f = fixture(r#"{"admin": ["*"]}"#);
    for path in ["muno/x", "travel/x"] {
        let req = send("POST", PUBLISH_URI, PUBLISH, Some(publish_body(path)));
        call(&f.app, req)
            .await
            .error(StatusCode::FORBIDDEN, "namespace_forbidden", path);
    }
    let uri = "/api/catalog/v2/search?attr=uses_credential.pg_main&q=muno";
    let a = call(&f.app, send("GET", uri, READ_SENSITIVE, None)).await;
    a.error(
        StatusCode::FORBIDDEN,
        "namespace_forbidden",
        "rs without entry",
    );
}

/// A sensitive search by the read-sensitive token must name (with `q`) a namespace
/// it is granted, unless it holds `"*"`; `q` is parsed, never compared as a string.
#[tokio::test]
async fn a_sensitive_search_is_confined_by_its_prefix() {
    let f = muno_only();
    let search = |q: &str| format!("/api/catalog/v2/search?attr=uses_credential.pg_main{q}");
    let a = call(
        &f.app,
        send("GET", &search("&q=muno"), READ_SENSITIVE, None),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    assert_eq!(a.json()["count"], 1, "{}", a.text());
    assert_eq!(a.json()["items"][0]["path"], "muno/app", "{}", a.text());
    let a = call(
        &f.app,
        send("GET", &search("&q=muno/app"), READ_SENSITIVE, None),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    for q in [
        "",
        "&q=travel",
        "&q=MUNO",
        "&q=Muno",
        "&q=travel/muno",
        "&q=muno/../travel",
        "&q=muno%2F..%2Ftravel",
        "&q=./muno",
        "&q=%EF%BD%8D%EF%BD%95%EF%BD%8E%EF%BD%8F",
        "&q=mu%E2%80%8Bno",
        // (Codex round-2 P2) Non-canonical aliases of a granted prefix: the original
        // decoded `q` is authorized, never a trimmed or normalized form of it.
        "&q=muno/",
        "&q=muno/app/",
        "&q=muno%2Fapp%2F",
        "&q=%20muno",
        "&q=muno%20",
        "&q=muno+",
        "&q=%20muno/app",
        "&q=muno/app%20",
        "&q=muno//app",
        "&q=muno/./app",
        "&q=./muno",
        "&q=MUNO",
        "&q=MUNO/app",
        "&q=%20",
    ] {
        let a = call(&f.app, send("GET", &search(q), READ_SENSITIVE, None)).await;
        a.error(StatusCode::FORBIDDEN, "namespace_forbidden", q);
        assert!(!a.text().contains("travel/app"), "{q}: {}", a.text());
        assert!(!a.text().contains("muno/app"), "{q}: {}", a.text());
    }
    // The same aliases are still accepted (normalized) by a plain, non-sensitive search.
    let a = call(
        &f.app,
        send(
            "GET",
            "/api/catalog/v2/search?type=playbook&q=muno/",
            INTERNAL,
            None,
        ),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    assert_eq!(a.json()["count"], 1, "{}", a.text());
    assert_eq!(a.json()["items"][0]["path"], "muno/app", "{}", a.text());
    // `"*"` needs no prefix.
    let f = fixture(r#"{"read-sensitive": ["*"]}"#);
    let a = call(&f.app, send("GET", &search(""), READ_SENSITIVE, None)).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    assert_eq!(a.json()["count"], 2, "{}", a.text());
}

/// The v1 sensitive lookup **without `ns=`** answers every namespace, so it needs the
/// read-sensitive token **and** that scope's `"*"` grant; a read-sensitive token with a
/// narrower grant (or no entry) gets the uniform v1 403, exactly like a missing or
/// wrong bearer. (PR 21's owner decision; PR 21b adds `ns=`, which lets a narrower
/// grant read its own namespaces: tests/v1_namespaces.rs.)
#[tokio::test]
async fn v1_sensitive_lookups_need_the_every_namespace_grant() {
    let uri = "/api/catalog/by-attribute?name=uses_credential.pg_main";
    for grants in [
        r#"{"read-sensitive": ["muno"], "publish": ["muno"], "admin": ["muno"]}"#,
        r#"{"read-sensitive": ["muno", "travel"]}"#,
        r#"{"read-sensitive": []}"#,
        r#"{"publish": ["*"], "admin": ["*"]}"#,
        "{}",
    ] {
        let f = fixture(grants);
        let a = call(&f.app, send("GET", uri, READ_SENSITIVE, None)).await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{grants}: {}", a.text());
        assert_eq!(
            a.text(),
            catalog_api::auth::V1_READ_SENSITIVE_FORBIDDEN,
            "{grants}"
        );
        // A non-sensitive name is still open to anyone.
        let plain = "/api/catalog/by-attribute?name=labels.none";
        let a = call(&f.app, send("GET", plain, "not-a-token", None)).await;
        assert_eq!(a.status, StatusCode::OK, "{grants}: {}", a.text());
    }
    let f = fixture(r#"{"read-sensitive": ["*"]}"#);
    let a = call(&f.app, send("GET", uri, READ_SENSITIVE, None)).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    assert_eq!(
        a.json()["paths"],
        json!(["muno/app", "travel/app"]),
        "{}",
        a.text()
    );
    // The `"*"` grant does not make any other bearer a sensitive reader.
    for token in [INTERNAL, PUBLISH, ADMIN] {
        let a = call(&f.app, send("GET", uri, token, None)).await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{}", a.text());
    }
}
