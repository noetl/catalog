//! **v1 `by-attribute?ns=`, over HTTP** (PR 21b; ADR-5; design/unified-catalog.md
//! §6).
//!
//! A sensitive name ([`catalog_api::policy::is_sensitive_attribute`]) with a
//! read-sensitive grant narrower than `"*"` needs `ns=` naming a granted canonical
//! namespace (exact compare: no trimming, no case folding), and the answer is confined
//! to it; without `ns` it is PR 21's uniform v1 403. With `"*"`, `ns` is optional and
//! narrows. A non-sensitive name is open and byte-identical without `ns`; `ns` narrows
//! it. Every refusal is the same fixed v1 plain-text 403 (or 503 when the scope is
//! unconfigured), naming neither the namespace nor the grant.
//!
//! The query string is percent-decoded once, as every query is: `ns=%6duno` **is**
//! `ns=muno` (the same answer); `ns=%256duno` is the text `%6duno`, which is not a
//! canonical namespace (403).

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use catalog_api::auth::{V1_READ_SENSITIVE_FORBIDDEN, V1_READ_SENSITIVE_UNCONFIGURED};
use catalog_api::{router, ApiState, NamespaceGrants};
use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{Attribute, AttributeValue, PublishRequest};
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

const INTERNAL: &str = "v1-ns-internal-token";
const READ_SENSITIVE: &str = "v1-ns-read-sensitive-token";
const PUBLISH: &str = "v1-ns-publish-token";
const ACTOR: &str = "token:seed";

const SENSITIVE: &str = "/api/catalog/by-attribute?name=uses_credential.pg_main";
const PLAIN: &str = "/api/catalog/by-attribute?name=labels.team";

const MUNO: &str = r#"{"read-sensitive": ["muno"]}"#;
const EVERY: &str = r#"{"read-sensitive": ["*"]}"#;

/// Spellings of `ns` that are not exactly a canonical namespace.
const NOT_CANONICAL: [&str; 12] = [
    "",
    "%20muno",
    "muno%20",
    "mu%20no",
    "muno%2Fx",
    "muno%2F..",
    "%2A",
    "%256duno",
    "%EF%BD%8D%EF%BD%95%EF%BD%8E%EF%BD%8F",
    "mu%E2%80%8Bno",
    "muno%00",
    "..",
];

struct Fixture {
    app: axum::Router,
    _dir: tempfile::TempDir,
}

/// `muno/app`, `muno/lib` and `travel/app` (r1 each), each with
/// `uses_credential.pg_main` and `labels.team`; the read-sensitive scope configured
/// (`scoped`) with `grants`.
fn fixture(grants: &str, scoped: bool) -> Fixture {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = StoreConfig::new(dir.path()).with_v2_writes(true);
    let mut s = CatalogStore::open(&cfg).expect("open store");
    for path in ["muno/app", "muno/lib", "travel/app"] {
        let req = PublishRequest::new("playbook", path, "a: 1\n", MEDIA_TYPE_PLAYBOOK, ACTOR)
            .expect("digestable");
        s.publish(req).expect("publish");
        let cred = Attribute::new(0, "uses_credential.pg_main", AttributeValue::Flag(true));
        s.set_attribute(path, cred).expect("attribute");
        let team = Attribute::new(0, "labels.team", AttributeValue::Text("core".into()));
        s.set_attribute(path, team).expect("attribute");
    }
    let state = ApiState::with_token(s, Some(INTERNAL.into()))
        .with_read_sensitive_token(scoped.then(|| READ_SENSITIVE.to_string()))
        .with_publish_token(Some(PUBLISH.into()))
        .with_token_namespaces(NamespaceGrants::parse(grants).expect("grants"));
    Fixture {
        app: router(state),
        _dir: dir,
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

    fn forbidden(&self, what: &str) {
        assert_eq!(
            self.status,
            StatusCode::FORBIDDEN,
            "{what}: {}",
            self.text()
        );
        assert_eq!(self.text(), V1_READ_SENSITIVE_FORBIDDEN, "{what}");
    }

    fn paths(&self, what: &str) -> Value {
        assert_eq!(self.status, StatusCode::OK, "{what}: {}", self.text());
        let v = self.json();
        let paths = v["paths"].as_array().expect("paths").len();
        assert_eq!(v["count"], paths, "{what}: count is the filtered count");
        v["paths"].clone()
    }
}

async fn get(app: &axum::Router, uri: &str, token: Option<&str>) -> Answer {
    let mut b = Request::builder().method("GET").uri(uri);
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req = b.body(Body::empty()).expect("request");
    let res = app.clone().oneshot(req).await.expect("infallible");
    let status = res.status();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    Answer {
        status,
        bytes: bytes.to_vec(),
    }
}

async fn rs(app: &axum::Router, uri: &str) -> Answer {
    get(app, uri, Some(READ_SENSITIVE)).await
}

#[tokio::test]
async fn a_narrow_grant_reads_its_own_namespace_with_ns() {
    let f = fixture(MUNO, true);
    // Without `ns`: PR 21's uniform 403 stays.
    rs(&f.app, SENSITIVE).await.forbidden("no ns");
    // Its namespace: answered, confined to it.
    let a = rs(&f.app, &format!("{SENSITIVE}&ns=muno")).await;
    assert_eq!(a.paths("ns=muno"), json!(["muno/app", "muno/lib"]));
    assert_eq!(a.json()["name"], "uses_credential.pg_main");
    // One percent-decoding, as for every query: `%6duno` is `muno`.
    let b = rs(&f.app, &format!("{SENSITIVE}&ns=%6duno")).await;
    assert_eq!(b.bytes, a.bytes);
    // Another namespace, or another spelling of this one: the same 403.
    for ns in ["travel", "MUNO", "Muno", "*"] {
        let uri = format!("{SENSITIVE}&ns={ns}");
        rs(&f.app, &uri).await.forbidden(&uri);
    }
    for ns in NOT_CANONICAL {
        let uri = format!("{SENSITIVE}&ns={ns}");
        rs(&f.app, &uri).await.forbidden(&uri);
    }
    // `ns` never makes another bearer a sensitive reader.
    let uri = format!("{SENSITIVE}&ns=muno");
    for token in [None, Some(INTERNAL), Some(PUBLISH), Some("wrong")] {
        let what = format!("{token:?}");
        get(&f.app, &uri, token).await.forbidden(&what);
    }
}

#[tokio::test]
async fn every_namespace_reads_everything_and_ns_narrows() {
    let f = fixture(EVERY, true);
    let all = rs(&f.app, SENSITIVE).await.paths("no ns");
    assert_eq!(all, json!(["muno/app", "muno/lib", "travel/app"]));
    let travel = rs(&f.app, &format!("{SENSITIVE}&ns=travel")).await;
    assert_eq!(travel.paths("ns=travel"), json!(["travel/app"]));
    // A canonical namespace with nothing in it: an empty answer (exact compare).
    let upper = rs(&f.app, &format!("{SENSITIVE}&ns=MUNO")).await;
    assert_eq!(upper.paths("ns=MUNO"), json!([]));
    // Not a canonical namespace: refused, even with `"*"`.
    for ns in NOT_CANONICAL {
        let uri = format!("{SENSITIVE}&ns={ns}");
        rs(&f.app, &uri).await.forbidden(&uri);
    }
}

#[tokio::test]
async fn no_grant_or_no_scope_reads_nothing() {
    for grants in [r#"{"read-sensitive": []}"#, r#"{"publish": ["*"]}"#, "{}"] {
        let f = fixture(grants, true);
        for uri in [SENSITIVE.to_string(), format!("{SENSITIVE}&ns=muno")] {
            let what = format!("{grants} {uri}");
            rs(&f.app, &uri).await.forbidden(&what);
        }
    }
    let f = fixture(EVERY, false);
    let a = rs(&f.app, &format!("{SENSITIVE}&ns=muno")).await;
    assert_eq!(a.status, StatusCode::SERVICE_UNAVAILABLE, "{}", a.text());
    assert_eq!(a.text(), V1_READ_SENSITIVE_UNCONFIGURED);
}

/// A non-sensitive name stays open to anyone; without `ns` the answer is unchanged,
/// with it the answer is narrowed by the same exact compare (no refusal).
#[tokio::test]
async fn ns_narrows_a_non_sensitive_lookup() {
    let f = fixture(MUNO, true);
    let a = get(&f.app, PLAIN, None).await;
    let want = json!({
        "name": "labels.team",
        "count": 3,
        "paths": ["muno/app", "muno/lib", "travel/app"],
    });
    assert_eq!(a.json(), want, "byte-for-byte the pre-PR 21b shape");
    let muno = get(&f.app, &format!("{PLAIN}&ns=muno"), None).await;
    assert_eq!(muno.paths("ns=muno"), json!(["muno/app", "muno/lib"]));
    for ns in ["MUNO", "nowhere", "%20muno", "muno%2Fapp"] {
        let uri = format!("{PLAIN}&ns={ns}");
        assert_eq!(get(&f.app, &uri, None).await.paths(&uri), json!([]));
    }
}

/// `ns` given twice is malformed (axum's v1 query rejection, 400), sensitive or not.
#[tokio::test]
async fn ns_twice_is_malformed() {
    let f = fixture(EVERY, true);
    for base in [SENSITIVE, PLAIN] {
        let uri = format!("{base}&ns=muno&ns=travel");
        let a = rs(&f.app, &uri).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{uri}: {}", a.text());
    }
}
