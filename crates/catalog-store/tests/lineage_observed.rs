//! **Observed lineage** (design/unified-catalog.md §2.7 "Lineage", §3.2
//! `catalog.lineage.observed`, §3.3 "lineage (produced-by / consumed-by)", §3.4;
//! roadmap PR 15): `record_observed_lineage` and the one-hop reads `produced_by`,
//! `consumed_by`, `outputs_of`, `inputs_of` — identity and replay, set equality,
//! validation, trust, the gate, reopen, `tick()` and the PR 14 graph left alone.
//!
//! The crash before the reverse row is simulated in `src/store/pointers.rs`'s unit
//! tests (it needs the private append points).

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{
    Attribute, AttributeValue, CatalogError, CatalogPath, CatalogRef, Constraint, DatasetPointer,
    DepRole, DependencySpec, Entity, EntityRef, GraphMode, Lifecycle, LineageEdge, Locator,
    Provenance, PublishRequest, Relation, RelationKind, ResolveLimits, ResourceType,
    VersionSelector,
};
use catalog_store::{CatalogStore, StoreConfig};
use std::collections::BTreeSet;
use std::path::Path;

const ACTOR: &str = "token:worker";

fn open(root: &Path, v2: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2)).expect("open")
}

fn playbook(s: &mut CatalogStore, path: &str, body: &str) -> u32 {
    s.publish(
        PublishRequest::new(
            "playbook",
            path,
            format!("p: {body}\n"),
            MEDIA_TYPE_PLAYBOOK,
            ACTOR,
        )
        .unwrap(),
    )
    .unwrap()
    .revision
}

fn dataset(s: &mut CatalogStore, ty: &str, path: &str, version: &str) -> u32 {
    let mut p = DatasetPointer::new(Locator::parse(&format!("s3://bucket/{path}")).unwrap());
    p.version_id = Some(version.into());
    s.register_pointer(ty, path, &p, ACTOR).unwrap().revision
}

fn record(
    s: &mut CatalogStore,
    x: i64,
    from: (&str, u32),
    to: (&str, u32),
    kind: RelationKind,
) -> catalog_model::CatalogResult<catalog_model::LineageRecorded> {
    s.record_observed_lineage(x, from, to, kind, ACTOR)
}

fn edge(pb: &str, pr: u32, ptr: &str, rev: u32, kind: &str, x: i64) -> LineageEdge {
    LineageEdge {
        playbook_path: pb.into(),
        playbook_revision: pr,
        pointer_path: ptr.into(),
        pointer_revision: rev,
        kind: kind.into(),
        execution_id: x,
    }
}

/// One probe write per dataset; returns each probe's first sequence.
#[derive(Debug, Clone, Copy)]
struct Seqs([u64; 4]);

fn probes(s: &mut CatalogStore, n: &mut u32) -> Seqs {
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
    Seqs([
        s.register(e).expect("c1"),
        s.assert_relation(Relation::new(
            EntityRef::pinned("probe", &p, 1),
            EntityRef::latest("probe", "probe/target"),
            RelationKind::Invokes,
            Provenance::Declared,
        ))
        .expect("c2"),
        s.set_attribute(
            &p,
            Attribute::new(1, "labels.probe", AttributeValue::Text("p".into())),
        )
        .expect("c3"),
        s.declare_type(ResourceType::new(format!("probe{n}"), false, true))
            .expect("c4"),
    ])
}

fn appended(before: Seqs, after: Seqs) -> [u64; 4] {
    std::array::from_fn(|i| after.0[i] - before.0[i] - 2)
}

fn refused_appending_nothing<T: std::fmt::Debug>(
    s: &mut CatalogStore,
    n: &mut u32,
    f: impl FnOnce(&mut CatalogStore) -> catalog_model::CatalogResult<T>,
) -> CatalogError {
    let before = probes(s, n);
    let e = f(s).expect_err("must be refused");
    let after = probes(s, n);
    assert_eq!(appended(before, after), [0; 4], "nothing appended for {e}");
    e
}

/// `ns/etl@1,@2` and `ns/report@1` (playbooks); `ns/datasets/raw@1,@2`,
/// `ns/artifacts/model-card@1` and `ns/models/clf@1` (pointers).
fn seed(s: &mut CatalogStore) {
    playbook(s, "ns/etl", "1");
    playbook(s, "ns/etl", "2");
    playbook(s, "ns/report", "1");
    dataset(s, "dataset", "ns/datasets/raw", "1");
    dataset(s, "dataset", "ns/datasets/raw", "2");
    dataset(s, "artifact", "ns/artifacts/model-card", "1");
    dataset(s, "model", "ns/models/clf", "1");
}

#[test]
fn produces_and_consumes_are_recorded_and_replays_append_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    seed(&mut s);
    let before = probes(&mut s, &mut n);
    let r = record(
        &mut s,
        7,
        ("ns/etl", 1),
        ("ns/datasets/raw", 1),
        RelationKind::Produces,
    )
    .unwrap();
    let after = probes(&mut s, &mut n);
    assert!(r.changed && !r.reverse_repaired);
    assert_eq!(
        appended(before, after),
        [0, 2, 0, 0],
        "forward + reverse c2 rows"
    );
    // The persisted shape: the v1 forward read shows the edge.
    let rels = s.relations_from("ns/etl").unwrap();
    assert_eq!(rels.len(), 1);
    assert_eq!(
        rels[0],
        Relation::new(
            EntityRef::pinned("playbook", "ns/etl", 1),
            EntityRef::pinned("dataset", "ns/datasets/raw", 1),
            RelationKind::Produces,
            Provenance::Observed { execution_id: 7 },
        )
    );
    assert_eq!(
        s.relations_to("ns/datasets/raw").unwrap(),
        vec![("ns/etl".to_string(), "produces".to_string())]
    );
    // Replay: nothing appended, the original op_seq.
    for _ in 0..2 {
        let before = probes(&mut s, &mut n);
        let again = record(
            &mut s,
            7,
            ("ns/etl", 1),
            ("ns/datasets/raw", 1),
            RelationKind::Produces,
        )
        .unwrap();
        let after = probes(&mut s, &mut n);
        assert_eq!(appended(before, after), [0; 4]);
        assert_eq!(
            (again.op_seq, again.changed, again.reverse_repaired),
            (r.op_seq, false, false)
        );
    }
    let c = record(
        &mut s,
        7,
        ("ns/report", 1),
        ("ns/datasets/raw", 1),
        RelationKind::Consumes,
    )
    .unwrap();
    assert!(c.changed);
    assert_eq!(
        s.produced_by("ns/datasets/raw", None).unwrap().items,
        vec![edge("ns/etl", 1, "ns/datasets/raw", 1, "produces", 7)]
    );
    assert_eq!(
        s.consumed_by("ns/datasets/raw", None).unwrap().items,
        vec![edge("ns/report", 1, "ns/datasets/raw", 1, "consumes", 7)]
    );
    assert_eq!(s.outputs_of("ns/etl", 1).unwrap().count, 1);
    assert_eq!(s.inputs_of("ns/etl", 1).unwrap().count, 0);
    assert_eq!(s.inputs_of("ns/report", 1).unwrap().count, 1);
}

/// Identity = (source path+rev, target path+rev, kind, execution): a different
/// execution, or the same execution from another source revision, or another
/// kind, is a distinct edge; `produced_by`/`consumed_by` (with and without the
/// revision filter) and `outputs_of`/`inputs_of` equal the expected sets exactly.
#[test]
fn identities_are_distinct_per_execution_and_source_revision_and_reads_are_exact_sets() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    seed(&mut s);
    let mut all: BTreeSet<LineageEdge> = BTreeSet::new();
    let pointers = [
        ("ns/datasets/raw", 1),
        ("ns/datasets/raw", 2),
        ("ns/artifacts/model-card", 1),
        ("ns/models/clf", 1),
    ];
    let sources = [("ns/etl", 1), ("ns/etl", 2), ("ns/report", 1)];
    let mut appended_edges = 0;
    for x in 1..=6i64 {
        for (i, src) in sources.iter().enumerate() {
            for (j, ptr) in pointers.iter().enumerate() {
                // A deterministic, sparse pattern.
                if (x as usize + i + j).is_multiple_of(3) {
                    continue;
                }
                let (kind, label) = if (i + j + x as usize).is_multiple_of(2) {
                    (RelationKind::Produces, "produces")
                } else {
                    (RelationKind::Consumes, "consumes")
                };
                let r = record(&mut s, x, *src, *ptr, kind).unwrap();
                assert!(r.changed);
                appended_edges += 1;
                all.insert(edge(src.0, src.1, ptr.0, ptr.1, label, x));
            }
        }
    }
    assert_eq!(all.len(), appended_edges);
    // The same execution from two source revisions: two edges.
    record(
        &mut s,
        100,
        ("ns/etl", 1),
        ("ns/models/clf", 1),
        RelationKind::Produces,
    )
    .unwrap();
    let r = record(
        &mut s,
        100,
        ("ns/etl", 2),
        ("ns/models/clf", 1),
        RelationKind::Produces,
    )
    .unwrap();
    assert!(r.changed);
    all.insert(edge("ns/etl", 1, "ns/models/clf", 1, "produces", 100));
    all.insert(edge("ns/etl", 2, "ns/models/clf", 1, "produces", 100));
    // Same everything, other kind: distinct.
    assert!(
        record(
            &mut s,
            100,
            ("ns/etl", 1),
            ("ns/models/clf", 1),
            RelationKind::Consumes
        )
        .unwrap()
        .changed
    );
    all.insert(edge("ns/etl", 1, "ns/models/clf", 1, "consumes", 100));

    let pick = |f: &dyn Fn(&LineageEdge) -> bool| -> Vec<LineageEdge> {
        all.iter().filter(|e| f(e)).cloned().collect()
    };
    for (ptr, _) in pointers {
        for rev in [None, Some(1), Some(2), Some(3)] {
            for (label, got) in [
                ("produces", s.produced_by(ptr, rev).unwrap()),
                ("consumes", s.consumed_by(ptr, rev).unwrap()),
            ] {
                let want = pick(&|e| {
                    e.pointer_path == ptr
                        && e.kind == label
                        && rev.is_none_or(|r| e.pointer_revision == r)
                });
                assert!(got.complete);
                assert_eq!(got.count, want.len());
                assert_eq!(got.items, want, "{label} {ptr} {rev:?}");
            }
        }
    }
    for (src, rev) in sources {
        let want =
            pick(&|e| e.playbook_path == src && e.playbook_revision == rev && e.kind == "produces");
        assert_eq!(
            s.outputs_of(src, rev).unwrap().items,
            want,
            "outputs {src}@{rev}"
        );
        let want =
            pick(&|e| e.playbook_path == src && e.playbook_revision == rev && e.kind == "consumes");
        assert_eq!(
            s.inputs_of(src, rev).unwrap().items,
            want,
            "inputs {src}@{rev}"
        );
    }
    let clf = s.produced_by("ns/models/clf", Some(1)).unwrap();
    assert!(clf.execution_ids().contains(&100));
    // A retraction removes every identity towards that pin and kind; a later record
    // restores one edge once.
    s.retract_relation(
        "ns/etl",
        EntityRef::pinned("model", "ns/models/clf", 1),
        "produces",
    )
    .unwrap();
    assert!(s
        .produced_by("ns/models/clf", Some(1))
        .unwrap()
        .items
        .iter()
        .all(|e| e.playbook_path != "ns/etl"));
    let back = record(
        &mut s,
        100,
        ("ns/etl", 2),
        ("ns/models/clf", 1),
        RelationKind::Produces,
    )
    .unwrap();
    assert!(back.changed);
    let again = record(
        &mut s,
        100,
        ("ns/etl", 2),
        ("ns/models/clf", 1),
        RelationKind::Produces,
    )
    .unwrap();
    assert!(!again.changed && !again.reverse_repaired);
}

#[test]
fn validation_refusals_append_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    seed(&mut s);
    let ok_from = ("ns/etl", 1);
    let ok_to = ("ns/datasets/raw", 1);
    type Case<'a> = (
        i64,
        (&'a str, u32),
        (&'a str, u32),
        RelationKind,
        &'a str,
        &'a str,
    );
    let cases: Vec<Case> = vec![
        (
            0,
            ok_from,
            ok_to,
            RelationKind::Produces,
            ACTOR,
            "invalid identifier: a lineage record: execution_id 0 must be positive",
        ),
        (
            -5,
            ok_from,
            ok_to,
            RelationKind::Consumes,
            ACTOR,
            "execution_id -5 must be positive",
        ),
        (
            1,
            ok_from,
            ok_to,
            RelationKind::Invokes,
            ACTOR,
            "relation kind \"invokes\" is not lineage",
        ),
        (
            1,
            ok_from,
            ok_to,
            RelationKind::DerivesFrom,
            ACTOR,
            "is not lineage",
        ),
        (
            1,
            ok_from,
            ok_to,
            RelationKind::Produces,
            "",
            "needs a non-empty actor",
        ),
        (
            1,
            ("ns/etl", 0),
            ok_to,
            RelationKind::Produces,
            ACTOR,
            "revision 0 does not exist",
        ),
        (
            1,
            ok_from,
            ("ns/datasets/raw", 0),
            RelationKind::Produces,
            ACTOR,
            "revision 0 does not exist",
        ),
        (
            1,
            ("ns//etl", 1),
            ok_to,
            RelationKind::Produces,
            ACTOR,
            "invalid identifier: a lineage record",
        ),
        (
            1,
            ("ns/etl", 9),
            ok_to,
            RelationKind::Produces,
            ACTOR,
            "not found: a lineage record: \"ns/etl\" revision 9 is not registered",
        ),
        (
            1,
            ok_from,
            ("ns/datasets/raw", 9),
            RelationKind::Produces,
            ACTOR,
            "not found:",
        ),
        (
            1,
            ok_from,
            ("ns/datasets/none", 1),
            RelationKind::Consumes,
            ACTOR,
            "not found:",
        ),
        (
            1,
            ("ns/datasets/raw", 1),
            ("ns/models/clf", 1),
            RelationKind::Produces,
            ACTOR,
            "observed lineage is recorded from a playbook revision",
        ),
        (
            1,
            ok_from,
            ("ns/report", 1),
            RelationKind::Produces,
            ACTOR,
            "observed lineage is recorded onto a pointer",
        ),
    ];
    for (x, from, to, kind, actor, needle) in cases {
        let e = refused_appending_nothing(&mut s, &mut n, |s| {
            s.record_observed_lineage(x, from, to, kind.clone(), actor)
        });
        assert!(e.to_string().contains(needle), "{x} {from:?} {to:?}: {e}");
    }
    assert_eq!(s.produced_by("ns/datasets/raw", None).unwrap().count, 0);
    // The reads validate too.
    for e in [
        s.produced_by("ns//x", None).unwrap_err(),
        s.consumed_by("ns/datasets/raw", Some(0)).unwrap_err(),
        s.outputs_of("ns/etl", 0).unwrap_err(),
        s.inputs_of("", 1).unwrap_err(),
    ] {
        assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
    }
}

/// A lineage target must be a **pointer revision**: a `dataset` registered by a v1
/// `register` (actor-less, no `meta.media_type`), even with byte-identical pointer
/// content, is refused with `invalid identifier:` and nothing appended.
#[test]
fn a_v1_registered_dataset_is_not_a_lineage_target() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    seed(&mut s);
    let pointer = DatasetPointer::new(Locator::parse("s3://bucket/legacy").unwrap());
    let content = pointer.to_canonical_json().unwrap();
    for (path, content) in [
        ("ns/datasets/legacy", content),
        ("ns/datasets/rows", "{\"rows\": [[1, 2]]}".to_string()),
    ] {
        s.register(Entity {
            resource_type: "dataset".into(),
            path: path.into(),
            version: 1,
            entity_id: 7,
            content_sha256: catalog_model::Digest::sha256(content.as_bytes())
                .hex()
                .to_string(),
            content: Some(content),
            archived_at: None,
            meta: None,
        })
        .unwrap();
        for kind in [RelationKind::Produces, RelationKind::Consumes] {
            let e = refused_appending_nothing(&mut s, &mut n, |s| {
                record(s, 1, ("ns/etl", 1), (path, 1), kind)
            });
            assert!(
                e.to_string().starts_with(&format!(
                    "invalid identifier: a lineage record: the target {path}@1 is not a \
                     pointer revision"
                )),
                "{e}"
            );
        }
        assert_eq!(s.produced_by(path, None).unwrap().count, 0);
        assert_eq!(s.consumed_by(path, None).unwrap().count, 0);
    }
}

/// Only actor-carrying `Observed` rows count: a generic `assert_relation` of a
/// `Produces`/`Consumes` edge (gate on, actor-less, any provenance) is ignored by
/// every lineage read, and does not block a real record.
#[test]
fn forged_actor_less_lineage_rows_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    seed(&mut s);
    for (kind, p) in [
        (
            RelationKind::Produces,
            Provenance::Observed { execution_id: 5 },
        ),
        (
            RelationKind::Consumes,
            Provenance::Observed { execution_id: 5 },
        ),
        (RelationKind::Produces, Provenance::Declared),
    ] {
        s.assert_relation(Relation::new(
            EntityRef::pinned("playbook", "ns/etl", 1),
            EntityRef::pinned("dataset", "ns/datasets/raw", 1),
            kind,
            p,
        ))
        .unwrap();
    }
    assert_eq!(s.produced_by("ns/datasets/raw", None).unwrap().count, 0);
    assert_eq!(s.consumed_by("ns/datasets/raw", None).unwrap().count, 0);
    assert_eq!(s.outputs_of("ns/etl", 1).unwrap().count, 0);
    assert_eq!(s.inputs_of("ns/etl", 1).unwrap().count, 0);
    let r = record(
        &mut s,
        5,
        ("ns/etl", 1),
        ("ns/datasets/raw", 1),
        RelationKind::Produces,
    )
    .unwrap();
    assert!(r.changed, "a forged row is not an identity");
    assert_eq!(s.produced_by("ns/datasets/raw", Some(1)).unwrap().count, 1);
}

#[test]
fn lineage_onto_archived_or_yanked_pointers_is_allowed() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    seed(&mut s);
    s.archive("ns/datasets/raw", 1, 5).unwrap();
    s.transition_lifecycle(
        "ns/datasets/raw",
        2,
        Lifecycle::yanked("bad").unwrap(),
        None,
        ACTOR.into(),
        6,
    )
    .unwrap();
    for rev in [1, 2] {
        assert!(
            record(
                &mut s,
                3,
                ("ns/etl", 1),
                ("ns/datasets/raw", rev),
                RelationKind::Consumes
            )
            .unwrap()
            .changed
        );
    }
    assert_eq!(s.consumed_by("ns/datasets/raw", None).unwrap().count, 2);
}

#[test]
fn with_the_gate_off_lineage_refuses_first_and_reads_work() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = open(dir.path(), true);
        seed(&mut s);
        record(
            &mut s,
            1,
            ("ns/etl", 1),
            ("ns/datasets/raw", 1),
            RelationKind::Produces,
        )
        .unwrap();
    }
    let mut s = open(dir.path(), false);
    let mut n = 0;
    for (x, from, kind, actor) in [
        (1, ("ns/etl", 1), RelationKind::Produces, ACTOR),
        (-1, ("ns/none", 0), RelationKind::Invokes, ""),
    ] {
        let e = refused_appending_nothing(&mut s, &mut n, |s| {
            s.record_observed_lineage(x, from, ("ns/datasets/raw", 2), kind, actor)
        });
        assert!(
            e.to_string()
                .starts_with("invalid identifier: v2 write refused: a lineage record"),
            "{e}"
        );
    }
    assert_eq!(s.produced_by("ns/datasets/raw", None).unwrap().count, 1);
    assert_eq!(s.outputs_of("ns/etl", 1).unwrap().count, 1);
}

#[test]
fn lineage_survives_a_reopen_and_tick_appends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let want = {
        let mut s = open(dir.path(), true);
        seed(&mut s);
        for x in 1..=3 {
            record(
                &mut s,
                x,
                ("ns/etl", 2),
                ("ns/datasets/raw", 2),
                RelationKind::Produces,
            )
            .unwrap();
            record(
                &mut s,
                x,
                ("ns/report", 1),
                ("ns/datasets/raw", 2),
                RelationKind::Consumes,
            )
            .unwrap();
        }
        (
            s.produced_by("ns/datasets/raw", None).unwrap(),
            s.consumed_by("ns/datasets/raw", Some(2)).unwrap(),
        )
    };
    assert_eq!((want.0.count, want.1.count), (3, 3));
    for gate in [false, true] {
        let mut s = open(dir.path(), gate);
        assert_eq!(s.produced_by("ns/datasets/raw", None).unwrap(), want.0);
        assert_eq!(s.consumed_by("ns/datasets/raw", Some(2)).unwrap(), want.1);
        let mut n = 0;
        let before = probes(&mut s, &mut n);
        s.tick().unwrap();
        let after = probes(&mut s, &mut n);
        assert_eq!(appended(before, after), [0; 4], "tick appends nothing");
        if gate {
            let r = record(
                &mut s,
                2,
                ("ns/etl", 2),
                ("ns/datasets/raw", 2),
                RelationKind::Produces,
            )
            .unwrap();
            assert!(!r.changed && !r.reverse_repaired);
        }
    }
}

/// D6: `Produces`/`Consumes` never enter the PR 14 dependency closure, `rdeps` or
/// locks — every one of those answers is identical before and after lineage
/// writes, and a re-recorded lock deduplicates with no edge appended.
#[test]
fn lineage_writes_leave_closure_rdeps_and_locks_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    seed(&mut s);
    playbook(&mut s, "ns/lib", "1");
    s.assert_relation(Relation::new(
        EntityRef::pinned("playbook", "ns/etl", 2),
        EntityRef::latest("playbook", "ns/lib"),
        RelationKind::DependsOn(DependencySpec {
            constraint: Constraint::Any,
            role: DepRole::ChildPlaybook,
            optional: false,
            templated: false,
            via: "step".into(),
        }),
        Provenance::Declared,
    ))
    .unwrap();
    let root = CatalogRef::new(
        CatalogPath::parse("ns/etl").unwrap(),
        VersionSelector::Latest,
    );
    let snapshot = |s: &CatalogStore| {
        (
            s.closure("ns/etl", 2, GraphMode::Declared, None).unwrap(),
            s.rdeps("ns/lib", Some(1), None).unwrap(),
            s.rdeps("ns/datasets/raw", None, None).unwrap(),
            s.rdeps("ns/etl", Some(2), None).unwrap(),
            s.closure("ns/report", 1, GraphMode::Declared, None)
                .unwrap(),
        )
    };
    let lock = s
        .record_lock(&root, 9, ACTOR, ResolveLimits::default())
        .unwrap();
    let before = snapshot(&s);
    assert_eq!(before.2.count, 1, "a pointer has no dependents");
    for x in 1..=3 {
        record(
            &mut s,
            x,
            ("ns/etl", 2),
            ("ns/datasets/raw", 1),
            RelationKind::Produces,
        )
        .unwrap();
        record(
            &mut s,
            x,
            ("ns/report", 1),
            ("ns/datasets/raw", 1),
            RelationKind::Consumes,
        )
        .unwrap();
        record(
            &mut s,
            x,
            ("ns/etl", 2),
            ("ns/models/clf", 1),
            RelationKind::Consumes,
        )
        .unwrap();
    }
    assert_eq!(snapshot(&s), before);
    let again = s
        .record_lock(&root, 9, ACTOR, ResolveLimits::default())
        .unwrap();
    assert!(again.deduplicated);
    assert_eq!(again.digest, lock.digest);
    assert_eq!((again.edges_appended, again.reverse_repaired), (0, 0));
    assert_eq!(again.entries, lock.entries);
    let locked = s
        .closure(
            "ns/etl",
            2,
            GraphMode::Locked {
                lock_digest: lock.digest.clone(),
            },
            None,
        )
        .unwrap();
    assert_eq!(locked.count, 2);
}
