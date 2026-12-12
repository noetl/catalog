//! **A frozen v1.0.1 store reopens and folds identically** under this release
//! (design/unified-catalog.md §3.5).
//!
//! `fixtures/v1_0_1_store/` was written by the real v1.0.1 `CatalogStore` (tag
//! `v1.0.1`, 756f3c6) and `fixtures/v1_0_1_expected_fold.json` is what v1.0.1 itself
//! folded from it after a reopen; `fixtures/README.md` records how both were made.
//! Every test copies the fixture into a temp dir first — opening a store may
//! write to it, and the committed fixture must never change.
//!
//! `snapshot()` is duplicated from `fixtures/v1_0_1_store_generator.rs.txt`; the two
//! must stay in step.

use catalog_model::{
    Constraint, DepRole, DependencySpec, Digest, EntityRef, Provenance, Relation, RelationKind,
};
use catalog_store::{CatalogStore, StoreConfig};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const PATHS: &[&str] = &[
    "fixtures/parent",
    "fixtures/child",
    "fixtures/multi",
    "fixtures/gone",
    "fixtures/restored",
    "fixtures/sourced",
    "fixtures/unregistered_target",
    "fixtures/retracted_target",
    "keychain/openai",
    "automation/agents/mcp/firestore",
    "adiona/category/10",
    "adiona/category/11",
    "adiona/trip/100",
    "docs/parent_notes",
];

const TYPES: &[&str] = &["playbook", "credential", "mcp", "table", "memory", "nope"];

const ATTR_NAMES: &[&str] = &[
    "labels.team",
    "labels.tier",
    "category_name",
    "uses_credential.openai",
    "uses_tool.http",
    "exposed_in_ui",
    "weight",
    "gone_attr",
];

/// The fold snapshot. ⚠ Duplicated from the generator.
fn snapshot(s: &CatalogStore) -> Value {
    let mut paths = serde_json::Map::new();
    for p in PATHS {
        let attrs: Vec<Value> = s
            .attributes_all_langs(p)
            .expect("attributes_all_langs")
            .into_iter()
            .map(|((name, lang), a)| json!([name, lang, a]))
            .collect();
        paths.insert(
            (*p).to_string(),
            json!({
                "versions": s.versions(p).expect("versions"),
                "latest": s.latest(p).expect("latest"),
                "attributes": s.attributes(p).expect("attributes"),
                "attributes_all_langs": attrs,
                "attributes_in_de": s.attributes_in(p, "de").expect("attributes_in"),
                "languages_of": s.languages_of(p).expect("languages_of"),
                "relations_from": s.relations_from(p).expect("relations_from"),
                "relations_to": s.relations_to(p).expect("relations_to"),
            }),
        );
    }
    let mut of_type = serde_json::Map::new();
    for t in TYPES {
        of_type.insert(
            (*t).to_string(),
            json!(s.resources_of_type(t).expect("resources_of_type")),
        );
    }
    let mut with_attr = serde_json::Map::new();
    for a in ATTR_NAMES {
        with_attr.insert(
            (*a).to_string(),
            json!(s
                .resources_with_attribute(a)
                .expect("resources_with_attribute")),
        );
    }
    let mut type_decl = serde_json::Map::new();
    for t in TYPES {
        type_decl.insert(
            (*t).to_string(),
            json!(s.resource_type(t).expect("resource_type")),
        );
    }
    json!({
        "paths": paths,
        "resources_of_type": of_type,
        "resources_with_attribute": with_attr,
        "resource_types": s.resource_types().expect("resource_types"),
        "resource_type": type_decl,
    })
}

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

/// A private copy of the fixture. Returns (tempdir guard, store root).
fn fixture_copy() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("store");
    let n = copy_dir(&fixture_dir(), &root);
    assert!(
        n >= 8,
        "fixture copy found only {n} files; wrong directory?"
    );
    (dir, root)
}

/// Compare per top-level section so a failure names where the folds diverged.
fn assert_folds_equal(got: &Value, want: &Value) {
    for (section, w) in want.as_object().expect("object") {
        if let (Some(go), Some(wo)) = (got[section].as_object(), w.as_object()) {
            for (k, wv) in wo {
                assert_eq!(
                    go.get(k),
                    Some(wv),
                    "fold diverged from v1.0.1 at {section}.{k}"
                );
            }
            assert_eq!(go.len(), wo.len(), "{section}: key count");
        } else {
            assert_eq!(&got[section], w, "fold diverged from v1.0.1 at {section}");
        }
    }
    assert_eq!(got, want);
}

#[test]
fn the_v1_0_1_store_reopens_and_folds_identically_with_the_gate_off_and_on() {
    let want = expected();
    for gate in [false, true] {
        let (_dir, root) = fixture_copy();
        let s = CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(gate))
            .expect("open v1.0.1 store");
        assert_folds_equal(&snapshot(&s), &want);
    }
}

#[test]
fn the_committed_fixture_is_not_mutated_by_the_tests() {
    // Every test opens a COPY. This checks the guard the other tests rely on: the
    // fixture still holds exactly the files the generator wrote.
    let mut files = Vec::new();
    fn walk(d: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(d).expect("read_dir") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                walk(&p, out)
            } else {
                out.push(p)
            }
        }
    }
    walk(&fixture_dir(), &mut files);
    assert_eq!(files.len(), 38, "the v1.0.1 fixture has 38 files");
}

fn pinned(path: &str) -> EntityRef {
    EntityRef::pinned("playbook", path, 2)
}

/// With the gate on, v2 edges land next to the v1.0.1 records; after a reopen (with
/// the gate OFF — reads never depend on it) both generations read back, forward and
/// reverse, and every v1.0.1 fold is unchanged.
#[test]
fn v2_edges_written_into_a_v1_0_1_store_read_back_alongside_the_old_records() {
    let (_dir, root) = fixture_copy();
    let lock = Digest::sha256(b"lock content");
    let spec = DependencySpec {
        constraint: Constraint::Semver("^1".parse().unwrap()),
        role: DepRole::ChildPlaybook,
        optional: false,
        templated: false,
        via: "workflow step \"start\", tool \"call_child\"".into(),
    };
    {
        let mut s = CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(true))
            .expect("open with gate on");
        // Declared (unpinned) and Resolved (pinned) DependsOn edges coexist (§2.6).
        s.assert_relation(Relation::new(
            pinned("fixtures/parent"),
            EntityRef::latest("playbook", "fixtures/child"),
            RelationKind::DependsOn(spec.clone()),
            Provenance::Extracted { at: 5 },
        ))
        .expect("depends_on");
        s.assert_relation(Relation::new(
            pinned("fixtures/parent"),
            EntityRef::pinned("playbook", "fixtures/child", 1),
            RelationKind::DependsOn(spec.clone()),
            Provenance::Resolved {
                at: 6,
                lock: lock.clone(),
            },
        ))
        .expect("resolved");
        s.assert_relation(Relation::new(
            pinned("fixtures/parent"),
            EntityRef::latest("dataset", "data/out"),
            RelationKind::Produces,
            Provenance::Observed { execution_id: 77 },
        ))
        .expect("produces");
        s.assert_relation(Relation::new(
            pinned("fixtures/parent"),
            EntityRef::latest("dataset", "data/in"),
            RelationKind::Consumes,
            Provenance::Observed { execution_id: 77 },
        ))
        .expect("consumes");
        s.tick().expect("tick");
    }

    let s = CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(false))
        .expect("reopen with gate off");
    let got = snapshot(&s);
    let mut want = expected();

    // Only the parent's outgoing list and the child's caller list change.
    let from = s.relations_from("fixtures/parent").expect("from");
    let v2: Vec<&Relation> = from.iter().filter(|r| r.is_v2()).collect();
    assert_eq!(v2.len(), 4, "all four v2 edges read back: {v2:#?}");
    assert!(v2.iter().any(|r| r.discovered_by
        == Provenance::Resolved {
            at: 6,
            lock: lock.clone()
        }
        && r.to_entity.version == Some(1)
        && r.kind.dependency() == Some(&spec)));
    assert!(v2.iter().any(|r| r.to_entity.version.is_none()
        && r.kind.discriminant() == "depends_on"
        && r.discovered_by == Provenance::Extracted { at: 5 }));
    let v1_from: Vec<Relation> = from.iter().filter(|r| !r.is_v2()).cloned().collect();
    assert_eq!(
        serde_json::to_value(&v1_from).unwrap(),
        want["paths"]["fixtures/parent"]["relations_from"],
        "the v1.0.1 edges of the parent are untouched"
    );

    assert_eq!(
        s.relations_to("fixtures/child").expect("to"),
        vec![
            ("fixtures/parent".to_string(), "depends_on".to_string()),
            ("fixtures/parent".to_string(), "invokes".to_string()),
            ("fixtures/sourced".to_string(), "invokes".to_string()),
        ]
    );
    assert_eq!(
        s.relations_to("data/out").expect("to"),
        vec![("fixtures/parent".to_string(), "produces".to_string())]
    );
    assert_eq!(
        s.relations_to("data/in").expect("to"),
        vec![("fixtures/parent".to_string(), "consumes".to_string())]
    );

    // Everything else is exactly the v1.0.1 fold.
    want["paths"]["fixtures/parent"]["relations_from"] =
        got["paths"]["fixtures/parent"]["relations_from"].clone();
    want["paths"]["fixtures/child"]["relations_to"] =
        got["paths"]["fixtures/child"]["relations_to"].clone();
    assert_folds_equal(&got, &want);
}

/// With the gate off (the default), a v2 edge is refused against the v1.0.1 store and
/// the store still folds to exactly the v1.0.1 snapshot after a reopen.
#[test]
fn with_the_gate_off_a_v1_0_1_store_stays_exactly_v1() {
    let (_dir, root) = fixture_copy();
    {
        let mut s =
            CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(false)).expect("open");
        let err = s
            .assert_relation(Relation::new(
                pinned("fixtures/parent"),
                EntityRef::latest("dataset", "data/out"),
                RelationKind::Produces,
                Provenance::Declared,
            ))
            .expect_err("gate off refuses");
        assert!(err.to_string().contains("CATALOG_V2_WRITES"), "{err}");
    }
    let s = CatalogStore::open(&StoreConfig::new(&root)).expect("reopen");
    assert_folds_equal(&snapshot(&s), &expected());
}
