//! **Dependency graph queries** (design/unified-catalog.md §3.3 "dependency closure",
//! "reverse deps / impact"; roadmap PR 14): `closure` (declared and locked modes)
//! and `rdeps`, against a 1,600-node synthetic graph compared with a brute-force
//! computation, the depth cap and node cap (`truncated`), the per-revision fold
//! (D3), unresolved leaves, cycles, the `Resolved`-edge trust rule and the gate.
//!
//! Lock recording is in `tests/lock_recording.rs`; crash simulations that need the
//! private append points are in `src/store/graph.rs`'s unit tests.

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{
    CatalogError, CatalogPath, CatalogRef, Constraint, DepRole, DependencySpec, EntityRef,
    GraphEdge, GraphMode, GraphNodeId, GraphUnresolvedReason, Provenance, PublishRequest, Relation,
    RelationKind, ResolveLimits, VersionSelector,
};
use catalog_store::{CatalogStore, StoreConfig};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::time::Instant;

const ACTOR: &str = "token:publish";

fn open(root: &Path, v2: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2)).expect("open")
}

/// Publish a new revision of `path` (distinct content per `tag`); returns it.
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

fn invokes(s: &mut CatalogStore, from: &str, rev: u32, to: &str) {
    s.assert_relation(Relation::new(
        EntityRef::pinned("playbook", from, rev),
        EntityRef::latest("playbook", to),
        RelationKind::Invokes,
        Provenance::Extracted { at: 1 },
    ))
    .expect("declare invokes");
}

fn declared() -> GraphMode {
    GraphMode::Declared
}

/// `(from path, to path, kind)` of every edge.
fn edge_set(edges: &[GraphEdge]) -> BTreeSet<(String, String, String)> {
    edges
        .iter()
        .map(|e| (e.from.path.clone(), e.to.path.clone(), e.kind.clone()))
        .collect()
}

/// A small deterministic generator (no extra dependency).
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, n: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) % n as u64) as usize
    }
}

const N: usize = 1600;
const LAYER: usize = 80;

fn syn(i: usize) -> String {
    format!("syn/n{i:04}")
}

/// **The 1,600-node synthetic graph**: 20 layers of 80 paths, one published
/// revision each; every node outside the last layer `depends_on` one node of the
/// next layer and, half the time, one of any later layer; a quarter `invoke` a
/// later node; one `invokes` back edge closes a cycle. Closure and reverse impact
/// are compared with a brute-force BFS (exact node sets, edge sets and counts).
#[test]
fn a_1600_node_graph_matches_brute_force_closure_and_reverse_impact() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let t = Instant::now();
    for i in 0..N {
        assert_eq!(publish(&mut s, &syn(i), "1"), 1);
    }
    let mut rng = Lcg(42);
    let mut adj: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    type Adj = BTreeMap<String, BTreeSet<(String, String)>>;
    fn add(s: &mut CatalogStore, adj: &mut Adj, from: usize, to: usize, kind: &str) {
        if kind == "depends_on" {
            depends_on(s, &syn(from), 1, &syn(to), spec(Constraint::Any, "seed"));
        } else {
            invokes(s, &syn(from), 1, &syn(to));
        }
        adj.entry(syn(from))
            .or_default()
            .insert((syn(to), kind.to_string()));
    }
    for i in 0..N {
        let layer = i / LAYER;
        if layer + 1 >= N / LAYER {
            continue;
        }
        let next = (layer + 1) * LAYER + rng.next(LAYER);
        add(&mut s, &mut adj, i, next, "depends_on");
        if rng.next(2) == 0 {
            let later = (layer + 1) * LAYER + rng.next(N - (layer + 1) * LAYER);
            add(&mut s, &mut adj, i, later, "depends_on");
        }
        if rng.next(4) == 0 {
            let later = (layer + 1) * LAYER + rng.next(N - (layer + 1) * LAYER);
            add(&mut s, &mut adj, i, later, "invokes");
        }
    }
    // A cycle through an invokes edge: the deepest node `n0000` reaches invokes
    // `n0000` back.
    let back = {
        let mut seen = BTreeSet::from([syn(0)]);
        let mut q = VecDeque::from([syn(0)]);
        while let Some(p) = q.pop_front() {
            for (to, _) in adj.get(&p).into_iter().flatten() {
                if seen.insert(to.clone()) {
                    q.push_back(to.clone());
                }
            }
        }
        seen.into_iter()
            .next_back()
            .expect("n0000 reaches something")
    };
    let back_i: usize = back["syn/n".len()..].parse().unwrap();
    add(&mut s, &mut adj, back_i, 0, "invokes");
    let edges_total: usize = adj.values().map(BTreeSet::len).sum();
    println!(
        "seeded {N} nodes and {edges_total} edges in {:?}",
        t.elapsed()
    );

    // Brute force: forward BFS (depth ≤ 32) from a root.
    let forward = |root: &str| -> (BTreeSet<String>, BTreeSet<(String, String, String)>) {
        let mut seen = BTreeSet::from([root.to_string()]);
        let mut edges = BTreeSet::new();
        let mut q = VecDeque::from([(root.to_string(), 0)]);
        while let Some((p, d)) = q.pop_front() {
            for (to, kind) in adj.get(&p).into_iter().flatten() {
                assert!(d < 32, "the synthetic graph is shallower than the cap");
                edges.insert((p.clone(), to.clone(), kind.clone()));
                if seen.insert(to.clone()) {
                    q.push_back((to.clone(), d + 1));
                }
            }
        }
        (seen, edges)
    };
    let mut radj: BTreeMap<String, BTreeSet<(String, String)>> = BTreeMap::new();
    for (from, tos) in &adj {
        for (to, kind) in tos {
            radj.entry(to.clone())
                .or_default()
                .insert((from.clone(), kind.clone()));
        }
    }
    let reverse = |target: &str| -> (BTreeSet<String>, BTreeSet<(String, String, String)>) {
        let mut seen = BTreeSet::from([target.to_string()]);
        let mut edges = BTreeSet::new();
        let mut q = VecDeque::from([target.to_string()]);
        while let Some(p) = q.pop_front() {
            for (from, kind) in radj.get(&p).into_iter().flatten() {
                edges.insert((from.clone(), p.clone(), kind.clone()));
                if seen.insert(from.clone()) {
                    q.push_back(from.clone());
                }
            }
        }
        (seen, edges)
    };

    // Closure from several roots, exact.
    for root in [0, 5, 400, 815, 1201, 1550] {
        let t = Instant::now();
        let c = s.closure(&syn(root), 1, declared(), None).expect("closure");
        let elapsed = t.elapsed();
        let (want_nodes, want_edges) = forward(&syn(root));
        let got_nodes: BTreeSet<String> = c.nodes.iter().map(|n| n.path.clone()).collect();
        assert_eq!(got_nodes, want_nodes, "closure nodes of {}", syn(root));
        assert_eq!(
            edge_set(&c.edges),
            want_edges,
            "closure edges of {}",
            syn(root)
        );
        assert_eq!(c.count, want_nodes.len());
        assert_eq!(c.edge_count, want_edges.len());
        assert!(c.complete && !c.truncated, "{}", syn(root));
        assert!(c.unresolved.is_empty());
        assert!(c.nodes.iter().all(|n| n.revision == Some(1)));
        assert_eq!(c.nodes[0].path, syn(root), "the root comes first");
        assert!(c.depth_reached <= 32);
        println!(
            "closure({}) = {} nodes, {} edges, depth {}, cycles {} in {elapsed:?}",
            syn(root),
            c.count,
            c.edge_count,
            c.depth_reached,
            c.cycles.len()
        );
        // The invokes back edge makes a cycle whenever its source is reached.
        let cyclic = want_nodes.contains(&back);
        assert_eq!(!c.cycles.is_empty(), cyclic, "cycles of {}", syn(root));
    }

    // Reverse impact across many paths: set equality, with and without a revision.
    let mut rng = Lcg(7);
    for _ in 0..12 {
        let target = syn(rng.next(N));
        let t = Instant::now();
        let r = s.rdeps(&target, Some(1), None).expect("rdeps");
        let elapsed = t.elapsed();
        let (want_nodes, want_edges) = reverse(&target);
        let got: BTreeSet<String> = r.nodes.iter().map(|n| n.path.clone()).collect();
        assert_eq!(got, want_nodes, "rdeps nodes of {target}");
        assert_eq!(edge_set(&r.edges), want_edges, "rdeps edges of {target}");
        assert!(r.complete && !r.truncated);
        let unpinned = s.rdeps(&target, None, None).expect("rdeps");
        let got: BTreeSet<String> = unpinned.nodes.iter().map(|n| n.path.clone()).collect();
        assert_eq!(got, want_nodes, "unpinned rdeps nodes of {target}");
        println!(
            "rdeps({target}) = {} nodes, {} edges in {elapsed:?}",
            r.count, r.edge_count
        );
    }

    // The public queries always apply the 4,096-node cap (there is no public way
    // to pass another); the cap truncation itself is tested in-crate
    // (`store::graph::tests::the_node_cap_truncates_deterministically`).
    assert_eq!(catalog_model::graph::MAX_GRAPH_NODES, 4096);
    let again = s.closure(&syn(0), 1, declared(), None).unwrap();
    assert_eq!(
        again,
        s.closure(&syn(0), 1, declared(), None).unwrap(),
        "deterministic"
    );
}

/// A chain of 40: the default depth (32) truncates, an explicit depth too, and a
/// depth above 32 is refused, never clamped.
#[test]
fn the_depth_cap_truncates_and_a_larger_depth_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let c = |i: usize| format!("chain/c{i:02}");
    for i in 0..40 {
        publish(&mut s, &c(i), "x");
    }
    for i in 0..39 {
        depends_on(&mut s, &c(i), 1, &c(i + 1), spec(Constraint::Any, "next"));
    }
    let full = s.closure(&c(0), 1, declared(), None).unwrap();
    assert_eq!(full.depth_limit, 32);
    assert_eq!(full.count, 33, "depths 0..=32");
    assert_eq!(full.edge_count, 32);
    assert_eq!(full.depth_reached, 32);
    assert!(full.truncated && !full.complete);

    let short = s.closure(&c(0), 1, declared(), Some(5)).unwrap();
    assert_eq!(
        (short.count, short.edge_count, short.depth_reached),
        (6, 5, 5)
    );
    assert!(short.truncated);

    let tail = s.closure(&c(10), 1, declared(), None).unwrap();
    assert_eq!(tail.count, 30);
    assert!(tail.complete, "the end of the chain is within the cap");

    let zero = s.closure(&c(0), 1, declared(), Some(0)).unwrap();
    assert_eq!(zero.count, 1);
    assert!(zero.truncated);
    assert!(s.closure(&c(39), 1, declared(), Some(0)).unwrap().complete);

    let r = s.rdeps(&c(39), Some(1), None).unwrap();
    assert_eq!(r.count, 33);
    assert!(r.truncated);
    assert!(s.rdeps(&c(39), None, Some(2)).unwrap().truncated);

    for e in [
        s.closure(&c(0), 1, declared(), Some(33)).unwrap_err(),
        s.rdeps(&c(0), None, Some(33)).unwrap_err(),
        s.closure(&c(0), 1, declared(), Some(u32::MAX)).unwrap_err(),
    ] {
        assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
        assert!(e.to_string().contains("refused, never clamped"), "{e}");
    }
}

/// D3: two revisions of one path declaring the same target both survive the
/// per-revision fold (each with its own constraint), while the v1
/// `relations_from` fold is unchanged (it collapses them, as it always has).
#[test]
fn two_revisions_declaring_the_same_target_both_survive_the_per_revision_fold() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    publish(&mut s, "ns/a", "1");
    publish(&mut s, "ns/a", "2");
    publish(&mut s, "ns/c", "1");
    publish(&mut s, "ns/c", "2");
    depends_on(
        &mut s,
        "ns/a",
        1,
        "ns/c",
        spec(Constraint::Revision(1), "r1"),
    );
    depends_on(&mut s, "ns/a", 2, "ns/c", spec(Constraint::Any, "r2"));

    // The v1 fold: one edge (the later), exactly as before PR 14.
    let v1 = s.relations_from("ns/a").unwrap();
    assert_eq!(v1.len(), 1);
    assert_eq!(v1[0].from_entity.version, Some(2));

    let c1 = s.closure("ns/a", 1, declared(), None).unwrap();
    assert_eq!(c1.edges.len(), 1);
    assert_eq!(c1.edges[0].to, GraphNodeId::new("ns/c", Some(1)));
    assert_eq!(c1.edges[0].constraint, Some(Constraint::Revision(1)));
    let c2 = s.closure("ns/a", 2, declared(), None).unwrap();
    assert_eq!(c2.edges[0].to, GraphNodeId::new("ns/c", Some(2)), "latest");
    assert_eq!(c2.edges[0].constraint, Some(Constraint::Any));

    // Reverse: both dependents of the path; per revision only the selecting one.
    let ids = |r: catalog_model::ReverseDependencies| -> Vec<GraphNodeId> {
        r.nodes.iter().skip(1).map(|n| n.id()).collect()
    };
    assert_eq!(
        ids(s.rdeps("ns/c", None, None).unwrap()),
        vec![
            GraphNodeId::new("ns/a", Some(1)),
            GraphNodeId::new("ns/a", Some(2))
        ]
    );
    assert_eq!(
        ids(s.rdeps("ns/c", Some(1), None).unwrap()),
        vec![GraphNodeId::new("ns/a", Some(1))]
    );
    assert_eq!(
        ids(s.rdeps("ns/c", Some(2), None).unwrap()),
        vec![GraphNodeId::new("ns/a", Some(2))]
    );

    // A later declaration for the same (revision, target, kind) replaces the
    // earlier one (the documented D3 limit).
    depends_on(&mut s, "ns/a", 1, "ns/c", spec(Constraint::Any, "r1 again"));
    let c1 = s.closure("ns/a", 1, declared(), None).unwrap();
    assert_eq!(c1.edges.len(), 1);
    assert_eq!(c1.edges[0].to, GraphNodeId::new("ns/c", Some(2)));

    // A retraction (no source revision) removes the edge from every revision.
    s.retract_relation("ns/a", EntityRef::latest("playbook", "ns/c"), "depends_on")
        .unwrap();
    assert!(s
        .closure("ns/a", 1, declared(), None)
        .unwrap()
        .edges
        .is_empty());
    assert!(s
        .closure("ns/a", 2, declared(), None)
        .unwrap()
        .edges
        .is_empty());
    assert_eq!(s.rdeps("ns/c", None, None).unwrap().count, 1);
}

/// Templated, remote-peer, malformed and unselectable targets are leaves, never
/// errors; `depends_on` cycles are reported, never refused, by the queries.
#[test]
fn unresolved_targets_are_leaves_and_cycles_are_reported() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    publish(&mut s, "ns/root", "1");
    publish(&mut s, "ns/b", "1");
    let mut templated = spec(Constraint::Any, "step \"t\"");
    templated.templated = true;
    depends_on(&mut s, "ns/root", 1, "{{ ctx.selected }}", templated);
    depends_on(
        &mut s,
        "ns/root",
        1,
        "noetl://peer/ns/x",
        spec(Constraint::Any, "step \"r\""),
    );
    depends_on(
        &mut s,
        "ns/root",
        1,
        "single",
        spec(Constraint::Any, "step \"m\""),
    );
    depends_on(
        &mut s,
        "ns/root",
        1,
        "ns/missing",
        spec(Constraint::Any, "step \"x\""),
    );
    depends_on(
        &mut s,
        "ns/root",
        1,
        "ns/b",
        spec(Constraint::Any, "step \"b\""),
    );
    depends_on(&mut s, "ns/b", 1, "ns/root", spec(Constraint::Any, "back"));

    let c = s.closure("ns/root", 1, declared(), None).unwrap();
    let reasons: BTreeMap<String, GraphUnresolvedReason> = c
        .unresolved
        .iter()
        .map(|u| (u.target.clone(), u.reason))
        .collect();
    assert_eq!(
        reasons,
        BTreeMap::from([
            (
                "{{ ctx.selected }}".to_string(),
                GraphUnresolvedReason::Templated
            ),
            (
                "noetl://peer/ns/x".to_string(),
                GraphUnresolvedReason::RemotePeer
            ),
            ("single".to_string(), GraphUnresolvedReason::InvalidTarget),
            (
                "ns/missing".to_string(),
                GraphUnresolvedReason::Unselectable
            ),
        ])
    );
    let templ = c
        .unresolved
        .iter()
        .find(|u| u.reason == GraphUnresolvedReason::Templated)
        .unwrap();
    assert_eq!(templ.location.as_deref(), Some("step \"t\""));
    assert_eq!(c.count, 2);
    assert!(c.complete, "unresolved leaves are not truncation");
    assert_eq!(
        c.cycles,
        vec![vec![
            GraphNodeId::new("ns/b", Some(1)),
            GraphNodeId::new("ns/root", Some(1)),
            GraphNodeId::new("ns/b", Some(1)),
        ]]
    );
    let r = s.rdeps("ns/root", Some(1), None).unwrap();
    assert_eq!(
        r.count, 2,
        "root@1 and b@1 (root@1 is reached again: a cycle)"
    );
    assert!(!r.cycles.is_empty());

    // Missing roots and bad inputs.
    assert!(matches!(
        s.closure("ns/root", 9, declared(), None).unwrap_err(),
        CatalogError::NotFound(_)
    ));
    assert!(matches!(
        s.rdeps("ns/root", Some(9), None).unwrap_err(),
        CatalogError::NotFound(_)
    ));
    assert!(matches!(
        s.closure("single", 1, declared(), None).unwrap_err(),
        CatalogError::InvalidIdentifier(_)
    ));
}

/// `Resolved` edges count in `rdeps` only when trusted (envelope actor): one
/// written by `record_lock` counts; an actor-less one written through the generic
/// (gated) `assert_relation` is ignored by every graph read.
#[test]
fn only_trusted_resolved_edges_count_in_reverse_impact() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    publish(&mut s, "ns/app", "1");
    publish(&mut s, "ns/lib", "1");
    publish(&mut s, "ns/lib", "2");
    publish(&mut s, "ns/other", "1");
    depends_on(
        &mut s,
        "ns/app",
        1,
        "ns/lib",
        spec(Constraint::Revision(1), "x"),
    );
    let rec = s
        .record_lock(
            &CatalogRef::new(
                CatalogPath::parse("ns/app").unwrap(),
                VersionSelector::Latest,
            ),
            10,
            ACTOR,
            ResolveLimits::default(),
        )
        .unwrap();
    // A forged, actor-less Resolved edge from ns/other@1 to ns/lib@2.
    s.assert_relation(Relation::new(
        EntityRef::pinned("playbook", "ns/other", 1),
        EntityRef::pinned("playbook", "ns/lib", 2),
        RelationKind::DependsOn(spec(Constraint::Any, "forged")),
        Provenance::Resolved {
            at: 1,
            lock: rec.digest.clone(),
        },
    ))
    .unwrap();
    let r1 = s.rdeps("ns/lib", Some(1), None).unwrap();
    let provs: BTreeSet<String> = r1
        .edges
        .iter()
        .map(|e| serde_json::to_string(&e.provenance).unwrap())
        .collect();
    assert_eq!(r1.count, 2, "lib@1 and app@1");
    assert!(provs.iter().any(|p| p.contains("resolved")), "{provs:?}");
    assert!(provs.iter().any(|p| p.contains("declared")), "{provs:?}");
    let r2 = s.rdeps("ns/lib", Some(2), None).unwrap();
    assert_eq!(r2.count, 1, "the forged edge is ignored: {r2:?}");
    // v1 reads still show the forged row (v1 reads unchanged).
    assert!(s
        .relations_from("ns/other")
        .unwrap()
        .iter()
        .any(|r| r.to_entity.version == Some(2)));
}

/// Queries need no gate: a store written with v2 writes on answers the same
/// after a reopen with them off.
#[test]
fn queries_work_with_the_gate_off() {
    let dir = tempfile::tempdir().unwrap();
    let (c, r) = {
        let mut s = open(dir.path(), true);
        publish(&mut s, "ns/a", "1");
        publish(&mut s, "ns/b", "1");
        depends_on(&mut s, "ns/a", 1, "ns/b", spec(Constraint::Any, "v"));
        invokes(&mut s, "ns/b", 1, "ns/a");
        (
            s.closure("ns/a", 1, declared(), None).unwrap(),
            s.rdeps("ns/b", Some(1), None).unwrap(),
        )
    };
    let s = open(dir.path(), false);
    assert!(!s.v2_writes_enabled());
    assert_eq!(s.closure("ns/a", 1, declared(), None).unwrap(), c);
    assert_eq!(s.rdeps("ns/b", Some(1), None).unwrap(), r);
    assert_eq!(c.count, 2);
    assert_eq!(c.cycles.len(), 1, "the invokes recursion is reported");
}
