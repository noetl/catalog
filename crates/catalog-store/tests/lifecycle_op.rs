//! **The c1 `Lifecycle` op in the store** (design/unified-catalog.md §2.3, §3.2, §3.4,
//! §3.5; roadmap PR 11).
//!
//! * `transition_lifecycle` accepts exactly what `Lifecycle::can_transition_to`
//!   allows (the full table over Draft, Published, Deprecated{None},
//!   Deprecated{Some}, Yanked), refuses everything else with `invalid state:`, and a
//!   refusal appends nothing;
//! * the v1 folds (`versions`, `latest`, `resources_of_type`) and the PR 9 / PR 10
//!   checks ignore lifecycle ops: nothing is hidden, duplicated, un-archived or
//!   freed;
//! * `revisions()` shows the folded lifecycle next to a distinct `archived` flag,
//!   including archived revisions, and survives a reopen with the gate on or off.
//!
//! "Nothing was appended" is proved by **sequence arithmetic** as in
//! `version_immutability.rs`: each dataset's engine assigns a contiguous sequence, so
//! two probe registrations with nothing appended in between are exactly
//! [`PROBE_WIDTH`] apart.

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{
    canonical_digest, CatalogError, CatalogRef, Digest, DigestStatus, Entity, Lifecycle,
    RevisionView, VersionMeta,
};
use catalog_store::{CatalogStore, StoreConfig};
use std::path::Path;

const AT: i64 = 1_760_000_000_000_000;
const ACTOR: &str = "token:admin";
/// A probe registration appends a forward row and its type-index row.
const PROBE_WIDTH: u64 = 2;

fn open(root: &Path, v2: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2)).expect("open")
}

fn entity(path: &str, version: u32, content: Option<&str>) -> Entity {
    let body = content.map(str::to_string);
    Entity {
        resource_type: "playbook".into(),
        path: path.into(),
        version,
        entity_id: i64::from(version) + 100,
        content_sha256: Digest::sha256(
            body.clone()
                .unwrap_or_else(|| format!("{path}@{version}"))
                .as_bytes(),
        )
        .hex()
        .to_string(),
        content: body,
        archived_at: None,
        meta: None,
    }
}

fn probe(s: &mut CatalogStore, n: &mut u32) -> u64 {
    *n += 1;
    s.register(entity(&format!("probe/{n}"), 1, None))
        .expect("probe")
}

fn states() -> Vec<Lifecycle> {
    vec![
        Lifecycle::Draft,
        Lifecycle::Published,
        Lifecycle::Deprecated { replacement: None },
        Lifecycle::Deprecated {
            replacement: Some(CatalogRef::parse("t/p@2").unwrap()),
        },
        Lifecycle::Yanked {
            reason: "CVE-2026-1".into(),
        },
    ]
}

fn transition(
    s: &mut CatalogStore,
    path: &str,
    version: u32,
    to: Lifecycle,
) -> Result<u64, CatalogError> {
    s.transition_lifecycle(path, version, to, None, ACTOR.into(), AT)
}

fn lifecycle_of(s: &CatalogStore, path: &str, version: u32) -> Lifecycle {
    s.revision(path, version)
        .expect("revision")
        .expect("registered")
        .lifecycle
}

/// Append a `Lifecycle { to: Draft }` op straight through the c1 engine, bypassing
/// `transition_lifecycle`. `Draft` is unreachable through this PR's API — every
/// revision starts `Published` (the §3.5 upcast) and `Published → Draft` is illegal;
/// only PR 12's publish will record a Draft — so this reproduces the record a future
/// writer would leave, to test the transitions out of it. The store must be closed.
fn seed_draft(root: &Path, path: &str, version: u32) {
    use catalog_store::{EntityDataset, EntityOp, EntityOpKind};
    use ehdb_l0::{Dataset, FlushPolicy, L0Config, L0Engine, LocalFsSubstrate};
    let name = EntityDataset::NAME;
    let cfg = L0Config::for_dataset(name, root.join(name))
        .with_shard_count(1)
        .with_seal_max_age(Some(catalog_store::store::SEAL_MAX_AGE))
        .with_flush(FlushPolicy::EveryAppend);
    let sub = std::sync::Arc::new(
        LocalFsSubstrate::new(root.join(name).join("substrate")).expect("substrate"),
    );
    let mut eng = L0Engine::<EntityDataset>::open(cfg, sub).expect("engine");
    eng.append_writer_assigned(EntityOp {
        op_seq: 0,
        path: path.into(),
        version,
        op: EntityOpKind::Lifecycle {
            to: Lifecycle::Draft,
            at: AT - 1,
            reason: None,
            actor: "token:publish".into(),
        },
        actor: None,
    })
    .expect("seed draft");
}

/// Drive `(path, 1)` of a fresh store into `from`, using only legal transitions from
/// the `Published` upcast (or the seeded Draft). Returns the (re)opened store.
fn store_in(root: &Path, path: &str, from: &Lifecycle) -> CatalogStore {
    let mut s = open(root, true);
    s.register(entity(path, 1, Some("k: v\n")))
        .expect("register");
    match from {
        Lifecycle::Draft => {
            drop(s);
            seed_draft(root, path, 1);
            s = open(root, true);
        }
        Lifecycle::Published => {}
        Lifecycle::Deprecated { .. } | Lifecycle::Yanked { .. } => {
            transition(&mut s, path, 1, from.clone()).expect("drive");
        }
    }
    assert_eq!(&lifecycle_of(&s, path, 1), from, "driven into {from}");
    s
}

/// **The lifecycle transition table.** Every `(from, to)` over the five
/// representative states: the store accepts exactly what `can_transition_to`
/// allows, a refusal is `InvalidState` and appends nothing to c1, an acceptance
/// appends exactly one op and becomes the folded lifecycle.
#[test]
fn the_store_accepts_exactly_the_legal_transitions() {
    let mut checked = 0;
    let mut accepted = 0;
    for (i, from) in states().into_iter().enumerate() {
        for (j, to) in states().into_iter().enumerate() {
            let dir = tempfile::tempdir().expect("tempdir");
            let path = format!("t/p{i}{j}");
            let mut s = store_in(dir.path(), &path, &from);
            let mut n = 0;
            let before = probe(&mut s, &mut n);
            let got = transition(&mut s, &path, 1, to.clone());
            let after = probe(&mut s, &mut n);
            let want = from.can_transition_to(&to);
            match got {
                Ok(seq) => {
                    assert!(want, "{from} -> {to} must be refused");
                    assert_eq!(after - before, PROBE_WIDTH + 1, "exactly one op appended");
                    assert!(before < seq && seq < after);
                    assert_eq!(lifecycle_of(&s, &path, 1), to);
                    accepted += 1;
                }
                Err(e) => {
                    assert!(!want, "{from} -> {to} must be accepted: {e}");
                    assert!(matches!(e, CatalogError::InvalidState(_)), "{e:?}");
                    assert!(
                        e.to_string()
                            .starts_with("invalid state: lifecycle transition refused"),
                        "{e}"
                    );
                    assert_eq!(after - before, PROBE_WIDTH, "a refusal appends nothing");
                    assert_eq!(lifecycle_of(&s, &path, 1), from, "unchanged");
                }
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 25, "denominator: 5 x 5");
    // Draft→Published, Published→Deprecated×2, Published→Yanked,
    // Deprecated×2→Yanked, Deprecated×2→Published.
    assert_eq!(accepted, 8);
}

#[test]
fn yanked_is_terminal_and_self_transitions_are_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    s.register(entity("t/y", 1, None)).expect("register");

    let e = transition(&mut s, "t/y", 1, Lifecycle::Published).expect_err("self");
    assert!(e.to_string().contains("self-transitions"), "{e}");
    let e = transition(&mut s, "t/y", 1, Lifecycle::Draft).expect_err("published -> draft");
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e}");

    let dep = Lifecycle::Deprecated { replacement: None };
    transition(&mut s, "t/y", 1, dep.clone()).expect("deprecate");
    let e = transition(
        &mut s,
        "t/y",
        1,
        Lifecycle::Deprecated {
            replacement: Some(CatalogRef::parse("t/y@2").unwrap()),
        },
    )
    .expect_err("deprecated -> deprecated with a new replacement is a self-transition");
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e}");

    let y = Lifecycle::yanked("bad").unwrap();
    transition(&mut s, "t/y", 1, y.clone()).expect("yank");
    for to in states() {
        let e = transition(&mut s, "t/y", 1, to.clone()).expect_err("terminal");
        assert!(e.to_string().contains("yanked is terminal"), "{to}: {e}");
    }
    // Neither archive nor restore un-yanks it. (Changed in PR 12: restore of a
    // yanked revision is now refused outright, design §2.3, instead of appending a
    // `Restored` op that left the yank in place.)
    s.archive("t/y", 1, AT).expect("archive");
    let e = s
        .restore("t/y", 1)
        .expect_err("PR 12: restore of a yank is refused");
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e}");
    assert_eq!(lifecycle_of(&s, "t/y", 1), y);
}

#[test]
fn an_unknown_revision_is_not_found_and_appends_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    s.register(entity("t/n", 1, None)).expect("register");
    let mut n = 0;
    let before = probe(&mut s, &mut n);
    for (path, version) in [("t/n", 2), ("t/never", 1), ("t/n", 0)] {
        let e = transition(&mut s, path, version, Lifecycle::yanked("x").unwrap())
            .expect_err("unknown");
        assert!(matches!(e, CatalogError::NotFound(_)), "{e:?}");
        assert!(e.to_string().starts_with("not found:"), "{e}");
        assert!(e.to_string().contains(&format!("version {version}")), "{e}");
    }
    assert_eq!(probe(&mut s, &mut n) - before, PROBE_WIDTH);
}

#[test]
fn invalid_actor_reason_at_or_target_is_refused_and_appends_nothing() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    s.register(entity("t/a", 1, None)).expect("register");
    let mut n = 0;
    let before = probe(&mut s, &mut n);
    let dep = || Lifecycle::Deprecated { replacement: None };
    let cases: Vec<(&str, Result<u64, CatalogError>)> = vec![
        (
            "empty actor",
            s.transition_lifecycle("t/a", 1, dep(), None, String::new(), AT),
        ),
        (
            "blank actor",
            s.transition_lifecycle("t/a", 1, dep(), None, " \t\n".into(), AT),
        ),
        (
            "long actor",
            s.transition_lifecycle("t/a", 1, dep(), None, "a".repeat(257), AT),
        ),
        (
            "control char",
            s.transition_lifecycle("t/a", 1, dep(), None, "token:\u{7}x".into(), AT),
        ),
        (
            "blank reason",
            s.transition_lifecycle("t/a", 1, dep(), Some("  ".into()), ACTOR.into(), AT),
        ),
        (
            "long reason",
            s.transition_lifecycle("t/a", 1, dep(), Some("r".repeat(1025)), ACTOR.into(), AT),
        ),
        (
            "negative at",
            s.transition_lifecycle("t/a", 1, dep(), None, ACTOR.into(), -1),
        ),
        (
            "empty yank reason",
            s.transition_lifecycle(
                "t/a",
                1,
                Lifecycle::Yanked {
                    reason: String::new(),
                },
                None,
                ACTOR.into(),
                AT,
            ),
        ),
        (
            "synthetic path",
            s.transition_lifecycle("\u{1}type/playbook", 1, dep(), None, ACTOR.into(), AT),
        ),
    ];
    assert_eq!(cases.len(), 9, "denominator");
    for (what, r) in cases {
        let e = r.expect_err(what);
        assert!(
            matches!(e, CatalogError::InvalidIdentifier(_)),
            "{what}: {e:?} (400 class, like every other caller-input refusal)"
        );
    }
    assert_eq!(probe(&mut s, &mut n) - before, PROBE_WIDTH);
    assert_eq!(lifecycle_of(&s, "t/a", 1), Lifecycle::Published);
    // At the bounds it is accepted (256-byte actor, 1024-byte reason).
    s.transition_lifecycle("t/a", 1, dep(), Some("r".repeat(1024)), "a".repeat(256), 0)
        .expect("at the bounds");
}

/// **ASSUMPTION:** archive and lifecycle are independent axes. An archived revision
/// may change lifecycle; archive and restore never erase or reset it.
#[test]
fn archived_revisions_change_lifecycle_and_archive_restore_keep_it() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    s.register(entity("t/ar", 1, None)).expect("register");
    s.register(entity("t/ar", 2, None)).expect("register");

    let dep = Lifecycle::Deprecated {
        replacement: Some(CatalogRef::parse("t/ar@2").unwrap()),
    };
    transition(&mut s, "t/ar", 1, dep.clone()).expect("deprecate");
    s.archive("t/ar", 1, AT + 5).expect("archive");
    let v = s.revision("t/ar", 1).unwrap().unwrap();
    assert!(v.archived && v.archived_at == Some(AT + 5));
    assert_eq!(v.lifecycle, dep, "archive keeps the lifecycle");

    // Transition while archived.
    let y = Lifecycle::yanked("superseded").unwrap();
    transition(&mut s, "t/ar", 1, y.clone()).expect("an archived revision may be yanked");
    let v = s.revision("t/ar", 1).unwrap().unwrap();
    assert!(v.archived);
    assert_eq!(v.lifecycle, y, "never shown as anything but its lifecycle");

    // Changed in PR 12 (design §2.3): restoring a yanked revision is refused, so it
    // stays archived and yanked (PR 11 appended the `Restored` op and kept the yank).
    let e = s
        .restore("t/ar", 1)
        .expect_err("PR 12 refuses restore of a yank");
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e}");
    let v = s.revision("t/ar", 1).unwrap().unwrap();
    assert!(v.archived && v.archived_at == Some(AT + 5));
    assert_eq!(v.lifecycle, y, "the yank is kept");

    // An archived, never-transitioned revision is archived + Published, not Yanked.
    s.archive("t/ar", 2, AT + 6).expect("archive v2");
    let v = s.revision("t/ar", 2).unwrap().unwrap();
    assert!(v.archived);
    assert_eq!(v.lifecycle, Lifecycle::Published);
}

/// v1 reads are unchanged by lifecycle ops: nothing hidden, duplicated or
/// un-archived (a yanked revision still appears; lifecycle-aware resolution is
/// PR 19).
#[test]
fn v1_reads_are_unchanged_by_lifecycle_ops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    for v in 1..=3 {
        s.register(entity("t/v1", v, Some(&format!("v: {v}\n"))))
            .expect("register");
    }
    s.archive("t/v1", 1, AT).expect("archive v1");
    let snapshot = |s: &CatalogStore| {
        (
            s.versions("t/v1").expect("versions"),
            s.latest("t/v1").expect("latest"),
            s.resources_of_type("playbook").expect("listing"),
        )
    };
    let before = snapshot(&s);
    assert_eq!(
        before.0.iter().map(|e| e.version).collect::<Vec<_>>(),
        [2, 3]
    );
    assert_eq!(before.1.as_ref().map(|e| e.version), Some(3));

    // Every version gets lifecycle ops, including the archived one and the latest.
    transition(&mut s, "t/v1", 1, Lifecycle::yanked("old").unwrap()).expect("yank v1");
    transition(
        &mut s,
        "t/v1",
        2,
        Lifecycle::Deprecated { replacement: None },
    )
    .expect("dep v2");
    transition(&mut s, "t/v1", 2, Lifecycle::Published).expect("undeprecate v2");
    transition(&mut s, "t/v1", 3, Lifecycle::yanked("bad").unwrap()).expect("yank v3");
    s.tick().expect("tick");

    assert_eq!(snapshot(&s), before, "v1 reads unchanged, gate on");
    drop(s);
    let s = open(dir.path(), false);
    assert_eq!(
        snapshot(&s),
        before,
        "v1 reads unchanged after a reopen, gate off"
    );

    // The v2 view shows what the v1 reads do not.
    let views = s.revisions("t/v1").expect("revisions");
    let got: Vec<(u32, &str, bool)> = views
        .iter()
        .map(|v| (v.entity.version, v.lifecycle.state(), v.archived))
        .collect();
    assert_eq!(
        got,
        [
            (1, "yanked", true),
            (2, "published", false),
            (3, "yanked", false)
        ]
    );
}

#[test]
fn revisions_include_archived_with_the_flag_sorted_by_version_with_digest_status() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    // Registered out of version order; v2 has no body; v3 carries meta.
    s.register(entity("t/r", 3, Some("v: 3\n")).with_meta())
        .expect("v3");
    s.register(entity("t/r", 1, Some("b: 2\na: 1\n")))
        .expect("v1");
    s.register(entity("t/r", 2, None)).expect("v2");
    s.archive("t/r", 2, AT).expect("archive v2");

    let views = s.revisions("t/r").expect("revisions");
    assert_eq!(views.len(), 3, "archived revisions are included");
    assert_eq!(
        views.iter().map(|v| v.entity.version).collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(views[0].digest_status, DigestStatus::Computed);
    assert_eq!(
        views[0].canonical_digest,
        Some(canonical_digest("a: 1\nb: 2\n").unwrap())
    );
    assert_eq!(views[1].digest_status, DigestStatus::LegacyRawOnly);
    assert_eq!(views[1].canonical_digest, None);
    assert!(views[1].archived && views[1].archived_at == Some(AT));
    assert_eq!(
        views[1].lifecycle,
        Lifecycle::Published,
        "archived is not yanked"
    );
    assert_eq!(views[2].digest_status, DigestStatus::Meta);
    assert_eq!(
        views[2].canonical_digest,
        Some(Digest::sha256(b"meta digest"))
    );
    assert!(views.iter().all(|v| v.lifecycle == Lifecycle::Published));
    // `versions()` still drops the archived one.
    assert_eq!(s.versions("t/r").unwrap().len(), 2);
    assert!(s.revisions("t/none").expect("empty").is_empty());
    assert_eq!(s.revision("t/r", 9).expect("none"), None);
}

/// A yank never frees a `(path, version)` (PR 9) or a path's type (PR 10).
#[test]
fn immutability_and_single_type_checks_ignore_lifecycle_ops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let original = entity("t/imm", 1, Some("v: 1\n"));
    let seq = s.register(original.clone()).expect("register");
    transition(&mut s, "t/imm", 1, Lifecycle::yanked("bad").unwrap()).expect("yank");
    s.archive("t/imm", 1, AT).expect("archive");

    // PR 9: a same-hash replay is still the no-op returning the ORIGINAL seq…
    let mut n = 0;
    let before = probe(&mut s, &mut n);
    assert_eq!(s.register(original.clone()).expect("replay"), seq);
    // …and different content is still refused.
    let e = s
        .register(entity("t/imm", 1, Some("v: changed\n")))
        .expect_err("immutable");
    assert!(e.to_string().starts_with("already exists:"), "{e}");
    // PR 10: another type is still refused, though the only version is yanked AND
    // archived.
    let mut other = entity("t/imm", 2, None);
    other.resource_type = "credential".into();
    let e = s.register(other).expect_err("type conflict");
    assert!(
        e.to_string()
            .starts_with("already exists: resource type conflict"),
        "{e}"
    );
    assert_eq!(
        probe(&mut s, &mut n) - before,
        PROBE_WIDTH,
        "nothing appended"
    );
    // The recorded entity is untouched.
    assert_eq!(s.revision("t/imm", 1).unwrap().unwrap().entity, original);
}

/// Gate-on store with meta and lifecycle ops; dropped and reopened with the gate on
/// and with it OFF (the reader release reads v2 records whatever the gate says):
/// identical views.
#[test]
fn meta_and_lifecycle_ops_survive_a_reopen_with_the_gate_on_or_off() {
    let dir = tempfile::tempdir().expect("tempdir");
    let views = {
        let mut s = open(dir.path(), true);
        s.register(entity("t/d", 1, Some("v: 1\n")).with_meta())
            .expect("meta");
        s.register(entity("t/d", 2, None)).expect("v1 shape");
        transition(
            &mut s,
            "t/d",
            1,
            Lifecycle::Deprecated {
                replacement: Some(CatalogRef::parse("t/d@2").unwrap()),
            },
        )
        .expect("deprecate");
        transition(&mut s, "t/d", 2, Lifecycle::yanked("bad").unwrap()).expect("yank");
        s.archive("t/d", 2, AT).expect("archive");
        s.tick().expect("tick");
        s.revisions("t/d").expect("views")
    };
    assert_eq!(views.len(), 2);
    assert_eq!(views[0].entity.meta, Some(meta()));
    for gate in [true, false] {
        let s = open(dir.path(), gate);
        assert_eq!(s.revisions("t/d").expect("views"), views, "gate={gate}");
        assert_eq!(
            s.revision("t/d", 1).unwrap().as_ref(),
            Some(&views[0]),
            "gate={gate}"
        );
    }
}

fn meta() -> VersionMeta {
    let mut m = VersionMeta::new(Digest::sha256(b"meta digest"), MEDIA_TYPE_PLAYBOOK);
    m.source = Some("api".into());
    m
}

trait WithMeta {
    fn with_meta(self) -> Self;
}

impl WithMeta for Entity {
    fn with_meta(mut self) -> Self {
        self.meta = Some(meta());
        self
    }
}

// Keep `RevisionView` in the import list meaningful: the store returns exactly the
// pure model fold.
#[test]
fn revisions_are_the_model_fold_of_the_revision_ops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), true);
    let e = entity("t/f", 1, Some("k: v\n"));
    s.register(e.clone()).expect("register");
    assert_eq!(
        s.revisions("t/f").unwrap(),
        vec![RevisionView::upcast(e)],
        "no ops after the registration: the plain upcast"
    );
}
