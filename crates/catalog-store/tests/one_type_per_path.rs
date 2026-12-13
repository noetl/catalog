//! **One resource type per path** (design/unified-catalog.md §7 row 10, §3.4).
//!
//! * a path is refused under any `resource_type` other than the one recorded for it,
//!   with `already exists: resource type conflict: …` (HTTP 409), naming the path and
//!   the types and never the content;
//! * "recorded" is **every `Registered` op ever written for the path** — archived and
//!   restored versions included — so archiving every version never frees the path;
//! * the check runs **before** immutability, so a same-`(path, version)`, same-hash
//!   replay under another type is refused too;
//! * a refusal appends **nothing** to any dataset (proved by sequence arithmetic, as in
//!   `version_immutability.rs`);
//! * types compare in the store's canonical lowercase form (`type_key`'s);
//! * legacy stores read and reopen unchanged; a legacy path already recorded under two
//!   types is frozen for new registrations (ASSUMPTION, spec-literal).

use catalog_model::{
    Attribute, AttributeValue, CatalogError, Entity, EntityRef, Provenance, Relation, RelationKind,
    TypeConflict,
};
use catalog_store::{CatalogStore, StoreConfig};
use std::collections::BTreeMap;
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

/// Distinct contents give distinct 64-hex strings (FNV-1a, repeated).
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

// --- sequence probes (see version_immutability.rs) ----------------------------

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

const PREFIX: &str = "already exists: resource type conflict: path ";

/// The refusal: exact prefix, `AlreadyExists`, structured fields, no content.
fn assert_type_conflict(
    err: CatalogError,
    path: &str,
    requested: &str,
    recorded: &[&str],
    content: &str,
) {
    assert!(
        matches!(err, CatalogError::AlreadyExists(_)),
        "wrong variant: {err:?}"
    );
    let msg = err.to_string();
    assert!(msg.starts_with(PREFIX), "{msg}");
    assert!(!msg.contains(content), "never echoes content: {msg}");
    let c = TypeConflict::from_error(&err).expect("a structured type conflict");
    assert_eq!(c.path, path);
    assert_eq!(c.requested, requested);
    assert_eq!(
        c.recorded,
        recorded.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    );
}

/// Everything a reader can observe about one path, for before/after comparisons.
type PathView = (
    Vec<Entity>,
    Option<Entity>,
    Vec<String>,
    Vec<String>,
    Vec<Relation>,
    BTreeMap<(String, Option<String>), Attribute>,
);

/// A type listing without the probes' own paths.
fn listing(s: &CatalogStore, t: &str) -> Vec<String> {
    s.resources_of_type(t)
        .expect("listing")
        .into_iter()
        .filter(|p| !p.starts_with("probe/"))
        .collect()
}

fn view(s: &CatalogStore, path: &str) -> PathView {
    (
        s.versions(path).expect("versions"),
        s.latest(path).expect("latest"),
        listing(s, "playbook"),
        listing(s, "credential"),
        s.relations_from(path).expect("relations"),
        s.attributes_all_langs(path).expect("attributes"),
    )
}

// --- register --------------------------------------------------------------------

#[test]
fn a_second_type_on_a_new_version_is_refused_and_appends_nothing() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "one/new-version";
    s.register(entity("playbook", path, 1, "pb body"))
        .expect("first");
    let before_view = view(&s, path);

    let before = probe_entity(&mut s, &mut n);
    let err = s
        .register(entity("credential", path, 2, "cred body"))
        .expect_err("refused");
    assert_type_conflict(err, path, "credential", &["playbook"], "cred body");
    assert_eq!(
        probe_entity(&mut s, &mut n),
        before + PROBE_WIDTH,
        "no forward or type-index row was appended"
    );
    assert_eq!(view(&s, path), before_view);
    assert!(s.resources_of_type("credential").expect("l").is_empty());
}

#[test]
fn the_same_type_on_a_new_version_is_accepted() {
    let (mut s, _d) = store();
    let path = "one/same-type";
    let v1 = s.register(entity("playbook", path, 1, "one")).expect("v1");
    let v2 = s.register(entity("playbook", path, 2, "two")).expect("v2");
    assert!(v2 > v1);
    let got: Vec<(u32, String)> = s
        .versions(path)
        .expect("versions")
        .into_iter()
        .map(|e| (e.version, e.resource_type))
        .collect();
    assert_eq!(got, vec![(1, "playbook".into()), (2, "playbook".into())]);
}

/// PR 10 supersedes PR 9's no-op for the cross-type case: the type check runs first.
#[test]
fn a_same_version_same_hash_replay_under_another_type_is_refused() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "one/replay";
    let original = s.register(entity("playbook", path, 1, "body")).expect("1");
    let before = probe_entity(&mut s, &mut n);
    let err = s
        .register(entity("credential", path, 1, "body"))
        .expect_err("refused, not a no-op");
    assert_type_conflict(err, path, "credential", &["playbook"], "body");
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    // The same-type replay is still the PR 9 no-op.
    assert_eq!(
        s.register(entity("playbook", path, 1, "body"))
            .expect("replay"),
        original
    );
}

/// The row-10 required test: archiving EVERY version never frees the path.
#[test]
fn reuse_after_archiving_every_version_of_the_path_is_still_refused() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "one/archived";
    s.register(entity("playbook", path, 1, "one")).expect("v1");
    s.register(entity("playbook", path, 2, "two")).expect("v2");
    s.archive(path, 1, 10).expect("archive v1");
    s.archive(path, 2, 11).expect("archive v2");
    assert_eq!(s.latest(path).expect("latest"), None, "precondition");
    assert!(
        s.versions(path).expect("versions").is_empty(),
        "precondition"
    );
    assert!(
        !s.resources_of_type("playbook")
            .expect("l")
            .contains(&path.to_string()),
        "precondition: the type index tombstoned the path"
    );

    let before = probe_entity(&mut s, &mut n);
    for (v, c) in [(3, "new"), (1, "one"), (2, "other")] {
        let err = s
            .register(entity("credential", path, v, c))
            .expect_err("still refused");
        assert_type_conflict(err, path, "credential", &["playbook"], "new");
    }
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    assert!(s.resources_of_type("credential").expect("l").is_empty());

    // The recorded type may still register a new version.
    s.register(entity("playbook", path, 3, "three"))
        .expect("same type after archive");
    assert_eq!(s.latest(path).expect("latest").map(|e| e.version), Some(3));
}

#[test]
fn archive_then_restore_then_another_type_is_refused() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "one/restored";
    s.register(entity("credential", path, 1, "c1")).expect("v1");
    s.archive(path, 1, 5).expect("archive");
    s.restore(path, 1).expect("restore");
    let before_view = view(&s, path);
    let before = probe_entity(&mut s, &mut n);
    let err = s
        .register(entity("playbook", path, 2, "pb"))
        .expect_err("refused");
    assert_type_conflict(err, path, "playbook", &["credential"], "pb");
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    assert_eq!(view(&s, path), before_view);
}

// --- register_from_source ---------------------------------------------------------

#[test]
fn register_from_source_under_another_type_appends_no_entity_edge_or_attribute() {
    let (mut s, _d) = store();
    let mut n = 0;
    let path = "one/sourced";
    let first = s
        .register_from_source(entity("playbook", path, 1, COMPOSITION), COMPOSITION, 1)
        .expect("first");
    assert!(first.relations > 0 && first.attributes > 0, "{first:?}");
    let before_view = view(&s, path);
    let with_attr_before = s.resources_with_attribute("uses_tool.playbook").expect("r");

    let (e0, a0, r0) = (
        probe_entity(&mut s, &mut n),
        probe_attr(&mut s),
        probe_rel(&mut s),
    );
    for (v, c) in [
        (2, format!("{COMPOSITION}\n# v2\n")),
        (1, COMPOSITION.into()),
    ] {
        let err = s
            .register_from_source(entity("mcp", path, v, &c), &c, 2)
            .expect_err("refused before extraction");
        assert_type_conflict(err, path, "mcp", &["playbook"], "workflow");
    }
    assert_eq!(probe_entity(&mut s, &mut n), e0 + PROBE_WIDTH, "c1");
    assert_eq!(probe_attr(&mut s), a0 + PROBE_WIDTH, "c3");
    assert_eq!(probe_rel(&mut s), r0 + PROBE_WIDTH, "c2");
    assert_eq!(view(&s, path), before_view);
    assert_eq!(
        s.resources_with_attribute("uses_tool.playbook").expect("r"),
        with_attr_before
    );
    assert!(s.resources_of_type("mcp").expect("l").is_empty());
}

// --- durability ------------------------------------------------------------------

#[test]
fn the_rule_survives_drop_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = "one/durable";
    {
        let mut s = open(dir.path());
        s.register(entity("playbook", path, 1, "one")).expect("v1");
        s.archive(path, 1, 3).expect("archive");
    }
    let mut s = open(dir.path());
    let mut n = 0;
    let before = probe_entity(&mut s, &mut n);
    let err = s
        .register(entity("credential", path, 2, "two"))
        .expect_err("refused after reopen");
    assert_type_conflict(err, path, "credential", &["playbook"], "two");
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    s.register(entity("playbook", path, 2, "two"))
        .expect("same type after reopen");
    drop(s);
    let s = open(dir.path());
    let got: Vec<(u32, String)> = s
        .versions(path)
        .expect("versions")
        .into_iter()
        .map(|e| (e.version, e.resource_type))
        .collect();
    assert_eq!(got, vec![(2, "playbook".into())]);
}

// --- the frozen v1.0.1 fixture -----------------------------------------------------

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

/// Every registered path in the fixture and its one type
/// (`fixtures/v1_0_1_store_generator.rs.txt`). It holds no multi-type path.
const FIXTURE_PATHS: [(&str, &str); 12] = [
    ("fixtures/parent", "playbook"),
    ("fixtures/child", "playbook"),
    ("fixtures/multi", "playbook"),
    ("fixtures/gone", "playbook"),
    ("fixtures/restored", "playbook"),
    ("fixtures/sourced", "playbook"),
    ("keychain/openai", "credential"),
    ("automation/agents/mcp/firestore", "mcp"),
    ("adiona/category/10", "table"),
    ("adiona/category/11", "table"),
    ("adiona/trip/100", "table"),
    ("docs/parent_notes", "memory"),
];

#[test]
fn v1_0_1_fixture_paths_keep_their_type() {
    let (_dir, root) = fixture_copy();
    let mut s = open(&root);
    let mut n = 0;

    // Reads first: every live version of every fixture path carries its one type.
    let views: Vec<_> = FIXTURE_PATHS
        .iter()
        .map(|(p, _)| s.versions(p).expect("versions"))
        .collect();
    for ((p, t), versions) in FIXTURE_PATHS.iter().zip(&views) {
        for e in versions {
            assert_eq!(&e.resource_type, t, "{p}");
        }
    }

    // A cross-type registration on each path (new version 9) is refused, appending
    // nothing — including `fixtures/gone`, whose every version is archived.
    let before = probe_entity(&mut s, &mut n);
    for (p, t) in FIXTURE_PATHS {
        let other = if t == "memory" { "playbook" } else { "memory" };
        let err = s
            .register(entity(other, p, 9, "cross"))
            .expect_err("refused");
        assert_type_conflict(err, p, other, &[t], "cross");
    }
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    let after: Vec<_> = FIXTURE_PATHS
        .iter()
        .map(|(p, _)| s.versions(p).expect("versions"))
        .collect();
    assert_eq!(after, views, "reads are unchanged");

    // A new same-type version on a fixture path is accepted.
    s.register(entity("playbook", "fixtures/parent", 3, "v: 3\n"))
        .expect("v3");
    s.register(entity("credential", "keychain/openai", 2, "k2"))
        .expect("credential v2");
    assert_eq!(
        s.latest("fixtures/parent").expect("l").map(|e| e.version),
        Some(3)
    );
}

// --- a legacy (pre-PR-10) mixed-type path ------------------------------------------

/// Append a second-type registration **the pre-PR-10 way**: a forward `Registered` row
/// then its type-index row, straight through the c1 engine, bypassing the check. This
/// is exactly what `append_registration` wrote before PR 10, so it reproduces a store
/// written by v1.5.1 or earlier.
fn legacy_append_registration(root: &Path, e: Entity) {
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
    let (path, version, rt) = (e.path.clone(), e.version, e.resource_type.clone());
    eng.append_writer_assigned(EntityOp {
        op_seq: 0,
        path: path.clone(),
        version,
        op: EntityOpKind::Registered(Box::new(e)),
        actor: None,
    })
    .expect("forward");
    eng.append_writer_assigned(EntityOp {
        op_seq: 0,
        path: path.clone(),
        version: 0,
        op: EntityOpKind::TypeIndex {
            index: catalog_store::datasets::type_key(&rt),
            path,
            live: true,
        },
        actor: None,
    })
    .expect("type index");
}

/// **ASSUMPTION (spec-literal):** the requested type must equal EVERY type ever
/// recorded, so a legacy path recorded under two types accepts no further registration
/// of any type — not even a same-hash replay of a version it already holds. Its reads,
/// reopen, archive and restore are unchanged, and nothing is rewritten.
#[test]
fn a_legacy_mixed_type_path_reads_unchanged_and_is_frozen_for_new_registrations() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = "legacy/mixed";
    {
        let mut s = open(dir.path());
        s.register(entity("playbook", path, 1, "pb")).expect("v1");
    }
    legacy_append_registration(dir.path(), entity("credential", path, 2, "cred"));

    let mut s = open(dir.path());
    let mut n = 0;
    let legacy_view = view(&s, path);
    let got: Vec<(u32, String)> = legacy_view
        .0
        .iter()
        .map(|e| (e.version, e.resource_type.clone()))
        .collect();
    assert_eq!(
        got,
        vec![(1, "playbook".into()), (2, "credential".into())],
        "the legacy store reads as written"
    );
    assert_eq!(legacy_view.2, vec![path.to_string()], "listed as playbook");
    assert_eq!(
        legacy_view.3,
        vec![path.to_string()],
        "listed as credential"
    );

    let before = probe_entity(&mut s, &mut n);
    for (t, v, c) in [
        ("playbook", 3, "pb3"),
        ("credential", 3, "cred3"),
        ("playbook", 1, "pb"),
        ("credential", 2, "cred"),
        ("mcp", 4, "m"),
    ] {
        let err = s.register(entity(t, path, v, c)).expect_err("frozen");
        assert_type_conflict(err, path, t, &["credential", "playbook"], "pb3");
    }
    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
    assert_eq!(view(&s, path), legacy_view, "nothing rewritten");

    // Reopen: still identical.
    drop(s);
    let mut s = open(dir.path());
    assert_eq!(view(&s, path), legacy_view);

    // Archive and restore of existing versions keep working.
    s.archive(path, 2, 42).expect("archive v2");
    assert_eq!(s.latest(path).expect("l").map(|e| e.version), Some(1));
    s.restore(path, 2).expect("restore v2");
    assert_eq!(
        s.latest(path)
            .expect("l")
            .map(|e| (e.version, e.resource_type)),
        Some((2, "credential".into()))
    );
}

// --- normalisation -----------------------------------------------------------------

/// Types compare in the store's canonical form: lowercase, as `type_key` files the
/// listing. The store does not trim (callers do), so a padded type is a different type.
#[test]
fn type_names_compare_case_insensitively_and_untrimmed() {
    let (mut s, _d) = store();
    let path = "one/case";
    s.register(entity("Playbook", path, 1, "a")).expect("v1");
    s.register(entity("playbook", path, 2, "b"))
        .expect("same type, other case");
    s.register(entity("PLAYBOOK", path, 3, "c"))
        .expect("same type, upper case");
    assert_eq!(
        s.resources_of_type("playbook").expect("l"),
        vec![path.to_string()]
    );
    let err = s
        .register(entity("Credential", path, 4, "d"))
        .expect_err("another type");
    assert_type_conflict(err, path, "Credential", &["playbook"], "zzz");
    let err = s
        .register(entity(" playbook", path, 4, "d"))
        .expect_err("not trimmed by the store");
    assert_type_conflict(err, path, " playbook", &["playbook"], "zzz");
}

// --- property ----------------------------------------------------------------------

/// SplitMix64: `proptest` is not a dev-dependency of this crate and none may be added,
/// so the property runs over a fixed set of seeds.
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

/// Over random sequences of register (type, version, content), archive, restore and
/// reopen on a small path set: every path's set of recorded types has size 1, a
/// registration is refused exactly when its type differs from the path's first type,
/// and every refusal appends nothing.
#[test]
fn property_every_path_has_exactly_one_recorded_type() {
    const PATHS: [&str; 3] = ["prop/a", "prop/b", "prop/c"];
    const TYPES: [&str; 4] = ["playbook", "Playbook", "credential", "mcp"];
    const CONTENTS: [&str; 3] = ["alpha", "beta", "gamma"];

    for seed in 0..24u64 {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let mut rng = Rng(seed);
        let mut s = open(&root);
        let mut n = 0;
        let mut first_type: BTreeMap<&str, String> = BTreeMap::new();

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
                    let t = TYPES[rng.below(4) as usize];
                    let c = CONTENTS[rng.below(3) as usize];
                    let before = probe_entity(&mut s, &mut n);
                    let got = s.register(entity(t, path, version, c));
                    let canon = t.to_lowercase();
                    match first_type.get(path) {
                        Some(ft) if *ft != canon => {
                            let err = got.expect_err("cross-type refused");
                            assert!(
                                TypeConflict::from_error(&err).is_some(),
                                "seed {seed} step {step}: {err}"
                            );
                            assert_eq!(
                                probe_entity(&mut s, &mut n),
                                before + PROBE_WIDTH,
                                "seed {seed} step {step}: a refusal appended"
                            );
                        }
                        _ => {
                            // Same type: accepted, a no-op, or a PR 9 content refusal —
                            // never a type conflict.
                            if let Err(e) = &got {
                                assert!(
                                    TypeConflict::from_error(e).is_none(),
                                    "seed {seed} step {step}: {e}"
                                );
                            } else {
                                first_type.entry(path).or_insert(canon);
                            }
                        }
                    }
                }
            }
        }

        // Reopen, then read each path's recorded type SET back from the store itself:
        // a refusal's `recorded` is the fold over every `Registered` op of the path, so
        // it must be exactly the model's one type.
        drop(s);
        let mut s = open(&root);
        for path in PATHS {
            match first_type.get(path) {
                Some(ft) => {
                    let other = if ft == "mcp" { "table" } else { "mcp" };
                    let before = probe_entity(&mut s, &mut n);
                    let err = s
                        .register(entity(other, path, 9, "x"))
                        .expect_err("cross-type refused");
                    let c = TypeConflict::from_error(&err).expect("type conflict");
                    assert_eq!(c.recorded, vec![ft.clone()], "seed {seed}: {path}");
                    assert_eq!(probe_entity(&mut s, &mut n), before + PROBE_WIDTH);
                    if let Some(e) = s.latest(path).expect("latest") {
                        assert_eq!(&e.resource_type.to_lowercase(), ft, "seed {seed}");
                    }
                }
                None => assert!(
                    s.versions(path).expect("versions").is_empty(),
                    "seed {seed}: {path}"
                ),
            }
            // Never listed under more than one type.
            let listed_under = ["playbook", "credential", "mcp"]
                .iter()
                .filter(|t| listing(&s, t).contains(&path.to_string()))
                .count();
            assert!(
                listed_under <= 1,
                "seed {seed}: {path} listed {listed_under}x"
            );
        }
    }
}
