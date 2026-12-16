//! **v1 response snapshots** (roadmap PR 19, Phase A): every route in
//! [`catalog_api::router`] is called against a fixed, deterministic store, and each
//! response's **status, `Content-Type` and exact body bytes** are compared against a
//! golden file in `tests/golden/v1/<case>.json`.
//!
//! This is the freeze that the v2 read API is built against: §4.3 says "v1 routes
//! unchanged", and an assertion on a handful of JSON fields cannot show that — a renamed
//! field, a reordered one, a changed error text or a changed content type all pass a
//! field check. A byte comparison catches all of them.
//!
//! # Updating the goldens
//!
//! ```text
//! UPDATE_V1_GOLDENS=1 cargo test -p catalog-api --test v1_snapshots
//! ```
//!
//! rewrites every golden from the current responses (and removes goldens for cases that
//! no longer exist) and fails nothing. Without it, a missing, stale or differing golden
//! is a failure, and every mismatch is reported at once rather than the first only.
//!
//! # Normalization — deliberately minimal
//!
//! [`Normalizer::apply`] rewrites exactly two things, on the raw body text, and nothing
//! else (no re-serialization, so key order, whitespace and number formatting are kept):
//!
//! 1. **Tempdir paths** (each `TempDir` used here, both as created and canonicalized,
//!    because macOS reports `/var/…` and `/private/var/…` for the same dir) → a named
//!    placeholder such as `<SOURCE_DIR>`.
//! 2. **The numeric value of the JSON keys in [`VOLATILE_NUMBER_FIELDS`]** — `op_seq`
//!    (an engine sequence) and `archived_at` (wall-clock time) → `<OP_SEQ>` /
//!    `<TIMESTAMP>`. Only a bare number after `"key":` is replaced, so a change of the
//!    field's *type* (say, to a string) still shows up as a diff.
//!
//! Not normalized, on purpose: `entity_id` (caller-supplied, `0` by default — the v1 API
//! generates no ids), `version` in `/health` and `catalog_build_info` (a release bump is
//! a deliberate golden refresh), and every error message.
//!
//! # Determinism
//!
//! * One `#[tokio::test]`, so the cases run in a fixed order in one process. ⚠ `/metrics`
//!   renders **process-global** counters: adding another test to this file would let its
//!   ingests and ticks leak into the `metrics` golden.
//! * The token is injected through [`ApiState::with_token`] and v2 writes are pinned off
//!   with [`StoreConfig::with_v2_writes`], so no process env is read or mutated (the only
//!   env read is `UPDATE_V1_GOLDENS`).
//! * `tick` runs against its **own empty store**: `seal_aged_parts` seals a part once
//!   its oldest record is older than `SEAL_MAX_AGE` (5 s wall clock), so a tick on the
//!   seeded store would make `sealed` (and the later `/health` part counts) depend on how
//!   fast the machine ran the cases before it.
//! * Extraction stamps relations with the current time, but no v1 response exposes that
//!   provenance, so it never reaches a body.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{header, Request};
use catalog_api::{router, ApiState};
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

const TOKEN: &str = "v1-snapshot-token";
const WRONG_TOKEN: &str = "not-the-v1-snapshot-token";
const READ_SENSITIVE_TOKEN: &str = "v1-snapshot-read-sensitive-token";
const UPDATE_ENV: &str = "UPDATE_V1_GOLDENS";

/// JSON keys whose **numeric** value is volatile, and the placeholder that replaces it.
const VOLATILE_NUMBER_FIELDS: [(&str, &str); 2] =
    [("op_seq", "<OP_SEQ>"), ("archived_at", "<TIMESTAMP>")];

/// A playbook that uses a credential alias (one `uses_credential.*` attribute) and
/// invokes a child playbook (one extracted relation).
const PARENT: &str = "kind: Playbook\nmetadata:\n  path: snap/parent\nworkflow:\n  - step: start\n    tool:\n      kind: postgres\n      auth: snap_secret\n  - step: call_child\n    tool:\n      kind: playbook\n      path: snap/child\n";

// ---------------------------------------------------------------------------
// normalization
// ---------------------------------------------------------------------------

/// The documented, minimal normalization. See the module docs.
#[derive(Default)]
struct Normalizer {
    /// `(literal path, placeholder)`, longest path first so a canonical
    /// `/private/var/…` is replaced before the `/var/…` it contains.
    dirs: Vec<(String, &'static str)>,
}

impl Normalizer {
    fn add_dir(&mut self, dir: &Path, placeholder: &'static str) {
        let mut forms = vec![dir.display().to_string()];
        if let Ok(canon) = dir.canonicalize() {
            forms.push(canon.display().to_string());
        }
        for f in forms {
            if !f.is_empty() && !self.dirs.iter().any(|(p, _)| *p == f) {
                self.dirs.push((f, placeholder));
            }
        }
        self.dirs.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
    }

    fn apply(&self, body: &str) -> String {
        let mut out = body.to_string();
        for (path, placeholder) in &self.dirs {
            out = out.replace(path.as_str(), placeholder);
        }
        for (key, placeholder) in VOLATILE_NUMBER_FIELDS {
            out = mask_number_field(&out, key, placeholder);
        }
        out
    }
}

/// Replace the bare number following each `"key":` with `placeholder`.
///
/// Inside a JSON string the quotes would be escaped (`\"key\":`), so text that merely
/// mentions the key is not touched.
fn mask_number_field(s: &str, key: &str, placeholder: &str) -> String {
    let needle = format!("\"{key}\":");
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(&needle) {
        let after = i + needle.len();
        out.push_str(&rest[..after]);
        let tail = &rest[after..];
        let n = tail
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'-')
            .count();
        if n > 0 {
            out.push_str(placeholder);
        }
        rest = &tail[n..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// requests
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Auth {
    Absent,
    Valid,
    Wrong,
    NotBearer,
}

fn raw(
    method: &str,
    uri: &str,
    auth: Auth,
    content_type: Option<&str>,
    body: Option<String>,
) -> Request<Body> {
    let mut b = Request::builder().method(method).uri(uri);
    match auth {
        Auth::Absent => {}
        Auth::Valid => b = b.header(header::AUTHORIZATION, format!("Bearer {TOKEN}")),
        Auth::Wrong => b = b.header(header::AUTHORIZATION, format!("Bearer {WRONG_TOKEN}")),
        Auth::NotBearer => b = b.header(header::AUTHORIZATION, format!("Token {TOKEN}")),
    }
    if let Some(ct) = content_type {
        b = b.header(header::CONTENT_TYPE, ct);
    }
    b.body(body.map(Body::from).unwrap_or_else(Body::empty))
        .expect("request")
}

/// A request with an optional JSON body (sent as `application/json`).
fn request(method: &str, uri: &str, auth: Auth, body: Option<serde_json::Value>) -> Request<Body> {
    match body {
        Some(v) => raw(
            method,
            uri,
            auth,
            Some("application/json"),
            Some(v.to_string()),
        ),
        None => raw(method, uri, auth, None, None),
    }
}

fn get(uri: &str) -> Request<Body> {
    request("GET", uri, Auth::Absent, None)
}

fn post(uri: &str, body: serde_json::Value) -> Request<Body> {
    request("POST", uri, Auth::Valid, Some(body))
}

fn delete(uri: &str, body: Option<serde_json::Value>) -> Request<Body> {
    request("DELETE", uri, Auth::Valid, body)
}

/// PR 21 harness: a sensitive `by-attribute` lookup (`uses_credential.*`) needs the
/// read-sensitive bearer, so the harness configures one and sends it on that request.
fn get_read_sensitive(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header(
            header::AUTHORIZATION,
            format!("Bearer {READ_SENSITIVE_TOKEN}"),
        )
        .body(Body::empty())
        .expect("request")
}

/// PR 21 harness: API ingest reads only under the configured ingest roots, so the
/// app that ingests is given the source directory as its root.
fn app_over(dir: &Path, token: Option<&str>, ingest_root: Option<&Path>) -> axum::Router {
    let store =
        CatalogStore::open(&StoreConfig::new(dir).with_v2_writes(false)).expect("open store");
    let state = ApiState::with_token(store, token.map(str::to_string))
        .with_read_sensitive_token(Some(READ_SENSITIVE_TOKEN.to_string()))
        // PR 21 (owner decision): the v1 sensitive lookup needs the `"*"` grant.
        .with_token_namespaces(
            catalog_api::NamespaceGrants::parse(r#"{"read-sensitive":["*"]}"#).expect("grants"),
        )
        .with_ingest_roots(ingest_root)
        .expect("ingest root");
    router(state)
}

// ---------------------------------------------------------------------------
// recording + golden comparison
// ---------------------------------------------------------------------------

struct Snapshot {
    name: String,
    status: u16,
    content_type: Option<String>,
    body: String,
}

impl Snapshot {
    fn golden_text(&self) -> String {
        let v = json!({
            "status": self.status,
            "content_type": self.content_type,
            "body": self.body,
        });
        let mut s = serde_json::to_string_pretty(&v).expect("render golden");
        s.push('\n');
        s
    }
}

struct Recorder {
    normalizer: Normalizer,
    cases: Vec<Snapshot>,
}

impl Recorder {
    async fn record(&mut self, name: &str, app: &axum::Router, req: Request<Body>) {
        assert!(
            !self.cases.iter().any(|c| c.name == name),
            "duplicate golden case name {name:?}"
        );
        let res = app.clone().oneshot(req).await.expect("response");
        let status = res.status().as_u16();
        let content_type = res.headers().get(header::CONTENT_TYPE).map(|v| {
            v.to_str()
                .expect("content-type is visible ASCII")
                .to_string()
        });
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        let text = String::from_utf8(bytes.to_vec()).expect("every v1 body is UTF-8");
        self.cases.push(Snapshot {
            name: name.to_string(),
            status,
            content_type,
            body: self.normalizer.apply(&text),
        });
    }

    fn finish(self) {
        let dir = golden_dir();
        let update = std::env::var(UPDATE_ENV).as_deref() == Ok("1");
        let names: BTreeSet<String> = self.cases.iter().map(|c| c.name.clone()).collect();
        let stale: Vec<PathBuf> = existing_goldens(&dir)
            .into_iter()
            .filter(|p| {
                p.file_stem()
                    .and_then(|s| s.to_str())
                    .is_none_or(|s| !names.contains(s))
            })
            .collect();

        println!("v1 golden cases ({}):", self.cases.len());
        for c in &self.cases {
            println!(
                "  {:<48} {} {}",
                c.name,
                c.status,
                c.content_type.as_deref().unwrap_or("-")
            );
        }

        if update {
            std::fs::create_dir_all(&dir).expect("create golden dir");
            for c in &self.cases {
                std::fs::write(dir.join(format!("{}.json", c.name)), c.golden_text())
                    .expect("write golden");
            }
            for p in &stale {
                std::fs::remove_file(p).expect("remove stale golden");
                println!("  removed stale golden {}", p.display());
            }
            println!(
                "{UPDATE_ENV}=1: wrote {} goldens to {}",
                self.cases.len(),
                dir.display()
            );
            return;
        }

        let mut failures = Vec::new();
        for c in &self.cases {
            let path = dir.join(format!("{}.json", c.name));
            let Ok(text) = std::fs::read_to_string(&path) else {
                failures.push(format!("{}: missing golden {}", c.name, path.display()));
                continue;
            };
            let golden: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    failures.push(format!("{}: unparseable golden: {e}", c.name));
                    continue;
                }
            };
            if golden["status"].as_u64() != Some(u64::from(c.status)) {
                failures.push(format!(
                    "{}: status {} != golden {}",
                    c.name, c.status, golden["status"]
                ));
            }
            if golden["content_type"].as_str() != c.content_type.as_deref() {
                failures.push(format!(
                    "{}: content_type {:?} != golden {}",
                    c.name, c.content_type, golden["content_type"]
                ));
            }
            if golden["body"].as_str() != Some(c.body.as_str()) {
                failures.push(format!(
                    "{}: body differs\n    actual: {}\n    golden: {}",
                    c.name, c.body, golden["body"]
                ));
            }
        }
        for p in &stale {
            failures.push(format!("stale golden with no case: {}", p.display()));
        }
        assert!(
            failures.is_empty(),
            "{} v1 snapshot mismatch(es); rerun with {UPDATE_ENV}=1 only if the change is \
             intended:\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}

fn golden_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/v1")
}

fn existing_goldens(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("json"))
        .collect();
    out.sort();
    out
}

/// A fixed ingest source: one of each outcome the walker reports.
fn write_ingest_source(root: &Path) {
    let src = root.join("objs");
    std::fs::create_dir_all(&src).expect("mkdir");
    for (file, body) in [
        (
            "a_ok.yaml",
            "kind: Playbook\nmetadata:\n  path: snap/ingested\nworkflow:\n  - step: s\n    tool:\n      kind: playbook\n      path: snap/child\n",
        ),
        ("b_cred.yaml", "kind: Credential\nmetadata:\n  path: snap/cred_ingested\n"),
        ("c_new_type.yaml", "kind: Dashboard\nmetadata:\n  path: snap/dash\n"),
        ("d_broken.yaml", "kind: Playbook\n  bad: [unclosed\n"),
        ("e_no_kind.yaml", "metadata:\n  path: snap/x\n"),
        ("f_no_path.yaml", "kind: Playbook\nmetadata: {}\n"),
        // snap/child@1 is already registered with different content.
        ("g_version_conflict.yaml", "kind: Playbook\nmetadata:\n  path: snap/child\n"),
        // snap/parent is recorded as a playbook.
        ("h_type_conflict.yaml", "kind: Credential\nmetadata:\n  path: snap/parent\n"),
    ] {
        std::fs::write(src.join(file), body).expect("write source file");
    }
}

// ---------------------------------------------------------------------------
// the snapshot run
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_v1_route_matches_its_golden_response() {
    let store_dir = tempfile::tempdir().expect("store dir");
    let source_dir = tempfile::tempdir().expect("source dir");
    let tick_dir = tempfile::tempdir().expect("tick dir");
    let unset_dir = tempfile::tempdir().expect("unconfigured dir");

    let app = app_over(store_dir.path(), Some(TOKEN), Some(source_dir.path()));
    let tick_app = app_over(tick_dir.path(), Some(TOKEN), None);
    let unconfigured = app_over(unset_dir.path(), None, None);
    write_ingest_source(source_dir.path());

    let mut normalizer = Normalizer::default();
    normalizer.add_dir(store_dir.path(), "<STORE_DIR>");
    normalizer.add_dir(source_dir.path(), "<SOURCE_DIR>");
    normalizer.add_dir(tick_dir.path(), "<TICK_STORE_DIR>");
    normalizer.add_dir(unset_dir.path(), "<UNCONFIGURED_STORE_DIR>");
    let mut r = Recorder {
        normalizer,
        cases: Vec::new(),
    };
    let source = format!("dir:{}", source_dir.path().display());

    // --- health + types, on the empty store ---
    r.record("health_empty", &app, get("/api/catalog/health"))
        .await;
    r.record("types_list_empty", &app, get("/api/catalog/types"))
        .await;
    for (case, name) in [
        ("types_declare_playbook", json!({"name": "playbook"})),
        ("types_declare_credential", json!({"name": "credential"})),
        (
            "types_declare_custom",
            json!({"name": " Dashboard ", "executable": false, "catalogued": true}),
        ),
        ("types_declare_empty_name_400", json!({"name": "  "})),
    ] {
        r.record(case, &app, post("/api/catalog/types", name)).await;
    }
    r.record("types_list", &app, get("/api/catalog/types"))
        .await;
    r.record("types_get", &app, get("/api/catalog/types/playbook"))
        .await;
    r.record(
        "types_get_custom",
        &app,
        get("/api/catalog/types/dashboard"),
    )
    .await;
    r.record("types_get_404", &app, get("/api/catalog/types/nope"))
        .await;

    // --- objects: register ---
    let child_v1 =
        json!({"resource_type": "playbook", "path": "snap/child", "content": "child: one\n"});
    r.record(
        "objects_register_plain",
        &app,
        post(
            "/api/catalog/objects",
            json!({"resource_type": "credential", "path": "snap/cred"}),
        ),
    )
    .await;
    r.record(
        "objects_register_extract",
        &app,
        post(
            "/api/catalog/objects",
            json!({"resource_type": "playbook", "path": "snap/parent", "content": PARENT, "extract": true}),
        ),
    )
    .await;
    r.record(
        "objects_register_with_content",
        &app,
        post("/api/catalog/objects", child_v1.clone()),
    )
    .await;
    r.record(
        "objects_register_new_version",
        &app,
        post(
            "/api/catalog/objects",
            json!({"resource_type": "playbook", "path": "snap/child", "version": 2, "content": "child: two\n"}),
        ),
    )
    .await;
    r.record(
        "objects_register_replay",
        &app,
        post("/api/catalog/objects", child_v1),
    )
    .await;
    r.record(
        "objects_register_version_conflict_409",
        &app,
        post(
            "/api/catalog/objects",
            json!({"resource_type": "playbook", "path": "snap/child", "content": "changed\n"}),
        ),
    )
    .await;
    r.record(
        "objects_register_type_conflict_409",
        &app,
        post(
            "/api/catalog/objects",
            json!({"resource_type": "credential", "path": "snap/child", "version": 3}),
        ),
    )
    .await;
    r.record(
        "objects_register_malformed_json_400",
        &app,
        raw(
            "POST",
            "/api/catalog/objects",
            Auth::Valid,
            Some("application/json"),
            Some("{not json".into()),
        ),
    )
    .await;
    r.record(
        "objects_register_missing_field_422",
        &app,
        post("/api/catalog/objects", json!({"path": "snap/no_type"})),
    )
    .await;
    r.record(
        "objects_register_no_content_type_415",
        &app,
        raw(
            "POST",
            "/api/catalog/objects",
            Auth::Valid,
            None,
            Some(json!({"resource_type": "playbook", "path": "snap/ct"}).to_string()),
        ),
    )
    .await;

    // --- objects: read ---
    r.record("objects_list_all", &app, get("/api/catalog/objects"))
        .await;
    r.record(
        "objects_list_by_type",
        &app,
        get("/api/catalog/objects?type=playbook"),
    )
    .await;
    r.record(
        "objects_list_blank_type",
        &app,
        get("/api/catalog/objects?type=%20"),
    )
    .await;
    r.record(
        "objects_list_undeclared_type",
        &app,
        get("/api/catalog/objects?type=nope"),
    )
    .await;
    r.record("objects_get", &app, get("/api/catalog/objects/snap/child"))
        .await;
    r.record(
        "objects_get_extracted",
        &app,
        get("/api/catalog/objects/snap/parent"),
    )
    .await;
    r.record(
        "objects_get_404",
        &app,
        get("/api/catalog/objects/snap/missing"),
    )
    .await;

    // --- attributes ---
    for (case, body) in [
        (
            "attributes_set_text",
            json!({"path": "snap/child", "name": "labels.team", "value": "core"}),
        ),
        (
            "attributes_set_flag",
            json!({"path": "snap/child", "name": "exposed_in_ui", "value": true}),
        ),
        (
            "attributes_set_integer",
            json!({"path": "snap/child", "name": "retries", "value": 3}),
        ),
        (
            "attributes_set_tagged",
            json!({"path": "snap/child", "name": "owner", "value": {"type": "text", "value": "ops"}}),
        ),
        (
            "attributes_set_json",
            json!({"path": "snap/child", "name": "extra", "value": {"a": [1, 2]}}),
        ),
        (
            "attributes_set_localized_en",
            json!({"path": "snap/child", "name": "display_name", "value": "Child", "lang": "en"}),
        ),
        (
            "attributes_set_localized_de",
            json!({"path": "snap/child", "name": "display_name", "value": "Kind", "lang": "de"}),
        ),
        (
            "attributes_set_rejected_tool_kind_400",
            json!({"path": "snap/child", "name": "uses_tool.agent", "value": true}),
        ),
    ] {
        r.record(case, &app, post("/api/catalog/attributes", body))
            .await;
    }
    r.record(
        "attributes_get",
        &app,
        get("/api/catalog/attributes/snap/child"),
    )
    .await;
    r.record(
        "attributes_get_lang",
        &app,
        get("/api/catalog/attributes/snap/child?lang=de"),
    )
    .await;
    r.record(
        "attributes_get_extracted",
        &app,
        get("/api/catalog/attributes/snap/parent"),
    )
    .await;
    r.record(
        "attributes_get_unknown_object",
        &app,
        get("/api/catalog/attributes/snap/missing"),
    )
    .await;
    r.record(
        "attributes_unset_lang",
        &app,
        delete(
            "/api/catalog/attributes/snap/child?name=display_name&lang=en",
            None,
        ),
    )
    .await;
    r.record(
        "attributes_unset",
        &app,
        delete("/api/catalog/attributes/snap/child?name=labels.team", None),
    )
    .await;
    r.record(
        "attributes_unset_missing_name_400",
        &app,
        delete("/api/catalog/attributes/snap/child", None),
    )
    .await;
    r.record(
        "attributes_get_after_unset",
        &app,
        get("/api/catalog/attributes/snap/child"),
    )
    .await;

    // --- by-attribute (the reverse lookup) ---
    r.record(
        "by_attribute_credential",
        &app,
        get_read_sensitive("/api/catalog/by-attribute?name=uses_credential.snap_secret"),
    )
    .await;
    r.record(
        "by_attribute_tool",
        &app,
        get("/api/catalog/by-attribute?name=uses_tool.postgres"),
    )
    .await;
    r.record(
        "by_attribute_none",
        &app,
        get("/api/catalog/by-attribute?name=nothing.here"),
    )
    .await;
    r.record(
        "by_attribute_missing_name_400",
        &app,
        get("/api/catalog/by-attribute"),
    )
    .await;

    // --- relations ---
    let edge = json!({
        "from_type": "playbook", "from_path": "snap/child",
        "to_type": "credential", "to_path": "snap/cred", "kind": "requires",
    });
    let v2_edge = json!({
        "from_type": "playbook", "from_path": "snap/child",
        "to_type": "credential", "to_path": "snap/cred", "kind": "depends_on",
    });
    r.record(
        "relations_assert",
        &app,
        post("/api/catalog/relations", edge.clone()),
    )
    .await;
    r.record(
        "relations_assert_pinned_version",
        &app,
        post(
            "/api/catalog/relations",
            json!({
                "from_type": "credential", "from_path": "snap/cred",
                "to_type": "playbook", "to_path": "snap/child", "to_version": 2,
                "kind": "Annotates",
            }),
        ),
    )
    .await;
    r.record(
        "relations_assert_unknown_kind_400",
        &app,
        post("/api/catalog/relations", v2_edge.clone()),
    )
    .await;
    r.record(
        "relations_from_extracted",
        &app,
        get("/api/catalog/relations/snap/parent"),
    )
    .await;
    r.record(
        "relations_from",
        &app,
        get("/api/catalog/relations/snap/child"),
    )
    .await;
    r.record(
        "relations_from_none",
        &app,
        get("/api/catalog/relations/snap/missing"),
    )
    .await;
    r.record(
        "relations_to",
        &app,
        get("/api/catalog/relations-to/snap/child"),
    )
    .await;
    r.record(
        "relations_to_credential",
        &app,
        get("/api/catalog/relations-to/snap/cred"),
    )
    .await;
    r.record(
        "relations_to_none",
        &app,
        get("/api/catalog/relations-to/snap/missing"),
    )
    .await;
    r.record(
        "relations_retract",
        &app,
        delete("/api/catalog/relations", Some(edge)),
    )
    .await;
    r.record(
        "relations_retract_unknown_kind_400",
        &app,
        delete("/api/catalog/relations", Some(v2_edge)),
    )
    .await;
    r.record(
        "relations_from_after_retract",
        &app,
        get("/api/catalog/relations/snap/child"),
    )
    .await;
    r.record(
        "relations_to_credential_after_retract",
        &app,
        get("/api/catalog/relations-to/snap/cred"),
    )
    .await;

    // --- lifecycle: archive / restore ---
    r.record(
        "objects_archive",
        &app,
        delete("/api/catalog/objects/snap/child?version=1", None),
    )
    .await;
    r.record(
        "objects_get_after_archive",
        &app,
        get("/api/catalog/objects/snap/child"),
    )
    .await;
    r.record(
        "objects_archive_404",
        &app,
        delete("/api/catalog/objects/snap/missing?version=1", None),
    )
    .await;
    r.record(
        "objects_archive_missing_version_400",
        &app,
        delete("/api/catalog/objects/snap/child", None),
    )
    .await;
    r.record(
        "objects_restore",
        &app,
        post(
            "/api/catalog/restore",
            json!({"path": "snap/child", "version": 1}),
        ),
    )
    .await;
    r.record(
        "objects_restore_unknown",
        &app,
        post(
            "/api/catalog/restore",
            json!({"path": "snap/missing", "version": 1}),
        ),
    )
    .await;
    r.record(
        "objects_get_after_restore",
        &app,
        get("/api/catalog/objects/snap/child"),
    )
    .await;

    // --- constraints ---
    r.record("constraints", &app, get("/api/catalog/constraints"))
        .await;

    // --- ingest ---
    r.record(
        "ingest_dir",
        &app,
        post(
            "/api/catalog/ingest",
            json!({"source": source, "subpath": "objs"}),
        ),
    )
    .await;
    r.record(
        "ingest_replay",
        &app,
        post(
            "/api/catalog/ingest",
            json!({"source": source, "subpath": "objs"}),
        ),
    )
    .await;
    r.record(
        "ingest_bad_source_400",
        &app,
        post("/api/catalog/ingest", json!({"source": "nonsense"})),
    )
    .await;
    r.record(
        "objects_list_after_ingest",
        &app,
        get("/api/catalog/objects"),
    )
    .await;
    r.record(
        "relations_to_after_ingest",
        &app,
        get("/api/catalog/relations-to/snap/child"),
    )
    .await;

    // --- tick, on its own empty store (see the module docs) ---
    r.record(
        "tick",
        &tick_app,
        request("POST", "/api/catalog/tick", Auth::Valid, None),
    )
    .await;

    // --- health of the seeded store, then metrics after every ingest and tick above ---
    r.record("health_seeded", &app, get("/api/catalog/health"))
        .await;
    r.record("metrics", &app, get("/metrics")).await;

    // --- routing errors ---
    r.record("route_unknown_404", &app, get("/api/catalog/nope"))
        .await;
    r.record(
        "types_method_not_allowed_405",
        &app,
        request("PUT", "/api/catalog/types", Auth::Valid, None),
    )
    .await;

    // --- auth: every write route, token unset (503) and wrong token (403) ---
    let rel = json!({
        "from_type": "playbook", "from_path": "snap/child",
        "to_type": "credential", "to_path": "snap/cred", "kind": "requires",
    });
    let write_routes: [(&str, &str, &str, Option<serde_json::Value>); 10] = [
        (
            "types_declare",
            "POST",
            "/api/catalog/types",
            Some(json!({"name": "playbook"})),
        ),
        (
            "objects_register",
            "POST",
            "/api/catalog/objects",
            Some(json!({"resource_type": "playbook", "path": "snap/auth"})),
        ),
        (
            "objects_archive",
            "DELETE",
            "/api/catalog/objects/snap/child?version=1",
            None,
        ),
        (
            "objects_restore",
            "POST",
            "/api/catalog/restore",
            Some(json!({"path": "snap/child", "version": 1})),
        ),
        (
            "attributes_set",
            "POST",
            "/api/catalog/attributes",
            Some(json!({"path": "snap/child", "name": "labels.team", "value": "core"})),
        ),
        (
            "attributes_unset",
            "DELETE",
            "/api/catalog/attributes/snap/child?name=exposed_in_ui",
            None,
        ),
        (
            "relations_assert",
            "POST",
            "/api/catalog/relations",
            Some(rel.clone()),
        ),
        (
            "relations_retract",
            "DELETE",
            "/api/catalog/relations",
            Some(rel),
        ),
        (
            "ingest",
            "POST",
            "/api/catalog/ingest",
            Some(json!({"source": "nonsense"})),
        ),
        ("tick", "POST", "/api/catalog/tick", None),
    ];
    for (slug, method, uri, body) in write_routes {
        r.record(
            &format!("{slug}_token_unset_503"),
            &unconfigured,
            request(method, uri, Auth::Valid, body.clone()),
        )
        .await;
        r.record(
            &format!("{slug}_token_wrong_403"),
            &app,
            request(method, uri, Auth::Wrong, body),
        )
        .await;
    }
    let declare = json!({"name": "playbook"});
    r.record(
        "types_declare_no_header_403",
        &app,
        request(
            "POST",
            "/api/catalog/types",
            Auth::Absent,
            Some(declare.clone()),
        ),
    )
    .await;
    r.record(
        "types_declare_not_bearer_403",
        &app,
        request(
            "POST",
            "/api/catalog/types",
            Auth::NotBearer,
            Some(declare.clone()),
        ),
    )
    .await;
    r.record(
        "types_declare_no_header_token_unset_503",
        &unconfigured,
        request("POST", "/api/catalog/types", Auth::Absent, Some(declare)),
    )
    .await;

    r.finish();
}

#[test]
fn normalization_masks_only_volatile_numbers() {
    let body =
        r#"{"op_seq":42,"x":{"archived_at":-17,"op_seq":"7"},"note":"\"op_seq\":9","entity_id":5}"#;
    assert_eq!(
        Normalizer::default().apply(body),
        r#"{"op_seq":<OP_SEQ>,"x":{"archived_at":<TIMESTAMP>,"op_seq":"7"},"note":"\"op_seq\":9","entity_id":5}"#
    );
}
