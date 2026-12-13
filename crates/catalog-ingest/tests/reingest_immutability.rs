//! **Re-ingest under version immutability** (design/unified-catalog.md §7 row 9).
//!
//! * Re-running ingest over unchanged files is idempotent: every file still accounts as
//!   `registered`, no new relation or attribute is recorded, and the folds are unchanged.
//! * A file whose content changed while its `metadata.version` did not is **skipped** with
//!   [`SkipReason::VersionConflict`] naming `path@version` and the file (never the
//!   content), the run continues with the remaining files, and the accounting still
//!   balances. Never a panic, never an aborted run, never an overwrite of `path@version`.
//!   (PR 16 stops using `metadata.version` as the revision.)

use catalog_ingest::{ingest, SkipReason, Source};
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

#[test]
fn reingesting_unchanged_files_is_idempotent_and_a_changed_file_is_reported() {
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
    assert_eq!(first.registered, 2);
    assert!(first.accounts_for_every_file());
    assert!(first.relations > 0 && first.attributes > 0, "{first:?}");
    let edges = s.relations_from("reingest/pb").expect("edges");
    let attrs = s.attributes_all_langs("reingest/pb").expect("attrs");
    let versions = s.versions("reingest/pb").expect("versions");

    // Unchanged: idempotent, and it survives a reopen.
    drop(s);
    let mut s = CatalogStore::open(&StoreConfig::new(&store_dir)).expect("reopen");
    for at in [2, 3] {
        let again = ingest(&mut s, &source, "pb", at).expect("re-ingest");
        assert_eq!(again.scanned, 2);
        assert_eq!(
            again.registered, 2,
            "unchanged files still account as registered"
        );
        assert!(again.accounts_for_every_file());
        assert_eq!(again.relations, 0, "no duplicate edges: {again:?}");
        assert_eq!(again.attributes, 0, "no duplicate attributes: {again:?}");
    }
    assert_eq!(s.relations_from("reingest/pb").expect("edges"), edges);
    assert_eq!(s.attributes_all_langs("reingest/pb").expect("attrs"), attrs);
    assert_eq!(s.versions("reingest/pb").expect("versions"), versions);

    // Changed content, same (default) metadata.version: skipped with a VersionConflict,
    // and the rest of the run (b.yaml, plus a brand-new c.yaml) still goes through.
    write(&src, "pb/a.yaml", &PB.replace("SELECT 1;", "SELECT 2;"));
    write(
        &src,
        "pb/c.yaml",
        &PB.replace("reingest/pb", "reingest/third"),
    );
    let run = ingest(&mut s, &source, "pb", 4).expect("a conflict does not abort the run");
    println!("{}", run.summary());
    assert_eq!(run.scanned, 3);
    assert_eq!(run.registered, 2, "b (replay) and c (new) still register");
    assert!(run.accounts_for_every_file(), "{run:?}");
    assert_eq!(run.skipped.len(), 1, "{run:?}");
    let (origin, reason) = &run.skipped[0];
    assert!(origin.ends_with("a.yaml"), "{origin:?}");
    match reason {
        SkipReason::VersionConflict {
            path,
            version,
            origin,
        } => {
            assert_eq!(path, "reingest/pb");
            assert_eq!(*version, 1);
            assert!(origin.contains("a.yaml"), "{origin}");
        }
        other => panic!("expected VersionConflict, got {other:?}"),
    }
    let msg = reason.to_string();
    assert!(
        msg.contains("reingest/pb@1") && msg.contains("a.yaml"),
        "names the path, version and file: {msg}"
    );
    assert!(!msg.contains("SELECT 2"), "never echoes content: {msg}");
    assert!(
        s.latest("reingest/third").expect("latest").is_some(),
        "a file after the conflict is still catalogued"
    );
    assert_eq!(
        s.latest("reingest/pb")
            .expect("latest")
            .and_then(|e| e.content)
            .as_deref(),
        Some(PB),
        "the original content still resolves"
    );

    // Bumping metadata.version makes the change a new version, which is accepted.
    write(
        &src,
        "pb/a.yaml",
        &PB.replace("SELECT 1;", "SELECT 2;")
            .replace("path: reingest/pb", "path: reingest/pb\n  version: 2"),
    );
    let bumped = ingest(&mut s, &source, "pb", 5).expect("new version");
    assert!(bumped.accounts_for_every_file());
    assert!(bumped.skipped.is_empty(), "{bumped:?}");
    assert_eq!(
        s.latest("reingest/pb").expect("latest").map(|e| e.version),
        Some(2)
    );
}
