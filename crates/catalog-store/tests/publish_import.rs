//! **Publish + internal import** (design/unified-catalog.md §2.3, §3.1, §3.4;
//! roadmap PR 12): the v2 gate, revision allocation, dedup by canonical digest per
//! path, semver uniqueness, the import matrix, the PR 9 / PR 10 rules, Restored
//! refused on a yanked revision, reopen durability and the v1.0.1 fixture.
//!
//! The crash-between-rows repair is simulated in `src/store.rs`'s unit tests (it
//! needs the private row builder); `tick_repair.rs` covers the healthy cases.

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{
    canonical_digest, Attribute, AttributeValue, CatalogError, Digest, Entity, EntityRef,
    Lifecycle, Provenance, PublishRequest, Relation, RelationKind, ResourceType, TypeConflict,
};
use catalog_store::{CatalogStore, StoreConfig};
use std::path::{Path, PathBuf};

const A: &str = "kind: Playbook\nname: a\n";
const B: &str = "kind: Playbook\nname: b\n";
const C: &str = "kind: Playbook\nname: c\n";

fn open(root: &Path, v2: Option<bool>) -> CatalogStore {
    let cfg = StoreConfig::new(root);
    let cfg = match v2 {
        Some(on) => cfg.with_v2_writes(on),
        None => cfg,
    };
    CatalogStore::open(&cfg).expect("open")
}

fn req(path: &str, body: &str, semver: Option<&str>) -> PublishRequest {
    let r = PublishRequest::new("playbook", path, body, MEDIA_TYPE_PLAYBOOK, "token:publish")
        .expect("digestable")
        .with_entity_id(9);
    match semver {
        Some(v) => r.with_semver(semver::Version::parse(v).unwrap()),
        None => r,
    }
}

fn sv(v: &str) -> semver::Version {
    semver::Version::parse(v).unwrap()
}

fn v1_entity(path: &str, version: u32, body: &str, rt: &str) -> Entity {
    Entity {
        resource_type: rt.into(),
        path: path.into(),
        version,
        entity_id: 1,
        content: Some(body.into()),
        content_sha256: Digest::sha256(body.as_bytes()).hex().to_string(),
        archived_at: None,
        meta: None,
    }
}

/// One probe write per dataset; returns each probe's first sequence.
#[derive(Debug, Clone, Copy)]
struct Seqs([u64; 4]);

fn probes(s: &mut CatalogStore, n: &mut u32) -> Seqs {
    *n += 1;
    let p = format!("probe/{n}");
    Seqs([
        s.register(v1_entity(&p, 1, "probe: 1\n", "playbook"))
            .expect("c1"),
        s.assert_relation(Relation::new(
            EntityRef::pinned("playbook", &p, 1),
            EntityRef::latest("playbook", "probe/target"),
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

/// Every dataset advanced by exactly one probe's width (2): nothing else appended.
fn assert_nothing_appended(before: Seqs, after: Seqs, what: &str) {
    for (i, ds) in ["c1", "c2", "c3", "c4"].iter().enumerate() {
        assert_eq!(
            after.0[i] - before.0[i],
            2,
            "{what}: {ds} must have no row appended"
        );
    }
}

fn assert_already_exists(e: CatalogError) -> String {
    assert!(matches!(e, CatalogError::AlreadyExists(_)), "{e:?}");
    e.to_string()
}

#[test]
fn with_v2_writes_off_publish_and_import_are_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    for (i, gate) in [None, Some(false)].into_iter().enumerate() {
        let mut s = open(&dir.path().join(i.to_string()), gate);
        assert!(!s.v2_writes_enabled());
        let mut n = 0;
        let before = probes(&mut s, &mut n);
        for (what, r) in [
            ("a publish", s.publish(req("g/p", A, Some("1.0.0")))),
            ("an import", s.import(req("g/p", A, None), 1)),
            // Even an invalid request gets the gate's answer first.
            ("an import", s.import(req("g/p", A, None), 0)),
        ] {
            let e = r.expect_err("gate off");
            assert!(matches!(e, CatalogError::InvalidIdentifier(_)));
            let msg = e.to_string();
            assert!(
                msg.starts_with(&format!("invalid identifier: v2 write refused: {what}"))
                    && msg.contains("CATALOG_V2_WRITES"),
                "{msg}"
            );
        }
        assert_nothing_appended(before, probes(&mut s, &mut n), "gate off");
        assert!(s.versions("g/p").unwrap().is_empty());
        assert!(s
            .paths_with_digest(&canonical_digest(A).unwrap())
            .unwrap()
            .is_empty());
        assert_eq!(s.revision_by_semver("g/p", &sv("1.0.0")).unwrap(), None);
    }
}

#[test]
fn publish_dedups_per_path_and_allocates_the_next_revision() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    let mut n = 0;
    let first = s.publish(req("d/one", A, None)).unwrap();
    assert_eq!((first.revision, first.deduplicated), (1, false));
    assert_eq!(first.canonical_digest, canonical_digest(A).unwrap());

    let before = probes(&mut s, &mut n);
    let again = s.publish(req("d/one", A, None)).unwrap();
    assert_eq!(again.revision, 1);
    assert!(again.deduplicated);
    assert_eq!(again.op_seq, first.op_seq, "the original forward op_seq");
    assert_nothing_appended(before, probes(&mut s, &mut n), "dedup");

    let second = s.publish(req("d/one", B, None)).unwrap();
    assert_eq!((second.revision, second.deduplicated), (2, false));

    // Same content at a second path: a revision there too; the digest index lists both.
    assert_eq!(s.publish(req("d/two", A, None)).unwrap().revision, 1);
    assert_eq!(
        s.paths_with_digest(&canonical_digest(A).unwrap()).unwrap(),
        vec![("d/one".to_string(), 1), ("d/two".to_string(), 1)]
    );

    let views = s.revisions("d/one").unwrap();
    assert_eq!(views.len(), 2);
    assert_eq!(
        views[0].lifecycle,
        Lifecycle::Published,
        "no initial lifecycle row"
    );
    assert_eq!(
        views[0].entity.meta.as_ref().unwrap().canonical_digest,
        first.canonical_digest
    );
    assert_eq!(views[0].entity.entity_id, 9);
    assert_eq!(s.resources_of_type("playbook").unwrap()[0], "d/one");
}

fn yank(s: &mut CatalogStore, path: &str, rev: u32) {
    s.transition_lifecycle(
        path,
        rev,
        Lifecycle::yanked("cve").unwrap(),
        None,
        "t".into(),
        2,
    )
    .unwrap();
}

#[test]
fn legacy_revisions_dedup_but_yanked_and_archived_ones_are_republished_as_new_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    s.register(v1_entity("l/p", 5, A, "playbook")).unwrap();
    // Different content: max(5) + 1.
    assert_eq!(s.publish(req("l/p", B, None)).unwrap().revision, 6);
    // Content identical to the legacy v1 revision: dedup returns it.
    let d = s.publish(req("l/p", A, None)).unwrap();
    assert_eq!((d.revision, d.deduplicated), (5, true));

    // A legacy-archived revision is unresolvable (§2.2): a new revision.
    s.archive("l/p", 6, 1).unwrap();
    let d = s.publish(req("l/p", B, None)).unwrap();
    assert_eq!((d.revision, d.deduplicated), (7, false), "archived: new");
    assert!(s.publish(req("l/p", B, None)).unwrap().deduplicated);
    // Restored counts again; of several holders the highest wins.
    s.restore("l/p", 6).unwrap();
    assert_eq!(s.publish(req("l/p", B, None)).unwrap().revision, 7);

    // A yanked revision is republished as a new revision (§2.3) …
    yank(&mut s, "l/p", 7);
    let d = s.publish(req("l/p", B, None)).unwrap();
    assert_eq!(
        (d.revision, d.deduplicated),
        (6, true),
        "restored 6 holds B"
    );
    assert_eq!(s.publish(req("l/p", C, None)).unwrap().revision, 8);
    yank(&mut s, "l/p", 8);
    let d = s.publish(req("l/p", C, None)).unwrap();
    assert_eq!((d.revision, d.deduplicated), (9, false), "yanked: new");
    assert!(s.publish(req("l/p", C, None)).unwrap().deduplicated);
    // A deprecated revision still dedups.
    s.transition_lifecycle(
        "l/p",
        9,
        Lifecycle::Deprecated { replacement: None },
        None,
        "t".into(),
        3,
    )
    .unwrap();
    assert_eq!(s.publish(req("l/p", C, None)).unwrap().revision, 9);

    // … but a yanked revision's semver label is never reused.
    let d = "kind: Playbook\nname: d\n";
    assert_eq!(
        s.publish(req("l/p", d, Some("1.0.0"))).unwrap().revision,
        10
    );
    yank(&mut s, "l/p", 10);
    assert_already_exists(s.publish(req("l/p", d, Some("1.0.0"))).unwrap_err());
    assert_eq!(s.publish(req("l/p", d, None)).unwrap().revision, 11);
}

#[test]
fn dedup_trusts_the_body_not_a_mismatching_raw_meta_digest() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    // A raw gate-on register stores meta unverified: body A, meta digest of B.
    let mut e = v1_entity("m/x", 1, A, "playbook");
    let mut meta = req("m/x", B, None).meta;
    meta.semver = None;
    e.meta = Some(meta);
    s.register(e).unwrap();
    let d = s.publish(req("m/x", A, None)).unwrap();
    assert_eq!((d.revision, d.deduplicated), (1, true), "body A matches");
    let d = s.publish(req("m/x", B, None)).unwrap();
    assert_eq!((d.revision, d.deduplicated), (2, false), "meta B ignored");
    // Import identity follows the body too.
    assert!(s.import(req("m/x", A, None), 1).unwrap().deduplicated);
    assert_already_exists(s.import(req("m/x", B, None), 1).unwrap_err());
}

#[test]
fn semver_is_unique_per_path_and_never_added_or_repointed() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    let mut n = 0;
    s.publish(req("s/p", A, Some("1.0.0"))).unwrap();
    assert_eq!(s.revision_by_semver("s/p", &sv("1.0.0")).unwrap(), Some(1));
    assert_eq!(
        s.revision_by_semver("s/p", &sv("1.0.0+anything")).unwrap(),
        Some(1)
    );

    let before = probes(&mut s, &mut n);
    for r in [
        req("s/p", B, Some("1.0.0")),
        // Build metadata does not make a new label (ADR-2).
        req("s/p", B, Some("1.0.0+b")),
        // Same digest, different semver: refused (ASSUMPTION).
        req("s/p", A, Some("2.0.0")),
        req("s/p", A, Some("1.0.0+other")),
    ] {
        assert_already_exists(s.publish(r).unwrap_err());
    }
    assert_nothing_appended(before, probes(&mut s, &mut n), "semver refusals");

    // Same digest + same semver, or no semver: idempotent.
    assert!(
        s.publish(req("s/p", A, Some("1.0.0")))
            .unwrap()
            .deduplicated
    );
    assert!(s.publish(req("s/p", A, None)).unwrap().deduplicated);
    // Same semver at another path is fine.
    assert_eq!(s.publish(req("s/q", B, Some("1.0.0"))).unwrap().revision, 1);

    // A revision published without a semver never gets one later.
    s.publish(req("s/p", B, None)).unwrap();
    let msg = assert_already_exists(s.publish(req("s/p", B, Some("3.0.0"))).unwrap_err());
    assert!(msg.contains("revision 2 with no semver"), "{msg}");
}

#[test]
fn import_matrix() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    let mut n = 0;
    let first = s.import(req("i/p", A, None), 1).unwrap();
    assert_eq!((first.revision, first.deduplicated), (1, false));
    assert_eq!(
        s.import(req("i/p", B, Some("1.1.0")), 2).unwrap().revision,
        2
    );

    let before = probes(&mut s, &mut n);
    // Same-digest replay.
    let r = s.import(req("i/p", A, None), 1).unwrap();
    assert_eq!(
        (r.revision, r.deduplicated, r.op_seq),
        (1, true, first.op_seq)
    );
    assert!(
        s.import(req("i/p", B, Some("1.1.0")), 2)
            .unwrap()
            .deduplicated
    );
    // Different digest at an existing revision.
    let msg = assert_already_exists(s.import(req("i/p", C, None), 1).unwrap_err());
    assert!(
        msg.contains("\"i/p\" revision 1") && !msg.contains("name: c"),
        "{msg}"
    );
    // Gap: refused naming the expected revision.
    let e = s.import(req("i/p", C, None), 5).unwrap_err();
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e:?}");
    assert!(e.to_string().contains("next expected revision is 3"), "{e}");
    // Revision 0.
    let e = s.import(req("i/p", C, None), 0).unwrap_err();
    assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
    // Semver uniqueness applies to import.
    assert_already_exists(s.import(req("i/p", C, Some("1.1.0")), 3).unwrap_err());
    assert_nothing_appended(before, probes(&mut s, &mut n), "import refusals");

    // An earlier revision's digest at the next revision is accepted (§3.4, §7
    // row 12, ADR-2); the digest index reports the highest revision per path.
    let r = s.import(req("i/p", A, None), 3).unwrap();
    assert_eq!((r.revision, r.deduplicated), (3, false));
    assert_eq!(
        s.paths_with_digest(&canonical_digest(A).unwrap()).unwrap(),
        vec![("i/p".to_string(), 3)]
    );
    // Its replay is idempotent; a publish of it dedups onto the highest.
    assert!(s.import(req("i/p", A, None), 3).unwrap().deduplicated);
    assert_eq!(s.publish(req("i/p", A, None)).unwrap().revision, 3);

    // Publish after import allocates max+1; import continues after publish.
    assert_eq!(s.publish(req("i/p", C, None)).unwrap().revision, 4);
    assert_eq!(
        s.import(req("i/p", "kind: Playbook\nname: d\n", None), 5)
            .unwrap()
            .revision,
        5
    );

    // A hole below max (legacy v1 at 1 and 5) is refused.
    s.register(v1_entity("i/hole", 1, A, "playbook")).unwrap();
    s.register(v1_entity("i/hole", 5, B, "playbook")).unwrap();
    let e = s.import(req("i/hole", C, None), 3).unwrap_err();
    assert!(
        matches!(e, CatalogError::InvalidState(_)) && e.to_string().contains("hole"),
        "{e}"
    );
    assert_eq!(s.import(req("i/hole", C, None), 6).unwrap().revision, 6);
}

#[test]
fn invalid_publish_inputs_are_refused_before_any_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    let mut n = 0;
    let before = probes(&mut s, &mut n);
    let mut wrong_digest = req("v/p", A, None);
    wrong_digest.meta.canonical_digest = canonical_digest(B).unwrap();
    let mut two_docs = req("v/p", A, None);
    two_docs.content = "a: 1\n---\nb: 2\n".into();
    let mut bad_meta = req("v/p", A, None);
    bad_meta.meta.media_type = "Not A Type".into();
    let mut bad_type = req("v/p", A, None);
    bad_type.resource_type = "Playbook".into();
    let mut no_actor = req("v/p", A, None);
    no_actor.actor = "  ".into();
    for (what, r) in [
        ("digest mismatch", wrong_digest),
        ("two documents", two_docs),
        ("meta", bad_meta),
        ("type", bad_type),
        ("actor", no_actor),
        ("single segment", req("single", A, None)),
        ("control char", req("a/b\u{1f}c", A, None)),
        ("synthetic", req("\u{1}digest/x", A, None)),
    ] {
        let e = s.publish(r).expect_err(what);
        assert!(
            matches!(e, CatalogError::InvalidIdentifier(_)),
            "{what}: {e:?}"
        );
        assert!(!e.to_string().contains("b: 2"), "content is never echoed");
    }
    assert_nothing_appended(before, probes(&mut s, &mut n), "invalid inputs");
}

#[test]
fn pr9_and_pr10_still_hold_against_published_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    let mut n = 0;
    s.publish(req("r/p", A, None)).unwrap();
    let before = probes(&mut s, &mut n);
    // PR 9: a v1 register at a published (path, revision) with different content.
    assert_already_exists(s.register(v1_entity("r/p", 1, B, "playbook")).unwrap_err());
    // PR 10: publish under a second type.
    let mut other = req("r/p", B, None);
    other.resource_type = "tool".into();
    let e = s.publish(other).unwrap_err();
    assert!(TypeConflict::from_error(&e).is_some(), "{e}");
    let mut other = req("r/p", B, None);
    other.resource_type = "tool".into();
    assert!(TypeConflict::from_error(&s.import(other, 2).unwrap_err()).is_some());
    assert_nothing_appended(before, probes(&mut s, &mut n), "PR 9 / PR 10");
    // A v1 path's recorded type is honoured by publish too.
    s.register(v1_entity("r/cred", 1, A, "credential")).unwrap();
    assert!(TypeConflict::from_error(&s.publish(req("r/cred", B, None)).unwrap_err()).is_some());
}

#[test]
fn a_raw_meta_registration_cannot_reuse_a_semver_label() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    s.publish(req("m/p", A, Some("1.0.0"))).unwrap();
    let mut e = v1_entity("m/p", 7, B, "playbook");
    e.meta = Some(req("m/p", B, Some("1.0.0+x")).meta);
    assert_already_exists(s.register(e).unwrap_err());
}

#[test]
fn restored_is_refused_on_a_yanked_revision_and_still_works_on_a_legacy_archive() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    let mut n = 0;
    s.register(v1_entity("y/p", 1, A, "playbook")).unwrap();
    s.register(v1_entity("y/p", 2, B, "playbook")).unwrap();
    // Archive of a yanked revision is allowed (independent axes) …
    s.transition_lifecycle(
        "y/p",
        1,
        Lifecycle::yanked("cve").unwrap(),
        None,
        "t".into(),
        1,
    )
    .unwrap();
    s.archive("y/p", 1, 2).unwrap();
    // … but restoring it is refused, and nothing is appended.
    let before = probes(&mut s, &mut n);
    let e = s.restore("y/p", 1).unwrap_err();
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e:?}");
    assert!(
        e.to_string().starts_with("invalid state: restore refused"),
        "{e}"
    );
    assert_nothing_appended(before, probes(&mut s, &mut n), "restore of a yank");
    assert!(s.revision("y/p", 1).unwrap().unwrap().archived);

    // A legacy archive that is not yanked restores as before.
    s.archive("y/p", 2, 3).unwrap();
    s.restore("y/p", 2).unwrap();
    assert!(!s.revision("y/p", 2).unwrap().unwrap().archived);

    // With the gate off, a yank written earlier still blocks the restore.
    drop(s);
    let mut s = open(dir.path(), Some(false));
    assert!(matches!(
        s.restore("y/p", 1),
        Err(CatalogError::InvalidState(_))
    ));
}

fn snapshot(s: &CatalogStore) -> String {
    let mut out = String::new();
    for p in ["u/a", "u/b"] {
        out += &serde_json::to_string(&s.revisions(p).unwrap()).unwrap();
        out += &format!("{:?}", s.revision_by_semver(p, &sv("1.0.0")).unwrap());
    }
    for body in [A, B] {
        out += &format!(
            "{:?}",
            s.paths_with_digest(&canonical_digest(body).unwrap())
                .unwrap()
        );
    }
    out += &format!("{:?}", s.resources_of_type("playbook").unwrap());
    out
}

#[test]
fn published_and_imported_revisions_survive_a_reopen_with_the_gate_on_or_off() {
    let dir = tempfile::tempdir().unwrap();
    let golden = {
        let mut s = open(dir.path(), Some(true));
        s.publish(req("u/a", A, Some("1.0.0"))).unwrap();
        s.publish(req("u/a", B, None)).unwrap();
        s.import(req("u/b", A, Some("1.0.0")), 1).unwrap();
        snapshot(&s)
    };
    for gate in [true, false] {
        let mut s = open(dir.path(), Some(gate));
        assert_eq!(snapshot(&s), golden, "gate {gate}");
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (0, 0), "healthy store");
        if gate {
            let d = s.publish(req("u/a", B, None)).unwrap();
            assert_eq!((d.revision, d.deduplicated), (2, true));
            assert!(s.import(req("u/b", A, None), 1).unwrap().deduplicated);
        } else {
            assert!(s.publish(req("u/a", B, None)).is_err());
        }
    }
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
        if e.file_type().expect("type").is_dir() {
            n += copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), &dst).expect("copy");
            n += 1;
        }
    }
    n
}

fn fixture_copy() -> (tempfile::TempDir, PathBuf) {
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1_0_1_store");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    assert!(copy_dir(&from, &root) >= 8, "fixture copy too small");
    (dir, root)
}

#[test]
fn publish_and_import_onto_the_v1_0_1_fixture_and_repair_leaves_v1_rows_alone() {
    let (_dir, root) = fixture_copy();
    let (v1_versions, v1_child) = {
        let mut s = open(&root, Some(true));
        let v1_versions = s.versions("fixtures/parent").unwrap();
        let v1_child = s.versions("fixtures/child").unwrap();
        assert_eq!(v1_versions.len(), 2);

        // Repair over a meta-less v1 store appends nothing.
        let mut n = 0;
        let before = probes(&mut s, &mut n);
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (0, 0));
        assert_nothing_appended(before, probes(&mut s, &mut n), "fixture tick");

        // Publish onto an existing fixture path: max + 1, its recorded type honoured.
        let p = s.publish(req("fixtures/parent", C, Some("1.0.0"))).unwrap();
        assert_eq!((p.revision, p.deduplicated), (3, false));
        let mut wrong = req("fixtures/parent", B, None);
        wrong.resource_type = "credential".into();
        assert!(TypeConflict::from_error(&s.publish(wrong).unwrap_err()).is_some());
        // Republishing a fixture body dedups to its legacy revision.
        let body = v1_versions[0].content.clone().unwrap();
        let d = s.publish(req("fixtures/parent", &body, None)).unwrap();
        assert_eq!((d.revision, d.deduplicated), (1, true));
        // Import the next revision.
        assert_eq!(
            s.import(req("fixtures/parent", "kind: Playbook\nname: z\n", None), 4)
                .unwrap()
                .revision,
            4
        );
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (0, 0));
        (v1_versions, v1_child)
    };
    let mut s = open(&root, Some(false));
    let all = s.versions("fixtures/parent").unwrap();
    assert_eq!(&all[..2], &v1_versions[..], "v1 rows unchanged");
    assert_eq!(all.len(), 4);
    assert_eq!(s.versions("fixtures/child").unwrap(), v1_child);
    assert_eq!(
        s.revision_by_semver("fixtures/parent", &sv("1.0.0"))
            .unwrap(),
        Some(3)
    );
    assert_eq!(s.tick().unwrap().repair_pending, 0);
}

/// **P2, PR 12 review: no revision is ever born archived.** `archive()` stays
/// permissive (v1 behaviour, kept on purpose): archiving a never-registered
/// version appends an orphan `Archived` op — the v1 `DELETE
/// /api/catalog/objects/{path}?version=N` route answers **200** for it whenever the
/// path has some live version, and `store_err` is not involved. Publish must then
/// skip past that revision and import must refuse it, appending nothing.
#[test]
fn an_orphan_archive_of_a_never_registered_version_is_never_inherited_by_a_new_revision() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    assert_eq!(s.publish(req("o/p", A, None)).unwrap().revision, 1);
    // Orphans at 2 (archived) and 3 (archived, then restored): both are skipped.
    s.archive("o/p", 2, 7).expect("permissive: v1 behaviour");
    s.archive("o/p", 3, 8).expect("permissive");
    s.restore("o/p", 3).expect("permissive");
    assert_eq!(
        s.versions("o/p").unwrap().len(),
        1,
        "the orphans register nothing"
    );

    // Import of the orphaned next revision is refused before any append.
    let p0 = probe_seq(&mut s);
    let p1 = probe_seq(&mut s);
    let e = s.import(req("o/p", B, None), 2).unwrap_err();
    assert!(
        matches!(&e, CatalogError::InvalidState(m) if m.contains("import refused")),
        "{e}"
    );
    assert_eq!(
        probe_seq(&mut s) - p1,
        p1 - p0,
        "the refused import appended nothing"
    );

    // Publish skips past the orphans and is not born archived.
    let p = s.publish(req("o/p", B, Some("1.0.0"))).unwrap();
    assert_eq!((p.revision, p.deduplicated), (4, false));
    let revs = s.revisions("o/p").unwrap();
    let r4 = revs
        .iter()
        .find(|r| r.entity.version == 4)
        .expect("revision 4");
    assert!(!r4.archived, "born live");
    assert_eq!(s.latest("o/p").unwrap().unwrap().version, 4);
    assert_eq!(s.revision_by_semver("o/p", &sv("1.0.0")).unwrap(), Some(4));
    // A replay dedups onto it; the skipped numbers stay holes for import.
    assert!(
        s.publish(req("o/p", B, Some("1.0.0")))
            .unwrap()
            .deduplicated
    );
    let e = s.import(req("o/p", C, None), 3).unwrap_err();
    assert!(
        matches!(&e, CatalogError::InvalidState(m) if m.contains("import hole")),
        "{e}"
    );
    assert_eq!(s.import(req("o/p", C, None), 5).unwrap().revision, 5);

    // A fresh path whose first version was orphan-archived starts above it.
    s.archive("o/fresh", 1, 9).expect("permissive");
    assert_eq!(s.publish(req("o/fresh", A, None)).unwrap().revision, 2);
    assert!(!s.revisions("o/fresh").unwrap()[0].archived);

    // Durable across reopen.
    drop(s);
    let s = open(dir.path(), Some(true));
    assert_eq!(s.latest("o/p").unwrap().unwrap().version, 5);
    assert_eq!(s.latest("o/fresh").unwrap().unwrap().version, 2);
}

/// The forward sequence of a v1 registration on a fresh scratch path (each call
/// appends the same number of ops, so equal gaps between calls mean nothing else
/// was appended in between).
fn probe_seq(s: &mut CatalogStore) -> u64 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(1);
    let n = N.fetch_add(1, Ordering::Relaxed);
    s.register(v1_entity(&format!("probe/{n}"), 1, A, "playbook"))
        .unwrap()
}

/// PR 12 review (P2): a semver label must be selectable as `<path>@<semver>`, a
/// canonical `CatalogRef` within the 2048-byte reference limit. Refused before any
/// row, on publish and import alike.
#[test]
fn a_semver_whose_reference_exceeds_the_reference_limit_is_refused_before_any_row() {
    use catalog_model::ids::{MAX_PATH_BYTES, MAX_REF_BYTES};
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    let path = format!("l/{}", "p".repeat(MAX_PATH_BYTES - 2));
    // `<path>@1.0.0-<pre>`: one byte over the limit.
    let over = format!(
        "1.0.0-{}",
        "a".repeat(MAX_REF_BYTES - path.len() - 1 - 6 + 1)
    );
    assert_eq!(path.len() + 1 + over.len(), MAX_REF_BYTES + 1);
    let mut n = 0;
    let before = probes(&mut s, &mut n);
    for r in [
        s.publish(req(&path, A, Some(&over))),
        s.import(req(&path, A, Some(&over)), 1),
    ] {
        let e = r.expect_err("over-long reference");
        assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
        assert!(e.to_string().contains("2048-byte limit"), "{e}");
    }
    assert_nothing_appended(before, probes(&mut s, &mut n), "over-long semver ref");

    // Exactly at the limit, and an ordinary label with build metadata: accepted.
    let at = format!("1.0.0-{}", "a".repeat(MAX_REF_BYTES - path.len() - 1 - 6));
    assert_eq!(path.len() + 1 + at.len(), MAX_REF_BYTES);
    let p = s.publish(req(&path, A, Some(&at))).expect("at the limit");
    assert_eq!(p.revision, 1);
    assert_eq!(s.revision_by_semver(&path, &sv(&at)).unwrap(), Some(1));
    let p = s
        .publish(req("l/normal", A, Some("1.2.3+build.7")))
        .expect("normal");
    assert_eq!(p.revision, 1);
    let p = s
        .import(req("l/normal", B, Some("1.3.0")), 2)
        .expect("import");
    assert_eq!((p.revision, p.deduplicated), (2, false));
}

/// PR 12 review (P1, documented ASSUMPTION): import creates only live revisions.
/// Seeding an archived server row is `import` then `archive(path, revision, at)`
/// by the caller; replaying the import afterwards (the caller's crash recovery)
/// deduplicates and does not un-archive it.
#[test]
fn import_then_archive_seeds_an_archived_revision_and_a_replay_keeps_it_archived() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    s.import(req("s/p", A, Some("1.0.0")), 1).expect("import 1");
    s.import(req("s/p", B, None), 2).expect("import 2");
    s.archive("s/p", 1, 1_000).expect("archive 1");
    let archived = |s: &CatalogStore| -> Vec<(u32, bool)> {
        s.revisions("s/p")
            .unwrap()
            .iter()
            .map(|r| (r.entity.version, r.archived))
            .collect()
    };
    assert_eq!(archived(&s), vec![(1, true), (2, false)]);
    let replay = s.import(req("s/p", A, Some("1.0.0")), 1).expect("replay");
    assert_eq!((replay.revision, replay.deduplicated), (1, true));
    assert_eq!(archived(&s), vec![(1, true), (2, false)]);
}
