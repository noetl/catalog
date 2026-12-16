//! **The `catalog ingest` CLI end to end** (roadmap PR 16): the real binary, a real
//! directory, a real store.
//!
//! * the first run registers revision 1 and stamps `extracted_at` in epoch
//!   **microseconds** (the CLI is one of the three producers of
//!   `Provenance::Extracted`);
//! * an unchanged re-run is a counted no-op (`unchanged=1`);
//! * a changed file at an unchanged `metadata.version` is revision 2, not a skip.

use catalog_model::Provenance;
use catalog_store::{CatalogStore, StoreConfig};
use std::process::Command;

const PB: &str = r#"
kind: Playbook
metadata:
  path: cli/pb
  version: 4
workflow:
  - step: start
    tool:
      - name: load
        kind: postgres
        auth: cli_alias
      - name: child
        kind: playbook
        path: cli/child
"#;

fn catalog(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_catalog"))
        .args(args)
        .output()
        .expect("run catalog");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "catalog {args:?} failed: {stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout
}

#[test]
fn cli_ingest_allocates_revisions_and_stamps_micros() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    std::fs::create_dir_all(src.join("pb")).expect("mkdir");
    std::fs::write(src.join("pb/a.yaml"), PB).expect("write");
    let store = dir.path().join("store");
    let (store_s, src_s) = (store.display().to_string(), src.display().to_string());
    let ingest = || {
        catalog(&[
            "ingest",
            "--store",
            &store_s,
            "--source",
            &src_s,
            "--subpath",
            "pb",
        ])
    };

    let before = catalog_ingest::now_micros().expect("clock");
    let first = ingest();
    let after = catalog_ingest::now_micros().expect("clock");
    println!("{first}");
    assert!(
        first.contains("registered=1 unchanged=0 skipped=0"),
        "{first}"
    );

    let again = ingest();
    assert!(
        again.contains("registered=1 unchanged=1 skipped=0"),
        "{again}"
    );

    std::fs::write(
        src.join("pb/a.yaml"),
        PB.replace("cli_alias", "cli_alias_2"),
    )
    .expect("write");
    let changed = ingest();
    assert!(
        changed.contains("registered=1 unchanged=0 skipped=0"),
        "{changed}"
    );

    let shown = catalog(&["show", "--store", &store_s, "--path", "cli/pb"]);
    println!("{shown}");
    assert!(shown.contains("2 live version(s)"), "{shown}");
    assert!(
        shown.contains("  v1 ") && shown.contains("  v2 "),
        "{shown}"
    );
    assert!(
        !shown.contains("  v4 "),
        "metadata.version is never the revision: {shown}"
    );

    let s = CatalogStore::open(&StoreConfig::new(&store)).expect("open");
    let rels = s.relations_from("cli/pb").expect("edges");
    assert!(!rels.is_empty());
    let first_at: Vec<i64> = rels
        .iter()
        .filter(|r| r.from_entity.version == Some(1))
        .map(|r| match r.discovered_by {
            Provenance::Extracted { at } => at,
            ref other => panic!("{other:?}"),
        })
        .collect();
    // The fold keeps the latest edge per (from path, to, kind); revision 2's edge to the
    // same child supersedes revision 1's, so look at whichever is there.
    for r in &rels {
        let Provenance::Extracted { at } = r.discovered_by else {
            panic!("{:?}", r.discovered_by);
        };
        assert!(at > 100_000_000_000_000, "micros, not seconds: {at}");
    }
    for at in first_at {
        assert!(
            (before..=after).contains(&at),
            "{at} not in [{before}, {after}]"
        );
    }
    let attrs = s.attributes("cli/pb").expect("attrs");
    assert!(attrs.contains_key("uses_credential.cli_alias"), "{attrs:?}");
    assert!(
        attrs.contains_key("uses_credential.cli_alias_2"),
        "{attrs:?}"
    );
    assert_eq!(
        attrs
            .get("labels.metadata_version")
            .map(|a| a.value.clone()),
        Some(catalog_model::AttributeValue::Text("4".into())),
        "a non-semver metadata.version is informational"
    );
}
