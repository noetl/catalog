//! `CATALOG_V2_WRITES` read from the process environment at `CatalogStore::open`.
//!
//! ⚠ This binary holds exactly ONE test, because it mutates the process environment
//! and Rust runs the tests of one binary in parallel threads. Every other gate test
//! uses `StoreConfig::with_v2_writes` and never reads the environment.

use catalog_model::{Entity, EntityRef, Lifecycle, Provenance, Relation, RelationKind};
use catalog_store::{CatalogStore, StoreConfig, V2_WRITES_ENV};

/// PR 11: the c1 gate resolves from the same setting. A lifecycle op is v2-only.
fn yank(s: &mut CatalogStore) -> catalog_model::CatalogResult<u64> {
    s.transition_lifecycle(
        "p/e",
        1,
        Lifecycle::yanked("x").unwrap(),
        None,
        "token:admin".into(),
        1,
    )
}

/// PR 13: the tag writes resolve from the same setting (the default stays OFF).
fn tag(s: &mut CatalogStore) -> catalog_model::CatalogResult<catalog_model::TagChange> {
    s.move_tag("p/e", "prod", 1, None, "token:publish")
}

/// PR 14: the lock record resolves from the same setting and refuses FIRST.
fn lock(s: &mut CatalogStore) -> catalog_model::CatalogResult<catalog_model::LockRecorded> {
    s.record_lock(
        &catalog_model::CatalogRef::parse("p/e@1").unwrap(),
        1,
        "token:publish",
        catalog_model::ResolveLimits::default(),
    )
}

/// PR 15: pointer registration and observed lineage resolve from the same setting
/// and refuse FIRST.
fn pointer(s: &mut CatalogStore) -> catalog_model::CatalogResult<catalog_model::PointerRegistered> {
    let p = catalog_model::DatasetPointer::new(
        catalog_model::Locator::parse("s3://bucket/p/x").unwrap(),
    );
    s.register_pointer("dataset", "p/datasets/x", &p, "token:publish")
}

fn lineage(s: &mut CatalogStore) -> catalog_model::CatalogResult<catalog_model::LineageRecorded> {
    s.record_observed_lineage(
        9,
        ("p/e", 1),
        ("p/datasets/x", 1),
        RelationKind::Produces,
        "token:worker",
    )
}

fn entity() -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: "p/e".into(),
        version: 1,
        entity_id: 1,
        content: None,
        content_sha256: "0".repeat(64),
        archived_at: None,
        meta: None,
    }
}

fn produces() -> Relation {
    Relation::new(
        EntityRef::pinned("playbook", "p/a", 1),
        EntityRef::latest("dataset", "d/x"),
        RelationKind::Produces,
        Provenance::Observed { execution_id: 1 },
    )
}

#[test]
fn the_environment_decides_only_when_there_is_no_override() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // Unset and every non-"on" spelling: off (the default).
    for value in [None, Some("off"), Some("ON"), Some("true"), Some("")] {
        match value {
            None => std::env::remove_var(V2_WRITES_ENV),
            Some(v) => std::env::set_var(V2_WRITES_ENV, v),
        }
        let mut s = CatalogStore::open(&StoreConfig::new(root)).expect("open");
        assert!(!s.v2_writes_enabled(), "{value:?} must leave v2 writes off");
        assert!(s.assert_relation(produces()).is_err(), "{value:?}");
        s.register(entity()).expect("v1 register");
        let e = yank(&mut s).expect_err("c1 gate off");
        assert!(e.to_string().contains("v2 write refused"), "{value:?}: {e}");
        let e = tag(&mut s).expect_err("tag write off by default");
        assert!(
            e.to_string().contains("v2 write refused: a tag move"),
            "{value:?}: {e}"
        );
        assert!(s.tags_of("p/e").unwrap().is_empty());
        let e = lock(&mut s).expect_err("lock record off by default");
        assert!(
            e.to_string().contains("v2 write refused: a lock record"),
            "{value:?}: {e}"
        );
        let e = pointer(&mut s).expect_err("pointer registration off by default");
        assert!(
            e.to_string()
                .starts_with("invalid identifier: v2 write refused: a pointer registration"),
            "{value:?}: {e}"
        );
        let e = lineage(&mut s).expect_err("lineage record off by default");
        assert!(
            e.to_string()
                .starts_with("invalid identifier: v2 write refused: a lineage record"),
            "{value:?}: {e}"
        );
        // The reads work with the gate off.
        assert_eq!(s.pointers_at_uri("s3://bucket/p/x").unwrap().count, 0);
        assert_eq!(s.produced_by("p/datasets/x", None).unwrap().count, 0);
    }

    // "on" enables…
    std::env::set_var(V2_WRITES_ENV, "on");
    {
        let mut s = CatalogStore::open(&StoreConfig::new(root)).expect("open");
        assert!(s.v2_writes_enabled());
        s.assert_relation(produces()).expect("env on accepts");
        // Tag first: a yanked revision can no longer be tagged.
        tag(&mut s).expect("env on accepts a tag move");
        yank(&mut s).expect("env on accepts a lifecycle op");
        pointer(&mut s).expect("env on accepts a pointer registration");
        lineage(&mut s).expect("env on accepts a lineage record");
    }
    // …but an explicit override wins over it.
    let mut s = CatalogStore::open(&StoreConfig::new(root).with_v2_writes(false)).expect("open");
    assert!(!s.v2_writes_enabled());
    assert!(s.assert_relation(produces()).is_err());
    assert!(yank(&mut s).is_err());
    assert!(s
        .remove_tag("p/e", "prod", Some(1), "token:publish")
        .is_err());
    assert!(pointer(&mut s).is_err());
    assert!(lineage(&mut s).is_err());
    // …and reads what the "on" store wrote.
    assert_eq!(s.pointers_at_uri("s3://bucket/p/x").unwrap().count, 1);
    assert_eq!(s.produced_by("p/datasets/x", Some(1)).unwrap().count, 1);

    // And the env is read at OPEN: changing it later does not flip a live store.
    std::env::remove_var(V2_WRITES_ENV);
    let s2 = CatalogStore::open(&StoreConfig::new(dir.path().join("other"))).expect("open");
    std::env::set_var(V2_WRITES_ENV, "on");
    assert!(!s2.v2_writes_enabled());
    std::env::remove_var(V2_WRITES_ENV);
}
