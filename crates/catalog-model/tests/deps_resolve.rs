//! The pure resolver (design/unified-catalog.md §2.2, §2.6): selection rules for
//! every selector and constraint against every lifecycle state, the closure, the
//! cycle check, diamonds and conflicts, `unresolvable`, limits and determinism.

use catalog_model::deps::{
    resolve, select_constraint, select_version, Candidate, CandidateSet, Constraint, DeclaredDep,
    DepRole, DepTarget, DependencySpec, ResolveError, ResolveLimits, Resolver, SelectError,
    UnresolvedReason, DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES,
};
use catalog_model::ids::{CatalogPath, CatalogRef, Digest, Revision, SourceRef, VersionSelector};
use catalog_model::lifecycle::Lifecycle;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn p(s: &str) -> CatalogPath {
    CatalogPath::parse(s).unwrap()
}

fn rev(n: u32) -> Revision {
    Revision::new(n).unwrap()
}

/// The digest every test candidate at `path@n` carries.
fn dg(path: &str, n: u32) -> Digest {
    Digest::sha256(format!("{path}@{n}").as_bytes())
}

fn cand(path: &str, n: u32) -> Candidate {
    Candidate::new("playbook", p(path), rev(n), dg(path, n))
}

fn spec(c: Constraint) -> DependencySpec {
    DependencySpec {
        constraint: c,
        role: DepRole::ChildPlaybook,
        optional: false,
        templated: false,
        via: "workflow step \"s\", tool \"t1\"".into(),
    }
}

fn dep(path: &str, c: Constraint) -> DeclaredDep {
    DeclaredDep::path(p(path), spec(c))
}

fn dep_at(path: &str, c: Constraint, via: &str) -> DeclaredDep {
    let mut s = spec(c);
    s.via = via.into();
    DeclaredDep::path(p(path), s)
}

fn r(s: &str) -> CatalogRef {
    CatalogRef::parse(s).unwrap()
}

fn yanked() -> Lifecycle {
    Lifecycle::yanked("broken").unwrap()
}

fn deprecated() -> Lifecycle {
    Lifecycle::Deprecated { replacement: None }
}

fn semver(s: &str) -> semver::Version {
    s.parse().unwrap()
}

fn range(s: &str) -> Constraint {
    Constraint::Semver(s.parse().unwrap())
}

fn set(cs: impl IntoIterator<Item = Candidate>) -> CandidateSet {
    cs.into_iter().collect()
}

fn paths(v: &[&str]) -> Vec<CatalogPath> {
    v.iter().map(|s| p(s)).collect()
}

// ---------------------------------------------------------------------------
// §2.2 selection: every selector × every lifecycle state × archived
// ---------------------------------------------------------------------------

/// What each selector class may select, by lifecycle state (§2.2). Archived is
/// never selectable by anything.
#[test]
fn selection_matrix_every_selector_against_every_lifecycle_state() {
    let states: Vec<(Lifecycle, &str)> = vec![
        (Lifecycle::Draft, "draft"),
        (Lifecycle::Published, "published"),
        (deprecated(), "deprecated"),
        (yanked(), "yanked"),
    ];
    let path = p("ns/a");
    for (state, name) in states {
        for archived in [false, true] {
            let mut c = cand("ns/a", 1)
                .with_semver(semver("1.2.0"))
                .with_tag("prod")
                .with_lifecycle(state.clone());
            if archived {
                c = c.archived();
            }
            let cs = vec![c];
            let ok_latest = !archived && name == "published";
            let ok_range = !archived && (name == "published" || name == "deprecated");
            let ok_exact = !archived;

            let sel = |s: VersionSelector| select_version(&cs, &path, &s).is_ok();
            let con = |c: Constraint| select_constraint(&cs, &path, &c).is_ok();
            let ctx = format!("state={name} archived={archived}");

            assert_eq!(sel(VersionSelector::Latest), ok_latest, "Latest {ctx}");
            assert_eq!(con(Constraint::Any), ok_latest, "Any {ctx}");
            assert_eq!(
                sel(VersionSelector::Range("^1".parse().unwrap())),
                ok_range,
                "Range {ctx}"
            );
            assert_eq!(con(range("^1")), ok_range, "Constraint::Semver {ctx}");
            assert_eq!(
                sel(VersionSelector::Revision(rev(1))),
                ok_exact,
                "Revision {ctx}"
            );
            assert_eq!(
                con(Constraint::Revision(1)),
                ok_exact,
                "Constraint::Revision {ctx}"
            );
            assert_eq!(
                sel(VersionSelector::Digest(dg("ns/a", 1))),
                ok_exact,
                "Digest {ctx}"
            );
            assert_eq!(
                con(Constraint::Digest(dg("ns/a", 1))),
                ok_exact,
                "Constraint::Digest {ctx}"
            );
            assert_eq!(
                sel(VersionSelector::Semver(semver("1.2.0"))),
                ok_exact,
                "exact Semver {ctx}"
            );
            assert_eq!(
                sel(VersionSelector::tag("prod").unwrap()),
                ok_exact,
                "Tag {ctx}"
            );
            assert_eq!(
                con(Constraint::Tag("prod".into())),
                ok_exact,
                "Constraint::Tag {ctx}"
            );
        }
    }
}

#[test]
fn latest_is_the_highest_published_revision_never_draft_deprecated_or_yanked() {
    let cs = vec![
        cand("ns/a", 1),
        cand("ns/a", 2),
        cand("ns/a", 3).with_lifecycle(deprecated()),
        cand("ns/a", 4).with_lifecycle(yanked()),
        cand("ns/a", 5).with_lifecycle(Lifecycle::Draft),
        cand("ns/a", 6).archived(),
    ];
    let c = select_constraint(&cs, &p("ns/a"), &Constraint::Any).unwrap();
    assert_eq!(c.revision, rev(2));
    let c = select_version(&cs, &p("ns/a"), &VersionSelector::Latest).unwrap();
    assert_eq!(c.revision, rev(2));
}

#[test]
fn range_picks_the_highest_semver_not_the_highest_revision() {
    let cs = vec![
        cand("ns/a", 1).with_semver(semver("1.0.0")),
        cand("ns/a", 2).with_semver(semver("1.5.0")),
        cand("ns/a", 3).with_semver(semver("1.1.0")),
        cand("ns/a", 4)
            .with_semver(semver("1.9.0"))
            .with_lifecycle(yanked()),
        cand("ns/a", 5)
            .with_semver(semver("1.8.0"))
            .with_lifecycle(Lifecycle::Draft),
        cand("ns/a", 6).with_semver(semver("1.7.0")).archived(),
        cand("ns/a", 7).with_semver(semver("2.0.0")),
        cand("ns/a", 8), // no semver: never matched by a range
    ];
    let c = select_constraint(&cs, &p("ns/a"), &range("^1")).unwrap();
    assert_eq!(c.revision, rev(2), "1.5.0 is the highest selectable ^1");
    // A deprecated revision is selectable by a range ...
    let mut cs2 = cs.clone();
    cs2[0] = cand("ns/a", 1)
        .with_semver(semver("1.6.0"))
        .with_lifecycle(deprecated());
    let c = select_constraint(&cs2, &p("ns/a"), &range("^1")).unwrap();
    assert_eq!(c.revision, rev(1));
    // ... but never by Any/Latest.
    let c = select_constraint(&cs2, &p("ns/a"), &Constraint::Any).unwrap();
    assert_eq!(c.revision, rev(8));
}

#[test]
fn revision_zero_never_matches() {
    let cs = vec![cand("ns/a", 1)];
    let e = select_constraint(&cs, &p("ns/a"), &Constraint::Revision(0)).unwrap_err();
    assert!(matches!(e, SelectError::NoMatch { .. }), "{e}");
    assert!(e.to_string().contains("revision 0 never matches"));
    // The unchecked selector variant behaves the same.
    let e = select_version(&cs, &p("ns/a"), &VersionSelector::Revision(Revision(0))).unwrap_err();
    assert!(matches!(e, SelectError::NoMatch { .. }), "{e}");
}

#[test]
fn a_missing_revision_digest_semver_or_tag_is_no_match() {
    let cs = vec![cand("ns/a", 1)];
    let a = p("ns/a");
    for c in [
        Constraint::Revision(2),
        Constraint::Digest(dg("ns/a", 2)),
        Constraint::Tag("prod".into()),
        range("^1"),
    ] {
        let e = select_constraint(&cs, &a, &c).unwrap_err();
        assert!(matches!(e, SelectError::NoMatch { .. }), "{c:?}: {e}");
    }
    let e = select_constraint(&[], &a, &Constraint::Any).unwrap_err();
    assert!(matches!(e, SelectError::NotFound { .. }), "{e}");
}

#[test]
fn invalid_tags_never_match_even_if_spelled_like_a_candidate_tag() {
    let cs = vec![cand("ns/a", 1).with_tag("prod")];
    for bad in ["3", "latest", "v1", "Prod", "1.2.3", "^1", "", "a b"] {
        let e = select_constraint(&cs, &p("ns/a"), &Constraint::Tag(bad.into())).unwrap_err();
        assert!(matches!(e, SelectError::InvalidTag { .. }), "{bad:?}: {e}");
        let e = select_version(&cs, &p("ns/a"), &VersionSelector::Tag(bad.into())).unwrap_err();
        assert!(matches!(e, SelectError::InvalidTag { .. }), "{bad:?}: {e}");
    }
}

/// ASSUMPTION (module docs): a tag is an explicit pointer, so it still names a
/// yanked (or draft, deprecated) revision; archived is never resolvable.
#[test]
fn a_tag_pointing_at_a_yanked_revision_resolves_but_not_at_an_archived_one() {
    let cs = vec![
        cand("ns/a", 1).with_tag("prod").with_lifecycle(yanked()),
        cand("ns/a", 2),
    ];
    let c = select_constraint(&cs, &p("ns/a"), &Constraint::Tag("prod".into())).unwrap();
    assert_eq!(c.revision, rev(1));

    let cs = vec![cand("ns/a", 1).with_tag("prod").archived(), cand("ns/a", 2)];
    let e = select_constraint(&cs, &p("ns/a"), &Constraint::Tag("prod".into())).unwrap_err();
    assert!(e.to_string().contains("archived"), "{e}");
}

#[test]
fn digest_references_are_scoped_by_path() {
    let s = set([cand("ns/a", 1), cand("ns/b", 1)]);
    // b's digest asked for at a: no fallback across paths.
    let root = CatalogRef::new(p("ns/a"), VersionSelector::Digest(dg("ns/b", 1)));
    let e = resolve(&root, &s, 0).unwrap_err();
    assert!(
        matches!(e, ResolveError::Root(SelectError::NoMatch { .. })),
        "{e}"
    );
    let root = CatalogRef::new(p("ns/a"), VersionSelector::Digest(dg("ns/a", 1)));
    assert_eq!(resolve(&root, &s, 0).unwrap().lock.root.path, p("ns/a"));
}

/// ASSUMPTION (module docs): legacy catalogs have duplicate digests at one
/// path, so they are not refused; the winner is the highest unarchived
/// revision with that digest, in any lifecycle state.
#[test]
fn a_digest_on_several_revisions_of_one_path_selects_the_highest_unarchived() {
    let d = dg("ns/a", 1);
    let at = |n: u32| Candidate::new("playbook", p("ns/a"), rev(n), d.clone());
    // Listed out of order, the highest yanked: still the winner.
    let cs = vec![
        at(3).with_lifecycle(yanked()),
        at(1),
        cand("ns/a", 4),
        at(2),
    ];
    let c = select_constraint(&cs, &p("ns/a"), &Constraint::Digest(d.clone())).unwrap();
    assert_eq!(c.revision, rev(3));
    let c = select_version(&cs, &p("ns/a"), &VersionSelector::Digest(d.clone())).unwrap();
    assert_eq!(c.revision, rev(3));
    // Other selectors are unaffected by the duplicates.
    let c = select_constraint(&cs, &p("ns/a"), &Constraint::Any).unwrap();
    assert_eq!(c.revision, rev(4));

    // An archived highest is skipped.
    let cs = vec![at(1), at(2), at(3).archived()];
    let c = select_constraint(&cs, &p("ns/a"), &Constraint::Digest(d.clone())).unwrap();
    assert_eq!(c.revision, rev(2));
    // Every revision with it archived: no match, never another digest.
    let cs = vec![at(1).archived(), at(2).archived(), cand("ns/a", 3)];
    let e = select_constraint(&cs, &p("ns/a"), &Constraint::Digest(d.clone())).unwrap_err();
    assert!(e.to_string().contains("archived"), "{e}");

    // Through the resolver: a qualified root, a bare root (one path, counted
    // once) and a dependency all pick the same winner.
    let s = set([
        at(1),
        at(2),
        cand("ns/r", 1).depends_on(dep("ns/a", Constraint::Digest(d.clone()))),
    ]);
    let root = CatalogRef::new(p("ns/a"), VersionSelector::Digest(d.clone()));
    assert_eq!(resolve(&root, &s, 0).unwrap().lock.root.revision, rev(2));
    let bare = resolve(&CatalogRef::bare_digest(d.clone()), &s, 0).unwrap();
    assert_eq!(bare.lock.root.revision, rev(2));
    let lock = resolve(&r("ns/r"), &s, 0).unwrap().lock;
    assert_eq!(lock.entries[0].pin.path, p("ns/a"));
    assert_eq!(lock.entries[0].pin.revision, rev(2));
}

#[test]
fn invalid_stored_tags_are_ignored_not_refused() {
    let cs = vec![
        cand("ns/a", 1).with_tag("Prod").with_tag("prod"),
        cand("ns/a", 2).with_tag("Prod").with_tag("a b"),
    ];
    let c = select_constraint(&cs, &p("ns/a"), &Constraint::Tag("prod".into())).unwrap();
    assert_eq!(c.revision, rev(1));
    let c = select_constraint(&cs, &p("ns/a"), &Constraint::Any).unwrap();
    assert_eq!(c.revision, rev(2));
    // ...and still never match.
    let e = select_constraint(&cs, &p("ns/a"), &Constraint::Tag("Prod".into())).unwrap_err();
    assert!(matches!(e, SelectError::InvalidTag { .. }), "{e}");
    assert_eq!(
        resolve(&r("ns/a@prod"), &set(cs), 0)
            .unwrap()
            .lock
            .root
            .revision,
        rev(1)
    );
}

#[test]
fn semvers_differing_only_in_build_metadata_collide_but_distinct_ones_do_not() {
    let cs = vec![
        cand("ns/a", 1).with_semver(semver("1.0.0+build.1")),
        cand("ns/a", 2).with_semver(semver("1.0.0-rc.1+build.1")),
        cand("ns/a", 3).with_semver(semver("1.0.1+build.1")),
    ];
    let c = select_constraint(&cs, &p("ns/a"), &range("^1")).unwrap();
    assert_eq!(c.revision, rev(3));
}

#[test]
fn a_bare_digest_resolves_only_when_exactly_one_path_matches() {
    let shared = Digest::sha256(b"same content");
    let at = |path: &str, n: u32| Candidate::new("playbook", p(path), rev(n), shared.clone());

    // One path: resolves.
    let s = set([at("ns/a", 1), cand("ns/b", 1)]);
    let res = resolve(&CatalogRef::bare_digest(shared.clone()), &s, 0).unwrap();
    assert_eq!(res.lock.root.path, p("ns/a"));

    // Two paths: 409-style ambiguity listing both, sorted.
    let s = set([at("ns/z", 1), at("ns/a", 2)]);
    let e = resolve(&CatalogRef::bare_digest(shared.clone()), &s, 0).unwrap_err();
    match &e {
        ResolveError::Root(SelectError::AmbiguousDigest { paths: ps, .. }) => {
            assert_eq!(ps, &paths(&["ns/a", "ns/z"]));
        }
        other => panic!("{other}"),
    }
    assert!(e.to_string().contains("ns/a, ns/z"), "{e}");
    assert!(e.to_string().contains("qualify it as <path>@"), "{e}");

    // An archived match is not resolvable, so it does not make the ref ambiguous.
    let s = set([at("ns/z", 1).archived(), at("ns/a", 2)]);
    let res = resolve(&CatalogRef::bare_digest(shared.clone()), &s, 0).unwrap();
    assert_eq!(res.lock.root.path, p("ns/a"));

    // No match at all.
    let s = set([cand("ns/b", 1)]);
    let e = resolve(&CatalogRef::bare_digest(shared), &s, 0).unwrap_err();
    assert!(
        matches!(e, ResolveError::Root(SelectError::NotFound { .. })),
        "{e}"
    );
}

#[test]
fn expect_must_match_and_never_falls_back() {
    let s = set([cand("ns/a", 1), cand("ns/a", 2)]);
    // Latest is revision 2; expecting revision 1's digest fails rather than
    // picking revision 1.
    let root = r(&format!("ns/a#{}", dg("ns/a", 1)));
    let e = resolve(&root, &s, 0).unwrap_err();
    match e {
        ResolveError::Root(SelectError::ExpectMismatch {
            revision,
            expected,
            actual,
            ..
        }) => {
            assert_eq!(revision, rev(2));
            assert_eq!(expected, dg("ns/a", 1));
            assert_eq!(actual, dg("ns/a", 2));
        }
        other => panic!("{other}"),
    }
    let root = r(&format!("ns/a#{}", dg("ns/a", 2)));
    assert_eq!(resolve(&root, &s, 0).unwrap().lock.root.revision, rev(2));
    let root = r(&format!("ns/a@1#{}", dg("ns/a", 1)));
    assert_eq!(resolve(&root, &s, 0).unwrap().lock.root.revision, rev(1));
}

#[test]
fn a_root_resource_type_filters_candidates() {
    let s = set([
        Candidate::new("bundle", p("ns/a"), rev(1), dg("ns/a", 1)),
        cand("ns/a", 2),
    ]);
    let mut root = r("ns/a");
    root.resource_type = Some("bundle".into());
    assert_eq!(resolve(&root, &s, 0).unwrap().lock.root.revision, rev(1));
    root.resource_type = Some("wasm_module".into());
    let e = resolve(&root, &s, 0).unwrap_err();
    assert!(
        matches!(e, ResolveError::Root(SelectError::NotFound { .. })),
        "{e}"
    );
}

#[test]
fn malformed_root_references_are_refused() {
    let s = set([cand("ns/a", 1)]);
    let root = CatalogRef {
        resource_type: None,
        path: None,
        selector: VersionSelector::Latest,
        expect: None,
    };
    assert!(matches!(
        resolve(&root, &s, 0),
        Err(ResolveError::InvalidRef(_))
    ));
    let root = CatalogRef {
        resource_type: None,
        path: Some(p("ns/a")),
        selector: VersionSelector::Digest(dg("ns/a", 1)),
        expect: Some(dg("ns/a", 2)),
    };
    assert!(matches!(
        resolve(&root, &s, 0),
        Err(ResolveError::InvalidRef(_))
    ));
}

#[test]
fn inconsistent_candidates_are_refused() {
    let cases: Vec<(Vec<Candidate>, &str)> = vec![
        (
            vec![cand("ns/a", 1), cand("ns/a", 1)],
            "revision 1 appears twice",
        ),
        (
            vec![
                cand("ns/a", 1).with_semver(semver("1.0.0")),
                cand("ns/a", 2).with_semver(semver("1.0.0")),
            ],
            "semver",
        ),
        (
            vec![
                cand("ns/a", 1).with_semver(semver("1.0.0+build.1")),
                cand("ns/a", 2).with_semver(semver("1.0.0+build.2")),
            ],
            "build metadata",
        ),
        (
            vec![
                cand("ns/a", 1).with_tag("prod"),
                cand("ns/a", 2).with_tag("prod"),
            ],
            "tag 'prod'",
        ),
        (
            vec![Candidate::new("Playbook", p("ns/a"), rev(1), dg("ns/a", 1))],
            "resource type",
        ),
        (
            vec![Candidate::new(
                "playbook",
                p("ns/a"),
                Revision(0),
                dg("ns/a", 1),
            )],
            "revision 0",
        ),
        (
            vec![cand("ns/a", 1).depends_on(DeclaredDep {
                target: DepTarget::Template("{{ x }}".into()),
                spec: spec(Constraint::Any),
            })],
            "templated",
        ),
        (
            vec![cand("ns/a", 1).depends_on(DeclaredDep {
                target: DepTarget::Path(p("ns/b")),
                spec: DependencySpec {
                    templated: true,
                    ..spec(Constraint::Any)
                },
            })],
            "Template target",
        ),
        (
            vec![cand("ns/a", 1).depends_on(DeclaredDep {
                target: DepTarget::RemotePeer(SourceRef::parse("gs://bucket/x.yaml").unwrap()),
                spec: spec(Constraint::Any),
            })],
            "noetl://",
        ),
    ];
    for (cs, want) in cases {
        let e = select_constraint(&cs, &p("ns/a"), &Constraint::Any).unwrap_err();
        assert!(
            matches!(&e, SelectError::InvalidCandidate { reason, .. } if reason.contains(want)),
            "want '{want}': {e}"
        );
        let e = resolve(&r("ns/a@1"), &set(cs), 0).unwrap_err();
        assert!(
            matches!(&e, ResolveError::InvalidCandidate { .. }),
            "want '{want}': {e}"
        );
    }
    // A candidate listed under another path.
    struct Lying;
    impl catalog_model::deps::CandidateSource for Lying {
        fn revisions(&self, _: &CatalogPath) -> Vec<Candidate> {
            vec![cand("ns/other", 1)]
        }
        fn paths_with_digest(&self, _: &Digest) -> Vec<CatalogPath> {
            Vec::new()
        }
    }
    let e = resolve(&r("ns/a"), &Lying, 0).unwrap_err();
    assert!(matches!(e, ResolveError::InvalidCandidate { .. }), "{e}");
}

// ---------------------------------------------------------------------------
// Closure, ordering, the root entry
// ---------------------------------------------------------------------------

#[test]
fn a_chain_is_locked_dependencies_first_root_last() {
    let s = set([
        cand("ns/root", 1).depends_on(dep("ns/a", Constraint::Any)),
        cand("ns/a", 1).depends_on(dep("ns/b", Constraint::Revision(1))),
        cand("ns/b", 1),
        cand("ns/b", 2),
    ]);
    let res = resolve(&r("ns/root"), &s, 42).unwrap();
    let l = &res.lock;
    assert_eq!(l.format, "noetl-lock/1");
    assert_eq!(l.resolver, catalog_model::MODEL_VERSION);
    assert_eq!(l.resolved_at, 42);
    let order: Vec<&str> = l.entries.iter().map(|e| e.pin.path.as_str()).collect();
    assert_eq!(order, ["ns/b", "ns/a", "ns/root"]);
    assert_eq!(
        l.entries[0].pin.revision,
        rev(1),
        "the constraint pinned b@1"
    );
    assert_eq!(l.entries[0].required_by, paths(&["ns/a"]));
    assert_eq!(l.entries[0].constraint, Constraint::Revision(1));
    assert_eq!(l.entries[2].pin, l.root);
    assert!(l.entries[2].required_by.is_empty());
    assert_eq!(l.entries[2].constraint, Constraint::Any);
    assert!(l.is_complete());
    assert!(res.invokes_cycles.is_empty());
    assert_eq!(l.path().unwrap(), p("ns/locks/root"));
}

#[test]
fn the_root_entry_records_what_the_root_reference_asked_for() {
    let s = set([cand("ns/a", 1)
        .with_semver(semver("1.2.3-rc.1"))
        .with_tag("prod")]);
    let cases = [
        ("ns/a", Constraint::Any),
        ("ns/a@1", Constraint::Revision(1)),
        ("ns/a@prod", Constraint::Tag("prod".into())),
        ("ns/a@1.2.3-rc.1", range("=1.2.3-rc.1")),
        ("ns/a@>=1.2.3-rc.1", range(">=1.2.3-rc.1")),
    ];
    for (text, want) in cases {
        let l = resolve(&r(text), &s, 0).unwrap().lock;
        assert_eq!(l.entries.last().unwrap().constraint, want, "{text}");
    }
    let l = resolve(
        &CatalogRef::new(p("ns/a"), VersionSelector::Digest(dg("ns/a", 1))),
        &s,
        0,
    )
    .unwrap()
    .lock;
    assert_eq!(
        l.entries.last().unwrap().constraint,
        Constraint::Digest(dg("ns/a", 1))
    );
}

#[test]
fn declarations_differing_only_in_role_resolve_the_same_in_any_order() {
    let mut wasm = spec(Constraint::Any);
    wasm.role = DepRole::WasmPlugin;
    let a = dep("ns/a", Constraint::Any);
    let b = DeclaredDep::path(p("ns/a"), wasm);
    let lock_for = |first: &DeclaredDep, second: &DeclaredDep| {
        let s = set([
            cand("ns/a", 1),
            cand("ns/r", 1)
                .depends_on(first.clone())
                .depends_on(second.clone()),
        ]);
        resolve(&r("ns/r"), &s, 0).unwrap()
    };
    let x = lock_for(&a, &b);
    assert_eq!(x, lock_for(&b, &a));
    assert_eq!(x.lock.entries.len(), 2);
}

#[test]
fn diamond_with_one_constraint_merges_required_by() {
    let s = set([
        cand("ns/root", 1)
            .depends_on(dep("ns/l", Constraint::Any))
            .depends_on(dep("ns/r", Constraint::Any)),
        cand("ns/l", 1).depends_on(dep("ns/c", Constraint::Any)),
        cand("ns/r", 1).depends_on(dep("ns/c", Constraint::Any)),
        cand("ns/c", 1),
        cand("ns/c", 2),
    ]);
    let l = resolve(&r("ns/root"), &s, 0).unwrap().lock;
    let order: Vec<&str> = l.entries.iter().map(|e| e.pin.path.as_str()).collect();
    assert_eq!(order, ["ns/c", "ns/l", "ns/r", "ns/root"]);
    assert_eq!(l.entries[0].pin.revision, rev(2));
    assert_eq!(l.entries[0].required_by, paths(&["ns/l", "ns/r"]));
}

#[test]
fn diamond_with_two_constraints_on_one_revision_keeps_one_entry_per_constraint() {
    let s = set([
        cand("ns/root", 1)
            .depends_on(dep("ns/l", Constraint::Any))
            .depends_on(dep("ns/r", Constraint::Any)),
        cand("ns/l", 1).depends_on(dep("ns/c", Constraint::Any)),
        cand("ns/r", 1).depends_on(dep("ns/c", Constraint::Revision(2))),
        cand("ns/c", 1),
        cand("ns/c", 2),
    ]);
    let l = resolve(&r("ns/root"), &s, 0).unwrap().lock;
    let c: Vec<_> = l
        .entries
        .iter()
        .filter(|e| e.pin.path == p("ns/c"))
        .collect();
    assert_eq!(c.len(), 2);
    assert!(
        c.iter().all(|e| e.pin.revision == rev(2)),
        "one revision per path"
    );
    // Ordered by the constraint's canonical JSON: "any" < {"revision":2}.
    assert_eq!(c[0].constraint, Constraint::Any);
    assert_eq!(c[0].required_by, paths(&["ns/l"]));
    assert_eq!(c[1].constraint, Constraint::Revision(2));
    assert_eq!(c[1].required_by, paths(&["ns/r"]));
    // Adjacent, and both before their dependents.
    assert_eq!(l.entries[0].pin.path, p("ns/c"));
    assert_eq!(l.entries[1].pin.path, p("ns/c"));
}

#[test]
fn diamond_with_constraints_selecting_different_revisions_is_a_conflict() {
    let s = set([
        cand("ns/root", 1)
            .depends_on(dep("ns/l", Constraint::Any))
            .depends_on(dep("ns/r", Constraint::Any)),
        cand("ns/l", 1).depends_on(dep("ns/c", Constraint::Revision(1))),
        cand("ns/r", 1).depends_on(dep("ns/c", Constraint::Any)),
        cand("ns/c", 1),
        cand("ns/c", 2),
    ]);
    let e = resolve(&r("ns/root"), &s, 0).unwrap_err();
    match &e {
        ResolveError::Conflict {
            path,
            first,
            second,
            first_by,
            second_by,
        } => {
            assert_eq!(path, &p("ns/c"));
            // l is walked before r (sorted declarations), so l's pin is first.
            assert_eq!((*first, *second), (rev(1), rev(2)));
            assert!(first_by.contains("ns/l@1"), "{first_by}");
            assert!(second_by.contains("ns/r@1"), "{second_by}");
        }
        other => panic!("{other}"),
    }
    assert!(e.to_string().contains("one revision per path"));
}

#[test]
fn a_dependency_on_another_revision_of_the_root_path_is_a_conflict() {
    let s = set([
        cand("ns/a", 2).depends_on(dep("ns/a", Constraint::Revision(1))),
        cand("ns/a", 1),
    ]);
    let e = resolve(&r("ns/a@2"), &s, 0).unwrap_err();
    assert!(matches!(e, ResolveError::Conflict { .. }), "{e}");
}

// ---------------------------------------------------------------------------
// Cycles
// ---------------------------------------------------------------------------

fn cycle_of(e: ResolveError) -> Vec<String> {
    match e {
        ResolveError::Cycle { cycle } => cycle.iter().map(|p| p.to_string()).collect(),
        other => panic!("expected a cycle, got {other}"),
    }
}

#[test]
fn a_self_loop_is_a_cycle() {
    let s = set([cand("ns/a", 1).depends_on(dep("ns/a", Constraint::Any))]);
    let e = resolve(&r("ns/a"), &s, 0).unwrap_err();
    assert!(e.to_string().contains("ns/a -> ns/a"), "{e}");
    assert_eq!(cycle_of(e), ["ns/a", "ns/a"]);
}

#[test]
fn a_two_cycle_is_reported_from_its_smallest_path() {
    let s = set([
        cand("ns/a", 1).depends_on(dep("ns/b", Constraint::Any)),
        cand("ns/b", 1).depends_on(dep("ns/a", Constraint::Any)),
    ]);
    // Whichever end is the root, the cycle reads the same.
    for root in ["ns/a", "ns/b"] {
        let e = resolve(&r(root), &s, 0).unwrap_err();
        assert_eq!(cycle_of(e), ["ns/a", "ns/b", "ns/a"], "root {root}");
    }
}

#[test]
fn a_long_cycle_is_reported_with_its_exact_path() {
    let s = set([
        cand("ns/root", 1).depends_on(dep("ns/n3", Constraint::Any)),
        cand("ns/n3", 1).depends_on(dep("ns/n4", Constraint::Any)),
        cand("ns/n4", 1).depends_on(dep("ns/n1", Constraint::Any)),
        cand("ns/n1", 1).depends_on(dep("ns/n5", Constraint::Any)),
        cand("ns/n5", 1).depends_on(dep("ns/n2", Constraint::Any)),
        cand("ns/n2", 1).depends_on(dep("ns/n3", Constraint::Any)),
    ]);
    let e = resolve(&r("ns/root"), &s, 0).unwrap_err();
    assert_eq!(
        cycle_of(e),
        ["ns/n1", "ns/n5", "ns/n2", "ns/n3", "ns/n4", "ns/n1"]
    );
}

#[test]
fn a_cycle_reachable_only_through_a_diamond_is_found() {
    // root → l → m, root → r → m, m → n → r: the cycle m → n → r → m exists only
    // because r is reached both from the root and from n.
    let s = set([
        cand("ns/root", 1)
            .depends_on(dep("ns/l", Constraint::Any))
            .depends_on(dep("ns/r", Constraint::Any)),
        cand("ns/l", 1).depends_on(dep("ns/m", Constraint::Any)),
        cand("ns/r", 1).depends_on(dep("ns/m", Constraint::Any)),
        cand("ns/m", 1).depends_on(dep("ns/n", Constraint::Any)),
        cand("ns/n", 1).depends_on(dep("ns/r", Constraint::Any)),
    ]);
    let e = resolve(&r("ns/root"), &s, 0).unwrap_err();
    assert_eq!(cycle_of(e), ["ns/m", "ns/n", "ns/r", "ns/m"]);
}

#[test]
fn a_diamond_without_a_cycle_is_not_mistaken_for_one() {
    let s = set([
        cand("ns/root", 1)
            .depends_on(dep("ns/a", Constraint::Any))
            .depends_on(dep("ns/b", Constraint::Any)),
        cand("ns/a", 1).depends_on(dep("ns/b", Constraint::Any)),
        cand("ns/b", 1),
    ]);
    let l = resolve(&r("ns/root"), &s, 0).unwrap().lock;
    let order: Vec<&str> = l.entries.iter().map(|e| e.pin.path.as_str()).collect();
    assert_eq!(order, ["ns/b", "ns/a", "ns/root"]);
    assert_eq!(l.entries[0].required_by, paths(&["ns/a", "ns/root"]));
}

#[test]
fn invokes_cycles_are_reported_not_refused() {
    // Recursive playbook: invokes itself.
    let s = set([cand("ns/a", 1).invokes(p("ns/a"))]);
    let res = resolve(&r("ns/a"), &s, 0).unwrap();
    assert_eq!(res.invokes_cycles, vec![paths(&["ns/a", "ns/a"])]);

    // Mixed: root DependsOn child, child Invokes root.
    let s = set([
        cand("ns/root", 1).depends_on(dep("ns/child", Constraint::Any)),
        cand("ns/child", 1).invokes(p("ns/root")),
    ]);
    let res = resolve(&r("ns/root"), &s, 0).unwrap();
    assert_eq!(
        res.invokes_cycles,
        vec![paths(&["ns/child", "ns/root", "ns/child"])]
    );
    assert_eq!(res.lock.entries.len(), 2, "Invokes edges are not pinned");

    // Two separate recursive components, reported sorted.
    let s = set([
        cand("ns/root", 1)
            .depends_on(dep("ns/x", Constraint::Any))
            .depends_on(dep("ns/b", Constraint::Any)),
        cand("ns/x", 1).invokes(p("ns/x")),
        cand("ns/b", 1).depends_on(dep("ns/c", Constraint::Any)),
        cand("ns/c", 1).invokes(p("ns/b")),
    ]);
    let res = resolve(&r("ns/root"), &s, 0).unwrap();
    assert_eq!(
        res.invokes_cycles,
        vec![paths(&["ns/b", "ns/c", "ns/b"]), paths(&["ns/x", "ns/x"])]
    );

    // An Invokes edge to a path outside the closure is ignored.
    let s = set([
        cand("ns/a", 1).invokes(p("ns/elsewhere")),
        cand("ns/elsewhere", 1),
    ]);
    let res = resolve(&r("ns/a"), &s, 0).unwrap();
    assert!(res.invokes_cycles.is_empty());
    assert_eq!(res.lock.entries.len(), 1);
}

// ---------------------------------------------------------------------------
// unresolvable and required failures
// ---------------------------------------------------------------------------

#[test]
fn templated_optional_and_remote_peer_dependencies_go_to_unresolvable_sorted() {
    let templated = DeclaredDep {
        target: DepTarget::Template("{{ ctx.selected_playbook }}".into()),
        spec: DependencySpec {
            templated: true,
            via: "step \"z\"".into(),
            ..spec(Constraint::Any)
        },
    };
    let peer = DeclaredDep {
        target: DepTarget::RemotePeer(SourceRef::parse("noetl://peer-1/ns/x@2").unwrap()),
        spec: DependencySpec {
            via: "step \"m\"".into(),
            ..spec(Constraint::Any)
        },
    };
    let optional = DeclaredDep {
        target: DepTarget::Path(p("ns/missing")),
        spec: DependencySpec {
            optional: true,
            via: "step \"a\"".into(),
            ..spec(range("^2"))
        },
    };
    let optional_yanked_only = DeclaredDep {
        target: DepTarget::Path(p("ns/gone")),
        spec: DependencySpec {
            optional: true,
            via: "step \"b\"".into(),
            ..spec(Constraint::Any)
        },
    };
    let s = set([
        cand("ns/root", 1)
            .depends_on(templated)
            .depends_on(peer)
            .depends_on(dep_at("ns/child", Constraint::Any, "step \"c\"")),
        cand("ns/child", 1)
            .depends_on(optional)
            .depends_on(optional_yanked_only),
        cand("ns/gone", 1).with_lifecycle(yanked()),
    ]);
    let l = resolve(&r("ns/root"), &s, 0).unwrap().lock;
    assert!(!l.is_complete());
    let got: Vec<(String, String, String, UnresolvedReason)> = l
        .unresolvable
        .iter()
        .map(|u| {
            (
                u.required_by.to_string(),
                u.location.clone(),
                u.constraint.clone(),
                u.reason,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "ns/child@1".into(),
                "step \"a\"".into(),
                "ns/missing@^2".into(),
                UnresolvedReason::OptionalMissing
            ),
            (
                "ns/child@1".into(),
                "step \"b\"".into(),
                "ns/gone".into(),
                UnresolvedReason::OptionalMissing
            ),
            (
                "ns/root@1".into(),
                "step \"m\"".into(),
                "noetl://peer-1/ns/x@2".into(),
                UnresolvedReason::RemotePeer
            ),
            (
                "ns/root@1".into(),
                "step \"z\"".into(),
                "{{ ctx.selected_playbook }}".into(),
                UnresolvedReason::Templated
            ),
        ]
    );
    // Excluded from the closure.
    let order: Vec<&str> = l.entries.iter().map(|e| e.pin.path.as_str()).collect();
    assert_eq!(order, ["ns/child", "ns/root"]);
}

#[test]
fn an_optional_dependency_that_resolves_is_locked() {
    let mut d = dep("ns/opt", Constraint::Any);
    d.spec.optional = true;
    let s = set([cand("ns/root", 1).depends_on(d), cand("ns/opt", 1)]);
    let l = resolve(&r("ns/root"), &s, 0).unwrap().lock;
    assert_eq!(l.entries.len(), 2);
    assert!(l.is_complete());
}

#[test]
fn a_required_dependency_that_fails_refuses_and_names_itself() {
    let cases: Vec<(Vec<Candidate>, Constraint)> = vec![
        (vec![], Constraint::Any), // nothing there
        (
            vec![cand("ns/dep", 1).with_lifecycle(yanked())],
            Constraint::Any,
        ), // only yanked
        (
            vec![cand("ns/dep", 1).with_lifecycle(Lifecycle::Draft)],
            range("*"),
        ), // only draft
        (vec![cand("ns/dep", 1).archived()], Constraint::Revision(1)), // archived
        (vec![cand("ns/dep", 1)], Constraint::Revision(0)), // revision 0
        (vec![cand("ns/dep", 1)], Constraint::Tag("Bad".into())), // invalid tag
    ];
    for (deps, c) in cases {
        let mut cs = deps;
        cs.push(cand("ns/root", 1).depends_on(dep_at("ns/dep", c.clone(), "step \"q\"")));
        let e = resolve(&r("ns/root"), &set(cs), 0).unwrap_err();
        match &e {
            ResolveError::RequiredDependency {
                required_by,
                location,
                target,
                ..
            } => {
                assert_eq!(required_by.to_string(), "ns/root@1");
                assert_eq!(location, "step \"q\"");
                assert!(target.starts_with("ns/dep"), "{target}");
            }
            other => panic!("{c:?}: {other}"),
        }
        assert!(e.to_string().contains("step \"q\""), "{e}");
    }
}

#[test]
fn archived_revisions_never_resolve_even_by_revision_or_digest() {
    let s = set([cand("ns/a", 1).archived(), cand("ns/a", 2)]);
    for root in [
        r("ns/a@1"),
        CatalogRef::new(p("ns/a"), VersionSelector::Digest(dg("ns/a", 1))),
    ] {
        let e = resolve(&root, &s, 0).unwrap_err();
        assert!(e.to_string().contains("archived"), "{e}");
    }
}

#[test]
fn yanked_and_draft_pins_still_resolve_by_revision_and_digest() {
    let s = set([
        cand("ns/root", 1)
            .depends_on(dep("ns/y", Constraint::Revision(1)))
            .depends_on(dep("ns/d", Constraint::Digest(dg("ns/d", 1))))
            .depends_on(dep("ns/p", range("^1"))),
        cand("ns/y", 1).with_lifecycle(yanked()),
        cand("ns/d", 1).with_lifecycle(Lifecycle::Draft),
        cand("ns/p", 1)
            .with_semver(semver("1.0.0"))
            .with_lifecycle(deprecated()),
    ]);
    let l = resolve(&r("ns/root"), &s, 0).unwrap().lock;
    assert_eq!(l.entries.len(), 4);
}

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

fn chain(n: usize) -> CandidateSet {
    (0..n)
        .map(|i| {
            let c = cand(&format!("ns/n{i:03}"), 1);
            if i + 1 < n {
                c.depends_on(dep(&format!("ns/n{:03}", i + 1), Constraint::Any))
            } else {
                c
            }
        })
        .collect()
}

#[test]
fn the_documented_default_limits() {
    assert_eq!(DEFAULT_MAX_NODES, 4096);
    assert_eq!(DEFAULT_MAX_DEPTH, 32);
    assert_eq!(
        ResolveLimits::default(),
        ResolveLimits {
            max_nodes: 4096,
            max_depth: 32
        }
    );
}

#[test]
fn the_node_cap_is_enforced() {
    let s = chain(5);
    let at = |max_nodes| {
        Resolver::new(ResolveLimits {
            max_nodes,
            max_depth: 100,
        })
        .resolve(&r("ns/n000"), &s, 0)
    };
    assert!(at(5).is_ok());
    assert_eq!(at(4).unwrap_err(), ResolveError::TooManyNodes { limit: 4 });
    assert_eq!(at(0).unwrap_err(), ResolveError::TooManyNodes { limit: 0 });
}

#[test]
fn the_depth_cap_is_the_longest_chain() {
    // 33 nodes = a 32-edge chain: exactly at the default limit.
    assert!(resolve(&r("ns/n000"), &chain(33), 0).is_ok());
    assert_eq!(
        resolve(&r("ns/n000"), &chain(34), 0).unwrap_err(),
        ResolveError::TooDeep {
            depth: 33,
            limit: 32
        }
    );
    // The longest chain counts, not the first one walked: root → a (short) and
    // root → b → c → d.
    let s = set([
        cand("ns/root", 1)
            .depends_on(dep("ns/a", Constraint::Any))
            .depends_on(dep("ns/b", Constraint::Any)),
        cand("ns/a", 1).depends_on(dep("ns/d", Constraint::Any)),
        cand("ns/b", 1).depends_on(dep("ns/c", Constraint::Any)),
        cand("ns/c", 1).depends_on(dep("ns/d", Constraint::Any)),
        cand("ns/d", 1),
    ]);
    let lim = |max_depth| {
        Resolver::new(ResolveLimits {
            max_nodes: 100,
            max_depth,
        })
        .resolve(&r("ns/root"), &s, 0)
    };
    assert!(lim(3).is_ok());
    assert_eq!(
        lim(2).unwrap_err(),
        ResolveError::TooDeep { depth: 3, limit: 2 }
    );
}

// ---------------------------------------------------------------------------
// Determinism
// ---------------------------------------------------------------------------

#[test]
fn input_order_does_not_change_the_lock_bytes() {
    let build = |reverse: bool| {
        let mut root = cand("ns/root", 1);
        let mut deps = vec![
            dep("ns/c", Constraint::Any),
            dep("ns/a", Constraint::Any),
            dep_at("ns/b", Constraint::Revision(1), "x"),
            dep_at("ns/b", Constraint::Revision(1), "y"),
        ];
        let mut cands = vec![
            cand("ns/a", 1).depends_on(dep("ns/b", Constraint::Revision(1))),
            cand("ns/b", 2),
            cand("ns/b", 1),
            cand("ns/c", 1).depends_on(dep("ns/b", Constraint::Revision(1))),
        ];
        if reverse {
            deps.reverse();
            cands.reverse();
        }
        root.dependencies = deps;
        cands.push(root);
        if reverse {
            cands.rotate_left(2);
        }
        set(cands)
    };
    let a = resolve(&r("ns/root"), &build(false), 7).unwrap();
    let b = resolve(&r("ns/root"), &build(true), 7).unwrap();
    assert_eq!(
        a.lock.to_canonical_json().unwrap(),
        b.lock.to_canonical_json().unwrap()
    );
    assert_eq!(a.lock.digest().unwrap(), b.lock.digest().unwrap());
}
