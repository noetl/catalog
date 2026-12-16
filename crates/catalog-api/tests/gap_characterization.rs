//! **Characterization tests for known gaps** (`design/unified-catalog.md` §7, roadmap
//! row 2).
//!
//! ⚠ These tests assert **current behavior, which is wrong**. They are deliberately not
//! `#[ignore]`d: each one pins today's answer so that the PR that fixes the gap has to
//! flip it on purpose, in the same diff. When one of these fails, read the comment on it
//! before "fixing" the test.
//!
//! The `extracted_at` gap lives here rather than in `catalog-extract` or
//! `catalog-ingest`: both take the timestamp as a parameter, and the seconds come from
//! the API handlers (`handlers.rs` `register_object` and `ingest`), so the API is the
//! only place the unit bug is observable.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use catalog_api::{router, ApiState, SharedRepository};
use catalog_model::Provenance;
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::BodyExt;
use tower::ServiceExt;

const TOKEN: &str = "test-internal-token";
/// PR 21: the read-sensitive token the flipped by-attribute gap needs.
const READ_SENSITIVE: &str = "test-read-sensitive-token";

struct Api {
    app: axum::Router,
    store: SharedRepository,
    _dir: tempfile::TempDir,
}

/// Same construction as `api_acceptance.rs`: the token is injected into `ApiState`, no
/// env mutation. The store handle is kept so a test can read what the API wrote.
fn api() -> Api {
    let dir = tempfile::tempdir().expect("td");
    let store = CatalogStore::open(&StoreConfig::new(dir.path())).expect("open");
    let state = ApiState::with_token(store, Some(TOKEN.to_string()))
        .with_read_sensitive_token(Some(READ_SENSITIVE.to_string()))
        // PR 21 (owner decision): the v1 sensitive lookup needs the `"*"` grant.
        .with_token_namespaces(
            catalog_api::NamespaceGrants::parse(r#"{"read-sensitive":["*"]}"#).expect("grants"),
        );
    Api {
        store: state.store.clone(),
        app: router(state),
        _dir: dir,
    }
}

async fn call(app: &axum::Router, req: Request<Body>) -> (StatusCode, serde_json::Value) {
    let res = app.clone().oneshot(req).await.expect("response");
    let status = res.status();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    let json = if bytes.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::String(
            String::from_utf8_lossy(&bytes).into_owned(),
        ))
    };
    (status, json)
}

/// A GET with **no** `authorization` header at all.
fn get_unauthenticated(path: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .body(Body::empty())
        .expect("req")
}

fn post_auth(path: &str, body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {TOKEN}"))
        .body(Body::from(body.to_string()))
        .expect("req")
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64
}

/// A playbook that invokes a child (one extracted relation) and uses a credential (one
/// `uses_credential.*` attribute).
const PARENT: &str = r#"
kind: Playbook
metadata:
  path: gap/parent
workflow:
  - step: start
    tool:
      kind: postgres
      auth: gap_secret_alias
  - step: call_child
    tool:
      kind: playbook
      path: gap/child
"#;

async fn register_parent(app: &axum::Router) {
    let (st, b) = call(
        app,
        post_auth(
            "/api/catalog/types",
            serde_json::json!({ "name": "playbook" }),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "declare playbook: {b}");
    let (st, b) = call(
        app,
        post_auth(
            "/api/catalog/objects",
            serde_json::json!({
                "resource_type": "playbook",
                "path": "gap/parent",
                "content": PARENT,
                "extract": true,
            }),
        ),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "register: {b}");
    assert_eq!(b["relations"], 1, "{b}");
}

fn get_with_bearer(path: &str, token: &str) -> Request<Body> {
    Request::builder()
        .uri(path)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .expect("req")
}

/// **Gap closed: the sensitive reverse lookup needs the read-sensitive scope.** `GET
/// /api/catalog/by-attribute?name=uses_credential.<alias>` answers "which objects use
/// this credential".
///
/// FLIPPED BY PR 21 (scopes / read-sensitive enforcement): it was answered with **no**
/// bearer token (200); it now requires the `read-sensitive` token, so an
/// unauthenticated call — and a call with the internal token (no implication between
/// scopes) — is refused with 403, and only the read-sensitive bearer gets the answer.
/// A non-credential attribute stays open.
#[tokio::test]
async fn gap_by_attribute_unauthenticated_answers_uses_credential_queries() {
    let Api { app, _dir, .. } = api();
    register_parent(&app).await;

    let uri = "/api/catalog/by-attribute?name=uses_credential.gap_secret_alias";
    let (st, body) = call(&app, get_unauthenticated(uri)).await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "PR 21: no bearer token is refused: {body}"
    );
    assert!(!body.to_string().contains("gap/parent"), "{body}");
    let (st, body) = call(&app, get_with_bearer(uri, TOKEN)).await;
    assert_eq!(
        st,
        StatusCode::FORBIDDEN,
        "the internal token is not read-sensitive"
    );
    assert!(!body.to_string().contains("gap/parent"), "{body}");
    let (st, body) = call(&app, get_with_bearer(uri, READ_SENSITIVE)).await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "uses_credential.gap_secret_alias");
    assert_eq!(body["count"], 1);
    assert_eq!(body["paths"], serde_json::json!(["gap/parent"]));

    // And a non-credential attribute, for completeness: still open.
    let (st, body) = call(
        &app,
        get_unauthenticated("/api/catalog/by-attribute?name=uses_tool.postgres"),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["paths"], serde_json::json!(["gap/parent"]));
}

/// **Gap: `extracted_at` is stored in seconds.** `Provenance::Extracted { at }` is
/// documented as epoch **micros** (`catalog-model/src/relation.rs`), but
/// `register_object` (and `ingest`) pass `as_secs()`, so the stored value is a
/// seconds timestamp.
///
/// FLIPPED BY PR 16 ("Extraction fixes"): `at` must be epoch microseconds, i.e. lie
/// within `[before_secs * 1_000_000, after_secs * 1_000_000 + 999_999]`.
#[tokio::test]
async fn gap_extracted_at_seconds_precision_on_register_with_extract() {
    let Api { app, store, _dir } = api();
    let before = now_secs();
    register_parent(&app).await;
    let after = now_secs();

    let rels = store
        .lock()
        .expect("lock")
        .relations_from("gap/parent")
        .expect("relations_from");
    assert_eq!(rels.len(), 1, "{rels:?}");
    let Provenance::Extracted { at } = rels[0].discovered_by else {
        panic!(
            "expected an extracted relation, got {:?}",
            rels[0].discovered_by
        );
    };
    assert!(
        (before..=after).contains(&at),
        "CURRENT BEHAVIOR: extracted_at is epoch SECONDS; got {at}, expected within \
         [{before}, {after}]"
    );
}
