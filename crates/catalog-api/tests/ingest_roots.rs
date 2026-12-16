//! **API ingest confined to `CATALOG_INGEST_ROOTS`** (roadmap PR 21;
//! design/unified-catalog.md §6).
//!
//! Startup validation (absolute, existing, a directory, not world-writable; dedupe;
//! errors name the variable and entry, never the value), then over HTTP: default deny
//! (503), auth and source syntax checked first, a sibling sharing the root's string
//! prefix (`/r/in` vs `/r/ingest`), `..` in the source and the subpath, an absolute
//! subpath, Windows spellings, symlinked files / directories / source components (never
//! followed: a fixed skip, or 403), a FIFO never opened, mixed case, a subpath that is
//! a file, and `git:` (a repo under a root with a `.git` directory, no discovery
//! upwards, ref injection refused, symlink blobs skipped).
//!
//! Swap detection (a file replaced between `lstat` and `open`) is not reproducible
//! deterministically from a test; it is the `dev`/`ino` comparison in
//! `src/ingest_roots.rs` (`read_regular`), and its residual window is documented there.

#![cfg(unix)]

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use catalog_api::ingest_roots::{
    BAD_REF, CHANGED, GIT_FAILED, GIT_REFUSED, HARD_LINK_SKIP_REASON, MAX_DOCUMENT_BYTES,
    NOT_A_DIRECTORY, OUTSIDE, SYMLINK_SKIP_REASON, UNCONFIGURED, UNREADABLE,
};
use catalog_api::{router, ApiState, IngestRoots};
use catalog_store::{CatalogStore, StoreConfig};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use tower::ServiceExt;

const TOKEN: &str = "ingest-roots-test-token";
const VARIABLE: &str = "CATALOG_INGEST_ROOTS";

fn doc(path: &str) -> String {
    format!("kind: Playbook\nmetadata:\n  path: {path}\n")
}

fn write(dir: &Path, name: &str, body: &str) {
    std::fs::write(dir.join(name), body).expect("write");
}

fn mkdir(p: &Path) -> PathBuf {
    std::fs::create_dir_all(p).expect("mkdir");
    p.to_path_buf()
}

// ---------------------------------------------------------------------------
// startup validation
// ---------------------------------------------------------------------------

#[test]
fn unset_or_blank_denies_everything() {
    assert!(IngestRoots::from_env_value(None).expect("unset").is_empty());
    let blank = std::ffi::OsStr::new("");
    assert!(IngestRoots::from_env_value(Some(blank))
        .expect("blank")
        .is_empty());
    assert!(IngestRoots::none().is_empty());
}

#[test]
fn valid_roots_are_canonicalized_and_deduplicated() {
    let t = tempfile::tempdir().expect("tempdir");
    let a = mkdir(&t.path().join("a"));
    let b = mkdir(&t.path().join("b"));
    symlink(&a, t.path().join("a-alias")).expect("symlink");
    let list = [a.clone(), b.clone(), t.path().join("a-alias"), a.clone()];
    let joined = std::env::join_paths(&list).expect("join");
    let roots = IngestRoots::from_env_value(Some(&joined)).expect("valid");
    let canon_a = std::fs::canonicalize(&a).expect("canon");
    let canon_b = std::fs::canonicalize(&b).expect("canon");
    assert_eq!(roots.roots(), [canon_a, canon_b]);
}

#[test]
fn an_invalid_root_fails_startup_naming_its_entry_never_its_value() {
    let t = tempfile::tempdir().expect("tempdir");
    let good = mkdir(&t.path().join("good"));
    let file = t.path().join("zq-file");
    write(t.path(), "zq-file", "x");
    let open = mkdir(&t.path().join("zq-open"));
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).expect("chmod");
    let sticky = mkdir(&t.path().join("zq-sticky"));
    std::fs::set_permissions(&sticky, std::fs::Permissions::from_mode(0o1777)).expect("chmod");
    let cases: [(PathBuf, &str); 5] = [
        (
            PathBuf::from("zq-relative/dir"),
            "an entry is not an absolute path",
        ),
        (
            t.path().join("zq-missing"),
            "an entry does not exist or cannot be resolved",
        ),
        (file, "an entry is not a directory"),
        (open, "an entry is world-writable"),
        (sticky, "an entry is world-writable"),
    ];
    for (bad, message) in cases {
        let e = IngestRoots::new([good.clone(), bad.clone()]).expect_err("invalid");
        assert_eq!(e.variable, VARIABLE);
        assert_eq!(e.entry, Some(2), "{bad:?}");
        assert_eq!(e.message, message, "{bad:?}");
        let shown = e.to_string();
        assert_eq!(shown, format!("CATALOG_INGEST_ROOTS (entry 2): {message}"));
        assert!(!shown.contains("zq"), "{shown}");
        // The test builder validates exactly as startup does.
        let dir = tempfile::tempdir().expect("tempdir");
        let s = CatalogStore::open(&StoreConfig::new(dir.path())).expect("store");
        let built = ApiState::with_token(s, Some(TOKEN.into())).with_ingest_roots([&bad]);
        assert_eq!(built.err().map(|e| e.message), Some(message), "{bad:?}");
    }
}

// ---------------------------------------------------------------------------
// over HTTP
// ---------------------------------------------------------------------------

struct Fixture {
    app: axum::Router,
    _store: tempfile::TempDir,
}

fn app(roots: &[&Path]) -> Fixture {
    let store = tempfile::tempdir().expect("tempdir");
    let s = CatalogStore::open(&StoreConfig::new(store.path())).expect("store");
    let state = ApiState::with_token(s, Some(TOKEN.into()))
        .with_ingest_roots(roots.iter().copied())
        .expect("roots");
    Fixture {
        app: router(state),
        _store: store,
    }
}

struct Answer {
    status: StatusCode,
    text: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|e| panic!("{e}: {}", self.text))
    }

    fn refused(&self, status: StatusCode, text: &str, what: &str) {
        assert_eq!(self.status, status, "{what}: {}", self.text);
        assert_eq!(self.text, text, "{what}");
    }
}

async fn send(app: &axum::Router, req: Request<Body>) -> Answer {
    let res = app.clone().oneshot(req).await.expect("infallible");
    let status = res.status();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    Answer {
        status,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn ingest_request(source: &str, subpath: &str, bearer: Option<&str>) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri("/api/catalog/ingest")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(token) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let body = json!({"source": source, "subpath": subpath}).to_string();
    b.body(Body::from(body)).expect("request")
}

async fn ingest(app: &axum::Router, source: &str, subpath: &str) -> Answer {
    send(app, ingest_request(source, subpath, Some(TOKEN))).await
}

fn dir_source(p: &Path) -> String {
    format!("dir:{}", p.display())
}

async fn object_exists(app: &axum::Router, path: &str) -> bool {
    let req = Request::builder()
        .uri(format!("/api/catalog/objects/{path}"))
        .body(Body::empty())
        .expect("request");
    let a = send(app, req).await;
    match a.status {
        StatusCode::OK => true,
        StatusCode::NOT_FOUND => false,
        other => panic!("objects/{path}: {other} {}", a.text),
    }
}

/// `t/in` (the root) holding `ok.yaml`, and its string-prefix sibling `t/ingest`
/// holding `secret.yaml` (catalog path `leak/secret`).
struct Tree {
    t: tempfile::TempDir,
    root: PathBuf,
    sibling: PathBuf,
}

fn tree() -> Tree {
    let t = tempfile::tempdir().expect("tempdir");
    let root = mkdir(&t.path().join("in"));
    write(&root, "ok.yaml", &doc("roots/ok"));
    let sibling = mkdir(&t.path().join("ingest"));
    write(&sibling, "secret.yaml", &doc("leak/secret"));
    Tree { t, root, sibling }
}

#[tokio::test]
async fn without_roots_every_api_ingest_is_503_after_auth_and_syntax() {
    let tr = tree();
    let f = app(&[]);
    let source = dir_source(&tr.root);
    let a = send(&f.app, ingest_request(&source, "", None)).await;
    assert_eq!(a.status, StatusCode::FORBIDDEN, "auth first: {}", a.text);
    let a = ingest(&f.app, "nope:/x", "").await;
    assert_eq!(
        a.status,
        StatusCode::BAD_REQUEST,
        "syntax second: {}",
        a.text
    );
    let a = ingest(&f.app, &source, "").await;
    a.refused(StatusCode::SERVICE_UNAVAILABLE, UNCONFIGURED, "no roots");
    assert!(!object_exists(&f.app, "roots/ok").await);
}

#[tokio::test]
async fn a_source_under_a_root_is_ingested() {
    let tr = tree();
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &dir_source(&tr.root), "").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    let v = a.json();
    assert_eq!(v["registered"], 1, "{v}");
    assert_eq!(v["accounts_for_every_file"], true, "{v}");
    assert!(object_exists(&f.app, "roots/ok").await);
    // A subdirectory as the source, and as a subpath.
    let sub = mkdir(&tr.root.join("sub"));
    write(&sub, "deep.yaml", &doc("roots/deep"));
    let a = ingest(&f.app, &dir_source(&sub), "").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    let a = ingest(&f.app, &dir_source(&tr.root), "sub").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    assert!(object_exists(&f.app, "roots/deep").await);
}

/// Outside means outside: the string-prefix sibling, `..` anywhere, an absolute or
/// Windows-spelled subpath, a relative source, a missing path. Every refusal is the
/// same fixed text, echoing nothing, and nothing outside is registered.
#[tokio::test]
async fn nothing_outside_the_roots_is_reachable() {
    let tr = tree();
    let f = app(&[&tr.root]);
    let t = tr.t.path();
    let root = &tr.root;
    let sources = [
        dir_source(&tr.sibling),
        format!("dir:{}/../ingest", root.display()),
        format!("dir:{}/./ok", root.display()),
        format!("dir:{}", t.display()),
        "dir:in".to_string(),
        "dir:relative/in".to_string(),
        "dir:C:\\in".to_string(),
        "dir:\\\\server\\share".to_string(),
        dir_source(&root.join("missing")),
        "dir:/".to_string(),
        format!("git:{}@HEAD", tr.sibling.display()),
    ];
    for source in &sources {
        let a = ingest(&f.app, source, "").await;
        a.refused(StatusCode::FORBIDDEN, OUTSIDE, source);
    }
    let subpaths = [
        "..",
        "../ingest",
        "sub/../../ingest",
        "./ok",
        "/",
        "//server/share",
        "..\\ingest",
        "C:\\ingest",
        "C:/ingest",
        "\\\\server\\share",
        "a//b",
        "a/",
        "missing",
        "a\u{0}b",
    ];
    let absolute = tr.sibling.display().to_string();
    for subpath in subpaths.iter().copied().chain([absolute.as_str()]) {
        let a = ingest(&f.app, &dir_source(root), subpath).await;
        a.refused(StatusCode::FORBIDDEN, OUTSIDE, subpath);
    }
    assert!(!object_exists(&f.app, "leak/secret").await);
    // A subpath that is a file is not a directory.
    let a = ingest(&f.app, &dir_source(root), "ok.yaml").await;
    a.refused(StatusCode::BAD_REQUEST, NOT_A_DIRECTORY, "a file");
}

/// A symlink below a root is never followed: in the walk it is a fixed skip (and
/// counted, so the accounting balances); as a source or subpath component it is 403.
#[tokio::test]
async fn symlinks_below_a_root_are_never_followed() {
    let tr = tree();
    let root = &tr.root;
    symlink(tr.sibling.join("secret.yaml"), root.join("link.yaml")).expect("symlink");
    symlink(&tr.sibling, root.join("linkdir")).expect("symlink");
    let inner = mkdir(&root.join("real"));
    write(&inner, "inner.yaml", &doc("roots/inner"));
    symlink(&inner, root.join("inner-alias")).expect("symlink");
    let f = app(&[root]);

    let a = ingest(&f.app, &dir_source(root), "").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    let v = a.json();
    assert_eq!(v["accounts_for_every_file"], true, "{v}");
    let skips: Vec<(String, String)> = v["skipped"]
        .as_array()
        .expect("skipped")
        .iter()
        .map(|s| {
            let origin = s["origin"].as_str().unwrap_or_default().to_string();
            (origin, s["reason"].as_str().unwrap_or_default().to_string())
        })
        .collect();
    for name in ["link.yaml", "linkdir", "inner-alias"] {
        let hit = skips
            .iter()
            .any(|(o, r)| o.ends_with(name) && r == SYMLINK_SKIP_REASON);
        assert!(hit, "{name} not skipped as a symlink: {v}");
    }
    assert!(!a.text.contains("secret"), "{}", a.text);
    assert!(!object_exists(&f.app, "leak/secret").await);
    assert!(object_exists(&f.app, "roots/inner").await);

    // As a source, or a subpath component: refused, even when it points back inside.
    for source in [root.join("linkdir"), root.join("inner-alias")] {
        let a = ingest(&f.app, &dir_source(&source), "").await;
        a.refused(
            StatusCode::FORBIDDEN,
            OUTSIDE,
            &source.display().to_string(),
        );
    }
    for subpath in ["linkdir", "inner-alias", "link.yaml"] {
        let a = ingest(&f.app, &dir_source(root), subpath).await;
        a.refused(StatusCode::FORBIDDEN, OUTSIDE, subpath);
    }
}

/// (Claude round-2 P3) A symlink inside root A pointing into root B is refused too:
/// the symlink check covers every configured root, not only the one the target
/// resolves under.
#[tokio::test]
async fn a_symlink_in_one_root_into_another_root_is_refused() {
    let tr = tree();
    let other = mkdir(&tr.t.path().join("other"));
    let inner = mkdir(&other.join("inner"));
    write(&inner, "b.yaml", &doc("roots/other"));
    symlink(&inner, tr.root.join("to-other")).expect("symlink");
    let f = app(&[&tr.root, &other]);
    // Directly, B is ingestible.
    let a = ingest(&f.app, &dir_source(&inner), "").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    // Through A's symlink, it is not.
    let source = tr.root.join("to-other");
    let a = ingest(&f.app, &dir_source(&source), "").await;
    a.refused(StatusCode::FORBIDDEN, OUTSIDE, "root A symlink into root B");
}

/// A symlink **above** the root (how the operator reaches it) is the operator's
/// choice, not a walk escape: the source resolves under the root and is ingested.
#[tokio::test]
async fn a_symlink_above_the_root_resolves_into_it() {
    let tr = tree();
    let alias = tr.t.path().join("alias");
    symlink(&tr.root, &alias).expect("symlink");
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &dir_source(&alias), "").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    assert_eq!(a.json()["registered"], 1, "{}", a.text);
}

/// Case is compared exactly (component-wise, after canonicalization): a differently
/// cased spelling either resolves to the very same root directory (a case-insensitive
/// file system) or is refused — never a different directory.
#[tokio::test]
async fn a_mixed_case_spelling_never_reaches_another_directory() {
    let tr = tree();
    let f = app(&[&tr.root]);
    let upper = tr.t.path().join("IN");
    let a = ingest(&f.app, &dir_source(&upper), "").await;
    match a.status {
        StatusCode::OK => assert_eq!(a.json()["registered"], 1, "{}", a.text),
        _ => a.refused(StatusCode::FORBIDDEN, OUTSIDE, "IN"),
    }
    let a = ingest(&f.app, &dir_source(&tr.t.path().join("INGEST")), "").await;
    a.refused(StatusCode::FORBIDDEN, OUTSIDE, "INGEST");
    assert!(!object_exists(&f.app, "leak/secret").await);
}

/// A FIFO named `*.yaml` is never opened (the request would hang otherwise).
#[tokio::test]
async fn a_fifo_is_never_opened() {
    let tr = tree();
    let fifo = tr.root.join("pipe.yaml");
    let made = Command::new("mkfifo").arg(&fifo).status();
    if !made.is_ok_and(|s| s.success()) {
        eprintln!("mkfifo unavailable; skipping");
        return;
    }
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &dir_source(&tr.root), "").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    assert_eq!(a.json()["registered"], 1, "{}", a.text);
}

/// (Claude round-1 P3) A hard link below a root can name a file outside it: a file
/// with more than one link is never read; it is a fixed skip, counted, so the
/// accounting still balances.
#[tokio::test]
async fn hard_links_are_refused_unread() {
    let tr = tree();
    std::fs::hard_link(tr.sibling.join("secret.yaml"), tr.root.join("hl.yaml")).expect("link");
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &dir_source(&tr.root), "").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    let v = a.json();
    assert_eq!(v["registered"], 1, "{v}");
    assert_eq!(v["scanned"], 2, "{v}");
    assert_eq!(v["accounts_for_every_file"], true, "{v}");
    let skipped = v["skipped"].as_array().expect("skipped");
    let hit = skipped.iter().any(|s| {
        s["origin"].as_str().is_some_and(|o| o.ends_with("hl.yaml"))
            && s["reason"] == HARD_LINK_SKIP_REASON
    });
    assert!(hit, "{v}");
    assert!(!a.text.contains("leak/secret"), "{}", a.text);
    assert!(!object_exists(&f.app, "leak/secret").await);
    assert!(object_exists(&f.app, "roots/ok").await);
}

/// (Codex round-1 P1) **Fails closed:** a listed YAML file that cannot be opened or
/// read aborts the whole request (409, nothing registered), and non-UTF-8 content is
/// 400 — never a silently shorter, "balanced" result.
#[tokio::test]
async fn an_unreadable_listed_file_fails_the_whole_ingest() {
    let tr = tree();
    let locked = tr.root.join("locked.yaml");
    write(&tr.root, "locked.yaml", &doc("roots/locked"));
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    if std::fs::File::open(&locked).is_ok() {
        // Running with privileges that ignore file modes (root): nothing to test.
        eprintln!("file modes are not enforced for this user; skipping");
        return;
    }
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &dir_source(&tr.root), "").await;
    a.refused(StatusCode::CONFLICT, CHANGED, "unreadable file");
    assert!(
        !object_exists(&f.app, "roots/ok").await,
        "nothing registered"
    );
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).expect("chmod");
}

/// (Claude round-3 P3) **A file over the 4 MiB cap fails the whole ingest** (fixed
/// 400, nothing registered); one exactly at the cap is read.
#[tokio::test]
async fn a_file_over_the_size_cap_fails_the_whole_ingest() {
    let tr = tree();
    let cap = usize::try_from(MAX_DOCUMENT_BYTES).expect("cap");
    let mut body = doc("roots/big").into_bytes();
    body.push(b'#');
    body.resize(cap, b' ');
    std::fs::write(tr.root.join("big.yaml"), &body).expect("write");
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &dir_source(&tr.root), "").await;
    assert_eq!(a.status, StatusCode::OK, "at the cap: {}", a.text);
    let f = app(&[&tr.root]);
    body.push(b' ');
    std::fs::write(tr.root.join("big.yaml"), &body).expect("write");
    let a = ingest(&f.app, &dir_source(&tr.root), "").await;
    a.refused(StatusCode::BAD_REQUEST, UNREADABLE, "over the cap");
    assert!(
        !object_exists(&f.app, "roots/ok").await,
        "nothing registered"
    );
}

#[tokio::test]
async fn non_utf8_content_fails_the_whole_ingest() {
    let tr = tree();
    std::fs::write(tr.root.join("bad.yaml"), b"kind: Playbook\n\xff\xfe\n").expect("write");
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &dir_source(&tr.root), "").await;
    a.refused(StatusCode::BAD_REQUEST, UNREADABLE, "non-UTF-8");
    assert!(
        !object_exists(&f.app, "roots/ok").await,
        "nothing registered"
    );
}

// ---------------------------------------------------------------------------
// git
// ---------------------------------------------------------------------------

fn git_available() -> bool {
    let out = Command::new("git").arg("--version").output();
    out.is_ok_and(|o| o.status.success())
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .expect("git");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git {args:?}: {err}");
}

/// A repository at `dir` with `a.yaml` and a committed symlink `link.yaml`.
fn repo(dir: &Path) {
    mkdir(dir);
    git(dir, &["init", "-q"]);
    write(dir, "a.yaml", &doc("git/a"));
    let sub = mkdir(&dir.join("sub"));
    write(&sub, "b.yaml", &doc("git/b"));
    symlink("/etc/hosts", dir.join("link.yaml")).expect("symlink");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "seed"]);
}

#[tokio::test]
async fn a_git_repository_under_a_root_is_read_by_ref() {
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let r = tr.root.join("repo");
    repo(&r);
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &format!("git:{}@HEAD", r.display()), "").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    let v = a.json();
    assert_eq!(v["registered"], 2, "{v}");
    let symlink_skipped = v["skipped"].as_array().expect("skipped").iter().any(|s| {
        s["origin"]
            .as_str()
            .is_some_and(|o| o.ends_with("link.yaml"))
            && s["reason"] == SYMLINK_SKIP_REASON
    });
    assert!(symlink_skipped, "{v}");
    assert!(object_exists(&f.app, "git/a").await);
    // The subpath is matched component-wise: only `sub/b.yaml` is in scope (the
    // symlink at the top is not even listed).
    let a = ingest(&f.app, &format!("git:{}@HEAD", r.display()), "sub").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text);
    let v = a.json();
    assert_eq!(v["scanned"], 1, "{v}");
    assert_eq!(v["accounts_for_every_file"], true, "{v}");
    assert!(!a.text.contains("link.yaml"), "{v}");
}

#[tokio::test]
async fn git_refs_cannot_inject_options_or_paths() {
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let r = tr.root.join("repo");
    repo(&r);
    let f = app(&[&tr.root]);
    for reference in [
        "--output=/tmp/zq",
        "-h",
        "HEAD:a.yaml",
        "HEAD..HEAD",
        "HE AD",
        "HEAD\n",
        "HEAD\u{0}",
    ] {
        let source = format!("git:{}@{reference}", r.display());
        let a = ingest(&f.app, &source, "").await;
        a.refused(StatusCode::BAD_REQUEST, BAD_REF, reference);
    }
    let a = ingest(&f.app, &format!("git:{}@HEAD", r.display()), "../x").await;
    a.refused(StatusCode::FORBIDDEN, OUTSIDE, "git subpath");
}

/// No discovery upwards (`GIT_CEILING_DIRECTORIES`, and the source itself must hold a
/// `.git` directory): a plain directory inside a repository, a `.git` file (a
/// worktree or `gitdir:` redirect) and a `.git` symlink are all refused.
#[tokio::test]
async fn git_never_discovers_a_repository_elsewhere() {
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let r = tr.root.join("repo");
    repo(&r);
    let outside = tr.t.path().join("outside-repo");
    repo(&outside);
    let f = app(&[&tr.root]);
    let cases = [
        r.join("sub"),
        tr.root.clone(),
        mkdir(&tr.root.join("gitfile")),
        mkdir(&tr.root.join("gitlink")),
        outside.clone(),
    ];
    let redirect = format!("gitdir: {}\n", outside.join(".git").display());
    write(&cases[2], ".git", &redirect);
    symlink(outside.join(".git"), cases[3].join(".git")).expect("symlink");
    for dir in &cases {
        let a = ingest(&f.app, &format!("git:{}@HEAD", dir.display()), "").await;
        a.refused(StatusCode::FORBIDDEN, OUTSIDE, &dir.display().to_string());
    }
}

/// (Codex round-1 P1, Claude round-1 P2) **git metadata may not point elsewhere or
/// fetch.** Each case is a fresh, otherwise valid repository under the root whose
/// `.git` was altered by hand: an alternate object store, a symlink in `.git` or
/// below `.git/objects` (or `objects` itself), `commondir` / `gitdir`, and a config
/// with an include, a partial clone or a promisor remote. Each is the fixed 403 and
/// nothing is registered.
#[tokio::test]
async fn git_metadata_indirections_are_refused() {
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let outside = tr.t.path().join("outside-repo");
    repo(&outside);
    let outside_objects = outside.join(".git/objects");
    let f = app(&[&tr.root]);
    type Alter = Box<dyn Fn(&Path)>;
    let append = |text: &'static str| -> Alter {
        Box::new(move |dot_git: &Path| {
            let mut config = std::fs::read_to_string(dot_git.join("config")).expect("config");
            config.push_str(text);
            std::fs::write(dot_git.join("config"), config).expect("config");
        })
    };
    let objects = outside_objects.clone();
    let alternates: Alter = Box::new(move |d: &Path| {
        let line = format!("{}\n", objects.display());
        std::fs::write(d.join("objects/info/alternates"), line).expect("alternates");
    });
    let objects = outside_objects.clone();
    let objects_link: Alter = Box::new(move |d: &Path| {
        symlink(&objects, d.join("objects/zz")).expect("symlink");
    });
    let objects = outside_objects.clone();
    let objects_itself: Alter = Box::new(move |d: &Path| {
        let moved = d.join("objects-moved");
        std::fs::rename(d.join("objects"), &moved).expect("rename");
        symlink(&objects, d.join("objects")).expect("symlink");
    });
    let objects = outside_objects.clone();
    let pack_link: Alter = Box::new(move |d: &Path| {
        symlink(objects.join("info"), d.join("objects/pack/elsewhere")).expect("symlink");
    });
    let outside_git = outside.join(".git");
    let top_link: Alter = Box::new(move |d: &Path| {
        symlink(outside_git.join("HEAD"), d.join("packed-refs")).expect("symlink");
    });
    // (Codex round-2 P1, Claude round-2 P3) Everything below `.git` is checked, not
    // only the top level and `objects/`: a nested ref symlink, a hard-linked loose
    // object and a hard-linked pack file are each refused.
    let outside_git = outside.join(".git");
    let nested_ref_link: Alter = Box::new(move |d: &Path| {
        let nested = mkdir(&d.join("refs/heads/feature/deep"));
        symlink(outside_git.join("HEAD"), nested.join("evil")).expect("symlink");
    });
    let objects = outside_objects.clone();
    let loose_hard_link: Alter = Box::new(move |d: &Path| {
        let loose = first_loose_object(&objects);
        let dir = mkdir(&d.join("objects/ff"));
        std::fs::hard_link(loose, dir.join("0".repeat(38))).expect("hard link");
    });
    let parked = tr.t.path().join("parked-packs");
    mkdir(&parked);
    let pack_hard_link: Alter = Box::new(move |d: &Path| {
        let repo_dir = d.parent().expect("repo");
        git(repo_dir, &["repack", "-a", "-d", "-q"]);
        let pack = std::fs::read_dir(d.join("objects/pack"))
            .expect("pack dir")
            .map(|e| e.expect("entry").path())
            .find(|p| p.extension().is_some_and(|e| e == "pack"))
            .expect("a pack file");
        let name = pack.file_name().expect("name").to_owned();
        std::fs::hard_link(&pack, parked.join(name)).expect("hard link");
    });
    let outside_git = outside.join(".git");
    let commondir: Alter = Box::new(move |d: &Path| {
        std::fs::write(d.join("commondir"), format!("{}\n", outside_git.display()))
            .expect("commondir");
    });
    let gitdir: Alter = Box::new(|d: &Path| {
        std::fs::write(d.join("gitdir"), "/elsewhere/.git\n").expect("gitdir");
    });
    let cases: Vec<(&str, Alter)> = vec![
        ("alternates", alternates),
        ("objects symlink", objects_link),
        ("objects itself a symlink", objects_itself),
        ("pack symlink", pack_link),
        ("top-level symlink", top_link),
        ("nested refs symlink", nested_ref_link),
        ("hard-linked loose object", loose_hard_link),
        ("hard-linked pack file", pack_hard_link),
        ("commondir", commondir),
        ("gitdir", gitdir),
        ("include", append("[include]\n\tpath = /elsewhere/config\n")),
        (
            "includeIf",
            append("[includeIf \"gitdir:/\"]\n\tpath = /elsewhere/config\n"),
        ),
        (
            "partial clone",
            append("[extensions]\n\tpartialClone = origin\n"),
        ),
        (
            "promisor remote",
            append("[remote \"origin\"]\n\turl = /elsewhere\n\tPromisor = true\n"),
        ),
    ];
    for (i, (what, alter)) in cases.iter().enumerate() {
        let r = tr.root.join(format!("repo-{i}"));
        repo(&r);
        // Unaltered, it is read.
        let source = format!("git:{}@HEAD", r.display());
        if i == 0 {
            let a = ingest(&f.app, &source, "sub").await;
            assert_eq!(a.status, StatusCode::OK, "{what} unaltered: {}", a.text);
        }
        alter(&r.join(".git"));
        let a = ingest(&f.app, &source, "").await;
        a.refused(StatusCode::FORBIDDEN, GIT_REFUSED, what);
    }
    assert!(!object_exists(&f.app, "git/a").await, "nothing registered");
}

/// A loose object file under `objects` (`objects/<2 hex>/<38 hex>`).
fn first_loose_object(objects: &Path) -> PathBuf {
    for dir in std::fs::read_dir(objects).expect("objects") {
        let dir = dir.expect("entry").path();
        let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.len() != 2 || !dir.is_dir() {
            continue;
        }
        if let Some(file) = std::fs::read_dir(&dir).expect("fan-out").next() {
            return file.expect("entry").path();
        }
    }
    panic!("no loose object under {}", objects.display());
}

/// (Codex round-2 P1) A repository cloned with hard links (`git clone --local`, the
/// default for a local path) shares its objects with the original and is refused; the
/// same clone made with `--no-hardlinks` is read.
#[tokio::test]
async fn a_hard_linked_clone_is_refused_and_no_hardlinks_is_read() {
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let original = tr.t.path().join("original");
    repo(&original);
    let f = app(&[&tr.root]);
    let origin = original.display().to_string();
    let linked = tr.root.join("linked");
    git(
        tr.t.path(),
        &[
            "clone",
            "-q",
            "--local",
            &origin,
            &linked.display().to_string(),
        ],
    );
    let a = ingest(&f.app, &format!("git:{}@HEAD", linked.display()), "").await;
    a.refused(StatusCode::FORBIDDEN, GIT_REFUSED, "clone --local");
    let copied = tr.root.join("copied");
    let target = copied.display().to_string();
    git(
        tr.t.path(),
        &["clone", "-q", "--no-hardlinks", &origin, &target],
    );
    let a = ingest(&f.app, &format!("git:{}@HEAD", copied.display()), "").await;
    assert_eq!(a.status, StatusCode::OK, "--no-hardlinks: {}", a.text);
    assert!(object_exists(&f.app, "git/a").await);
}

/// (Claude round-2 P3) **A git blob that is not UTF-8 fails the whole ingest** with
/// the same 400 as a non-UTF-8 `dir:` file, never decoded lossily.
#[tokio::test]
async fn a_non_utf8_git_blob_fails_the_whole_ingest() {
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let r = tr.root.join("repo");
    repo(&r);
    std::fs::write(r.join("bad.yaml"), b"kind: Playbook\n\xff\xfe\n").expect("write");
    git(&r, &["add", "-A"]);
    git(&r, &["commit", "-q", "-m", "bad"]);
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &format!("git:{}@HEAD", r.display()), "").await;
    a.refused(StatusCode::BAD_REQUEST, UNREADABLE, "non-UTF-8 blob");
    assert!(!object_exists(&f.app, "git/a").await, "nothing registered");
}

/// (Codex round-3 P2) **Anything below `.git` that is neither a regular file nor a
/// directory is refused** (a FIFO there could block git): a Unix socket under
/// `.git/refs` is the fixed 403 and nothing is registered.
#[tokio::test]
async fn a_socket_below_dot_git_is_refused() {
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let r = tr.root.join("repo");
    repo(&r);
    let socket = r.join(".git/refs/s");
    // A hard failure, never a silent skip: the path stays well under the platform's
    // socket path limit (104 bytes on macOS) for the usual temporary directories.
    let _listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind a socket");
    assert!(std::fs::symlink_metadata(&socket).is_ok(), "socket exists");
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &format!("git:{}@HEAD", r.display()), "").await;
    a.refused(StatusCode::FORBIDDEN, GIT_REFUSED, "socket in .git/refs");
    assert!(!object_exists(&f.app, "git/a").await, "nothing registered");
}

/// (Claude round-3 P3) **A tree entry whose name is not UTF-8 fails the whole
/// ingest** (400, nothing registered), never decoded lossily.
#[tokio::test]
async fn a_non_utf8_git_entry_name_fails_the_whole_ingest() {
    use std::os::unix::ffi::OsStrExt;
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let r = tr.root.join("repo");
    repo(&r);
    let out = Command::new("git")
        .current_dir(&r)
        .args(["rev-parse", "HEAD:a.yaml"])
        .output()
        .expect("git");
    assert!(out.status.success());
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    // Staged straight into the index (no file on disk, whose name the file system
    // might refuse).
    let mut info = format!("100644,{id},").into_bytes();
    info.extend_from_slice(b"bad\xff.yaml");
    let staged = Command::new("git")
        .current_dir(&r)
        .args(["update-index", "--add", "--cacheinfo"])
        .arg(std::ffi::OsStr::from_bytes(&info))
        .output()
        .expect("git");
    assert!(
        staged.status.success(),
        "{}",
        String::from_utf8_lossy(&staged.stderr)
    );
    git(&r, &["commit", "-q", "-m", "non-UTF-8 name"]);
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &format!("git:{}@HEAD", r.display()), "").await;
    a.refused(StatusCode::BAD_REQUEST, UNREADABLE, "non-UTF-8 name");
    assert!(!object_exists(&f.app, "git/a").await, "nothing registered");
}

/// (Codex round-1 P1) **A listed blob that cannot be read fails the whole ingest**
/// (fixed 400, nothing registered) instead of being dropped from the answer.
#[tokio::test]
async fn a_missing_git_blob_fails_the_whole_ingest() {
    if !git_available() {
        eprintln!("git unavailable; skipping");
        return;
    }
    let tr = tree();
    let r = tr.root.join("repo");
    repo(&r);
    let out = Command::new("git")
        .current_dir(&r)
        .args(["rev-parse", "HEAD:a.yaml"])
        .output()
        .expect("git");
    assert!(out.status.success());
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let loose = r.join(".git/objects").join(&id[..2]).join(&id[2..]);
    std::fs::remove_file(&loose).expect("the fresh blob is a loose object");
    let f = app(&[&tr.root]);
    let a = ingest(&f.app, &format!("git:{}@HEAD", r.display()), "").await;
    a.refused(StatusCode::BAD_REQUEST, GIT_FAILED, "missing blob");
    assert!(!object_exists(&f.app, "git/b").await, "nothing registered");
}
