//! **The generic (API-facing) v2 writes** (roadmap PR 20a; design/unified-catalog.md
//! §4.3, §6): `publish_generic` / `import_generic` (the `system` namespace and the
//! managed types refused in the store, before anything is appended; a `server:`
//! source import-only; the import conflicts typed), `record_observed_lineage_batch`
//! (every item checked before any is appended; 1 to 100 items), and the `system`
//! refusal the raw tag, lifecycle and lineage writes gained. The raw `publish` /
//! `import` are unchanged (internal seeding still writes `system/*`).

use catalog_model::lifecycle::{MEDIA_TYPE_LOCK, MEDIA_TYPE_PLAYBOOK};
use catalog_model::{
    Attribute, AttributeValue, CatalogError, DatasetPointer, Entity, EntityRef, Lifecycle, Locator,
    Provenance, PublishRequest, Relation, RelationKind, ResourceType,
};
use catalog_store::{
    is_system_path, CatalogStore, ImportConflict, ObservedLineage, StoreConfig, V2WriteError,
    MANAGED_RESOURCE_TYPES, MAX_LINEAGE_BATCH,
};
use std::path::Path;

const ACTOR: &str = "token:internal";

fn open(root: &Path, v2: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2)).expect("open")
}

fn request(ty: &str, path: &str, content: &str) -> PublishRequest {
    PublishRequest::new(ty, path, content, MEDIA_TYPE_PLAYBOOK, ACTOR).expect("digestable")
}

fn from_server(mut req: PublishRequest) -> PublishRequest {
    req.meta.source = Some("server:7".into());
    req
}

fn dataset(s: &mut CatalogStore, path: &str) -> u32 {
    let mut p = DatasetPointer::new(Locator::parse(&format!("s3://bucket/{path}")).unwrap());
    p.version_id = Some("1".into());
    s.register_pointer("dataset", path, &p, ACTOR)
        .expect("pointer")
        .revision
}

/// One probe op per dataset; returns each op's sequence.
fn probe(s: &mut CatalogStore, n: &mut u32) -> [u64; 4] {
    *n += 1;
    let p = format!("probe/{n}");
    let e = Entity {
        resource_type: "probe".into(),
        path: p.clone(),
        version: 1,
        entity_id: 1,
        content: None,
        content_sha256: "0".repeat(64),
        archived_at: None,
        meta: None,
    };
    let edge = Relation::new(
        EntityRef::pinned("probe", &p, 1),
        EntityRef::latest("probe", "probe/target"),
        RelationKind::Invokes,
        Provenance::Declared,
    );
    let attr = Attribute::new(1, "labels.probe", AttributeValue::Text("p".into()));
    [
        s.register(e).expect("c1"),
        s.assert_relation(edge).expect("c2"),
        s.set_attribute(&p, attr).expect("c3"),
        s.declare_type(ResourceType::new(format!("probe{n}"), false, true))
            .expect("c4"),
    ]
}

/// Run `f`, which must be refused, and prove it appended nothing to c1–c4.
fn appends_nothing<T, E: std::fmt::Debug>(
    s: &mut CatalogStore,
    n: &mut u32,
    f: impl FnOnce(&mut CatalogStore) -> Result<T, E>,
) -> E {
    let a = probe(s, n);
    let b = probe(s, n);
    let Err(e) = f(s) else {
        panic!("must be refused");
    };
    let c = probe(s, n);
    for i in 0..4 {
        assert_eq!(c[i] - b[i], b[i] - a[i], "{e:?} appended to dataset {i}");
    }
    e
}

#[test]
fn generic_publish_and_import_refuse_the_system_namespace_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    for path in ["system/x", "system/tools/http"] {
        assert!(is_system_path(path));
        let e = appends_nothing(&mut s, &mut n, |s| {
            s.publish_generic(request("playbook", path, "a: 1\n"))
        });
        assert!(matches!(e, V2WriteError::SystemNamespace { .. }), "{e:?}");
        let e = appends_nothing(&mut s, &mut n, |s| {
            s.import_generic(from_server(request("playbook", path, "a: 1\n")), 1)
        });
        assert!(matches!(e, V2WriteError::SystemNamespace { .. }), "{e:?}");
        // The `system` refusal comes before the managed-type one.
        let e = s
            .publish_generic(request("lock", path, "a: 1\n"))
            .unwrap_err();
        assert!(matches!(e, V2WriteError::SystemNamespace { .. }), "{e:?}");
    }
    // The raw publish is unchanged: internal seeding still writes `system/*`.
    s.publish(request("playbook", "system/tools/http", "kind: http\n"))
        .expect("the raw publish is the seeding path");
}

#[test]
fn generic_publish_and_import_refuse_managed_types_and_media_types() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    for ty in MANAGED_RESOURCE_TYPES {
        let path = format!("ns/m_{ty}");
        let e = appends_nothing(&mut s, &mut n, |s| {
            s.publish_generic(request(ty, &path, "a: 1\n"))
        });
        assert!(
            matches!(e, V2WriteError::TypeNotPublishable { .. }),
            "{ty}: {e:?}"
        );
        let upper = ty.to_uppercase();
        let e = s
            .publish_generic(request(&upper, &path, "a: 1\n"))
            .unwrap_err();
        assert!(
            matches!(e, V2WriteError::TypeNotPublishable { .. }),
            "{ty}: {e:?}"
        );
        let e = appends_nothing(&mut s, &mut n, |s| {
            s.import_generic(from_server(request(ty, &path, "a: 1\n")), 1)
        });
        assert!(
            matches!(e, V2WriteError::TypeNotPublishable { .. }),
            "{ty}: {e:?}"
        );
    }
    let mut req = request("playbook", "ns/lockish", "a: 1\n");
    req.meta.media_type = MEDIA_TYPE_LOCK.into();
    let e = appends_nothing(&mut s, &mut n, |s| s.publish_generic(req));
    assert!(
        matches!(e, V2WriteError::TypeNotPublishable { .. }),
        "{e:?}"
    );
    // An ordinary type publishes.
    let p = s
        .publish_generic(request("playbook", "ns/app", "a: 1\n"))
        .expect("publish");
    assert_eq!((p.revision, p.deduplicated), (1, false));
}

#[test]
fn server_provenance_is_import_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    let e = appends_nothing(&mut s, &mut n, |s| {
        s.publish_generic(from_server(request("playbook", "ns/a", "a: 1\n")))
    });
    assert!(
        matches!(e, V2WriteError::Catalog(CatalogError::InvalidIdentifier(_))),
        "{e:?}"
    );
    let e = appends_nothing(&mut s, &mut n, |s| {
        s.import_generic(request("playbook", "ns/a", "a: 1\n"), 1)
    });
    assert!(
        matches!(e, V2WriteError::Catalog(CatalogError::InvalidIdentifier(_))),
        "{e:?}"
    );
    // The whole source is validated in the store, not just its `server:` prefix.
    for bad in [
        "server:",
        "server:0",
        "server:007",
        "server:abc",
        "server: 7",
    ] {
        let mut req = request("playbook", "ns/a", "a: 1\n");
        req.meta.source = Some(bad.into());
        let e = appends_nothing(&mut s, &mut n, |s| s.import_generic(req, 1));
        assert!(
            matches!(e, V2WriteError::Catalog(CatalogError::InvalidIdentifier(_))),
            "{bad}: {e:?}"
        );
    }
    let p = s
        .import_generic(from_server(request("playbook", "ns/a", "a: 1\n")), 1)
        .expect("import");
    assert_eq!((p.revision, p.deduplicated), (1, false));
}

#[test]
fn pointer_registration_refuses_the_system_namespace_however_it_is_spelled() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    for path in [
        "system/datasets/x",
        "System/datasets/x",
        "SYSTEM/datasets/x",
    ] {
        let mut p = DatasetPointer::new(Locator::parse("s3://bucket/sys/datasets/x").unwrap());
        p.version_id = Some("1".into());
        let e = appends_nothing(&mut s, &mut n, |s| {
            s.register_pointer("dataset", path, &p, ACTOR)
        });
        assert!(
            matches!(e, CatalogError::InvalidIdentifier(_)),
            "{path}: {e}"
        );
        assert!(e.to_string().contains("`system` namespace"), "{path}: {e}");
    }
}

#[test]
fn import_conflicts_are_typed_and_keep_the_raw_error() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let imp = |content: &str| from_server(request("playbook", "ns/imp", content));
    s.import_generic(imp("v: 1\n"), 1).expect("r1");
    // Replay.
    let p = s.import_generic(imp("v: 1\n"), 1).expect("replay");
    assert!(p.deduplicated);

    let mut n = 0;
    let e = appends_nothing(&mut s, &mut n, |s| s.import_generic(imp("v: x\n"), 1));
    let V2WriteError::Import { conflict, error } = e else {
        panic!("not an import conflict: {e:?}");
    };
    assert_eq!(conflict, ImportConflict::Collision);
    assert!(matches!(error, CatalogError::AlreadyExists(_)), "{error}");
    // The typed error carries exactly the raw method's error.
    let raw = s.import(imp("v: x\n"), 1).unwrap_err();
    assert_eq!(raw, error);

    let e = appends_nothing(&mut s, &mut n, |s| s.import_generic(imp("v: 3\n"), 3));
    let V2WriteError::Import { conflict, error } = e else {
        panic!("not an import conflict: {e:?}");
    };
    assert_eq!(conflict, ImportConflict::Gap { expected: 2 });
    assert!(matches!(error, CatalogError::InvalidState(_)), "{error}");
    assert_eq!(s.import(imp("v: 3\n"), 3).unwrap_err(), error);

    s.import_generic(imp("v: 2\n"), 2).expect("r2 in order");
}

#[test]
fn generic_writes_respect_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), false);
    let e = s
        .publish_generic(request("playbook", "ns/a", "a: 1\n"))
        .unwrap_err();
    assert!(
        matches!(e, V2WriteError::Catalog(CatalogError::InvalidIdentifier(_))),
        "{e:?}"
    );
    // The gate comes first: even a system path reports the gate.
    let e = s
        .publish_generic(request("playbook", "system/x", "a: 1\n"))
        .unwrap_err();
    assert!(e.to_string().contains("v2 write refused"), "{e}");
    let item = ObservedLineage {
        execution_id: 1,
        playbook: ("ns/a".into(), 1),
        pointer: ("ns/datasets/d".into(), 1),
        kind: RelationKind::Produces,
    };
    let e = s.record_observed_lineage_batch(&[item], ACTOR).unwrap_err();
    assert_eq!(e.index, None);
    assert!(e.to_string().contains("v2 write refused"), "{e}");
}

// ---------------------------------------------------------------------------
// lineage batches
// ---------------------------------------------------------------------------

fn item(x: i64, playbook: &str, pointer: &str, rev: u32) -> ObservedLineage {
    ObservedLineage {
        execution_id: x,
        playbook: (playbook.into(), 1),
        pointer: (pointer.into(), rev),
        kind: RelationKind::Produces,
    }
}

fn lineage_store(root: &Path) -> CatalogStore {
    let mut s = open(root, true);
    s.publish(request("playbook", "ns/job", "name: job\n"))
        .expect("playbook");
    assert_eq!(dataset(&mut s, "ns/datasets/orders"), 1);
    s
}

#[test]
fn a_lineage_batch_is_validated_before_anything_is_appended() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = lineage_store(dir.path());
    let mut n = 0;
    let good = item(5, "ns/job", "ns/datasets/orders", 1);
    for (bad, index) in [
        (item(5, "ns/job", "ns/datasets/orders", 9), 1),
        (item(5, "ns/datasets/orders", "ns/datasets/orders", 1), 1),
        (item(0, "ns/job", "ns/datasets/orders", 1), 1),
        (item(5, "system/job", "ns/datasets/orders", 1), 1),
        (item(5, "ns/job", "system/datasets/x", 1), 1),
    ] {
        let batch = [good.clone(), bad, good.clone()];
        let e = appends_nothing(&mut s, &mut n, |s| {
            s.record_observed_lineage_batch(&batch, ACTOR)
        });
        assert_eq!(e.index, Some(index), "{e}");
    }
    let e = s
        .record_observed_lineage_batch(&[item(5, "system/job", "ns/datasets/orders", 1)], ACTOR)
        .unwrap_err();
    assert!(
        matches!(e.error, V2WriteError::SystemNamespace { .. }),
        "{e:?}"
    );
    // A bad actor refuses the batch (at the first item's check).
    let e = appends_nothing(&mut s, &mut n, |s| {
        s.record_observed_lineage_batch(std::slice::from_ref(&good), " ")
    });
    assert_eq!(e.index, Some(0), "{e}");

    // Nothing was appended above: the good item is new now, then a replay.
    let r = s
        .record_observed_lineage_batch(&[good.clone(), good.clone()], ACTOR)
        .expect("batch");
    assert_eq!(r.len(), 2);
    assert!(r[0].changed && !r[1].changed, "{r:?}");
    let r = s
        .record_observed_lineage_batch(std::slice::from_ref(&good), ACTOR)
        .expect("replay");
    assert!(!r[0].changed);
    // The batch and the single-edge method record the same edge.
    let one = s
        .record_observed_lineage(
            5,
            ("ns/job", 1),
            ("ns/datasets/orders", 1),
            good.kind,
            ACTOR,
        )
        .expect("single");
    assert!(!one.changed);
}

#[test]
fn a_lineage_batch_holds_1_to_100_items() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = lineage_store(dir.path());
    let batch = |k: i64| -> Vec<ObservedLineage> {
        (0..k)
            .map(|i| item(100 + i, "ns/job", "ns/datasets/orders", 1))
            .collect()
    };
    let mut n = 0;
    let e = appends_nothing(&mut s, &mut n, |s| {
        s.record_observed_lineage_batch(&[], ACTOR)
    });
    assert_eq!(e.index, None);
    let over = batch(MAX_LINEAGE_BATCH as i64 + 1);
    let e = appends_nothing(&mut s, &mut n, |s| {
        s.record_observed_lineage_batch(&over, ACTOR)
    });
    assert_eq!(e.index, None);
    let r = s
        .record_observed_lineage_batch(&batch(MAX_LINEAGE_BATCH as i64), ACTOR)
        .expect("100 items");
    assert_eq!(r.len(), MAX_LINEAGE_BATCH);
    assert!(r.iter().all(|x| x.changed));
}

// ---------------------------------------------------------------------------
// the raw writes' `system` refusal
// ---------------------------------------------------------------------------

#[test]
fn raw_tag_lifecycle_and_lineage_writes_refuse_the_system_namespace() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    // Seeded through the raw publish (the internal path).
    s.publish(request("playbook", "system/tools/http", "kind: http\n"))
        .expect("seed");
    s.publish(request("playbook", "ns/job", "name: job\n"))
        .expect("playbook");
    dataset(&mut s, "ns/datasets/orders");
    let mut n = 0;
    let refused = |e: CatalogError| {
        assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e}");
        assert!(e.to_string().contains("`system` namespace"), "{e}");
    };
    let e = appends_nothing(&mut s, &mut n, |s| {
        s.move_tag("system/tools/http", "prod", 1, None, ACTOR)
    });
    refused(e);
    let e = appends_nothing(&mut s, &mut n, |s| {
        s.remove_tag("system/tools/http", "prod", None, ACTOR)
    });
    refused(e);
    let e = appends_nothing(&mut s, &mut n, |s| {
        let to = Lifecycle::Deprecated { replacement: None };
        s.transition_lifecycle("system/tools/http", 1, to, None, ACTOR.into(), 1)
    });
    refused(e);
    let e = appends_nothing(&mut s, &mut n, |s| {
        s.record_observed_lineage(
            1,
            ("system/tools/http", 1),
            ("ns/datasets/orders", 1),
            RelationKind::Consumes,
            ACTOR,
        )
    });
    refused(e);
    // Outside `system` the same calls still work.
    s.move_tag("ns/job", "prod", 1, None, ACTOR).expect("tag");
    let to = Lifecycle::Deprecated { replacement: None };
    s.transition_lifecycle("ns/job", 1, to, None, ACTOR.into(), 1)
        .expect("lifecycle");
}
