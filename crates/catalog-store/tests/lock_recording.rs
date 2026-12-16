//! **Lock recording** (design/unified-catalog.md §2.6, §3.2 `catalog.lock.recorded`,
//! §3.4; roadmap PR 14): `record_lock` — lock path, revision allocation, digest
//! dedup on replay onto the live lock revision (a new revision after a yank or
//! archive, PR 12 semantics), `Resolved` edges, cycle / required-missing refusal with nothing
//! appended, `unresolvable`, the gate, root refusals, locked-mode closure, reopen
//! durability, `tick()` non-interference and the v1.0.1 fixture.
//!
//! The crash after the lock entity (before its edges) and the replay self-heal of a
//! missing reverse row are simulated in `src/store/graph.rs`'s unit tests (they need
//! the private append points).

use catalog_model::lifecycle::{MEDIA_TYPE_LOCK, MEDIA_TYPE_PLAYBOOK};
use catalog_model::{
    Attribute, AttributeValue, CatalogError, CatalogPath, CatalogRef, Constraint, DepRole,
    DependencySpec, Digest, EntityRef, GraphMode, GraphNodeId, GraphUnresolvedReason, Lifecycle,
    Lock, LockRecorded, Provenance, PublishRequest, Relation, RelationKind, ResolveLimits,
    ResourceType, UnresolvedReason, VersionSelector,
};
use catalog_store::{CatalogStore, StoreConfig};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const ACTOR: &str = "token:publish";

fn open(root: &Path, v2: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2)).expect("open")
}

fn publish(s: &mut CatalogStore, path: &str, tag: &str) -> u32 {
    let content = format!("path: {path}\ncontent: {tag}\n");
    s.publish(
        PublishRequest::new("playbook", path, content, MEDIA_TYPE_PLAYBOOK, ACTOR)
            .expect("digestable"),
    )
    .expect("publish")
    .revision
}

fn spec(constraint: Constraint, via: &str) -> DependencySpec {
    DependencySpec {
        constraint,
        role: DepRole::ChildPlaybook,
        optional: false,
        templated: false,
        via: via.into(),
    }
}

fn depends_on(s: &mut CatalogStore, from: &str, rev: u32, to: &str, spec: DependencySpec) {
    s.assert_relation(Relation::new(
        EntityRef::pinned("playbook", from, rev),
        EntityRef::latest("playbook", to),
        RelationKind::DependsOn(spec),
        Provenance::Declared,
    ))
    .expect("declare depends_on");
}

fn latest(path: &str) -> CatalogRef {
    CatalogRef::new(CatalogPath::parse(path).unwrap(), VersionSelector::Latest)
}

fn record(s: &mut CatalogStore, path: &str, at: i64) -> catalog_model::CatalogResult<LockRecorded> {
    s.record_lock(&latest(path), at, ACTOR, ResolveLimits::default())
}

/// One probe write per dataset; returns each probe's first sequence.
#[derive(Debug, Clone, Copy)]
struct Seqs([u64; 4]);

fn probes(s: &mut CatalogStore, n: &mut u32) -> Seqs {
    *n += 1;
    let p = format!("probe/{n}");
    let e = catalog_model::Entity {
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

/// What advanced between two probes beyond the probe itself (2 per dataset).
fn appended(before: Seqs, after: Seqs) -> [u64; 4] {
    std::array::from_fn(|i| after.0[i] - before.0[i] - 2)
}

/// `ns/app` → `ns/lib` (any) and `ns/util` (revision 1); `ns/lib` → `ns/util`
/// (any): a diamond whose two constraints select `ns/util@1`.
fn seed_diamond(s: &mut CatalogStore) {
    publish(s, "ns/app", "1");
    publish(s, "ns/lib", "1");
    publish(s, "ns/util", "1");
    depends_on(
        s,
        "ns/app",
        1,
        "ns/lib",
        spec(Constraint::Any, "step \"lib\""),
    );
    depends_on(
        s,
        "ns/app",
        1,
        "ns/util",
        spec(Constraint::Revision(1), "step \"u\""),
    );
    depends_on(
        s,
        "ns/lib",
        1,
        "ns/util",
        spec(Constraint::Any, "step \"lu\""),
    );
}

/// The `Resolved` edges currently in the v1 forward view of `path`.
fn resolved_from(s: &CatalogStore, path: &str) -> Vec<Relation> {
    s.relations_from(path)
        .unwrap()
        .into_iter()
        .filter(|r| matches!(r.discovered_by, Provenance::Resolved { .. }))
        .collect()
}

#[test]
fn record_lock_writes_the_lock_entity_and_resolved_edges_and_dedups_on_replay() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    seed_diamond(&mut s);
    let mut n = 0;

    let before = probes(&mut s, &mut n);
    let rec = record(&mut s, "ns/app", 1_000).expect("record");
    let after = probes(&mut s, &mut n);
    assert_eq!(rec.lock_path, "ns/locks/app");
    assert_eq!(rec.revision, 1);
    assert!(!rec.deduplicated);
    assert_eq!(rec.entries, 4, "util (two constraints), lib, app");
    assert_eq!(rec.edges, 3, "util←lib, util←app, lib←app");
    assert_eq!(rec.edges_appended, 3);
    assert_eq!(rec.reverse_repaired, 0);
    assert!(rec.unresolvable.is_empty());
    assert_eq!(rec.root.path.as_str(), "ns/app");
    // c1: forward + type + digest rows (no semver); c2: 3 forward + 3 reverse; no
    // c3 (no sys.lock.* attributes), no c4.
    assert_eq!(appended(before, after), [3, 6, 0, 0]);
    assert!(
        s.attributes("ns/locks/app").unwrap().is_empty(),
        "no sys.lock.*"
    );

    // The lock entity.
    let views = s.revisions("ns/locks/app").unwrap();
    assert_eq!(views.len(), 1);
    let v = &views[0];
    assert_eq!(v.entity.resource_type, "lock");
    assert_eq!(v.lifecycle, Lifecycle::Published);
    let meta = v.entity.meta.as_ref().unwrap();
    assert_eq!(meta.media_type, MEDIA_TYPE_LOCK);
    assert_eq!(meta.canonical_digest, rec.digest);
    assert_eq!(v.entity.content_sha256, rec.digest.hex());
    let lock = Lock::from_canonical_json(v.entity.content.as_deref().unwrap()).unwrap();
    assert_eq!(lock.digest().unwrap(), rec.digest);
    assert_eq!(lock.resolved_at, 1_000);
    assert_eq!(
        s.paths_with_digest(&rec.digest).unwrap(),
        vec![("ns/locks/app".to_string(), 1)]
    );
    assert_eq!(s.resources_of_type("lock").unwrap(), vec!["ns/locks/app"]);

    // The Resolved edges: shape (original spec, at, lock digest), next to the
    // declared ones (pinned target vs unpinned: both coexist).
    let app = resolved_from(&s, "ns/app");
    assert_eq!(app.len(), 2);
    for r in &app {
        assert_eq!(
            r.discovered_by,
            Provenance::Resolved {
                at: 1_000,
                lock: rec.digest.clone()
            }
        );
        assert_eq!(r.from_entity, EntityRef::pinned("playbook", "ns/app", 1));
        assert_eq!(r.to_entity.version, Some(1));
    }
    let to_util = app.iter().find(|r| r.to_entity.path == "ns/util").unwrap();
    assert_eq!(
        to_util.kind,
        RelationKind::DependsOn(spec(Constraint::Revision(1), "step \"u\""))
    );
    assert_eq!(
        s.relations_from("ns/app").unwrap().len(),
        4,
        "2 declared + 2 resolved"
    );
    assert_eq!(resolved_from(&s, "ns/lib").len(), 1);
    assert!(s
        .relations_to("ns/util")
        .unwrap()
        .contains(&("ns/app".to_string(), "depends_on".to_string())));

    // Replay with the same resolved_at: dedup, nothing appended anywhere.
    let before = probes(&mut s, &mut n);
    let again = record(&mut s, "ns/app", 1_000).expect("replay");
    assert_eq!(appended(before, probes(&mut s, &mut n)), [0, 0, 0, 0]);
    assert!(again.deduplicated);
    assert_eq!(again.revision, 1);
    assert_eq!(again.op_seq, rec.op_seq);
    assert_eq!(again.digest, rec.digest);
    assert_eq!((again.edges_appended, again.reverse_repaired), (0, 0));

    // A new resolved_at: new content, new revision, new Resolved edges (which
    // supersede the old ones per (revision, target) in the per-revision fold).
    let later = record(&mut s, "ns/app", 2_000).expect("re-lock");
    assert_eq!(later.revision, 2);
    assert!(!later.deduplicated);
    assert_ne!(later.digest, rec.digest);
    assert_eq!(later.edges_appended, 3);
    assert!(resolved_from(&s, "ns/app").iter().all(|r| r.discovered_by
        == Provenance::Resolved {
            at: 2_000,
            lock: later.digest.clone()
        }));

    // tick() repairs nothing (the lock's publish rows are complete) and appends no
    // edge.
    let before = probes(&mut s, &mut n);
    let t = s.tick().unwrap();
    assert_eq!((t.repaired, t.repair_pending), (0, 0));
    assert_eq!(appended(before, probes(&mut s, &mut n)), [0, 0, 0, 0]);
}

#[test]
fn locked_mode_closure_equals_the_lock_document() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    seed_diamond(&mut s);
    let rec = record(&mut s, "ns/app", 5).unwrap();
    let lock = Lock::from_canonical_json(
        s.revision("ns/locks/app", rec.revision)
            .unwrap()
            .unwrap()
            .entity
            .content
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    // Declared edges change after locking; the locked closure does not.
    publish(&mut s, "ns/lib", "2");
    let c = s
        .closure(
            "ns/app",
            1,
            GraphMode::Locked {
                lock_digest: rec.digest.clone(),
            },
            None,
        )
        .unwrap();
    let want_nodes: BTreeSet<GraphNodeId> = lock
        .entries
        .iter()
        .map(|e| GraphNodeId::new(e.pin.path.as_str(), Some(e.pin.revision.get())))
        .collect();
    let got_nodes: BTreeSet<GraphNodeId> = c.nodes.iter().map(|n| n.id()).collect();
    assert_eq!(got_nodes, want_nodes);
    let want_edges: BTreeSet<(String, String, String)> = lock
        .entries
        .iter()
        .flat_map(|e| {
            e.required_by.iter().map(|r| {
                (
                    r.to_string(),
                    e.pin.path.to_string(),
                    serde_json::to_string(&e.constraint).unwrap(),
                )
            })
        })
        .collect();
    let got_edges: BTreeSet<(String, String, String)> = c
        .edges
        .iter()
        .map(|e| {
            (
                e.from.path.clone(),
                e.to.path.clone(),
                serde_json::to_string(e.constraint.as_ref().unwrap()).unwrap(),
            )
        })
        .collect();
    assert_eq!(got_edges, want_edges);
    assert!(c.edges.iter().all(|e| e.provenance
        == Provenance::Resolved {
            at: 5,
            lock: rec.digest.clone()
        }));
    assert!(c.complete);
    // The declared closure moved on (lib is now @2).
    let d = s.closure("ns/app", 1, GraphMode::Declared, None).unwrap();
    assert!(d
        .nodes
        .iter()
        .any(|n| n.id() == GraphNodeId::new("ns/lib", Some(2))));

    // Unknown digest, and a digest for another root revision: not found.
    for (digest, rev) in [(Digest::sha256(b"nope"), 1), (rec.digest.clone(), 2)] {
        let e = s
            .closure(
                "ns/app",
                rev,
                GraphMode::Locked {
                    lock_digest: digest,
                },
                None,
            )
            .unwrap_err();
        assert!(matches!(e, CatalogError::NotFound(_)), "{e:?}");
    }
}

/// Nothing appended to c1–c4 by a refusal.
fn assert_refused_appending_nothing(
    s: &mut CatalogStore,
    n: &mut u32,
    f: impl FnOnce(&mut CatalogStore) -> CatalogError,
) -> CatalogError {
    let before = probes(s, n);
    let e = f(s);
    assert_eq!(appended(before, probes(s, n)), [0, 0, 0, 0], "{e}");
    e
}

#[test]
fn a_dependency_cycle_or_a_missing_required_dependency_refuses_the_lock_appending_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    publish(&mut s, "ns/a", "1");
    publish(&mut s, "ns/b", "1");
    publish(&mut s, "ns/c", "1");
    depends_on(&mut s, "ns/c", 1, "ns/a", spec(Constraint::Any, "c"));
    depends_on(&mut s, "ns/a", 1, "ns/b", spec(Constraint::Any, "a"));
    depends_on(&mut s, "ns/b", 1, "ns/a", spec(Constraint::Any, "b"));
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| record(s, "ns/c", 1).unwrap_err());
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e:?}");
    assert_eq!(
        e.to_string(),
        "invalid state: lock refused: DependsOn cycle: ns/a -> ns/b -> ns/a"
    );
    assert!(s.revisions("ns/locks/c").unwrap().is_empty());

    publish(&mut s, "ns/d", "1");
    depends_on(
        &mut s,
        "ns/d",
        1,
        "ns/missing",
        spec(Constraint::Any, "step \"m\""),
    );
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| record(s, "ns/d", 1).unwrap_err());
    let msg = e.to_string();
    assert!(
        msg.starts_with("invalid state: lock refused: required dependency 'ns/missing'"),
        "{msg}"
    );
    assert!(msg.contains("step \"m\""), "{msg}");

    // A required declaration whose target is not a path at all.
    publish(&mut s, "ns/e", "1");
    depends_on(&mut s, "ns/e", 1, "single", spec(Constraint::Any, "bad"));
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| record(s, "ns/e", 1).unwrap_err());
    assert!(
        e.to_string().starts_with("invalid state: lock refused:"),
        "{e}"
    );

    // Too deep for the caller's limits.
    let limits = ResolveLimits {
        max_nodes: 4096,
        max_depth: 0,
    };
    publish(&mut s, "ns/f", "1");
    depends_on(&mut s, "ns/f", 1, "ns/a2", spec(Constraint::Any, "x"));
    publish(&mut s, "ns/a2", "1");
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
        s.record_lock(&latest("ns/f"), 1, ACTOR, limits)
            .unwrap_err()
    });
    assert!(
        e.to_string().starts_with("invalid state: lock refused:"),
        "{e}"
    );
}

#[test]
fn templated_optional_missing_and_remote_peer_dependencies_are_listed_in_unresolvable() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    publish(&mut s, "ns/root", "1");
    publish(&mut s, "ns/child", "1");
    let mut templated = spec(Constraint::Any, "workflow step \"s\", tool \"t1\"");
    templated.templated = true;
    depends_on(
        &mut s,
        "ns/root",
        1,
        "{{ ctx.selected_playbook }}",
        templated,
    );
    let mut optional = spec(Constraint::Revision(3), "step \"opt\"");
    optional.optional = true;
    depends_on(&mut s, "ns/root", 1, "ns/nope", optional.clone());
    depends_on(&mut s, "ns/root", 1, "not a path", optional);
    depends_on(
        &mut s,
        "ns/root",
        1,
        "noetl://peer/ns/remote",
        spec(Constraint::Any, "step \"peer\""),
    );
    depends_on(
        &mut s,
        "ns/root",
        1,
        "ns/child",
        spec(Constraint::Any, "step \"c\""),
    );
    let rec = record(&mut s, "ns/root", 7).expect("recorded despite unresolvable deps");
    let got: Vec<(String, String, UnresolvedReason)> = rec
        .unresolvable
        .iter()
        .map(|u| (u.constraint.clone(), u.location.clone(), u.reason))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "not a path".to_string(),
                "step \"opt\"".to_string(),
                UnresolvedReason::OptionalMissing
            ),
            (
                "ns/nope@3".to_string(),
                "step \"opt\"".to_string(),
                UnresolvedReason::OptionalMissing
            ),
            (
                "noetl://peer/ns/remote".to_string(),
                "step \"peer\"".to_string(),
                UnresolvedReason::RemotePeer
            ),
            (
                "{{ ctx.selected_playbook }}".to_string(),
                "workflow step \"s\", tool \"t1\"".to_string(),
                UnresolvedReason::Templated
            ),
        ]
    );
    assert!(rec
        .unresolvable
        .iter()
        .all(|u| u.required_by.path.as_str() == "ns/root"));
    assert_eq!(rec.entries, 2);
    assert_eq!(rec.edges, 1);
    let lock = Lock::from_canonical_json(
        s.revision(&rec.lock_path, 1)
            .unwrap()
            .unwrap()
            .entity
            .content
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    assert!(!lock.is_complete());
    assert_eq!(lock.unresolvable, rec.unresolvable);
}

#[test]
fn root_refusals_and_input_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    publish(&mut s, "system/tools/http", "1");
    publish(&mut s, "ns/app", "1");
    record(&mut s, "ns/app", 1).unwrap();
    let ident = |e: &CatalogError| matches!(e, CatalogError::InvalidIdentifier(_));

    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
        record(s, "system/tools/http", 1).unwrap_err()
    });
    assert!(
        ident(&e) && e.to_string().contains("`system` namespace"),
        "{e}"
    );
    // A lock-typed root, by path and by the reference's type.
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
        record(s, "ns/locks/app", 1).unwrap_err()
    });
    assert!(ident(&e) && e.to_string().contains("is a lock"), "{e}");
    let mut typed = latest("ns/app");
    typed.resource_type = Some("lock".into());
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
        s.record_lock(&typed, 1, ACTOR, ResolveLimits::default())
            .unwrap_err()
    });
    assert!(ident(&e), "{e}");
    // A bare digest naming the lock entity itself.
    let lock_digest = s
        .revision("ns/locks/app", 1)
        .unwrap()
        .unwrap()
        .canonical_digest
        .unwrap();
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
        s.record_lock(
            &CatalogRef::bare_digest(lock_digest),
            1,
            ACTOR,
            ResolveLimits::default(),
        )
        .unwrap_err()
    });
    assert!(ident(&e) && e.to_string().contains("is a lock"), "{e}");
    // Unknown root, and a root with no selectable revision.
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
        record(s, "ns/unknown", 1).unwrap_err()
    });
    assert!(matches!(e, CatalogError::NotFound(_)), "{e:?}");
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
        s.record_lock(
            &CatalogRef::new(
                CatalogPath::parse("ns/app").unwrap(),
                VersionSelector::Revision(catalog_model::Revision(9)),
            ),
            1,
            ACTOR,
            ResolveLimits::default(),
        )
        .unwrap_err()
    });
    assert!(matches!(e, CatalogError::NotFound(_)), "{e:?}");
    // An invalid reference (no path, not a digest).
    let bad = CatalogRef {
        resource_type: None,
        path: None,
        selector: VersionSelector::Latest,
        expect: None,
    };
    let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
        s.record_lock(&bad, 1, ACTOR, ResolveLimits::default())
            .unwrap_err()
    });
    assert!(ident(&e), "{e}");
    // Inputs.
    for (actor, at) in [("", 1), ("  ", 1), ("x\u{7}", 1), (ACTOR, -1)] {
        let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
            s.record_lock(&latest("ns/app"), at, actor, ResolveLimits::default())
                .unwrap_err()
        });
        assert!(ident(&e), "{actor:?} {at}: {e}");
    }
    // A bare digest root of a playbook works and locks at its own path.
    let d = s
        .revision("ns/app", 1)
        .unwrap()
        .unwrap()
        .canonical_digest
        .unwrap();
    let rec = s
        .record_lock(
            &CatalogRef::bare_digest(d),
            1,
            ACTOR,
            ResolveLimits::default(),
        )
        .unwrap();
    assert_eq!(rec.lock_path, "ns/locks/app");
    assert_eq!(rec.root.path.as_str(), "ns/app");
    // The root entry records the root reference (a digest here), so the content
    // differs from the `@latest` lock: a new revision.
    assert!(!rec.deduplicated);
    assert_eq!(rec.revision, 2);
}

#[test]
fn with_the_gate_off_record_lock_refuses_first_and_appends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = open(dir.path(), true);
        publish(&mut s, "ns/app", "1");
    }
    let mut s = open(dir.path(), false);
    let mut n = 0;
    // Even with every other input wrong (system root, empty actor, negative time).
    for (root, actor, at) in [("ns/app", ACTOR, 1), ("system/x", "", -5)] {
        let e = assert_refused_appending_nothing(&mut s, &mut n, |s| {
            s.record_lock(&latest(root), at, actor, ResolveLimits::default())
                .unwrap_err()
        });
        assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
        assert!(
            e.to_string()
                .starts_with("invalid identifier: v2 write refused: a lock record"),
            "{e}"
        );
    }
    assert!(s.revisions("ns/locks/app").unwrap().is_empty());
    // Queries still work.
    assert_eq!(
        s.closure("ns/app", 1, GraphMode::Declared, None)
            .unwrap()
            .count,
        1
    );
}

#[test]
fn a_recorded_lock_and_the_queries_survive_a_reopen_with_the_gate_on_and_off() {
    let dir = tempfile::tempdir().unwrap();
    let (rec, declared, locked, rdeps, views) = {
        let mut s = open(dir.path(), true);
        seed_diamond(&mut s);
        let rec = record(&mut s, "ns/app", 42).unwrap();
        let mode = GraphMode::Locked {
            lock_digest: rec.digest.clone(),
        };
        (
            rec.clone(),
            s.closure("ns/app", 1, GraphMode::Declared, None).unwrap(),
            s.closure("ns/app", 1, mode, None).unwrap(),
            s.rdeps("ns/util", Some(1), None).unwrap(),
            s.revisions("ns/locks/app").unwrap(),
        )
    };
    for gate in [true, false] {
        let mut s = open(dir.path(), gate);
        let mode = GraphMode::Locked {
            lock_digest: rec.digest.clone(),
        };
        assert_eq!(
            s.closure("ns/app", 1, GraphMode::Declared, None).unwrap(),
            declared
        );
        assert_eq!(s.closure("ns/app", 1, mode, None).unwrap(), locked);
        assert_eq!(s.rdeps("ns/util", Some(1), None).unwrap(), rdeps);
        assert_eq!(s.revisions("ns/locks/app").unwrap(), views);
        if gate {
            let again = record(&mut s, "ns/app", 42).unwrap();
            assert!(again.deduplicated);
            assert_eq!((again.edges_appended, again.reverse_repaired), (0, 0));
        }
    }
    assert_eq!(rdeps.count, 3, "util@1, lib@1, app@1");
}

// ---------------------------------------------------------------------------
// The frozen v1.0.1 fixture
// ---------------------------------------------------------------------------

fn copy_dir(from: &Path, to: &Path) -> usize {
    std::fs::create_dir_all(to).expect("mkdir");
    let mut n = 0;
    for e in std::fs::read_dir(from).expect("read_dir") {
        let e = e.expect("entry");
        let dst = to.join(e.file_name());
        if e.file_type().expect("file_type").is_dir() {
            n += copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), &dst).expect("copy");
            n += 1;
        }
    }
    n
}

/// A **copy** of the checked-in v1.0.1 store (never mutated): declare dependencies
/// between fixture paths, record a lock, reopen; every v1 fold of a fixture path
/// other than the declaring one is unchanged, and the lock reads back.
#[test]
fn a_lock_recorded_over_a_copy_of_the_v1_0_1_fixture_leaves_its_v1_folds_alone() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1_0_1_store");
    let dir = tempfile::tempdir().unwrap();
    let root: PathBuf = dir.path().join("store");
    assert!(copy_dir(&fixture, &root) >= 8);
    let want: Value =
        serde_json::from_str(include_str!("fixtures/v1_0_1_expected_fold.json")).unwrap();
    let paths: Vec<String> = want["paths"].as_object().unwrap().keys().cloned().collect();
    let check = |s: &CatalogStore, skip: &str| {
        for p in &paths {
            let w = &want["paths"][p];
            assert_eq!(
                json!(s.versions(p).unwrap()),
                w["versions"],
                "versions({p})"
            );
            assert_eq!(json!(s.latest(p).unwrap()), w["latest"], "latest({p})");
            if p != skip {
                assert_eq!(
                    json!(s.relations_from(p).unwrap()),
                    w["relations_from"],
                    "relations_from({p})"
                );
            }
        }
    };
    let rec = {
        let mut s = open(&root, true);
        check(&s, "");
        // fixtures/sourced@1 (a v1 revision with a body) depends on
        // fixtures/parent@2; fixtures/parent@2 also invokes children without
        // bodies (unpinnable, so the declared closure lists them as leaves).
        depends_on(
            &mut s,
            "fixtures/sourced",
            1,
            "fixtures/parent",
            spec(Constraint::Revision(2), "fixture"),
        );
        let rec = record(&mut s, "fixtures/sourced", 1_700_000_000_000_000).unwrap();
        assert_eq!(rec.lock_path, "fixtures/locks/sourced");
        assert_eq!(rec.entries, 2);
        assert_eq!(rec.edges_appended, 1);
        let c = s
            .closure("fixtures/parent", 2, GraphMode::Declared, None)
            .unwrap();
        assert!(!c.unresolved.is_empty(), "{c:?}");
        check(&s, "fixtures/sourced");
        rec
    };
    for gate in [false, true] {
        let s = open(&root, gate);
        check(&s, "fixtures/sourced");
        let locked = s
            .closure(
                "fixtures/sourced",
                1,
                GraphMode::Locked {
                    lock_digest: rec.digest.clone(),
                },
                None,
            )
            .unwrap();
        assert_eq!(locked.count, 2);
        let r = s.rdeps("fixtures/parent", Some(2), None).unwrap();
        assert!(r
            .nodes
            .iter()
            .any(|n| n.id() == GraphNodeId::new("fixtures/sourced", Some(1))));
    }
}

// ---------------------------------------------------------------------------
// Pinned declarations: the lock, the declared closure and rdeps agree (round 3)
// ---------------------------------------------------------------------------

/// A declared `depends_on` whose target is **pinned** by `to_entity.version`.
fn depends_on_pinned(
    s: &mut CatalogStore,
    from: &str,
    rev: u32,
    to: &str,
    to_rev: u32,
    spec: DependencySpec,
) {
    s.assert_relation(Relation::new(
        EntityRef::pinned("playbook", from, rev),
        EntityRef::pinned("playbook", to, to_rev),
        RelationKind::DependsOn(spec),
        Provenance::Declared,
    ))
    .expect("declare a pinned depends_on");
}

type EdgeId = (GraphNodeId, GraphNodeId, String);

fn closure_graph(
    c: &catalog_model::DependencyClosure,
) -> (BTreeSet<GraphNodeId>, BTreeSet<EdgeId>) {
    (
        c.nodes.iter().map(|n| n.id()).collect(),
        c.edges
            .iter()
            .map(|e| {
                (
                    e.from.clone(),
                    e.to.clone(),
                    serde_json::to_string(e.constraint.as_ref().unwrap()).unwrap(),
                )
            })
            .collect(),
    )
}

fn rdeps_nodes(s: &CatalogStore, path: &str, rev: u32) -> BTreeSet<GraphNodeId> {
    s.rdeps(path, Some(rev), None)
        .unwrap()
        .nodes
        .iter()
        .map(|n| n.id())
        .collect()
}

fn node(path: &str, rev: u32) -> GraphNodeId {
    GraphNodeId::new(path, Some(rev))
}

/// The locked and the declared closure of `path@rev`, which must be equal.
fn locked_equals_declared(s: &CatalogStore, path: &str, rev: u32, rec: &LockRecorded) {
    let locked = s
        .closure(
            path,
            rev,
            GraphMode::Locked {
                lock_digest: rec.digest.clone(),
            },
            None,
        )
        .unwrap();
    let declared = s.closure(path, rev, GraphMode::Declared, None).unwrap();
    assert_eq!(closure_graph(&locked), closure_graph(&declared));
}

/// P2 (round 3): `ns/pin@1` declares `DependsOn { constraint: Any }` **pinned** to
/// `ns/t@1` while `ns/t@2` exists. The lock pins `ns/t@1` (the effective
/// `{"revision":1}` constraint, as the declared closure and `rdeps` select it),
/// not latest; the `Resolved` edge still carries the original `Any` spec (D1).
#[test]
fn a_pinned_declaration_is_locked_at_its_pin_like_the_declared_closure_and_rdeps() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    publish(&mut s, "ns/t", "1");
    publish(&mut s, "ns/t", "2");
    publish(&mut s, "ns/pin", "1");
    let original = spec(Constraint::Any, "step \"t\"");
    depends_on_pinned(&mut s, "ns/pin", 1, "ns/t", 1, original.clone());

    let rec = record(&mut s, "ns/pin", 7).unwrap();
    let lock = Lock::from_canonical_json(
        s.revision(&rec.lock_path, rec.revision)
            .unwrap()
            .unwrap()
            .entity
            .content
            .as_deref()
            .unwrap(),
    )
    .unwrap();
    let t = lock
        .entries
        .iter()
        .find(|e| e.pin.path.as_str() == "ns/t")
        .expect("ns/t is locked");
    assert_eq!(t.pin.revision.get(), 1, "pinned at t@1, not latest t@2");
    assert_eq!(
        t.constraint,
        Constraint::Revision(1),
        "the effective constraint"
    );
    assert_eq!(lock.entries.len(), 2);

    // The Resolved edge pin@1 -> t@1 carries the ORIGINAL spec.
    let edges = resolved_from(&s, "ns/pin");
    assert_eq!(edges.len(), 1, "{edges:?}");
    assert_eq!(edges[0].from_entity.version, Some(1));
    assert_eq!(edges[0].to_entity.path, "ns/t");
    assert_eq!(edges[0].to_entity.version, Some(1));
    assert_eq!(edges[0].kind, RelationKind::DependsOn(original));

    // locked closure == declared closure; rdeps agrees.
    locked_equals_declared(&s, "ns/pin", 1, &rec);
    let declared = s.closure("ns/pin", 1, GraphMode::Declared, None).unwrap();
    assert_eq!(
        closure_graph(&declared).0,
        BTreeSet::from([node("ns/pin", 1), node("ns/t", 1)])
    );
    assert_eq!(
        rdeps_nodes(&s, "ns/t", 1),
        BTreeSet::from([node("ns/t", 1), node("ns/pin", 1)])
    );
    assert_eq!(
        rdeps_nodes(&s, "ns/t", 2),
        BTreeSet::from([node("ns/t", 2)])
    );
}

/// P2 (round 3): one revision re-pinned from `ns/t@1` to `ns/t@2`.
///
/// * Both pins live (the D3 fold keys by `to_version`, so the second assert does
///   not replace the first): the declarations stay distinct (they no longer
///   collapse before resolution), the declared closure shows both, and the lock
///   is **refused** (one pin per path: a version conflict), appending nothing.
/// * The old pin retracted: the lock pins `ns/t@2`, and the locked closure, the
///   declared closure and `rdeps` agree.
#[test]
fn a_revision_re_pinned_from_one_revision_to_another_is_consistent_or_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    publish(&mut s, "ns/t", "1");
    publish(&mut s, "ns/t", "2");
    publish(&mut s, "ns/pin", "1");
    let original = spec(Constraint::Any, "step \"t\"");
    depends_on_pinned(&mut s, "ns/pin", 1, "ns/t", 1, original.clone());
    depends_on_pinned(&mut s, "ns/pin", 1, "ns/t", 2, original.clone());

    let declared = s.closure("ns/pin", 1, GraphMode::Declared, None).unwrap();
    assert_eq!(
        closure_graph(&declared).0,
        BTreeSet::from([node("ns/pin", 1), node("ns/t", 1), node("ns/t", 2)])
    );
    let err = record(&mut s, "ns/pin", 7).unwrap_err();
    assert!(
        matches!(&err, CatalogError::InvalidState(m) if m.contains("lock refused")),
        "{err:?}"
    );
    assert!(resolved_from(&s, "ns/pin").is_empty());
    assert!(s.revisions("ns/locks/pin").unwrap().is_empty());

    // Retract the old pin: only t@2 is declared now.
    s.retract_relation(
        "ns/pin",
        EntityRef::pinned("playbook", "ns/t", 1),
        "depends_on",
    )
    .unwrap();
    let rec = record(&mut s, "ns/pin", 8).unwrap();
    let edges = resolved_from(&s, "ns/pin");
    assert_eq!(edges.len(), 1, "{edges:?}");
    assert_eq!(edges[0].to_entity.version, Some(2));
    assert_eq!(edges[0].kind, RelationKind::DependsOn(original));
    locked_equals_declared(&s, "ns/pin", 1, &rec);
    assert_eq!(
        closure_graph(&s.closure("ns/pin", 1, GraphMode::Declared, None).unwrap()).0,
        BTreeSet::from([node("ns/pin", 1), node("ns/t", 2)])
    );
    assert_eq!(
        rdeps_nodes(&s, "ns/t", 2),
        BTreeSet::from([node("ns/t", 2), node("ns/pin", 1)])
    );
    assert_eq!(
        rdeps_nodes(&s, "ns/t", 1),
        BTreeSet::from([node("ns/t", 1)])
    );
}

/// P3 (round 3): locked mode picks the lock revision by its recorded canonical
/// digest before parsing. Two locks of one root at one lock path (a re-lock with
/// another `resolved_at`) each answer with their own document; the digest of a
/// non-lock revision is `not found:`.
#[test]
fn locked_mode_selects_the_lock_revision_by_its_recorded_digest() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    seed_diamond(&mut s);
    let a = record(&mut s, "ns/app", 5).unwrap();
    let b = record(&mut s, "ns/app", 6).unwrap();
    assert_eq!(a.lock_path, b.lock_path);
    assert_ne!(a.revision, b.revision);
    assert_ne!(a.digest, b.digest);
    for (rec, at) in [(&a, 5), (&b, 6)] {
        let c = s
            .closure(
                "ns/app",
                1,
                GraphMode::Locked {
                    lock_digest: rec.digest.clone(),
                },
                None,
            )
            .unwrap();
        assert!(!c.edges.is_empty());
        assert!(c.edges.iter().all(|e| e.provenance
            == Provenance::Resolved {
                at,
                lock: rec.digest.clone()
            }));
    }
    // The digest of a non-lock revision elsewhere is not a lock.
    let other = s
        .revision("ns/app", 1)
        .unwrap()
        .unwrap()
        .canonical_digest
        .unwrap();
    let e = s
        .closure("ns/app", 1, GraphMode::Locked { lock_digest: other }, None)
        .unwrap_err();
    assert!(matches!(e, CatalogError::NotFound(_)), "{e:?}");
}

fn publish_typed(s: &mut CatalogStore, resource_type: &str, path: &str) -> u32 {
    // PR 15 (D3): the public `publish` refuses a pointer type
    // (`dataset`/`artifact`/`model`); those are written only through
    // `register_pointer` (a real pointer, under `<ns>/<segment>/<name>`).
    if catalog_model::lineage::is_pointer_resource_type(resource_type) {
        let locator = catalog_model::Locator::parse(&format!("s3://bucket/{path}")).unwrap();
        return s
            .register_pointer(
                resource_type,
                path,
                &catalog_model::DatasetPointer::new(locator),
                ACTOR,
            )
            .expect("register_pointer")
            .revision;
    }
    let content = format!("{{\"path\":\"{path}\"}}");
    s.publish(
        PublishRequest::new(resource_type, path, content, "application/json", ACTOR)
            .expect("digestable"),
    )
    .expect("publish")
    .revision
}

fn role_spec(role: DepRole, via: &str) -> DependencySpec {
    DependencySpec {
        role,
        ..spec(Constraint::Any, via)
    }
}

/// §2.6 role check (PR 14): a resolved declaration whose role does not accept the
/// selected pin's resource type refuses the lock with nothing appended; every
/// resolved declaration of the pin is checked, not only the one the edge carries;
/// a matching pair is accepted and its edge carries the declared role.
#[test]
fn a_dependency_role_that_does_not_accept_the_pins_resource_type_refuses_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    publish_typed(&mut s, "dataset", "ns/datasets/data");

    // child_playbook -> a dataset: refused, nothing appended to c1-c4.
    publish(&mut s, "ns/app", "1");
    depends_on(
        &mut s,
        "ns/app",
        1,
        "ns/datasets/data",
        role_spec(DepRole::ChildPlaybook, "step \"d\""),
    );
    let e =
        assert_refused_appending_nothing(&mut s, &mut n, |s| record(s, "ns/app", 1).unwrap_err());
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e:?}");
    assert_eq!(
        e.to_string(),
        "invalid state: lock refused: dependency role child_playbook does not accept \
         resource type dataset (ns/app@1 -> ns/datasets/data@1, step \"d\")"
    );
    assert!(s.revisions("ns/locks/app").unwrap().is_empty());
    assert!(resolved_from(&s, "ns/app").is_empty());

    // A valid declaration of the same pin does not excuse an invalid one: an
    // unpinned `{"revision":1}` declaration and a declaration pinned at @1 have
    // the same effective constraint, so both select the one entry ns/datasets/data@1.
    publish(&mut s, "ns/mixed", "1");
    depends_on(
        &mut s,
        "ns/mixed",
        1,
        "ns/datasets/data",
        DependencySpec {
            constraint: Constraint::Revision(1),
            ..role_spec(DepRole::Dataset, "step \"ok\"")
        },
    );
    depends_on_pinned(
        &mut s,
        "ns/mixed",
        1,
        "ns/datasets/data",
        1,
        role_spec(DepRole::Credential, "step \"bad\""),
    );
    let e =
        assert_refused_appending_nothing(&mut s, &mut n, |s| record(s, "ns/mixed", 1).unwrap_err());
    assert_eq!(
        e.to_string(),
        "invalid state: lock refused: dependency role credential does not accept \
         resource type dataset (ns/mixed@1 -> ns/datasets/data@1, step \"bad\")"
    );
    assert!(s.revisions("ns/locks/mixed").unwrap().is_empty());

    // dataset -> a dataset: accepted; the Resolved edge carries the declared role.
    publish(&mut s, "ns/ok", "1");
    depends_on(
        &mut s,
        "ns/ok",
        1,
        "ns/datasets/data",
        role_spec(DepRole::Dataset, "step \"d\""),
    );
    let rec = record(&mut s, "ns/ok", 1).expect("a matching role is accepted");
    assert_eq!(rec.entries, 2);
    assert_eq!(rec.edges_appended, 1);
    let edges = resolved_from(&s, "ns/ok");
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].to_entity.path, "ns/datasets/data");
    assert!(
        matches!(&edges[0].kind, RelationKind::DependsOn(sp) if sp.role == DepRole::Dataset),
        "{:?}",
        edges[0].kind
    );
    // The queries do not refuse a mismatch: the declared closure of the refused
    // root still lists its dataset target.
    let c = s
        .closure("ns/app", 1, GraphMode::Declared, None)
        .expect("the declared closure does not apply the role check");
    assert!(c
        .nodes
        .iter()
        .any(|n| n.id() == node("ns/datasets/data", 1)));
}

/// **Review round 5 (owner sign-off item, behaviour kept):** lock dedup follows PR
/// 12 publish semantics — the same lock content dedups onto the existing **live**
/// (not yanked, not archived) lock revision only. After the lock revision is
/// yanked (or archived), re-recording identical content (same closure, same
/// `resolved_at`) issues a fresh lock revision, and its `Resolved` edges, which
/// carry the same lock digest and `resolved_at`, dedup by exact identity: nothing
/// new is appended to c2.
#[test]
fn a_yanked_lock_is_re_recorded_as_a_new_revision_and_appends_no_edges() {
    for archive in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut s = open(dir.path(), true);
        seed_diamond(&mut s);
        let mut n = 0;
        let rec = record(&mut s, "ns/app", 1_000).expect("record");
        assert_eq!((rec.revision, rec.edges_appended), (1, 3));
        if archive {
            s.archive("ns/locks/app", rec.revision, 5).expect("archive");
        } else {
            s.transition_lifecycle(
                "ns/locks/app",
                rec.revision,
                Lifecycle::yanked("bad lock").unwrap(),
                None,
                ACTOR.into(),
                5,
            )
            .expect("yank");
        }

        let before = probes(&mut s, &mut n);
        let again = record(&mut s, "ns/app", 1_000).expect("re-record");
        let after = probes(&mut s, &mut n);
        assert!(!again.deduplicated, "archive={archive}");
        assert_eq!(
            again.revision, 2,
            "archive={archive}: a fresh lock revision"
        );
        assert_eq!(again.digest, rec.digest, "same content, same digest");
        assert_ne!(again.op_seq, rec.op_seq);
        assert_eq!(
            (again.edges, again.edges_appended, again.reverse_repaired),
            (3, 0, 0),
            "archive={archive}: the edges dedup by exact identity"
        );
        // c1: forward + type + digest rows; c2: nothing.
        assert_eq!(appended(before, after), [3, 0, 0, 0], "archive={archive}");
        assert_eq!(
            resolved_from(&s, "ns/app").len(),
            2,
            "archive={archive}: no duplicate Resolved edge"
        );

        // A further replay dedups onto the new live revision.
        let third = record(&mut s, "ns/app", 1_000).expect("replay");
        assert!(third.deduplicated);
        assert_eq!(
            (third.revision, third.edges_appended, third.reverse_repaired),
            (2, 0, 0)
        );
    }
}

/// The unresolved leaves of `path@rev` in one closure mode, as
/// `(target, reason)`, sorted.
fn unresolved_leaves(
    s: &CatalogStore,
    path: &str,
    rev: u32,
    mode: GraphMode,
) -> Vec<(String, GraphUnresolvedReason)> {
    let mut v: Vec<_> = s
        .closure(path, rev, mode, None)
        .unwrap()
        .unresolved
        .iter()
        .map(|u| (u.target.clone(), u.reason))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// P2 (round 6): a remote-peer declaration with a non-`Any` constraint is reported
/// with the peer URI verbatim (never `uri@constraint`), identically in the lock's
/// `unresolvable`, the locked closure and the declared closure.
#[test]
fn a_constrained_remote_peer_renders_the_same_verbatim_target_in_both_modes() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    publish(&mut s, "ns/root", "1");
    for (uri, c) in [
        ("noetl://peer/ns/tagged", Constraint::Tag("stable".into())),
        ("noetl://peer/ns/rev", Constraint::Revision(4)),
    ] {
        depends_on(&mut s, "ns/root", 1, uri, spec(c, "step \"peer\""));
    }
    let rec = record(&mut s, "ns/root", 7).expect("recorded");
    let mut in_lock: Vec<String> = rec
        .unresolvable
        .iter()
        .map(|u| u.constraint.clone())
        .collect();
    in_lock.sort();
    assert_eq!(in_lock, ["noetl://peer/ns/rev", "noetl://peer/ns/tagged"]);
    let declared = unresolved_leaves(&s, "ns/root", 1, GraphMode::Declared);
    let locked = unresolved_leaves(
        &s,
        "ns/root",
        1,
        GraphMode::Locked {
            lock_digest: rec.digest.clone(),
        },
    );
    let want = vec![
        (
            "noetl://peer/ns/rev".to_string(),
            GraphUnresolvedReason::RemotePeer,
        ),
        (
            "noetl://peer/ns/tagged".to_string(),
            GraphUnresolvedReason::RemotePeer,
        ),
    ];
    assert_eq!(declared, want);
    assert_eq!(locked, want);
}

/// P3 (round 6): a templated declaration with blank target text is a template:
/// a **required** one does not refuse the lock, and it is recorded (optional or
/// not) as `Templated` with the `<empty>` placeholder, in the lock and in both
/// closure modes.
#[test]
fn a_blank_templated_declaration_never_refuses_the_lock_and_is_listed_as_templated() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    publish(&mut s, "ns/root", "1");
    let mut required = spec(Constraint::Any, "step \"blank-required\"");
    required.templated = true;
    let mut optional = spec(Constraint::Any, "step \"blank-optional\"");
    optional.templated = true;
    optional.optional = true;
    depends_on(&mut s, "ns/root", 1, "   ", required);
    depends_on(&mut s, "ns/root", 1, " ", optional);
    let rec = record(&mut s, "ns/root", 7).expect("a blank template never refuses the lock");
    let got: Vec<(String, String, UnresolvedReason)> = rec
        .unresolvable
        .iter()
        .map(|u| (u.constraint.clone(), u.location.clone(), u.reason))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "<empty>".to_string(),
                "step \"blank-optional\"".to_string(),
                UnresolvedReason::Templated
            ),
            (
                "<empty>".to_string(),
                "step \"blank-required\"".to_string(),
                UnresolvedReason::Templated
            ),
        ]
    );
    let want = vec![
        ("<empty>".to_string(), GraphUnresolvedReason::Templated),
        ("<empty>".to_string(), GraphUnresolvedReason::Templated),
    ];
    assert_eq!(
        unresolved_leaves(&s, "ns/root", 1, GraphMode::Declared),
        want
    );
    assert_eq!(
        unresolved_leaves(
            &s,
            "ns/root",
            1,
            GraphMode::Locked {
                lock_digest: rec.digest.clone()
            }
        ),
        want
    );
}
