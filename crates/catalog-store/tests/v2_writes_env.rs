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
    }

    // "on" enables…
    std::env::set_var(V2_WRITES_ENV, "on");
    {
        let mut s = CatalogStore::open(&StoreConfig::new(root)).expect("open");
        assert!(s.v2_writes_enabled());
        s.assert_relation(produces()).expect("env on accepts");
        yank(&mut s).expect("env on accepts a lifecycle op");
    }
    // …but an explicit override wins over it.
    let mut s = CatalogStore::open(&StoreConfig::new(root).with_v2_writes(false)).expect("open");
    assert!(!s.v2_writes_enabled());
    assert!(s.assert_relation(produces()).is_err());
    assert!(yank(&mut s).is_err());

    // And the env is read at OPEN: changing it later does not flip a live store.
    std::env::remove_var(V2_WRITES_ENV);
    let s2 = CatalogStore::open(&StoreConfig::new(dir.path().join("other"))).expect("open");
    std::env::set_var(V2_WRITES_ENV, "on");
    assert!(!s2.v2_writes_enabled());
    std::env::remove_var(V2_WRITES_ENV);
}
