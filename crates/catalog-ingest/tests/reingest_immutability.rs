//! **Re-ingest with store-allocated revisions** (design/unified-catalog.md §4.2, §7 rows 9
//! and 16).
//!
//! Since roadmap PR 16 ingest never uses `metadata.version` as the revision; the store
//! allocates it (`register_next_from_source`):
//!
//! * Re-running ingest over unchanged files is a counted no-op: every file still
//!   accounts as `registered`, `unchanged` counts them, no row of any kind is appended,
//!   and the folds are unchanged — across a reopen too.
//! * A changed file is the path's **next revision** (`max + 1`), not a skip, whatever
//!   its `metadata.version` says. Earlier revisions stay immutable and readable.
//! * Dedup is against the **latest** revision only: reverting A → B → A is revision 3.
//! * A store whose earlier ingests used `metadata.version` as the revision keeps those
//!   revisions; the next changed file continues at `max + 1`.
//! * `metadata.version` is informational: a non-semver value becomes
//!   `labels.metadata_version`, a full semver is not recorded as an attribute.

use catalog_ingest::{ingest, Source, METADATA_VERSION_ATTRIBUTE};
use catalog_model::{AttributeValue, Entity, Provenance};
use catalog_store::{CatalogStore, StoreConfig};

fn write(root: &std::path::Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, body).expect("write");
}

const PB: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: reingest
  path: reingest/pb
workflow:
  - step: start
    tool:
      kind: postgres
      auth: adiona_actor
      command: "SELECT 1;"
  - step: child
    tool:
      kind: playbook
      path: reingest/child
"#;

fn revisions(s: &CatalogStore, path: &str) -> Vec<u32> {
    s.revisions(path)
        .expect("revisions")
        .iter()
        .map(|r| r.entity.version)
        .collect()
}

#[test]
fn reingesting_unchanged_files_is_a_counted_no_op_and_a_changed_file_is_the_next_revision() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    let store_dir = dir.path().join("store");
    write(&src, "pb/a.yaml", PB);
    write(
        &src,
        "pb/b.yaml",
        &PB.replace("reingest/pb", "reingest/other"),
    );

    let mut s = CatalogStore::open(&StoreConfig::new(&store_dir)).expect("open");
    let source = Source::Dir(src.clone());

    let first = ingest(&mut s, &source, "pb", 1).expect("first ingest");
    assert_eq!((first.registered, first.unchanged), (2, 0));
    assert!(first.accounts_for_every_file());
    assert!(first.relations > 0 && first.attributes > 0, "{first:?}");
    assert_eq!(
        revisions(&s, "reingest/pb"),
        vec![1],
        "the first revision is 1"
    );
    let edges = s.relations_from("reingest/pb").expect("edges");
    let attrs = s.attributes_all_langs("reingest/pb").expect("attrs");
    let versions = s.versions("reingest/pb").expect("versions");

    // Unchanged: a counted no-op, and it survives a reopen.
    drop(s);
    let mut s = CatalogStore::open(&StoreConfig::new(&store_dir)).expect("reopen");
    for at in [2, 3] {
        let again = ingest(&mut s, &source, "pb", at).expect("re-ingest");
        assert_eq!(again.scanned, 2);
        assert_eq!(
            again.registered, 2,
            "unchanged files still account as registered"
        );
        assert_eq!(again.unchanged, 2, "{}", again.summary());
        assert!(again.accounts_for_every_file());
        assert_eq!(again.relations, 0, "no duplicate edges: {again:?}");
        assert_eq!(again.attributes, 0, "no duplicate attributes: {again:?}");
    }
    assert_eq!(s.relations_from("reingest/pb").expect("edges"), edges);
    assert_eq!(s.attributes_all_langs("reingest/pb").expect("attrs"), attrs);
    assert_eq!(s.versions("reingest/pb").expect("versions"), versions);
    assert_eq!(revisions(&s, "reingest/pb"), vec![1]);

    // Changed content, same (absent) metadata.version: the next revision, not a skip.
    let changed = PB.replace("SELECT 1;", "SELECT 2;");
    write(&src, "pb/a.yaml", &changed);
    write(
        &src,
        "pb/c.yaml",
        &PB.replace("reingest/pb", "reingest/third"),
    );
    let run = ingest(&mut s, &source, "pb", 4).expect("ingest");
    println!("{}", run.summary());
    assert_eq!(run.scanned, 3);
    assert_eq!(
        run.registered, 3,
        "a (new revision), b (unchanged), c (new)"
    );
    assert_eq!(run.unchanged, 1, "b");
    assert!(run.skipped.is_empty(), "{:?}", run.skipped);
    assert!(run.accounts_for_every_file(), "{run:?}");
    assert_eq!(revisions(&s, "reingest/pb"), vec![1, 2]);
    let latest = s.latest("reingest/pb").expect("latest").expect("some");
    assert_eq!(
        (latest.version, latest.content.as_deref()),
        (2, Some(changed.as_str()))
    );
    assert_eq!(
        s.revision("reingest/pb", 1)
            .expect("rev 1")
            .and_then(|r| r.entity.content)
            .as_deref(),
        Some(PB),
        "revision 1 is immutable and still readable"
    );
    // The new revision's edges pin it.
    let pinned: Vec<Option<u32>> = s
        .relations_from("reingest/pb")
        .expect("edges")
        .iter()
        .map(|r| r.from_entity.version)
        .collect();
    assert!(pinned.contains(&Some(2)), "{pinned:?}");
}

#[test]
fn metadata_version_is_ignored_and_a_revert_is_a_new_revision() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    let source = Source::Dir(src.clone());
    let a = "kind: Playbook\nmetadata:\n  path: rev/pb\n  version: 7\nbody: a\n";
    let b = "kind: Playbook\nmetadata:\n  path: rev/pb\n  version: 7\nbody: b\n";

    for (at, body, want) in [(1, a, vec![1]), (2, b, vec![1, 2]), (3, a, vec![1, 2, 3])] {
        write(&src, "pb/x.yaml", body);
        let res = ingest(&mut s, &source, "pb", at).expect("ingest");
        assert_eq!((res.registered, res.unchanged), (1, 0), "at={at}");
        assert_eq!(revisions(&s, "rev/pb"), want, "at={at}");
    }
    // A → B → A: revision 3 holds A again (dedup is against the latest revision only).
    assert_eq!(
        s.latest("rev/pb").expect("latest").map(|e| e.content),
        Some(Some(a.to_string()))
    );
    let again = ingest(&mut s, &source, "pb", 4).expect("ingest");
    assert_eq!(again.unchanged, 1);
    assert_eq!(revisions(&s, "rev/pb"), vec![1, 2, 3]);
}

#[test]
fn a_store_that_used_metadata_version_as_the_revision_continues_at_max_plus_one() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    // What a pre-PR-16 ingest wrote for `metadata.version: 5`.
    let old = "kind: Playbook\nmetadata:\n  path: legacy/pb\n  version: 5\n";
    s.register_from_source(
        Entity {
            resource_type: "playbook".into(),
            path: "legacy/pb".into(),
            version: 5,
            entity_id: 0,
            content: Some(old.into()),
            content_sha256: catalog_ingest::sha256_hex(old.as_bytes()),
            archived_at: None,
            meta: None,
        },
        old,
        1,
    )
    .expect("legacy registration");

    write(&src, "pb/x.yaml", old);
    let same = ingest(&mut s, &Source::Dir(src.clone()), "pb", 2).expect("ingest");
    assert_eq!(
        same.unchanged, 1,
        "the recorded revision 5 already holds it"
    );
    assert_eq!(revisions(&s, "legacy/pb"), vec![5]);

    write(&src, "pb/x.yaml", &format!("{old}changed: true\n"));
    let res = ingest(&mut s, &Source::Dir(src), "pb", 3).expect("ingest");
    assert_eq!((res.registered, res.unchanged), (1, 0));
    assert_eq!(revisions(&s, "legacy/pb"), vec![5, 6]);
}

#[test]
fn a_non_semver_metadata_version_is_an_informational_label_and_a_semver_is_not() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    let docs = [
        ("a.yaml", "v/string", "  version: \"1.0\"\n", Some("1.0")),
        ("b.yaml", "v/int", "  version: 2\n", Some("2")),
        ("c.yaml", "v/semver", "  version: 1.2.3\n", None),
        ("d.yaml", "v/semver_pre", "  version: 2.0.0-rc.1\n", None),
        ("e.yaml", "v/word", "  version: v3\n", Some("v3")),
        ("f.yaml", "v/bool", "  version: true\n", None),
        ("g.yaml", "v/absent", "", None),
        (
            "h.yaml",
            "v/label_wins",
            "  version: \"1.0\"\n  labels:\n    metadata_version: explicit\n",
            Some("explicit"),
        ),
    ];
    for (file, path, extra, _) in &docs {
        write(
            &src,
            &format!("pb/{file}"),
            &format!("kind: Playbook\nmetadata:\n  path: {path}\n{extra}"),
        );
    }
    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    let res = ingest(&mut s, &Source::Dir(src), "pb", 1).expect("ingest");
    assert_eq!(res.registered, docs.len(), "{}", res.summary());
    for (_, path, _, want) in &docs {
        let got = s
            .attributes(path)
            .expect("attributes")
            .get(METADATA_VERSION_ATTRIBUTE)
            .map(|a| a.value.clone());
        assert_eq!(
            got,
            want.map(|w| AttributeValue::Text(w.to_string())),
            "{path}"
        );
        assert_eq!(
            revisions(&s, path),
            vec![1],
            "{path}: metadata.version is never the revision"
        );
    }
}

/// Round-2 review: `labels.metadata_version` is per path, latest wins, so a changed file
/// whose `metadata.version` became a full semver or was removed must not keep reading
/// the previous revision's `"1.0"`. Through ingest end to end: `"1.0"` → `1.2.3` and
/// `"1.0"` → absent clear it, `"1.0"` → `"2.0"` updates it, and an unchanged re-run
/// appends nothing (its counts and the folds are unchanged).
#[test]
fn a_changed_files_metadata_version_label_tracks_the_latest_revision() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    let doc =
        |path: &str, extra: &str| format!("kind: Playbook\nmetadata:\n  path: {path}\n{extra}");
    let cases = [
        ("a.yaml", "mv/semver", "  version: 1.2.3\n", None),
        ("b.yaml", "mv/absent", "", None),
        ("c.yaml", "mv/update", "  version: \"2.0\"\n", Some("2.0")),
    ];
    for (file, path, _, _) in &cases {
        write(
            &src,
            &format!("pb/{file}"),
            &doc(path, "  version: \"1.0\"\n"),
        );
    }
    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    ingest(&mut s, &Source::Dir(src.clone()), "pb", 1).expect("first ingest");
    let label = |s: &CatalogStore, path: &str| {
        s.attributes(path)
            .expect("attributes")
            .get(METADATA_VERSION_ATTRIBUTE)
            .map(|a| a.value.clone())
    };
    for (_, path, _, _) in &cases {
        assert_eq!(
            label(&s, path),
            Some(AttributeValue::Text("1.0".into())),
            "{path}"
        );
    }

    for (file, path, extra, _) in &cases {
        write(&src, &format!("pb/{file}"), &doc(path, extra));
    }
    let res = ingest(&mut s, &Source::Dir(src.clone()), "pb", 2).expect("changed ingest");
    assert_eq!((res.registered, res.unchanged), (3, 0), "{}", res.summary());
    for (_, path, _, want) in &cases {
        assert_eq!(revisions(&s, path), vec![1, 2], "{path}");
        assert_eq!(
            label(&s, path),
            want.map(|w| AttributeValue::Text(w.to_string())),
            "{path}"
        );
    }

    let attrs: Vec<_> = cases
        .iter()
        .map(|(_, p, _, _)| s.attributes_all_langs(p).expect("attrs"))
        .collect();
    let again = ingest(&mut s, &Source::Dir(src), "pb", 3).expect("unchanged ingest");
    assert_eq!(
        (again.registered, again.unchanged, again.attributes),
        (3, 3, 0)
    );
    for ((_, p, _, _), before) in cases.iter().zip(&attrs) {
        assert_eq!(&s.attributes_all_langs(p).expect("attrs"), before, "{p}");
    }
}

/// Every `Provenance::Extracted` timestamp the CLI's clock produces is epoch
/// **microseconds** (PR 16). The library takes `at` as given; this checks the helper the
/// CLI and the API stamp it with.
#[test]
fn ingest_stamps_extracted_at_in_microseconds() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    write(&src, "pb/a.yaml", PB);
    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    let at = catalog_ingest::now_micros().expect("clock");
    assert!(at > 100_000_000_000_000, "micros, not seconds: {at}");
    ingest(&mut s, &Source::Dir(src), "pb", at).expect("ingest");
    for r in s.relations_from("reingest/pb").expect("edges") {
        assert_eq!(r.discovered_by, Provenance::Extracted { at });
    }
}

#[test]
fn the_clock_refuses_times_it_cannot_express_in_microseconds() {
    use std::time::{Duration, UNIX_EPOCH};
    assert_eq!(
        catalog_ingest::epoch_micros(UNIX_EPOCH + Duration::from_micros(1_700_000_000_123_456)),
        Ok(1_700_000_000_123_456)
    );
    let before_epoch = UNIX_EPOCH - Duration::from_secs(1);
    let e = catalog_ingest::epoch_micros(before_epoch).expect_err("before the epoch");
    assert!(e.to_string().starts_with("clock error:"), "{e}");
    let e = catalog_ingest::duration_micros(Duration::from_secs(u64::MAX)).expect_err("overflow");
    assert!(e.to_string().contains("does not fit an i64"), "{e}");
    assert_eq!(
        catalog_ingest::duration_micros(Duration::from_micros(i64::MAX as u64)),
        Ok(i64::MAX)
    );
}
