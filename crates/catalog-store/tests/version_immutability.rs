//! **Version immutability and the `c2` reverse-key guard** (design/unified-catalog.md
//! §7 row 9, §3.1, §3.4, §6).
//!
//! * same `(path, version)` + same `content_sha256` → idempotent no-op: nothing is
//!   appended and the ORIGINAL forward op sequence is returned;
//! * different `content_sha256` → `already exists:`, nothing appended, original content
//!   still served;
//! * archived (and restored) versions still count as existing;
//! * a forward c2 write whose endpoint begins with `\u{1}to/` is refused before any
//!   row is appended.
//!
//! "Nothing was appended" is proved by **sequence arithmetic**, not by reading folds:
//! each dataset's engine assigns a contiguous, monotonic sequence, so an unrelated probe
//! write before and after the call under test must be exactly one probe's width apart.
//! A fold could hide an appended row (e.g. a duplicate edge folds onto the original);
//! the sequence cannot.

use catalog_model::{Attribute, AttributeValue, Entity, EntityRef, Provenance, Relation};
use catalog_model::{CatalogError, RelationKind};
use catalog_store::{CatalogStore, Registered, StoreConfig};
use std::path::{Path, PathBuf};

const COMPOSITION: &str =
    include_str!("../../catalog-extract/tests/fixtures/playbook_composition.yaml");

fn open(root: &Path) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root)).expect("open")
}

fn store() -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = open(dir.path());
    (s, dir)
}

/// A stand-in content hash: distinct contents give distinct 64-hex strings (FNV-1a,
/// repeated). The store compares the string, never recomputes it.
fn hash(content: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in content.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}").repeat(4)
}

fn entity(rt: &str, path: &str, version: u32, content: &str) -> Entity {
    Entity {
        resource_type: rt.into(),
        path: path.into(),
        version,
        entity_id: 7,
        content: Some(content.into()),
        content_sha256: hash(content),
        archived_at: None,
        meta: None,
    }
}

// --- sequence probes ---------------------------------------------------------
//
// Each probe is one logical write to one dataset and consumes exactly two sequences
// (forward row + its index row), so two consecutive probes with nothing in between
// differ by exactly 2.

const PROBE_WIDTH: u64 = 2;

fn probe_entity(s: &mut CatalogStore, n: &mut u32) -> u64 {
    *n += 1;
    s.register(entity("playbook", &format!("probe/entity/{n}"), 1, "probe"))
        .expect("probe register")
}

fn probe_attr(s: &mut CatalogStore) -> u64 {
    s.set_attribute(
        "probe/attrs",
        Attribute::new(9, "labels.probe", AttributeValue::Text("p".into())),
    )
    .expect("probe attribute")
}

fn probe_rel(s: &mut CatalogStore) -> u64 {
    s.assert_relation(Relation::new(
        EntityRef::pinned("playbook", "probe/rel", 1),
        EntityRef::latest("playbook", "probe/target"),
        RelationKind::Invokes,
        Provenance::Declared,
    ))
    .expect("probe relation")
}

fn assert_already_exists(err: CatalogError, path: &str, version: u32, content: &str) {
    let msg = err.to_string();
    assert!(
        matches!(err, CatalogError::AlreadyExists(_)),
        "wrong variant: {err:?}"
    );
    assert!(msg.starts_with("already exists:"), "{msg}");
    assert!(msg.contains(path), "names the path: {msg}");
    assert!(
        msg.contains(&format!("version {version}")),
        "names the version: {msg}"
    );
    assert!(!msg.contains(content), "never echoes content: {msg}");
}

fn content_of_version(s: &CatalogStore, path: &str, version: u32) -> Option<String> {
    s.versions(path)
        .expect("versions")
        .into_iter()
        .find(|e| e.version == version)
        .and_then(|e| e.content)
}

// --- register ----------------------------------------------------------------

/// The probes themselves are contiguous: the arithmetic every other test relies on.
#[test]
fn the_probe_arithmetic_holds() {
    let (mut s, _d) = store();
    let mut n = 0;
    let a = probe_entity(&mut s, &mut n);
    let b = probe_entity(&mut s, &mut n);
    assert_eq!(b, a + PROBE_WIDTH);
    let a = probe_attr(&mut s);
    assert_eq!(probe_attr(&mut s), a + PROBE_WIDTH);
    let a = probe_rel(&mut s);
    assert_eq!(probe_rel(&mut s), a + PROBE_WIDTH);
}

#[test]
fn a_same_hash_replay_returns_the_original_seq_and_appends_nothing() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "imm/replay";

    let original = s
        .register(entity("playbook", path, 1, "body"))
        .expect("first");
    let versions_before = s.versions(path).expect("versions");
    let latest_before = s.latest(path).expect("latest");
    let listing_before = s.resources_of_type("playbook").expect("listing");

    let before = probe_entity(&mut s, &mut n);
    for _ in 0..3 {
        let replay = s
            .register(entity("playbook", path, 1, "body"))
            .expect("same-hash replay is accepted");
        assert_eq!(replay, original, "returns the ORIGINAL forward op seq");
    }
    let after = probe_entity(&mut s, &mut n);
    assert_eq!(
        after,
        before + PROBE_WIDTH,
        "three replays appended no forward row and no type-index row"
    );

    assert_eq!(s.versions(path).expect("versions"), versions_before);
    assert_eq!(s.latest(path).expect("latest"), latest_before);
    // The listing gained only the two probes.
    let mut want = listing_before;
    want.extend(["probe/entity/1".to_string(), "probe/entity/2".to_string()]);
    want.sort();
    assert_eq!(s.resources_of_type("playbook").expect("listing"), want);
}

#[test]
fn a_different_hash_is_refused_and_the_original_still_resolves() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "imm/collide";

    let original = s
        .register(entity("playbook", path, 1, "original body"))
        .expect("first");
    let before = probe_entity(&mut s, &mut n);
    let err = s
        .register(entity("playbook", path, 1, "SECRET replacement"))
        .expect_err("different content at an existing (path, version)");
    assert_already_exists(err, path, 1, "SECRET replacement");
    assert_eq!(
        probe_entity(&mut s, &mut n),
        before + PROBE_WIDTH,
        "a refusal appends nothing"
    );

    assert_eq!(
        content_of_version(&s, path, 1).as_deref(),
        Some("original body")
    );
    assert_eq!(
        s.latest(path).expect("latest").and_then(|e| e.content),
        Some("original body".into())
    );
    // And the original is still replayable as a no-op afterwards.
    assert_eq!(
        s.register(entity("playbook", path, 1, "original body"))
            .expect("replay"),
        original
    );
}

#[test]
fn an_archived_version_still_counts_as_existing() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "imm/archived";

    let original = s
        .register(entity("playbook", path, 1, "body"))
        .expect("first");
    s.archive(path, 1, 1_700_000_000_000_000).expect("archive");
    assert_eq!(s.latest(path).expect("latest"), None);
    assert!(!s
        .resources_of_type("playbook")
        .expect("listing")
        .contains(&path.to_string()));

    // Same hash: a no-op that does NOT restore the version.
    let before = probe_entity(&mut s, &mut n);
    assert_eq!(
        s.register(entity("playbook", path, 1, "body"))
            .expect("same-hash replay on an archived version"),
        original
    );
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    assert_eq!(s.latest(path).expect("latest"), None, "still archived");
    assert!(
        !s.resources_of_type("playbook")
            .expect("listing")
            .contains(&path.to_string()),
        "a replay must not put an archived path back in the listing"
    );

    // Different hash: archive never frees a (path, version) for new content.
    let err = s
        .register(entity("playbook", path, 1, "new body"))
        .expect_err("archived version is still immutable");
    assert_already_exists(err, path, 1, "new body");

    // Restoring brings back the ORIGINAL content.
    s.restore(path, 1).expect("restore");
    assert_eq!(
        s.latest(path).expect("latest").and_then(|e| e.content),
        Some("body".into())
    );
}

/// A version whose latest op is a `Restored` is dropped by `versions()` (it folds the
/// latest op per version and emits only `Registered`), so the immutability check must
/// not be built on `versions()`. Pinned here.
#[test]
fn a_restored_version_still_counts_as_existing() {
    let (mut s, _d) = store();
    let path = "imm/restored";
    s.register(entity("playbook", path, 1, "body"))
        .expect("first");
    s.archive(path, 1, 1).expect("archive");
    s.restore(path, 1).expect("restore");
    let err = s
        .register(entity("playbook", path, 1, "other body"))
        .expect_err("restored version is immutable");
    assert_already_exists(err, path, 1, "other body");
    assert_eq!(
        s.latest(path).expect("latest").and_then(|e| e.content),
        Some("body".into())
    );
}

#[test]
fn a_new_version_on_the_same_path_is_still_accepted() {
    let (mut s, _d) = store();
    let path = "imm/versions";
    let v1 = s.register(entity("playbook", path, 1, "one")).expect("v1");
    let v2 = s
        .register(entity("playbook", path, 2, "two"))
        .expect("v2 with different content");
    assert!(v2 > v1);
    // Same content at a NEW version is also fine: immutability is per (path, version).
    s.register(entity("playbook", path, 3, "two"))
        .expect("v3, same content as v2");
    // Updated by PR 10 (one resource type per path): this step used to register v4 as
    // a `credential` and expect success. A path now keeps its first type for its whole
    // history, so v4 stays a playbook; the cross-type refusal itself is pinned in
    // `tests/one_type_per_path.rs`.
    s.register(entity("playbook", path, 4, "four"))
        .expect("v4, a new version");
    let got: Vec<(u32, String)> = s
        .versions(path)
        .expect("versions")
        .into_iter()
        .map(|e| (e.version, e.content.unwrap_or_default()))
        .collect();
    assert_eq!(
        got,
        vec![
            (1, "one".into()),
            (2, "two".into()),
            (3, "two".into()),
            (4, "four".into())
        ]
    );
}

/// **ASSUMPTION (spec-literal, §7 row 9):** `content_sha256` equality is the identity.
/// The same `(path, version)` and hash with a different `entity_id`, or with the body
/// projected away, is a **silent** no-op: the recorded entity wins and nothing about the
/// replay is written.
///
/// Updated by PR 10: this test used to replay under a different `resource_type` too and
/// expect the same no-op. One-type-per-path runs BEFORE immutability, so a cross-type
/// replay is now refused (`already exists: resource type conflict: …`, nothing
/// appended); only the same-type half of PR 9's assumption remains, and is pinned here.
#[test]
fn same_hash_with_a_different_entity_id_is_a_no_op_but_a_different_type_is_refused() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "imm/retyped";
    let original = s
        .register(entity("playbook", path, 1, "body"))
        .expect("first");

    let before = probe_entity(&mut s, &mut n);
    let mut reprojected = entity("playbook", path, 1, "body");
    reprojected.entity_id = 99;
    reprojected.content = None;
    assert_eq!(s.register(reprojected).expect("no-op"), original);
    let mut retyped = entity("credential", path, 1, "body");
    retyped.entity_id = 99;
    retyped.content = None;
    let err = s
        .register(retyped)
        .expect_err("cross-type replay refused (PR 10)");
    assert!(
        err.to_string()
            .starts_with("already exists: resource type conflict:"),
        "{err}"
    );
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);

    let v = s.versions(path).expect("versions");
    assert_eq!(v.len(), 1);
    assert_eq!(v[0].resource_type, "playbook", "the recorded type wins");
    assert_eq!(v[0].entity_id, 7);
    assert_eq!(v[0].content.as_deref(), Some("body"));
    assert!(s
        .resources_of_type("credential")
        .expect("listing")
        .is_empty());
}

// --- register_from_source ----------------------------------------------------

fn edge_view(s: &CatalogStore, path: &str) -> (Vec<Relation>, Vec<(String, Vec<String>)>) {
    let edges = s.relations_from(path).expect("relations_from");
    let mut to = Vec::new();
    for e in &edges {
        let p = e.to_entity.path.clone();
        to.push((
            p.clone(),
            s.relations_to(&p)
                .expect("relations_to")
                .into_iter()
                .map(|(f, k)| format!("{f}|{k}"))
                .collect(),
        ));
    }
    (edges, to)
}

#[test]
fn register_from_source_replay_creates_no_duplicate_edges_or_attributes() {
    let (mut s, _d) = store();
    let path = "imm/sourced";
    let mut e = entity("playbook", path, 1, "");
    e.content = Some(COMPOSITION.into());
    e.content_sha256 = hash(COMPOSITION);

    let first = s
        .register_from_source(e.clone(), COMPOSITION, 1)
        .expect("first");
    assert!(
        first.relations > 0 && first.attributes > 0,
        "precondition: the fixture yields edges and attributes: {first:?}"
    );
    let edges_before = edge_view(&s, path);
    let attrs_before = s.attributes_all_langs(path).expect("attrs");
    let reverse_before: Vec<Vec<String>> = attrs_before
        .keys()
        .map(|(name, _)| s.resources_with_attribute(name).expect("reverse"))
        .collect();

    let mut n = 0;
    let (e0, a0, r0) = (
        probe_entity(&mut s, &mut n),
        probe_attr(&mut s),
        probe_rel(&mut s),
    );
    // A later extracted_at must not matter: nothing is re-extracted.
    let replay = s
        .register_from_source(e.clone(), COMPOSITION, 999)
        .expect("replay");
    assert_eq!(
        replay,
        Registered {
            op_seq: first.op_seq,
            relations: 0,
            attributes: 0,
        },
        "original seq; counts are what THIS call appended"
    );
    // A plain register() replay is the same no-op.
    assert_eq!(s.register(e.clone()).expect("plain replay"), first.op_seq);

    assert_eq!(probe_entity(&mut s, &mut n), e0 + PROBE_WIDTH, "no c1 rows");
    assert_eq!(probe_attr(&mut s), a0 + PROBE_WIDTH, "no c3 rows");
    assert_eq!(probe_rel(&mut s), r0 + PROBE_WIDTH, "no c2 rows");

    assert_eq!(edge_view(&s, path), edges_before);
    assert_eq!(s.attributes_all_langs(path).expect("attrs"), attrs_before);
    let reverse_after: Vec<Vec<String>> = attrs_before
        .keys()
        .map(|(name, _)| s.resources_with_attribute(name).expect("reverse"))
        .collect();
    assert_eq!(reverse_after, reverse_before);
}

#[test]
fn register_from_source_with_a_different_hash_appends_nothing_at_all() {
    let (mut s, _d) = store();
    let path = "imm/sourced-collide";
    s.register_from_source(entity("playbook", path, 1, "kind: Playbook\n"), "", 1)
        .expect("first, no edges");

    let mut n = 0;
    let (e0, a0, r0) = (
        probe_entity(&mut s, &mut n),
        probe_attr(&mut s),
        probe_rel(&mut s),
    );
    let mut changed = entity("playbook", path, 1, "");
    changed.content = Some(COMPOSITION.into());
    changed.content_sha256 = hash(COMPOSITION);
    let err = s
        .register_from_source(changed, COMPOSITION, 1)
        .expect_err("different content at an existing (path, version)");
    assert_already_exists(err, path, 1, "workflow");

    assert_eq!(probe_entity(&mut s, &mut n), e0 + PROBE_WIDTH, "no c1 rows");
    assert_eq!(probe_attr(&mut s), a0 + PROBE_WIDTH, "no c3 rows");
    assert_eq!(probe_rel(&mut s), r0 + PROBE_WIDTH, "no c2 rows");
    assert!(s.relations_from(path).expect("edges").is_empty());
    assert!(s.attributes_all_langs(path).expect("attrs").is_empty());
}

/// A consequence of "a replay appends nothing", pinned so it is a decision and not an
/// accident: a version first registered WITHOUT extraction does not gain edges when the
/// same content is later registered from source.
#[test]
fn a_replay_from_source_does_not_backfill_extraction() {
    let (mut s, _d) = store();
    let path = "imm/late-extract";
    let mut e = entity("playbook", path, 1, "");
    e.content = Some(COMPOSITION.into());
    e.content_sha256 = hash(COMPOSITION);
    let seq = s.register(e.clone()).expect("plain register");
    let r = s
        .register_from_source(e, COMPOSITION, 1)
        .expect("replay from source");
    assert_eq!(
        r,
        Registered {
            op_seq: seq,
            relations: 0,
            attributes: 0
        }
    );
    assert!(s.relations_from(path).expect("edges").is_empty());
}

/// An extracted edge whose target is in the reverse-edge key space is dropped, not
/// written and not a half-registration; the document's other edges are recorded.
#[test]
fn an_extracted_edge_into_the_reverse_key_space_is_dropped_not_fatal() {
    let (mut s, _d) = store();
    let path = "imm/evil-source";
    let src = "workflow:\n  - step: a\n    tool:\n      kind: playbook\n      path: \"\\u0001to/evil\"\n  - step: b\n    tool:\n      kind: playbook\n      path: good/child\n";
    let r = s
        .register_from_source(entity("playbook", path, 1, src), src, 1)
        .expect("registration is not gated by extraction");
    assert_eq!(r.relations, 1, "only the good edge is counted: {r:?}");
    let edges = s.relations_from(path).expect("edges");
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].to_entity.path, "good/child");
    assert!(s
        .relations_to("\u{1}to/evil")
        .expect("nested key")
        .is_empty());
    assert_eq!(s.latest(path).expect("latest").map(|e| e.version), Some(1));
}

// --- durability --------------------------------------------------------------

#[test]
fn immutability_survives_drop_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let path = "imm/durable";

    let original = {
        let mut s = open(&root);
        let seq = s
            .register(entity("playbook", path, 1, "durable body"))
            .expect("first");
        s.archive(path, 1, 5).expect("archive");
        s.restore(path, 1).expect("restore");
        seq
    };

    {
        let mut s = open(&root);
        let mut n = 0;
        let before = probe_entity(&mut s, &mut n);
        assert_eq!(
            s.register(entity("playbook", path, 1, "durable body"))
                .expect("replay after reopen"),
            original
        );
        let err = s
            .register(entity("playbook", path, 1, "changed"))
            .expect_err("refused after reopen");
        assert_already_exists(err, path, 1, "changed");
        assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    }

    let s = open(&root);
    assert_eq!(
        s.latest(path).expect("latest").and_then(|e| e.content),
        Some("durable body".into())
    );
}

// --- the frozen v1.0.1 fixture -------------------------------------------------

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

/// A private copy of the frozen fixture; the committed one is never opened.
fn fixture_copy() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("store");
    let from = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1_0_1_store");
    assert!(copy_dir(&from, &root) >= 8, "fixture copy too small");
    (dir, root)
}

/// The generator's entity shape (`fixtures/v1_0_1_store_generator.rs.txt`): the hash is
/// the zero-padded version.
fn fixture_entity(path: &str, version: u32, content: Option<&str>) -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: path.into(),
        version,
        entity_id: 1000 + i64::from(version),
        content: content.map(str::to_string),
        content_sha256: format!("{version:064}"),
        archived_at: None,
        meta: None,
    }
}

#[test]
fn immutability_holds_for_records_written_by_v1_0_1() {
    let (_dir, root) = fixture_copy();
    let mut s = open(&root);
    let mut n = 0;

    let parent_before = s.versions("fixtures/parent").expect("versions");
    assert_eq!(parent_before.len(), 2, "fixture precondition");

    // Live version: same hash is a no-op (twice, same seq), different hash refused.
    let before = probe_entity(&mut s, &mut n);
    let seq = s
        .register(fixture_entity("fixtures/parent", 1, Some("v: 1\n")))
        .expect("replay of a v1.0.1 record");
    assert_eq!(
        s.register(fixture_entity("fixtures/parent", 1, Some("v: 1\n")))
            .expect("again"),
        seq
    );
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    let mut changed = fixture_entity("fixtures/parent", 1, Some("v: 9\n"));
    changed.content_sha256 = "f".repeat(64);
    assert_already_exists(
        s.register(changed).expect_err("refused"),
        "fixtures/parent",
        1,
        "v: 9",
    );
    assert_eq!(
        s.versions("fixtures/parent").expect("versions"),
        parent_before
    );

    // Archived in the fixture (every version): same hash is a no-op that leaves it gone.
    s.register(fixture_entity("fixtures/gone", 1, None))
        .expect("replay of an archived v1.0.1 record");
    assert_eq!(s.latest("fixtures/gone").expect("latest"), None);
    assert!(!s
        .resources_of_type("playbook")
        .expect("listing")
        .contains(&"fixtures/gone".to_string()));
    let mut changed = fixture_entity("fixtures/gone", 1, None);
    changed.content_sha256 = "f".repeat(64);
    assert!(matches!(
        s.register(changed),
        Err(CatalogError::AlreadyExists(_))
    ));

    // Archived-then-restored in the fixture.
    let mut changed = fixture_entity("fixtures/restored", 1, None);
    changed.content_sha256 = "f".repeat(64);
    assert!(matches!(
        s.register(changed),
        Err(CatalogError::AlreadyExists(_))
    ));

    // A new version on a fixture path is accepted.
    s.register(fixture_entity("fixtures/parent", 3, Some("v: 3\n")))
        .expect("v3");
    assert_eq!(
        s.latest("fixtures/parent")
            .expect("latest")
            .map(|e| e.version),
        Some(3)
    );
}

// --- the c2 reverse-key guard --------------------------------------------------

fn rel(from: &str, to: &str) -> Relation {
    Relation::new(
        EntityRef::pinned("playbook", from, 1),
        EntityRef::latest("playbook", to),
        RelationKind::Invokes,
        Provenance::Declared,
    )
}

fn assert_guard_refusal(err: CatalogError, which: &str) {
    let msg = err.to_string();
    assert!(
        matches!(err, CatalogError::InvalidIdentifier(_)),
        "wrong variant: {err:?}"
    );
    assert!(msg.starts_with("invalid identifier:"), "{msg}");
    assert!(msg.contains(which) && msg.contains("reverse-edge"), "{msg}");
}

fn assert_no_c2_rows(s: &CatalogStore) {
    // A forward row with from_path "\u{1}to/victim" would be read back by
    // relations_from of that key; a reverse row for target "victim" by relations_to.
    assert!(s
        .relations_from("\u{1}to/victim")
        .expect("forward")
        .is_empty());
    assert!(s.relations_to("victim").expect("reverse").is_empty());
    assert!(s.relations_to("\u{1}to/y").expect("nested").is_empty());
    assert!(s.relations_to("y").expect("reverse").is_empty());
    assert!(s.relations_from("x").expect("forward").is_empty());
}

#[test]
fn the_c2_guard_refuses_reverse_key_endpoints_before_any_append() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    {
        let mut s = open(&root);
        let before = probe_rel(&mut s);

        assert_guard_refusal(
            s.assert_relation(rel("\u{1}to/victim", "y"))
                .expect_err("from_path in the reverse key space"),
            "from_path",
        );
        assert_guard_refusal(
            s.assert_relation(rel("x", "\u{1}to/y"))
                .expect_err("to_path in the reverse key space"),
            "to_path",
        );
        assert_guard_refusal(
            s.retract_relation(
                "\u{1}to/victim",
                EntityRef::latest("playbook", "y"),
                "invokes",
            )
            .expect_err("retract from_path in the reverse key space"),
            "from_path",
        );
        assert_guard_refusal(
            s.retract_relation("x", EntityRef::latest("playbook", "\u{1}to/y"), "invokes")
                .expect_err("retract to_path in the reverse key space"),
            "to_path",
        );

        assert_eq!(
            probe_rel(&mut s),
            before + PROBE_WIDTH,
            "four refusals appended no forward and no reverse row"
        );
        assert_no_c2_rows(&s);

        // A path merely CONTAINING the sentinel later on is not the key space.
        s.assert_relation(rel("ok/\u{1}to/x", "ok/target"))
            .expect("only a leading sentinel is refused");
    }

    // Survives reopen: still nothing, still refused.
    let mut s = open(&root);
    assert_no_c2_rows(&s);
    assert!(matches!(
        s.assert_relation(rel("\u{1}to/victim", "y")),
        Err(CatalogError::InvalidIdentifier(_))
    ));
    assert_no_c2_rows(&s);
}

// --- property: the first registration always wins ------------------------------

/// A tiny deterministic generator (SplitMix64): `proptest` is not a dev-dependency of
/// this crate and none may be added, so the property is checked over a fixed set of
/// seeds instead. Each case is a random sequence of register/archive/restore calls over
/// a few paths, versions and contents, with reopens interleaved.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[test]
fn property_the_final_content_of_every_version_is_its_first_registration() {
    use std::collections::BTreeMap;
    const PATHS: [&str; 3] = ["prop/a", "prop/b", "prop/c"];
    const CONTENTS: [&str; 4] = ["alpha", "beta", "gamma", "delta"];

    for seed in 0..24u64 {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let mut rng = Rng(seed);
        let mut s = open(&root);
        // (path, version) -> (first content, first seq)
        let mut first: BTreeMap<(&str, u32), (&str, u64)> = BTreeMap::new();

        for step in 0..40 {
            let path = PATHS[rng.below(3) as usize];
            let version = 1 + rng.below(3) as u32;
            match rng.below(10) {
                0 => {
                    let _ = s.archive(path, version, i64::from(step));
                }
                1 => {
                    let _ = s.restore(path, version);
                }
                2 => {
                    drop(s);
                    s = open(&root);
                }
                _ => {
                    let content = CONTENTS[rng.below(4) as usize];
                    let got = s.register(entity("playbook", path, version, content));
                    match first.get(&(path, version)) {
                        None => {
                            let seq = got.expect("first registration accepted");
                            first.insert((path, version), (content, seq));
                        }
                        Some(&(c, seq)) if c == content => {
                            assert_eq!(got.expect("replay"), seq, "seed {seed} step {step}");
                        }
                        Some(_) => {
                            assert!(
                                matches!(got, Err(CatalogError::AlreadyExists(_))),
                                "seed {seed} step {step}: {got:?}"
                            );
                        }
                    }
                }
            }
        }

        // Restore every version so `latest()` serves each path's highest version, then
        // reopen so the check reads only what is durable.
        for &(path, version) in first.keys() {
            s.restore(path, version).expect("restore");
        }
        drop(s);
        let mut s = open(&root);
        for (&(path, version), &(content, seq)) in &first {
            assert_eq!(
                s.register(entity("playbook", path, version, content))
                    .expect("first content still replays"),
                seq,
                "seed {seed}: {path}@{version}"
            );
            let other = CONTENTS.iter().find(|c| **c != content).expect("other");
            assert!(matches!(
                s.register(entity("playbook", path, version, other)),
                Err(CatalogError::AlreadyExists(_))
            ));
        }
        for path in PATHS {
            if let Some(top) = first
                .keys()
                .filter(|(p, _)| *p == path)
                .map(|(_, v)| *v)
                .max()
            {
                assert_eq!(
                    s.latest(path)
                        .expect("latest")
                        .and_then(|e| e.content)
                        .as_deref(),
                    Some(first[&(path, top)].0),
                    "seed {seed}: latest({path}) serves the first content of v{top}"
                );
            }
        }
    }
}
