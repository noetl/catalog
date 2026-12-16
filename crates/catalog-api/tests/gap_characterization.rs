//! **Characterization tests for known gaps** (`design/unified-catalog.md` §7, roadmap
//! row 2).
//!
//! ⚠ The `gap_*` tests assert **current behavior, which is wrong**. They are
//! deliberately not `#[ignore]`d: each one pins today's answer so that the PR that fixes
//! the gap has to flip it on purpose, in the same diff. When one of these fails, read the
//! comment on it before "fixing" the test.
//!
//! One gap remains here: `gap_by_attribute_unauthenticated_answers_uses_credential_queries`
//! (PR 21). Flipped so far: the `extracted_at` seconds gap
//! (`gap_extracted_at_seconds_precision_on_register_with_extract`), now
//! `extracted_at_is_epoch_micros_on_register_and_ingest` (PR 16). It lives here because
//! the clock is read in the API handlers (`register_object`, `ingest`) and the CLI;
//! `catalog-extract` and `catalog-ingest` take the timestamp as a parameter.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use catalog_api::{router, ApiState, SharedRepository};
use catalog_model::Provenance;
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::BodyExt;
use tower::ServiceExt;

const TOKEN: &str = "test-internal-token";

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
    let state = ApiState::with_token(store, Some(TOKEN.to_string()));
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

fn now_micros() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_micros(),
    )
    .expect("fits i64")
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

/// **Gap: the sensitive reverse lookup is unauthenticated.** `GET
/// /api/catalog/by-attribute?name=uses_credential.<alias>` answers "which objects use
/// this credential" with **no** bearer token, and with a token configured on the
/// server, so this is not the unconfigured-token path.
///
/// FLIPPED BY PR 21 (scopes / read-sensitive enforcement): `by-attribute` for
/// `uses_credential.*` must require the `read-sensitive` scope, so an unauthenticated
/// call must be refused (403) instead of answering.
#[tokio::test]
async fn gap_by_attribute_unauthenticated_answers_uses_credential_queries() {
    let Api { app, _dir, .. } = api();
    register_parent(&app).await;

    let (st, body) = call(
        &app,
        get_unauthenticated("/api/catalog/by-attribute?name=uses_credential.gap_secret_alias"),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "CURRENT BEHAVIOR: no bearer token is required: {body}"
    );
    assert_eq!(body["name"], "uses_credential.gap_secret_alias");
    assert_eq!(body["count"], 1);
    assert_eq!(body["paths"], serde_json::json!(["gap/parent"]));

    // And a non-credential attribute, for completeness: all of by-attribute is open.
    let (st, body) = call(
        &app,
        get_unauthenticated("/api/catalog/by-attribute?name=uses_tool.postgres"),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["paths"], serde_json::json!(["gap/parent"]));
}

/// **Fixed (PR 16): `extracted_at` is epoch microseconds.** Was
/// `gap_extracted_at_seconds_precision_on_register_with_extract`:
/// `Provenance::Extracted { at }` is documented as epoch **micros**
/// (`catalog-model/src/relation.rs`), but `register_object` and `ingest` passed
/// `as_secs()`. Both now stamp checked epoch microseconds (`catalog_ingest::now_micros`).
/// Rows already written in seconds are left verbatim (no rewrite; §3.7).
#[tokio::test]
async fn extracted_at_is_epoch_micros_on_register_and_ingest() {
    let Api { app, store, _dir } = api();
    let before = now_micros();
    register_parent(&app).await;
    let after = now_micros();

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
    assert!(at > 100_000_000_000_000, "micros, not seconds: {at}");
    assert!(
        (before..=after).contains(&at),
        "extracted_at is epoch MICROSECONDS; got {at}, expected within [{before}, {after}]"
    );

    // The bulk ingest route stamps micros too.
    let src = tempfile::tempdir().expect("td");
    std::fs::create_dir_all(src.path().join("objs")).expect("mkdir");
    std::fs::write(
        src.path().join("objs/a.yaml"),
        PARENT.replace("gap/parent", "gap/ingested"),
    )
    .expect("write");
    let before = now_micros();
    let (st, b) = call(
        &app,
        post_auth(
            "/api/catalog/ingest",
            serde_json::json!({"source": format!("dir:{}", src.path().display()), "subpath": "objs"}),
        ),
    )
    .await;
    let after = now_micros();
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["registered"], 1, "{b}");
    let rels = store
        .lock()
        .expect("lock")
        .relations_from("gap/ingested")
        .expect("relations_from");
    assert_eq!(rels.len(), 1, "{rels:?}");
    let Provenance::Extracted { at } = rels[0].discovered_by else {
        panic!("{:?}", rels[0].discovered_by);
    };
    assert!(
        at > 100_000_000_000_000 && (before..=after).contains(&at),
        "{at}"
    );
}
