//! **The `CATALOG_V2_WRITES` gate** (design/unified-catalog.md §3.5, roadmap PR 6).
//!
//! The v2 relation shapes are readable from this release on, but the store refuses
//! to **write** them while v2 writes are off — because the first such record makes the
//! store root unreadable to every v1.0.x binary sharing it
//! (`tests/v1_reader_rejects_v2_records.rs`). These tests use the programmatic
//! override (`StoreConfig::with_v2_writes`) so they never touch the process
//! environment; `tests/v2_writes_env.rs` covers the environment variable itself.

use catalog_model::{
    Constraint, DepRole, DependencySpec, Digest, EntityRef, Provenance, Relation, RelationKind,
};
use catalog_store::{CatalogError, CatalogStore, StoreConfig};

const FROM: &str = "p/source";

fn spec() -> DependencySpec {
    DependencySpec {
        constraint: Constraint::Digest(Digest::sha256(b"child")),
        role: DepRole::WasmPlugin,
        optional: true,
        templated: false,
        via: "workflow step \"s\", tool \"t1\"".into(),
    }
}

fn edge(to: &str, version: Option<u32>, kind: RelationKind, p: Provenance) -> Relation {
    Relation::new(
        EntityRef::pinned("playbook", FROM, 1),
        EntityRef {
            resource_type: "playbook".into(),
            path: to.into(),
            version,
        },
        kind,
        p,
    )
}

/// Every v2 edge shape, with the error fragment naming what was refused.
fn v2_edges() -> Vec<(Relation, &'static str)> {
    let lock = Digest::sha256(b"lock");
    vec![
        (
            edge(
                "p/dep",
                None,
                RelationKind::DependsOn(spec()),
                Provenance::Declared,
            ),
            "relation kind \"depends_on\"",
        ),
        (
            edge(
                "p/out",
                None,
                RelationKind::Produces,
                Provenance::Observed { execution_id: 1 },
            ),
            "relation kind \"produces\"",
        ),
        (
            edge(
                "p/in",
                None,
                RelationKind::Consumes,
                Provenance::Observed { execution_id: 1 },
            ),
            "relation kind \"consumes\"",
        ),
        (
            // A v1 kind with the v2 provenance.
            edge(
                "p/dep",
                Some(3),
                RelationKind::Invokes,
                Provenance::Resolved {
                    at: 9,
                    lock: lock.clone(),
                },
            ),
            "provenance \"resolved\"",
        ),
        (
            // Both v2: the kind is named first.
            edge(
                "p/dep",
                Some(3),
                RelationKind::DependsOn(spec()),
                Provenance::Resolved { at: 9, lock },
            ),
            "relation kind \"depends_on\"",
        ),
    ]
}

fn targets() -> [&'static str; 3] {
    ["p/dep", "p/out", "p/in"]
}

fn open(root: &std::path::Path, v2: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2)).expect("open")
}

/// Gate off: every v2 shape is refused with a clear 4xx-class error, and NOTHING is
/// written — no forward row, no reverse row — not even across a reopen.
#[test]
fn with_v2_writes_off_every_v2_edge_is_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), false);
    assert!(!s.v2_writes_enabled());

    // A v1 edge to the same target, so "unchanged" is checked against a non-empty
    // baseline rather than an empty one.
    s.assert_relation(edge(
        "p/dep",
        None,
        RelationKind::Invokes,
        Provenance::Declared,
    ))
    .expect("v1 edge");
    let before_from = s.relations_from(FROM).expect("from");
    let before_to: Vec<_> = targets()
        .iter()
        .map(|t| s.relations_to(t).expect("to"))
        .collect();
    assert_eq!(before_from.len(), 1);

    let cases = v2_edges();
    assert_eq!(cases.len(), 5, "denominator");
    for (rel, what) in cases {
        let err = s.assert_relation(rel.clone()).expect_err("must refuse");
        assert!(
            matches!(err, CatalogError::InvalidIdentifier(_)),
            "{err:?} must be InvalidIdentifier (catalog-api maps it to 400, not 500)"
        );
        let msg = err.to_string();
        assert!(
            msg.starts_with("invalid identifier: v2 write refused: ")
                && msg.contains(what)
                && msg.contains("CATALOG_V2_WRITES"),
            "{msg}"
        );
        assert_eq!(s.relations_from(FROM).expect("from"), before_from);
        for (t, b) in targets().iter().zip(&before_to) {
            assert_eq!(&s.relations_to(t).expect("to"), b, "reverse index of {t}");
        }
    }
    drop(s);

    let s = open(dir.path(), true);
    assert_eq!(s.relations_from(FROM).expect("from"), before_from);
    for (t, b) in targets().iter().zip(&before_to) {
        assert_eq!(&s.relations_to(t).expect("to"), b, "after reopen: {t}");
    }
}

/// Gate on: every v2 shape is accepted, survives a reopen (with the gate OFF — reads
/// never depend on it), and folds with its reverse edges.
#[test]
fn with_v2_writes_on_every_v2_edge_is_written_and_survives_a_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut s = open(dir.path(), true);
        assert!(s.v2_writes_enabled());
        for (rel, _) in v2_edges() {
            s.assert_relation(rel).expect("gate on accepts");
        }
        s.tick().expect("tick");
    }
    let s = open(dir.path(), false);
    let from = s.relations_from(FROM).expect("from");
    // Edge identity is (target, version, kind label): the two Resolved edges to
    // p/dep@3 are one `invokes` edge and one `depends_on` edge; the declared
    // depends_on to unpinned p/dep is a third.
    assert_eq!(from.len(), 5, "{from:#?}");
    assert!(from.iter().all(Relation::is_v2));
    let resolved_dep = from
        .iter()
        .find(|r| r.to_entity.version == Some(3) && r.kind.discriminant() == "depends_on")
        .expect("resolved depends_on");
    assert_eq!(resolved_dep.kind.dependency(), Some(&spec()));
    assert!(matches!(
        resolved_dep.discovered_by,
        Provenance::Resolved { at: 9, .. }
    ));

    assert_eq!(
        s.relations_to("p/dep").expect("to"),
        vec![
            (FROM.to_string(), "depends_on".to_string()),
            (FROM.to_string(), "invokes".to_string()),
        ]
    );
    assert_eq!(
        s.relations_to("p/out").expect("to"),
        vec![(FROM.to_string(), "produces".to_string())]
    );
    assert_eq!(
        s.relations_to("p/in").expect("to"),
        vec![(FROM.to_string(), "consumes".to_string())]
    );
}

/// The payload is not part of the edge identity: re-asserting a `DependsOn` with a
/// corrected constraint is one edge with the newer payload, as for `References`.
#[test]
fn a_reasserted_depends_on_is_one_edge_with_the_newest_payload() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let mut newer = spec();
    newer.constraint = Constraint::Revision(4);
    for sp in [spec(), newer.clone()] {
        s.assert_relation(edge(
            "p/dep",
            None,
            RelationKind::DependsOn(sp),
            Provenance::Extracted { at: 1 },
        ))
        .expect("assert");
    }
    let from = s.relations_from(FROM).expect("from");
    assert_eq!(from.len(), 1);
    assert_eq!(from[0].kind.dependency(), Some(&newer));
}

/// Retraction is NOT gated: a `Retracted` row and its reverse tombstone carry the kind
/// as a plain string, which a v1.0.x reader reads. So a v2 edge written while the gate
/// was on can be retracted after it is turned off, and the reverse index follows.
#[test]
fn retracting_a_v2_edge_is_allowed_with_the_gate_off_and_keeps_the_reverse_index_consistent() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut s = open(dir.path(), true);
        s.assert_relation(edge(
            "p/out",
            None,
            RelationKind::Produces,
            Provenance::Observed { execution_id: 1 },
        ))
        .expect("produces");
        s.assert_relation(edge(
            "p/out",
            None,
            RelationKind::Invokes,
            Provenance::Declared,
        ))
        .expect("invokes");
    }
    let mut s = open(dir.path(), false);
    s.retract_relation(FROM, EntityRef::latest("playbook", "p/out"), "produces")
        .expect("retract is v1-readable, so not gated");
    let from = s.relations_from(FROM).expect("from");
    assert_eq!(from.len(), 1);
    assert_eq!(from[0].kind, RelationKind::Invokes);
    assert_eq!(
        s.relations_to("p/out").expect("to"),
        vec![(FROM.to_string(), "invokes".to_string())]
    );

    // An unknown label is still refused, gate or not.
    let err = s
        .retract_relation(FROM, EntityRef::latest("playbook", "p/out"), "bogus")
        .expect_err("unknown label");
    assert!(err.to_string().contains("unknown relation kind"), "{err}");
}

/// v1 edges are written whatever the gate says.
#[test]
fn v1_edges_are_unaffected_by_the_gate() {
    for gate in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = open(dir.path(), gate);
        for k in RelationKind::all_v1() {
            for p in [
                Provenance::Declared,
                Provenance::Extracted { at: 1 },
                Provenance::Observed { execution_id: 2 },
            ] {
                s.assert_relation(edge("p/t", None, k.clone(), p))
                    .expect("v1 edge");
            }
        }
        assert_eq!(
            s.relations_from(FROM).expect("from").len(),
            6,
            "gate={gate}"
        );
    }
}
