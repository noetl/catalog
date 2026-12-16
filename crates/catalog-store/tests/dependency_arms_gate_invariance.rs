//! **Roadmap PR 17 changes no registration row, whatever `CATALOG_V2_WRITES` says.**
//!
//! `catalog_extract::find_dependencies` is report-only: persisting `DependsOn` edges is
//! deferred until after #47 (it needs an envelope actor, §2.1). So registering the
//! PR 17 dependency fixtures — child playbooks with versions/digests/templates, wasm
//! plugins, MCP servers, agent tools, keychains, locators — through both write paths
//! (`register_from_source` and the ingest path `register_next_from_source`) must append
//! **byte-identical** c1/c2/c3 rows with the gate off and on, and none of them v2.
//!
//! The gate is set with `StoreConfig::with_v2_writes`, never through the process
//! environment, so nothing leaks into other tests (see `v2_writes_env.rs`).

use catalog_model::{Digest, Entity};
use catalog_store::{AttributeDataset, CatalogStore, EntityDataset, RelationDataset, StoreConfig};

/// Every record of one dataset, read raw from the log, with the store closed.
fn raw_rows<D: ehdb_l0::Dataset>(root: &std::path::Path) -> Vec<D::Record> {
    use ehdb_l0::{FlushPolicy, L0Config, L0Engine, LocalFsSubstrate};
    let name = D::NAME;
    let cfg = L0Config::for_dataset(name, root.join(name))
        .with_shard_count(1)
        .with_seal_max_age(Some(catalog_store::store::SEAL_MAX_AGE))
        .with_flush(FlushPolicy::EveryAppend);
    let sub = std::sync::Arc::new(
        LocalFsSubstrate::new(root.join(name).join("substrate")).expect("substrate"),
    );
    let eng = L0Engine::<D>::open(cfg, sub).expect("engine");
    eng.read_partition_after(0, 0).expect("raw read")
}

fn json_rows<T: serde::Serialize>(rows: &[T]) -> Vec<String> {
    rows.iter()
        .map(|r| serde_json::to_string(r).expect("serialize"))
        .collect()
}

/// `(stem, body)` of every PR 17 dependency fixture.
fn dep_fixtures() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../catalog-extract/tests/dep_fixtures");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("dep_fixtures")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    files.sort();
    files
        .into_iter()
        .map(|p| {
            let stem = p
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            (stem, std::fs::read_to_string(&p).expect("read"))
        })
        .collect()
}

fn entity(path: &str, version: u32, body: &str) -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: path.into(),
        version,
        entity_id: 0,
        content: Some(body.into()),
        content_sha256: Digest::sha256(body.as_bytes()).hex().to_string(),
        archived_at: None,
        meta: None,
    }
}

/// Register every fixture through both write paths; returns (relations, attributes).
fn register_all(root: &std::path::Path, v2_writes: bool) -> (usize, usize) {
    let config = StoreConfig::new(root).with_v2_writes(v2_writes);
    let mut s = CatalogStore::open(&config).expect("open");
    assert_eq!(s.v2_writes_enabled(), v2_writes);
    let at = 1_765_000_000_000_000;
    let (mut relations, mut attributes) = (0, 0);
    for (stem, body) in dep_fixtures() {
        let r = s
            .register_from_source(entity(&format!("pr17/{stem}"), 1, &body), &body, at)
            .unwrap_or_else(|e| panic!("register_from_source {stem}: {e}"));
        relations += r.relations;
        attributes += r.attributes;
        let next = entity(&format!("pr17next/{stem}"), 0, &body);
        let r = s
            .register_next_from_source(next, &body, at, &[])
            .unwrap_or_else(|e| panic!("register_next_from_source {stem}: {e}"));
        assert_eq!((r.revision, r.deduplicated), (1, false), "{stem}");
        relations += r.relations;
        attributes += r.attributes;
    }
    (relations, attributes)
}

#[test]
fn registering_dependency_fixtures_writes_identical_v1_rows_with_the_gate_off_and_on() {
    let fixtures = dep_fixtures();
    assert_eq!(
        fixtures.len(),
        16,
        "4 full verbatim + 4 wrapped verbatim snippets + 8 synthetic PR 17 fixtures"
    );
    // Precondition: the fixtures really do carry dependency declarations. 31 over the
    // 16 `dep_fixtures` (the 33 of the catalog-extract corpus test adds 2 from the PR 16
    // fixtures `playbook_composition` and `save_delegation_test`, not registered here).
    // Per fixture: child_constraints 14, playbook_step 1, keychain_credential 1,
    // templated 5, wasm_plugin 3, playbooks_retired 1, agent_tools 2, mcp_ollama 1,
    // keychain_no_leak 2, dedup_conflicts 1; the other six emit none.
    let declared: usize = fixtures
        .iter()
        .map(|(_, b)| {
            catalog_extract::find_dependencies(b)
                .expect("parse")
                .dependencies
                .len()
        })
        .sum();
    assert_eq!(
        declared, 31,
        "find_dependencies sees declarations in the fixtures"
    );

    let off = tempfile::tempdir().expect("tempdir");
    let on = tempfile::tempdir().expect("tempdir");
    let counts_off = register_all(off.path(), false);
    let counts_on = register_all(on.path(), true);
    assert_eq!(counts_off, counts_on, "the same rows are reported appended");
    assert!(
        counts_off.0 > 0,
        "child playbooks still yield Invokes edges"
    );

    let c1_off = raw_rows::<EntityDataset>(off.path());
    let c2_off = raw_rows::<RelationDataset>(off.path());
    let c3_off = raw_rows::<AttributeDataset>(off.path());
    let c1_on = raw_rows::<EntityDataset>(on.path());
    let c2_on = raw_rows::<RelationDataset>(on.path());
    let c3_on = raw_rows::<AttributeDataset>(on.path());

    // Non-vacuous: every dataset has rows (16 fixtures x 2 paths of entity +
    // type-index rows; the child-playbook fixtures' Invokes edges; the facts).
    assert!(!c1_off.is_empty() && !c2_off.is_empty() && !c3_off.is_empty());
    // Checked on both sides, not only inferred from the equality below.
    for (side, c1, c2, c3) in [
        ("off", &c1_off, &c2_off, &c3_off),
        ("on", &c1_on, &c2_on, &c3_on),
    ] {
        assert!(c1.iter().all(|o| !o.is_v2()), "gate {side}: c1 rows are v1");
        assert!(
            c2.iter().all(|o| !o.is_v2()),
            "gate {side}: c2 rows are v1: no DependsOn"
        );
        assert!(c3.iter().all(|o| !o.is_v2()), "gate {side}: c3 rows are v1");
    }
    let c2_json = json_rows(&c2_off);
    // `RelationKind::DependsOn` serialises as `depends_on` (snake_case).
    assert!(
        c2_json.iter().all(|r| !r.contains("depends_on")),
        "no DependsOn edge is written by registration in PR 17"
    );

    assert_eq!(json_rows(&c1_off), json_rows(&c1_on), "c1 byte-identical");
    assert_eq!(c2_json, json_rows(&c2_on), "c2 byte-identical");
    assert_eq!(json_rows(&c3_off), json_rows(&c3_on), "c3 byte-identical");
    println!(
        "gate off == gate on over {} fixtures x 2 write paths: c1={} c2={} c3={} rows \
         ({} relations, {} attributes appended; {declared} declarations not persisted)",
        fixtures.len(),
        c1_off.len(),
        c2_off.len(),
        c3_off.len(),
        counts_off.0,
        counts_off.1
    );
}
