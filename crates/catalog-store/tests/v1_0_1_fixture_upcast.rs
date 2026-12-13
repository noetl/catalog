//! **The frozen v1.0.1 store upcasts at read time** (design/unified-catalog.md §3.5,
//! roadmap PR 11, "v1.0.1 fixture upcast").
//!
//! `v1_0_1_fixture_reopen.rs` (unchanged) proves the v1 folds are identical under
//! this release. This file proves the v2 view of the same store: every revision is
//! `Published` (no record has a lifecycle op), its digest is computed from the body
//! when there is one and `legacy-raw-only` otherwise, and the legacy archive shows as
//! the distinct `archived` flag. Then lifecycle ops are appended to a COPY (gate on)
//! and the store reopens with the v1 folds still exactly v1.0.1's.
//!
//! Every test copies the fixture into a temp dir first; the committed fixture is
//! never opened in place (`v1_0_1_fixture_reopen.rs` checks its file count).

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{
    canonical_digest, Digest, DigestStatus, Entity, Lifecycle, RevisionView, VersionMeta,
};
use catalog_store::{CatalogStore, StoreConfig};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Every registered path of the fixture, with its revision count (the generator,
/// `fixtures/v1_0_1_store_generator.rs.txt`).
const REGISTERED: &[(&str, usize)] = &[
    ("fixtures/parent", 2),
    ("fixtures/child", 1),
    ("fixtures/multi", 2),
    ("fixtures/gone", 1),
    ("fixtures/restored", 1),
    ("fixtures/sourced", 1),
    ("keychain/openai", 1),
    ("automation/agents/mcp/firestore", 1),
    ("adiona/category/10", 1),
    ("adiona/category/11", 1),
    ("adiona/trip/100", 1),
    ("docs/parent_notes", 1),
];
/// Edge targets that were never registered: no revisions.
const UNREGISTERED: &[&str] = &["fixtures/unregistered_target", "fixtures/retracted_target"];
/// The legacy archives the generator wrote, `(path, version, at)`; `fixtures/restored`
/// was archived and then restored, so it is not archived.
const ARCHIVED: &[(&str, u32, i64)] = &[
    ("fixtures/multi", 1, 1_700_000_000_000_001),
    ("fixtures/gone", 1, 1_700_000_000_000_002),
];
const TYPES: &[&str] = &["playbook", "credential", "mcp", "table", "memory", "nope"];

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1_0_1_store")
}

fn expected() -> Value {
    serde_json::from_str(include_str!("fixtures/v1_0_1_expected_fold.json"))
        .expect("golden fold parses")
}

fn copy_dir(from: &Path, to: &Path) -> usize {
    std::fs::create_dir_all(to).expect("mkdir");
    let mut n = 0;
    for e in std::fs::read_dir(from).expect("read_dir") {
        let e = e.expect("entry");
        let dst = to.join(e.file_name());
        if e.file_type().expect("file_type").is_dir() {
            n += copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), &dst).expect("copy");
            n += 1;
        }
    }
    n
}

fn fixture_copy() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("store");
    assert!(
        copy_dir(&fixture_dir(), &root) >= 8,
        "wrong fixture directory?"
    );
    (dir, root)
}

fn open(root: &Path, v2: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2)).expect("open")
}

/// The c1-derived v1 folds (the only ones a c1 op can affect), compared with the
/// v1.0.1 golden file section by section.
fn assert_v1_c1_folds_are_v1_0_1(s: &CatalogStore) {
    let want = expected();
    for (p, _) in REGISTERED {
        let w = &want["paths"][*p];
        assert_eq!(
            json!(s.versions(p).unwrap()),
            w["versions"],
            "versions({p})"
        );
        assert_eq!(json!(s.latest(p).unwrap()), w["latest"], "latest({p})");
    }
    for t in TYPES {
        assert_eq!(
            json!(s.resources_of_type(t).unwrap()),
            want["resources_of_type"][*t],
            "resources_of_type({t})"
        );
    }
}

#[test]
fn every_v1_0_1_revision_upcasts_to_published_with_the_right_digest_and_archive_flag() {
    for gate in [false, true] {
        let (_dir, root) = fixture_copy();
        let s = open(&root, gate);
        let mut total = 0;
        let mut by_status = std::collections::BTreeMap::new();
        for (path, count) in REGISTERED {
            let views = s.revisions(path).expect("revisions");
            assert_eq!(views.len(), *count, "{path}: archived revisions included");
            for v in &views {
                assert_eq!(v.entity.path, *path);
                assert_eq!(v.lifecycle, Lifecycle::Published, "{path}: upcast");
                assert_eq!(v.entity.meta, None, "v1.0.1 never wrote meta");
                match v.entity.content.as_deref() {
                    Some(body) => {
                        assert_eq!(v.digest_status, DigestStatus::Computed, "{path}");
                        assert_eq!(v.canonical_digest, Some(canonical_digest(body).unwrap()));
                    }
                    None => {
                        assert_eq!(v.digest_status, DigestStatus::LegacyRawOnly, "{path}");
                        assert_eq!(v.canonical_digest, None);
                    }
                }
                let archived = ARCHIVED
                    .iter()
                    .find(|(p, ver, _)| p == path && *ver == v.entity.version)
                    .map(|(_, _, at)| *at);
                assert_eq!(
                    v.archived,
                    archived.is_some(),
                    "{path}@{}",
                    v.entity.version
                );
                assert_eq!(v.archived_at, archived);
                // Never shown as yanked, archived or not.
                assert!(!v.lifecycle.is_terminal());
                // A live revision's entity is exactly what the v1 read serves.
                if !v.archived {
                    if let Some(e) = s
                        .versions(path)
                        .unwrap()
                        .into_iter()
                        .find(|e| e.version == v.entity.version)
                    {
                        assert_eq!(e, v.entity);
                    }
                }
                *by_status.entry(v.digest_status.as_str()).or_insert(0) += 1;
                total += 1;
            }
        }
        for p in UNREGISTERED {
            assert!(s.revisions(p).unwrap().is_empty(), "{p}");
        }
        assert_eq!(total, 14, "denominator: every registered revision");
        // parent@1, parent@2 and sourced@1 carry bodies; the other 11 do not.
        assert_eq!(by_status.get("computed"), Some(&3), "{by_status:?}");
        assert_eq!(by_status.get("legacy-raw-only"), Some(&11), "{by_status:?}");
        assert_eq!(by_status.get("meta"), None);
        // The restored revision: not archived, Published.
        let r = s.revision("fixtures/restored", 1).unwrap().unwrap();
        assert!(!r.archived && r.lifecycle == Lifecycle::Published);
        assert_v1_c1_folds_are_v1_0_1(&s);
    }
}

/// Lifecycle ops (and a meta registration at a new path) appended to a copy of the
/// v1.0.1 store with the gate on: after a reopen with the gate OFF the v2 views show
/// them, and every v1 c1 fold is still exactly the v1.0.1 one.
#[test]
fn lifecycle_ops_appended_to_a_v1_0_1_store_read_back_and_leave_the_v1_folds_alone() {
    let (_dir, root) = fixture_copy();
    let yank = Lifecycle::yanked("retired").unwrap();
    let dep = Lifecycle::Deprecated { replacement: None };
    {
        let mut s = open(&root, true);
        let at = 1_760_000_000_000_000;
        let t = |s: &mut CatalogStore, p: &str, v: u32, to: Lifecycle| {
            s.transition_lifecycle(p, v, to, None, "token:admin".into(), at)
                .unwrap_or_else(|e| panic!("{p}@{v}: {e}"))
        };
        t(&mut s, "fixtures/parent", 2, dep.clone()); // the latest, live
        t(&mut s, "fixtures/multi", 1, yank.clone()); // archived
        t(&mut s, "fixtures/gone", 1, yank.clone()); // archived, path delisted
        t(&mut s, "fixtures/restored", 1, dep.clone()); // restored
        t(&mut s, "fixtures/restored", 1, Lifecycle::Published);
        // A meta registration under a type the golden listing does not read.
        s.register(Entity {
            resource_type: "tool".into(),
            path: "v2/tools/x".into(),
            version: 1,
            entity_id: 9,
            content: None,
            content_sha256: "f".repeat(64),
            archived_at: None,
            meta: Some(VersionMeta::new(Digest::sha256(b"x"), MEDIA_TYPE_PLAYBOOK)),
        })
        .expect("meta registration");
        s.tick().expect("tick");
    }
    let s = open(&root, false);
    assert_v1_c1_folds_are_v1_0_1(&s);
    let life = |p: &str, v: u32| s.revision(p, v).unwrap().unwrap();
    assert_eq!(life("fixtures/parent", 2).lifecycle, dep);
    assert_eq!(life("fixtures/parent", 1).lifecycle, Lifecycle::Published);
    let m = life("fixtures/multi", 1);
    assert!(m.archived && m.lifecycle == yank);
    assert_eq!(life("fixtures/multi", 2).lifecycle, Lifecycle::Published);
    let g = life("fixtures/gone", 1);
    assert!(g.archived && g.lifecycle == yank);
    let r = life("fixtures/restored", 1);
    assert!(!r.archived && r.lifecycle == Lifecycle::Published);
    let x = s.revisions("v2/tools/x").unwrap();
    assert_eq!(x.len(), 1);
    assert_eq!(x[0].digest_status, DigestStatus::Meta);
    assert_eq!(
        x,
        vec![RevisionView::upcast(
            s.versions("v2/tools/x").unwrap().remove(0)
        )]
    );
}
