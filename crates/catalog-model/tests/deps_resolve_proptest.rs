//! Property tests for the resolver (design/unified-catalog.md §2.2, §2.6, roadmap
//! PR 8): generated acyclic closures lock in canonical topological order with the
//! root last; the lock bytes do not depend on input order; a cycle is always
//! refused with a well-formed cycle path; ranges and `Any` never choose a yanked,
//! draft or archived revision.

use std::collections::{BTreeMap, BTreeSet};

use catalog_model::deps::{
    resolve, select_constraint, Candidate, CandidateSet, Constraint, DeclaredDep, DepRole,
    DependencySpec, Lock, ResolveError,
};
use catalog_model::ids::{CatalogPath, CatalogRef, Digest, Revision, VersionSelector};
use catalog_model::lifecycle::Lifecycle;
use proptest::prelude::*;

fn node(i: usize) -> CatalogPath {
    CatalogPath::parse(&format!("ns/n{i:02}")).unwrap()
}

fn lifecycle(i: u8) -> Lifecycle {
    match i % 4 {
        0 => Lifecycle::Draft,
        1 => Lifecycle::Published,
        2 => Lifecycle::Deprecated { replacement: None },
        _ => Lifecycle::yanked("gone").unwrap(),
    }
}

fn spec(c: Constraint, via: String) -> DependencySpec {
    DependencySpec {
        constraint: c,
        role: DepRole::ChildPlaybook,
        optional: false,
        templated: false,
        via,
    }
}

/// A small deterministic shuffle (proptest shrinks the seed).
fn shuffle<T>(v: &mut [T], mut seed: u64) {
    for i in (1..v.len()).rev() {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        v.swap(i, (seed >> 33) as usize % (i + 1));
    }
}

/// A generated graph: `edges` (from → to), per-node extra revisions
/// `(lifecycle, archived)` after a published revision 1, and per-node whether
/// incoming edges use `Any` (true) or `Revision(1)`.
#[derive(Debug, Clone)]
struct Graph {
    n: usize,
    edges: BTreeSet<(usize, usize)>,
    extra: Vec<Vec<(u8, bool)>>,
    by_any: Vec<bool>,
}

impl Graph {
    fn candidates(&self, seed: u64) -> CandidateSet {
        let mut cands = Vec::new();
        for i in 0..self.n {
            let path = node(i);
            let mut deps: Vec<DeclaredDep> = self
                .edges
                .iter()
                .filter(|(f, _)| *f == i)
                .map(|(_, t)| {
                    let c = if self.by_any[*t] {
                        Constraint::Any
                    } else {
                        Constraint::Revision(1)
                    };
                    DeclaredDep::path(node(*t), spec(c, format!("step {t}")))
                })
                .collect();
            shuffle(&mut deps, seed ^ i as u64);
            for (k, (lc, archived)) in std::iter::once((1u8, false))
                .chain(self.extra[i].iter().copied())
                .enumerate()
            {
                let rev = Revision::new(k as u32 + 1).unwrap();
                let mut c = Candidate::new(
                    "playbook",
                    path.clone(),
                    rev,
                    Digest::sha256(format!("{path}@{rev}").as_bytes()),
                )
                .with_lifecycle(lifecycle(lc));
                if archived {
                    c = c.archived();
                }
                c.dependencies = deps.clone();
                cands.push(c);
            }
        }
        shuffle(&mut cands, seed);
        cands.into_iter().collect()
    }

    /// The revision the resolver must pick for node `i`.
    fn expected_revision(&self, i: usize) -> u32 {
        if !self.by_any[i] {
            return 1;
        }
        std::iter::once((1u8, false))
            .chain(self.extra[i].iter().copied())
            .enumerate()
            .filter(|(_, (lc, archived))| lc % 4 == 1 && !archived)
            .map(|(k, _)| k as u32 + 1)
            .max()
            .expect("revision 1 is published")
    }

    fn reachable(&self) -> BTreeSet<usize> {
        let mut seen = BTreeSet::from([0]);
        let mut todo = vec![0];
        while let Some(x) = todo.pop() {
            for (_, t) in self.edges.iter().filter(|(f, _)| *f == x) {
                if seen.insert(*t) {
                    todo.push(*t);
                }
            }
        }
        seen
    }
}

fn dag() -> impl Strategy<Value = Graph> {
    (2usize..=10).prop_flat_map(|n| {
        let pairs = n * (n - 1) / 2;
        (
            prop::collection::vec(prop::bool::weighted(0.35), pairs),
            prop::collection::vec(prop::collection::vec((0u8..4, any::<bool>()), 0..3), n),
            prop::collection::vec(any::<bool>(), n),
        )
            .prop_map(move |(bits, extra, by_any)| {
                let mut edges = BTreeSet::new();
                let mut k = 0;
                for i in 0..n {
                    for j in (i + 1)..n {
                        if bits[k] {
                            edges.insert((i, j));
                        }
                        k += 1;
                    }
                }
                Graph {
                    n,
                    edges,
                    extra,
                    by_any,
                }
            })
    })
}

fn root() -> CatalogRef {
    CatalogRef::new(
        node(0),
        VersionSelector::Revision(Revision::new(1).unwrap()),
    )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Acyclic closures resolve; entries are topologically sorted with the root
    /// last, every entry's dependencies before it; the closure is exactly the
    /// reachable set, each pinned by the §2.2 rules; the lock is valid and
    /// round-trips byte for byte.
    #[test]
    fn acyclic_closures_lock_in_topological_order(g in dag(), seed in any::<u64>()) {
        let res = resolve(&root(), &g.candidates(seed), 1).unwrap();
        let l = &res.lock;
        l.validate().unwrap();
        prop_assert!(res.invokes_cycles.is_empty());

        let last = l.entries.last().unwrap();
        prop_assert_eq!(&last.pin, &l.root);
        prop_assert!(last.required_by.is_empty());

        // First and last index of each path.
        let mut first: BTreeMap<CatalogPath, usize> = BTreeMap::new();
        let mut lastx: BTreeMap<CatalogPath, usize> = BTreeMap::new();
        for (i, e) in l.entries.iter().enumerate() {
            first.entry(e.pin.path.clone()).or_insert(i);
            lastx.insert(e.pin.path.clone(), i);
        }
        let reach: BTreeSet<CatalogPath> = g.reachable().into_iter().map(node).collect();
        let locked: BTreeSet<CatalogPath> = first.keys().cloned().collect();
        prop_assert_eq!(&locked, &reach);

        for (i, e) in l.entries.iter().enumerate() {
            // Dependents come later.
            for r in &e.required_by {
                prop_assert!(first[r] > i, "{} required by {} before it", e.pin.path, r);
            }
            // Dependencies come earlier.
            let from = (0..g.n).find(|k| node(*k) == e.pin.path).unwrap();
            for (_, t) in g.edges.iter().filter(|(f, _)| *f == from) {
                prop_assert!(lastx[&node(*t)] < i, "{} before its dep {}", e.pin.path, node(*t));
            }
            prop_assert_eq!(e.pin.revision.get(), if from == 0 { 1 } else { g.expected_revision(from) });
        }

        let bytes = l.to_canonical_json().unwrap();
        prop_assert_eq!(&Lock::from_canonical_json(&bytes).unwrap(), l);
    }

    /// The lock bytes do not depend on the order candidates or declarations
    /// arrive in.
    #[test]
    fn resolution_is_independent_of_input_order(g in dag(), s1 in any::<u64>(), s2 in any::<u64>()) {
        let a = resolve(&root(), &g.candidates(s1), 5).unwrap();
        let b = resolve(&root(), &g.candidates(s2), 5).unwrap();
        prop_assert_eq!(a.lock.to_canonical_json().unwrap(), b.lock.to_canonical_json().unwrap());
        prop_assert_eq!(a.invokes_cycles, b.invokes_cycles);
    }

    /// A DAG plus a chain from the root and one back edge always has a reachable
    /// cycle; it is refused, and the reported cycle is a real, closed, simple
    /// cycle starting at its smallest path. Which cycle is reported does not
    /// depend on input order.
    #[test]
    fn cycles_are_refused_with_a_well_formed_path(
        g in dag(),
        k_frac in 0.0f64..1.0,
        m_frac in 0.0f64..1.0,
        s1 in any::<u64>(),
        s2 in any::<u64>(),
    ) {
        let mut g = g;
        let k = 1 + ((g.n - 1) as f64 * k_frac) as usize; // chain end, 1..n-1
        let m = ((k + 1) as f64 * m_frac) as usize;       // back-edge target, 0..=k
        for i in 0..k {
            g.edges.insert((i, i + 1));
        }
        g.edges.insert((k, m.min(k)));
        // The root is pinned @1; make every edge into the back-edge target agree,
        // so the generated graph has a cycle and no conflict.
        g.by_any[m.min(k)] = false;
        let e1 = resolve(&root(), &g.candidates(s1), 0).unwrap_err();
        let e2 = resolve(&root(), &g.candidates(s2), 0).unwrap_err();
        prop_assert_eq!(&e1, &e2);
        let ResolveError::Cycle { cycle } = e1 else {
            return Err(TestCaseError::fail(format!("expected a cycle, got {e1}")));
        };
        prop_assert!(cycle.len() >= 2);
        prop_assert_eq!(cycle.first(), cycle.last());
        let members = &cycle[..cycle.len() - 1];
        let distinct: BTreeSet<&CatalogPath> = members.iter().collect();
        prop_assert_eq!(distinct.len(), members.len());
        prop_assert_eq!(Some(&cycle[0]), members.iter().min());
        let idx = |p: &CatalogPath| (0..g.n).find(|k| node(*k) == *p).unwrap();
        for w in cycle.windows(2) {
            prop_assert!(g.edges.contains(&(idx(&w[0]), idx(&w[1]))), "{} -> {} is not an edge", w[0], w[1]);
        }
    }

    /// Ranges and `Any` never choose a yanked, draft or archived revision, and
    /// choose the §2.2 winner whenever one exists.
    #[test]
    fn ranges_and_any_never_choose_yanked_draft_or_archived(
        revs in prop::collection::vec((0u8..4, any::<bool>(), prop::option::of((0u64..3, 0u64..4))), 1..10),
        req in prop::sample::select(vec!["*", "^0", "^1", "^2", ">=1.1", "<1.2", "~1.2", "=2.3.0"]),
        seed in any::<u64>(),
    ) {
        let path = node(0);
        let mut seen = BTreeSet::new();
        let mut cands: Vec<Candidate> = revs
            .iter()
            .enumerate()
            .map(|(k, (lc, archived, sv))| {
                let rev = Revision::new(k as u32 + 1).unwrap();
                let mut c = Candidate::new("playbook", path.clone(), rev, Digest::sha256(&[k as u8]))
                    .with_lifecycle(lifecycle(*lc));
                if *archived {
                    c = c.archived();
                }
                if let Some((a, b)) = sv {
                    if seen.insert((*a, *b)) {
                        c = c.with_semver(semver::Version::new(*a, *b, 0));
                    }
                }
                c
            })
            .collect();
        shuffle(&mut cands, seed);

        let published = |c: &Candidate| !c.archived && matches!(c.lifecycle, Lifecycle::Published);
        let any_winner = cands.iter().filter(|c| published(c)).map(|c| c.revision).max();
        match select_constraint(&cands, &path, &Constraint::Any) {
            Ok(c) => {
                prop_assert!(published(c));
                prop_assert_eq!(Some(c.revision), any_winner);
            }
            Err(_) => prop_assert!(any_winner.is_none()),
        }

        let r: semver::VersionReq = req.parse().unwrap();
        let eligible = |c: &Candidate| {
            !c.archived
                && matches!(c.lifecycle, Lifecycle::Published | Lifecycle::Deprecated { .. })
                && c.semver.as_ref().is_some_and(|v| r.matches(v))
        };
        let range_winner = cands.iter().filter(|c| eligible(c)).map(|c| c.semver.clone().unwrap()).max();
        match select_constraint(&cands, &path, &Constraint::Semver(r.clone())) {
            Ok(c) => {
                prop_assert!(eligible(c), "{req} chose {:?}", c.lifecycle);
                prop_assert_eq!(c.semver.clone(), range_winner);
            }
            Err(_) => prop_assert!(range_winner.is_none()),
        }
    }
}
