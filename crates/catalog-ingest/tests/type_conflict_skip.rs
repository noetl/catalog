//! **Ingest under one-resource-type-per-path** (design/unified-catalog.md §7 row 10).
//!
//! A document whose `metadata.path` is already recorded under a different `kind` is
//! **skipped** with [`SkipReason::TypeConflict`] (path, requested type, recorded types,
//! file — never content). The run continues and `scanned == registered + skipped`.
//! Reachable within one run (two files share a path) and across runs.

use catalog_ingest::{ingest, SkipReason, Source};
use catalog_store::{CatalogStore, StoreConfig};

fn write(root: &std::path::Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
    std::fs::write(p, body).expect("write");
}

const SECRET: &str = "s3cr3t-body-marker";

#[test]
fn a_second_kind_on_a_recorded_path_is_a_type_conflict_skip_and_the_run_continues() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    // The walk is sorted by origin, so `a_*.yaml` registers first.
    write(
        &src,
        "pb/a_playbook.yaml",
        "kind: Playbook\nmetadata:\n  path: shared/path\n",
    );
    write(
        &src,
        "pb/b_credential.yaml",
        &format!("kind: Credential\nmetadata:\n  path: shared/path\n  version: 2\nx: {SECRET}\n"),
    );
    write(
        &src,
        "pb/c_other.yaml",
        "kind: Playbook\nmetadata:\n  path: other/path\n",
    );

    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    let res = ingest(&mut s, &Source::Dir(src.clone()), "pb", 1).expect("ingest");
    println!("{}", res.summary());
    assert_eq!(res.scanned, 3);
    assert_eq!(res.registered, 2, "the run continued past the conflict");
    assert!(res.accounts_for_every_file());
    assert_eq!(res.skipped.len(), 1);

    let (origin, reason) = &res.skipped[0];
    assert!(origin.ends_with("b_credential.yaml"), "{origin:?}");
    match reason {
        SkipReason::TypeConflict {
            path,
            requested,
            recorded,
            origin,
        } => {
            assert_eq!(path, "shared/path");
            assert_eq!(requested, "credential");
            assert_eq!(recorded, &vec!["playbook".to_string()]);
            assert!(origin.ends_with("b_credential.yaml"), "{origin}");
        }
        other => panic!("expected TypeConflict, got {other:?}"),
    }
    let text = reason.to_string();
    assert!(text.starts_with("type conflict: shared/path"), "{text}");
    assert!(!text.contains(SECRET), "never echoes content: {text}");

    // Nothing of the refused document was written.
    assert_eq!(
        s.versions("shared/path")
            .expect("versions")
            .iter()
            .map(|e| (e.version, e.resource_type.clone()))
            .collect::<Vec<_>>(),
        vec![(1, "playbook".to_string())]
    );
    assert!(s
        .resources_of_type("credential")
        .expect("listing")
        .is_empty());

    // Across runs: the conflict is decided from recorded state, so a re-run skips the
    // same file again and still balances.
    let again = ingest(&mut s, &Source::Dir(src), "pb", 2).expect("re-ingest");
    assert!(again.accounts_for_every_file());
    assert_eq!(again.registered, 2);
    assert!(matches!(
        again.skipped.as_slice(),
        [(_, SkipReason::TypeConflict { .. })]
    ));
}

/// The c4 type declaration a run makes must follow a **successful** registration. A
/// file the store refuses for a `TypeConflict` appends nothing to c4, on the first run or
/// any re-run. (`VersionConflict` was removed by PR 16; see the last test.)
///
/// Observed through the type listing: a refused new kind must not appear in it, and a
/// refused known kind must not re-declare the type (the fold is latest-op-wins, so a
/// re-declaration would overwrite the sentinel flags declared below).
#[test]
fn a_type_conflict_skip_declares_no_type_across_runs() {
    let dir = tempfile::tempdir().expect("td");
    let first = dir.path().join("first");
    write(
        &first,
        "pb/a_playbook.yaml",
        "kind: Playbook\nmetadata:\n  path: shared/path\n",
    );
    let refused = dir.path().join("refused");
    // A kind the store has never seen, and a known noetl kind, both on the recorded path.
    write(
        &refused,
        "pb/b_dashboard.yaml",
        "kind: Dashboard\nmetadata:\n  path: shared/path\n  version: 2\n",
    );
    write(
        &refused,
        "pb/c_credential.yaml",
        "kind: Credential\nmetadata:\n  path: shared/path\n  version: 3\n",
    );

    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    ingest(&mut s, &Source::Dir(first), "pb", 1).expect("ingest");
    // Sentinel flags noetl's seed would never declare for `credential`.
    s.declare_type(catalog_model::ResourceType::new("credential", true, false))
        .expect("declare sentinel");
    let before = s.resource_types().expect("types");

    for at in [2, 3] {
        let res = ingest(&mut s, &Source::Dir(refused.clone()), "pb", at).expect("ingest");
        assert_eq!(res.registered, 0);
        assert!(res.accounts_for_every_file());
        assert!(res
            .skipped
            .iter()
            .all(|(_, r)| matches!(r, SkipReason::TypeConflict { .. })));
        assert!(
            res.new_types.is_empty(),
            "a refused kind is not catalogued: {:?}",
            res.new_types
        );
        assert_eq!(s.resource_types().expect("types"), before, "run at={at}");
        assert_eq!(s.resource_type("dashboard").expect("type"), None);
    }
}

/// Was `a_version_conflict_skip_declares_no_type_across_runs`. Since PR 16 an edited
/// file at an unchanged `metadata.version` is not refused at all: it is the path's next
/// revision, and re-running over it is an `unchanged` no-op.
#[test]
fn an_edited_file_at_the_same_metadata_version_is_the_next_revision_not_a_skip() {
    let dir = tempfile::tempdir().expect("td");
    let first = dir.path().join("first");
    write(
        &first,
        "pb/a.yaml",
        "kind: Playbook\nmetadata:\n  path: p/v\n  version: 1\nx: original\n",
    );
    let edited = dir.path().join("edited");
    write(
        &edited,
        "pb/a.yaml",
        "kind: Playbook\nmetadata:\n  path: p/v\n  version: 1\nx: edited\n",
    );

    let mut s = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    ingest(&mut s, &Source::Dir(first), "pb", 1).expect("ingest");

    for (at, unchanged) in [(2, 0), (3, 1)] {
        let res = ingest(&mut s, &Source::Dir(edited.clone()), "pb", at).expect("ingest");
        assert_eq!(res.registered, 1, "run at={at}: {}", res.summary());
        assert_eq!(res.unchanged, unchanged, "run at={at}");
        assert!(res.skipped.is_empty(), "{:?}", res.skipped);
        assert!(res.accounts_for_every_file());
    }
    let versions: Vec<u32> = s
        .versions("p/v")
        .expect("versions")
        .iter()
        .map(|e| e.version)
        .collect();
    assert_eq!(
        versions,
        vec![1, 2],
        "the edit is revision 2; revision 1 is intact"
    );
}
