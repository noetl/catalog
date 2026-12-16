//! **An unchanged re-ingest appends nothing to c1–c4** (roadmap PR 16, round-1 review).
//!
//! Two ways a re-run used to append on every run, each pinned here by counting all four
//! datasets (entities c1, relations c2, attributes c3, resource types c4) with probe
//! writes before and after:
//!
//! * two files in one source sharing a `metadata.path` and `kind`: with latest-only
//!   dedup they alternated as new revisions (A → 1, B → 2, then A → 3, B → 4, …). Now
//!   the first file in scan order registers and every later one is a
//!   `SkipReason::DuplicatePath`, on every run;
//! * `declare_type` once per kind per run: two c4 rows per type per run. Now a type is
//!   declared only when the store's recorded declaration is absent or differs.

use catalog_ingest::{ingest, sha256_hex, SkipReason, Source};
use catalog_model::{
    Attribute, AttributeValue, Entity, EntityRef, Provenance, Relation, RelationKind, ResourceType,
};
use catalog_store::{CatalogStore, StoreConfig};

fn write(root: &std::path::Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, body).expect("write");
}

/// Every probe write is one logical write, two sequences (forward + index row).
const PROBE_WIDTH: u64 = 2;

struct Probes {
    n: u32,
}

impl Probes {
    fn all(&mut self, s: &mut CatalogStore) -> [u64; 4] {
        self.n += 1;
        let n = self.n;
        let path = format!("probe/e/{n}");
        [
            s.register(Entity {
                resource_type: "probe".into(),
                path,
                version: 1,
                entity_id: 0,
                content: Some("probe".into()),
                content_sha256: sha256_hex(b"probe"),
                archived_at: None,
                meta: None,
            })
            .expect("c1 probe"),
            s.assert_relation(Relation::new(
                EntityRef::pinned("probe", "probe/rel", 1),
                EntityRef::latest("probe", format!("probe/target/{n}")),
                RelationKind::Invokes,
                Provenance::Declared,
            ))
            .expect("c2 probe"),
            s.set_attribute(
                "probe/attrs",
                Attribute::new(9, "labels.probe", AttributeValue::Integer(i64::from(n))),
            )
            .expect("c3 probe"),
            s.declare_type(ResourceType::new(format!("probe{n}"), false, true))
                .expect("c4 probe"),
        ]
    }

    fn assert_nothing_between(&mut self, s: &mut CatalogStore, before: [u64; 4], what: &str) {
        let after = self.all(s);
        for (i, ds) in ["c1", "c2", "c3", "c4"].iter().enumerate() {
            assert_eq!(
                after[i],
                before[i] + PROBE_WIDTH,
                "{what}: something was appended to {ds}"
            );
        }
    }
}

const PB: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: dup
  path: dup/pb
  version: "1.0"
workflow:
  - step: start
    tool:
      kind: postgres
      auth: adiona_actor
      command: "SELECT 1;"
  - step: child
    tool:
      kind: playbook
      path: dup/child
"#;

fn revisions(s: &CatalogStore, path: &str) -> Vec<u32> {
    s.revisions(path)
        .expect("revisions")
        .iter()
        .map(|r| r.entity.version)
        .collect()
}

#[test]
fn the_probe_arithmetic_holds() {
    let dir = tempfile::tempdir().expect("td");
    let mut s = CatalogStore::open(&StoreConfig::new(dir.path())).expect("open");
    let mut p = Probes { n: 0 };
    let before = p.all(&mut s);
    p.assert_nothing_between(&mut s, before, "two consecutive probes");
}

#[test]
fn two_files_sharing_a_path_register_once_and_a_rerun_appends_nothing() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    let store_dir = dir.path().join("store");
    // Same `metadata.path` and `kind`, different content. `a` sorts first.
    write(&src, "pb/a.yaml", PB);
    let b = PB.replace("SELECT 1;", "SELECT 2;");
    write(&src, "pb/b.yaml", &b);
    let source = Source::Dir(src.clone());

    let mut s = CatalogStore::open(&StoreConfig::new(&store_dir)).expect("open");
    let first = ingest(&mut s, &source, "pb", 1).expect("first ingest");
    println!("{}", first.summary());
    assert_eq!(
        (first.scanned, first.registered, first.unchanged),
        (2, 1, 0)
    );
    assert!(first.accounts_for_every_file());
    assert_eq!(first.skipped.len(), 1, "{:?}", first.skipped);
    let (skipped_file, reason) = &first.skipped[0];
    assert!(skipped_file.ends_with("pb/b.yaml"), "{skipped_file:?}");
    match reason {
        SkipReason::DuplicatePath {
            path,
            first,
            origin,
        } => {
            assert_eq!(path, "dup/pb");
            assert!(first.ends_with("pb/a.yaml"), "{first}");
            assert!(origin.ends_with("pb/b.yaml"), "{origin}");
        }
        other => panic!("expected DuplicatePath, got {other:?}"),
    }
    assert!(reason.to_string().starts_with("duplicate path: dup/pb"));
    assert_eq!(revisions(&s, "dup/pb"), vec![1], "exactly one registration");
    assert_eq!(
        s.latest("dup/pb")
            .expect("latest")
            .expect("some")
            .content
            .as_deref(),
        Some(PB),
        "the first file in scan order wins"
    );

    // Re-run twice (once across a reopen): nothing at all appended to c1–c4.
    let mut probes = Probes { n: 0 };
    for (at, reopen) in [(2, false), (3, true)] {
        if reopen {
            drop(s);
            s = CatalogStore::open(&StoreConfig::new(&store_dir)).expect("reopen");
        }
        let before = probes.all(&mut s);
        let again = ingest(&mut s, &source, "pb", at).expect("re-ingest");
        println!("{}", again.summary());
        assert_eq!(
            (again.scanned, again.registered, again.unchanged),
            (2, 1, 1),
            "a is unchanged, b is still the duplicate"
        );
        assert!(matches!(
            again.skipped.as_slice(),
            [(_, SkipReason::DuplicatePath { .. })]
        ));
        probes.assert_nothing_between(&mut s, before, &format!("re-run at {at}"));
        assert_eq!(revisions(&s, "dup/pb"), vec![1]);
    }
}

#[test]
fn an_unchanged_rerun_declares_no_type_and_appends_nothing_to_c1_through_c4() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    let store_dir = dir.path().join("store");
    write(&src, "pb/pb.yaml", PB);
    write(
        &src,
        "pb/cred.yaml",
        "kind: Credential\nmetadata:\n  path: dup/cred\n",
    );
    // Not one of noetl's types: declared executable+catalogued by default.
    write(
        &src,
        "pb/dash.yaml",
        "kind: Dashboard\nmetadata:\n  path: dup/dash\n",
    );
    let source = Source::Dir(src.clone());

    let mut s = CatalogStore::open(&StoreConfig::new(&store_dir)).expect("open");
    let first = ingest(&mut s, &source, "pb", 1).expect("first ingest");
    assert_eq!((first.registered, first.unchanged), (3, 0));
    let types = s.resource_types().expect("types");
    for t in ["playbook", "credential", "dashboard"] {
        assert!(types.iter().any(|d| d.name == t), "{t} declared: {types:?}");
    }

    let mut probes = Probes { n: 0 };
    for (at, reopen) in [(2, false), (3, true)] {
        if reopen {
            drop(s);
            s = CatalogStore::open(&StoreConfig::new(&store_dir)).expect("reopen");
        }
        let before = probes.all(&mut s);
        let again = ingest(&mut s, &source, "pb", at).expect("re-ingest");
        assert_eq!((again.registered, again.unchanged), (3, 3), "{again:?}");
        assert!(again.skipped.is_empty());
        probes.assert_nothing_between(&mut s, before, &format!("unchanged re-run at {at}"));
    }
}

#[test]
fn a_type_recorded_with_different_flags_is_redeclared_once() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    write(&src, "pb/pb.yaml", PB);
    let source = Source::Dir(src);
    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    // Recorded, but contradicting noetl's seed (playbook is executable).
    s.declare_type(ResourceType::new("playbook", false, false))
        .expect("declare");

    ingest(&mut s, &source, "pb", 1).expect("ingest");
    let expected = catalog_model::noetl_resource_types()
        .into_iter()
        .find(|t| t.name == "playbook")
        .expect("seed");
    assert_eq!(
        s.resource_type("playbook").expect("read"),
        Some(expected),
        "a differing declaration is corrected"
    );

    let mut probes = Probes { n: 0 };
    let before = probes.all(&mut s);
    ingest(&mut s, &source, "pb", 2).expect("re-ingest");
    probes.assert_nothing_between(&mut s, before, "re-run after the correction");
}
