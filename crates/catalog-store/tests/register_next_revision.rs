//! **`register_next_from_source`: store-allocated revisions for ingest** (roadmap PR 16;
//! design/unified-catalog.md §4.2, §3.4 *As built (PR 16)*).
//!
//! * the first revision of a fresh path is 1; changed content is `max + 1`; the
//!   entity's `version` field is ignored;
//! * content equal to the **latest** recorded revision (archived included) is a no-op
//!   that appends nothing to c1–c4 and returns that revision, `deduplicated: true`;
//! * dedup is against the latest revision only: A → B → A is a new revision;
//! * an orphan archive/restore slot above `max` is skipped (the publish rule);
//! * the PR 10 type rule runs first and a refusal appends nothing;
//! * v1 rows only: it works with `CATALOG_V2_WRITES` off;
//! * it survives a reopen, and the single writer (`&mut self`, a mutex in the API)
//!   makes concurrent callers get distinct revisions.
//!
//! "Nothing was appended" is proved by sequence arithmetic, as in
//! `version_immutability.rs`: an unrelated probe write before and after the call must
//! be exactly one probe's width apart in every dataset.

use catalog_model::{
    Attribute, AttributeValue, CatalogError, CatalogRepository, Entity, EntityRef, Provenance,
    Relation, RelationKind, ResourceType,
};
use catalog_store::{CatalogStore, RegisteredRevision, StoreConfig};
use std::path::Path;

const COMPOSITION: &str =
    include_str!("../../catalog-extract/tests/fixtures/playbook_composition.yaml");

fn open(root: &Path) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(false)).expect("open")
}

fn store() -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = open(dir.path());
    (s, dir)
}

fn hash(content: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in content.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}").repeat(4)
}

/// `version` is deliberately a value the store must ignore.
fn entity(rt: &str, path: &str, content: &str) -> Entity {
    Entity {
        resource_type: rt.into(),
        path: path.into(),
        version: 99,
        entity_id: 7,
        content: Some(content.into()),
        content_sha256: hash(content),
        archived_at: None,
        meta: None,
    }
}

fn next(s: &mut CatalogStore, path: &str, content: &str) -> RegisteredRevision {
    s.register_next_from_source(entity("playbook", path, content), content, 1, &[])
        .expect("register_next_from_source")
}

fn revisions(s: &CatalogStore, path: &str) -> Vec<(u32, bool)> {
    s.revisions(path)
        .expect("revisions")
        .iter()
        .map(|r| (r.entity.version, r.archived))
        .collect()
}

// --- probes: one logical write per dataset, two sequences each ------------------

const PROBE_WIDTH: u64 = 2;

struct Probes {
    n: u32,
}

impl Probes {
    fn all(&mut self, s: &mut CatalogStore) -> [u64; 4] {
        self.n += 1;
        let n = self.n;
        [
            s.register(entity("playbook", &format!("probe/e/{n}"), "probe"))
                .expect("c1 probe"),
            s.assert_relation(Relation::new(
                EntityRef::pinned("playbook", "probe/rel", 1),
                EntityRef::latest("playbook", format!("probe/target/{n}")),
                RelationKind::Invokes,
                Provenance::Declared,
            ))
            .expect("c2 probe"),
            s.set_attribute(
                "probe/attrs",
                Attribute::new(9, "labels.probe", AttributeValue::Integer(i64::from(n))),
            )
            .expect("c3 probe"),
            s.declare_type(ResourceType::new(format!("probe{n}"), false, true))
                .expect("c4 probe"),
        ]
    }

    /// Asserts that nothing but the probes was appended between `before` and now.
    fn assert_nothing_between(&mut self, s: &mut CatalogStore, before: [u64; 4], what: &str) {
        let after = self.all(s);
        for (i, ds) in ["c1", "c2", "c3", "c4"].iter().enumerate() {
            assert_eq!(
                after[i],
                before[i] + PROBE_WIDTH,
                "{what}: something was appended to {ds}"
            );
        }
    }
}

#[test]
fn the_probe_arithmetic_holds() {
    let (mut s, _d) = store();
    let mut p = Probes { n: 0 };
    let before = p.all(&mut s);
    p.assert_nothing_between(&mut s, before, "two probes");
}

#[test]
fn the_first_revision_is_1_and_changed_content_is_max_plus_one_whatever_the_version_says() {
    let (mut s, _d) = store();
    let r1 = next(&mut s, "n/pb", COMPOSITION);
    assert_eq!((r1.revision, r1.deduplicated), (1, false), "{r1:?}");
    assert!(r1.relations > 0, "extraction rows are written: {r1:?}");
    assert!(r1.attributes > 0, "{r1:?}");
    let changed = format!("{COMPOSITION}\n# edited\n");
    let r2 = next(&mut s, "n/pb", &changed);
    assert_eq!((r2.revision, r2.deduplicated), (2, false));
    assert!(r2.op_seq > r1.op_seq);
    assert_eq!(revisions(&s, "n/pb"), vec![(1, false), (2, false)]);
    assert_eq!(
        s.latest("n/pb").expect("latest").and_then(|e| e.content),
        Some(changed)
    );
    // The relations of revision 2 pin revision 2.
    let pinned: Vec<Option<u32>> = s
        .relations_from("n/pb")
        .expect("edges")
        .iter()
        .map(|r| r.from_entity.version)
        .collect();
    assert!(pinned.iter().all(|v| *v == Some(2)), "{pinned:?}");
}

#[test]
fn same_content_as_the_latest_revision_appends_nothing_to_c1_through_c4() {
    let (mut s, _d) = store();
    let first = next(&mut s, "n/same", COMPOSITION);
    let edges = s.relations_from("n/same").expect("edges");
    let attrs = s.attributes_all_langs("n/same").expect("attrs");
    let mut p = Probes { n: 0 };
    let before = p.all(&mut s);
    for _ in 0..3 {
        let again = next(&mut s, "n/same", COMPOSITION);
        assert_eq!(
            again,
            RegisteredRevision {
                revision: 1,
                op_seq: first.op_seq,
                deduplicated: true,
                relations: 0,
                attributes: 0,
            }
        );
    }
    p.assert_nothing_between(&mut s, before, "three same-content calls");
    assert_eq!(s.relations_from("n/same").expect("edges"), edges);
    assert_eq!(s.attributes_all_langs("n/same").expect("attrs"), attrs);
    assert_eq!(revisions(&s, "n/same"), vec![(1, false)]);
}

#[test]
fn reverting_to_an_older_revisions_content_is_a_new_revision() {
    let (mut s, _d) = store();
    let (a, b) = ("k: a\n", "k: b\n");
    assert_eq!(next(&mut s, "n/revert", a).revision, 1);
    assert_eq!(next(&mut s, "n/revert", b).revision, 2);
    let back = next(&mut s, "n/revert", a);
    assert_eq!(
        (back.revision, back.deduplicated),
        (3, false),
        "dedup is against the latest revision only"
    );
    assert!(next(&mut s, "n/revert", a).deduplicated);
}

#[test]
fn an_archived_latest_revision_still_dedups_and_stays_archived() {
    let (mut s, _d) = store();
    next(&mut s, "n/arch", "k: a\n");
    s.archive("n/arch", 1, 5).expect("archive");
    let mut p = Probes { n: 0 };
    let before = p.all(&mut s);
    let again = next(&mut s, "n/arch", "k: a\n");
    assert_eq!((again.revision, again.deduplicated), (1, true));
    p.assert_nothing_between(&mut s, before, "a replay onto an archived latest");
    assert_eq!(s.latest("n/arch").expect("latest"), None, "not restored");
    // Changed content after an archived latest is max + 1.
    let r = next(&mut s, "n/arch", "k: b\n");
    assert_eq!((r.revision, r.deduplicated), (2, false));
    assert_eq!(revisions(&s, "n/arch"), vec![(1, true), (2, false)]);
}

#[test]
fn an_orphan_archive_or_restore_slot_is_skipped() {
    let (mut s, _d) = store();
    // Fresh path whose revision 1 already carries an orphan archive (the permissive
    // legacy archive appends one for a never-registered version).
    s.archive("n/orphan", 1, 5).expect("orphan archive");
    assert_eq!(next(&mut s, "n/orphan", "k: a\n").revision, 2);
    // Orphan archive and restore above max.
    s.archive("n/orphan", 3, 6).expect("orphan archive");
    s.restore("n/orphan", 4).expect("orphan restore");
    let r = next(&mut s, "n/orphan", "k: b\n");
    assert_eq!(r.revision, 5, "3 and 4 stay permanent holes");
    assert_eq!(revisions(&s, "n/orphan"), vec![(2, false), (5, false)]);
}

#[test]
fn a_cross_type_registration_is_refused_and_appends_nothing() {
    let (mut s, _d) = store();
    next(&mut s, "n/typed", COMPOSITION);
    let mut p = Probes { n: 0 };
    let before = p.all(&mut s);
    let err = s
        .register_next_from_source(entity("mcp", "n/typed", "k: other\n"), "k: other\n", 1, &[])
        .expect_err("a second type is refused");
    assert!(matches!(err, CatalogError::AlreadyExists(_)), "{err:?}");
    let c = catalog_model::TypeConflict::from_error(&err).expect("a TypeConflict");
    assert_eq!(c.recorded, vec!["playbook".to_string()]);
    p.assert_nothing_between(&mut s, before, "a cross-type refusal");
    // Same content under another type is refused too, never a dedup.
    assert!(s
        .register_next_from_source(entity("mcp", "n/typed", COMPOSITION), COMPOSITION, 1, &[])
        .is_err());
}

#[test]
fn informational_attributes_are_recorded_and_an_extracted_one_of_the_same_name_wins() {
    let (mut s, _d) = store();
    let src = "kind: Playbook\nmetadata:\n  path: n/info\n  labels:\n    metadata_version: explicit\n    other: x\n";
    let informational = [
        Attribute::new(
            0,
            "labels.metadata_version",
            AttributeValue::Text("1.0".into()),
        ),
        Attribute::new(0, "labels.extra", AttributeValue::Text("y".into())),
    ];
    let r = s
        .register_next_from_source(entity("playbook", "n/info", src), src, 1, &informational)
        .expect("register");
    assert_eq!(
        r.attributes, 3,
        "two labels + one informational (the colliding one is dropped)"
    );
    let attrs = s.attributes("n/info").expect("attrs");
    assert_eq!(
        attrs["labels.metadata_version"].value,
        AttributeValue::Text("explicit".into())
    );
    assert_eq!(
        attrs["labels.extra"].value,
        AttributeValue::Text("y".into())
    );
    // A dedup writes no informational attribute either.
    let again = s
        .register_next_from_source(entity("playbook", "n/info", src), src, 1, &informational)
        .expect("again");
    assert_eq!((again.deduplicated, again.attributes), (true, 0));
}

fn label(v: &str) -> [Attribute; 1] {
    [Attribute::new(
        0,
        catalog_model::METADATA_VERSION_ATTRIBUTE,
        AttributeValue::Text(v.into()),
    )]
}

fn current_label(s: &CatalogStore, path: &str) -> Option<AttributeValue> {
    s.attributes(path)
        .expect("attributes")
        .get(catalog_model::METADATA_VERSION_ATTRIBUTE)
        .map(|a| a.value.clone())
}

fn labelled(s: &CatalogStore) -> Vec<String> {
    let mut v = s
        .resources_with_attribute(catalog_model::METADATA_VERSION_ATTRIBUTE)
        .expect("reverse");
    v.sort();
    v
}

/// Round-2 review: attributes are per path, latest wins, and a registration never
/// unsets on its own — so without a clear, `"1.0"` would still read as the label of a
/// later revision whose `metadata.version` is a semver or absent. A new revision with
/// no `labels.metadata_version` unsets it (forward `Unset` + reverse tombstone); a new
/// value replaces it; a deduplicated call appends nothing.
#[test]
fn a_new_revision_without_the_metadata_version_label_unsets_the_stale_one() {
    let (mut s, _d) = store();
    let reg = |s: &mut CatalogStore, path: &str, body: &str, info: &[Attribute]| {
        s.register_next_from_source(entity("playbook", path, body), body, 1, info)
            .expect("register")
    };

    // "1.0" -> semver "1.2.3" (the caller passes no informational label) clears it.
    assert_eq!(
        reg(&mut s, "m/semver", "v: 1.0\n", &label("1.0")).revision,
        1
    );
    assert_eq!(
        current_label(&s, "m/semver"),
        Some(AttributeValue::Text("1.0".into()))
    );
    let r = reg(&mut s, "m/semver", "v: 1.2.3\n", &[]);
    assert_eq!((r.revision, r.deduplicated, r.attributes), (2, false, 0));
    assert_eq!(
        current_label(&s, "m/semver"),
        None,
        "the stale label is unset"
    );

    // "1.0" -> absent clears it too.
    reg(&mut s, "m/absent", "v: 1.0\n", &label("1.0"));
    reg(&mut s, "m/absent", "no: version\n", &[]);
    assert_eq!(current_label(&s, "m/absent"), None);

    // "1.0" -> "2.0" updates it.
    reg(&mut s, "m/update", "v: 1.0\n", &label("1.0"));
    reg(&mut s, "m/update", "v: 2.0\n", &label("2.0"));
    assert_eq!(
        current_label(&s, "m/update"),
        Some(AttributeValue::Text("2.0".into()))
    );

    // An extracted `metadata.labels.metadata_version` counts as carrying it: no unset.
    reg(&mut s, "m/explicit", "v: 1.0\n", &label("1.0"));
    let explicit =
        "kind: Playbook\nmetadata:\n  path: m/explicit\n  labels:\n    metadata_version: x\n";
    reg(&mut s, "m/explicit", explicit, &[]);
    assert_eq!(
        current_label(&s, "m/explicit"),
        Some(AttributeValue::Text("x".into()))
    );

    // The reverse index agrees with the forward fold (tombstoned, not just shadowed).
    assert_eq!(
        labelled(&s),
        vec!["m/explicit".to_string(), "m/update".to_string()]
    );

    // An unchanged re-run appends nothing — no second unset either — and a path that
    // never had the label gets no unset row on a new revision.
    let mut p = Probes { n: 0 };
    let before = p.all(&mut s);
    assert!(reg(&mut s, "m/semver", "v: 1.2.3\n", &[]).deduplicated);
    assert!(reg(&mut s, "m/update", "v: 2.0\n", &label("2.0")).deduplicated);
    p.assert_nothing_between(&mut s, before, "unchanged re-runs");
    reg(&mut s, "m/never", "a: 1\n", &[]);
    let before = p.all(&mut s);
    let r = reg(&mut s, "m/never", "a: 2\n", &[]);
    assert_eq!(r.revision, 2);
    let after = p.all(&mut s);
    assert_eq!(
        after[2],
        before[2] + PROBE_WIDTH,
        "no c3 row for a label never set"
    );
    assert_eq!(current_label(&s, "m/never"), None);
}

/// v1-only by contract: an entity carrying `Entity.meta` is refused
/// **unconditionally** — with `CATALOG_V2_WRITES` off AND on (round-1 review: with the
/// gate on it used to be accepted and its `meta` persisted) — and nothing at all is
/// appended to c1–c4.
#[test]
fn a_meta_carrying_entity_is_refused_with_the_gate_off_and_on() {
    for gate in [false, true] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s =
            CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(gate)).expect("open");
        let mut probes = Probes { n: 0 };
        let before = probes.all(&mut s);
        let mut e = entity("playbook", "n/meta", "k: v\n");
        e.meta = Some(catalog_model::VersionMeta::new(
            catalog_model::canonical_digest("k: v\n").expect("digest"),
            catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK,
        ));
        let err = s
            .register_next_from_source(e, "k: v\n", 1, &[])
            .expect_err("meta refused");
        assert!(
            matches!(err, CatalogError::InvalidIdentifier(_))
                && err.to_string().contains("does not accept `Entity.meta`"),
            "gate {gate}: {err}"
        );
        assert!(
            s.revisions("n/meta").expect("revisions").is_empty(),
            "gate {gate}"
        );
        probes.assert_nothing_between(&mut s, before, &format!("meta refused, gate {gate}"));
    }
}

#[test]
fn allocated_revisions_survive_drop_and_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut s = open(dir.path());
        assert_eq!(next(&mut s, "n/durable", "k: a\n").revision, 1);
        assert_eq!(next(&mut s, "n/durable", "k: b\n").revision, 2);
    }
    let mut s = open(dir.path());
    assert_eq!(revisions(&s, "n/durable"), vec![(1, false), (2, false)]);
    let same = next(&mut s, "n/durable", "k: b\n");
    assert_eq!((same.revision, same.deduplicated), (2, true));
    assert_eq!(next(&mut s, "n/durable", "k: c\n").revision, 3);
    drop(s);
    let s = open(dir.path());
    assert_eq!(
        s.latest("n/durable").expect("latest").map(|e| e.version),
        Some(3)
    );
}

/// The single writer: callers sharing the store behind a mutex (as `catalog-api` does)
/// each get a distinct revision, because the read-allocate-append runs inside one
/// `&mut self` call.
#[test]
fn concurrent_callers_behind_the_single_writer_get_distinct_revisions() {
    let dir = tempfile::tempdir().expect("tempdir");
    let shared: std::sync::Arc<std::sync::Mutex<dyn CatalogRepository + Send>> =
        std::sync::Arc::new(std::sync::Mutex::new(open(dir.path())));
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let shared = shared.clone();
            std::thread::spawn(move || {
                let body = format!("k: {i}\n");
                shared
                    .lock()
                    .expect("lock")
                    .register_next_from_source(entity("playbook", "n/race", &body), &body, 1, &[])
                    .expect("register")
                    .revision
            })
        })
        .collect();
    let mut got: Vec<u32> = handles
        .into_iter()
        .map(|h| h.join().expect("join"))
        .collect();
    got.sort();
    assert_eq!(got, (1..=8).collect::<Vec<u32>>());
}

// --- PR 18: the read-only plan, the dedup condition, bundle provenance labels ----

fn text_attr(name: &str, value: &str) -> Attribute {
    Attribute::new(0, name, AttributeValue::Text(value.into()))
}

/// `plan_next_from_source` predicts exactly what `register_next_from_source` does
/// (append, dedup, refusal) and appends nothing itself.
#[test]
fn the_plan_matches_the_registration_and_appends_nothing() {
    use catalog_store::NextRevisionPlan;
    let (mut s, _d) = store();
    let mut p = Probes { n: 0 };
    let path = "n/plan";

    let before = p.all(&mut s);
    let plan = s
        .plan_next_from_source(&entity("playbook", path, COMPOSITION), None)
        .expect("plan");
    p.assert_nothing_between(&mut s, before, "plan of a fresh path");
    assert_eq!(plan, NextRevisionPlan::Append { revision: 1 });
    let r1 = next(&mut s, path, COMPOSITION);
    assert_eq!(r1.revision, plan.revision());

    let plan = s
        .plan_next_from_source(&entity("playbook", path, COMPOSITION), None)
        .expect("plan");
    assert_eq!(
        plan,
        NextRevisionPlan::Deduplicated {
            revision: 1,
            op_seq: r1.op_seq
        }
    );

    // A type conflict: refused by the plan exactly as by the registration.
    let before = p.all(&mut s);
    let e = s
        .plan_next_from_source(&entity("credential", path, "x"), None)
        .expect_err("type conflict");
    assert!(catalog_model::TypeConflict::from_error(&e).is_some(), "{e}");
    p.assert_nothing_between(&mut s, before, "refused plan");
}

/// Revision exhaustion: a path whose highest revision is `u32::MAX` is refused by
/// the plan (and the registration) for changed content, and nothing is appended;
/// unchanged content still deduplicates.
#[test]
fn revision_exhaustion_is_refused_by_the_plan_and_appends_nothing() {
    let (mut s, _d) = store();
    let mut p = Probes { n: 0 };
    let path = "n/max";
    let mut at_max = entity("playbook", path, "at max");
    at_max.version = u32::MAX;
    s.register(at_max).expect("seed u32::MAX");

    let before = p.all(&mut s);
    let e = s
        .plan_next_from_source(&entity("playbook", path, "changed"), None)
        .expect_err("exhausted");
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e}");
    let e = s
        .register_next_from_source(entity("playbook", path, "changed"), "changed", 1, &[])
        .expect_err("exhausted");
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e}");
    p.assert_nothing_between(&mut s, before, "exhaustion");

    let same = s
        .plan_next_from_source(&entity("playbook", path, "at max"), None)
        .expect("same content plans a dedup");
    assert_eq!(same.revision(), u32::MAX);
}

/// `register_next_from_source_with(.., Some(attr))`: same content deduplicates only
/// while the path's current `attr.name` equals `attr.value`; otherwise a new
/// revision (same content) is appended.
#[test]
fn a_dedup_condition_on_an_attribute_allocates_a_new_revision_when_it_differs() {
    let (mut s, _d) = store();
    let path = "n/cond";
    let digest = |v: &str| text_attr("ingest.bundle.manifest_digest", v);
    let reg = |s: &mut CatalogStore, d: &Attribute| {
        s.register_next_from_source_with(
            entity("bundle", path, "facade"),
            "facade",
            1,
            std::slice::from_ref(d),
            Some(d),
        )
        .expect("register")
    };
    let a = digest("sha256:aa");
    let b = digest("sha256:bb");
    let r1 = reg(&mut s, &a);
    assert_eq!((r1.revision, r1.deduplicated), (1, false));
    let again = reg(&mut s, &a);
    assert_eq!((again.revision, again.deduplicated), (1, true));
    let r2 = reg(&mut s, &b);
    assert_eq!((r2.revision, r2.deduplicated), (2, false));
    assert_eq!(
        s.attributes(path).expect("attrs")["ingest.bundle.manifest_digest"].value,
        b.value
    );
    // `None` is exactly the plain registration: content alone decides.
    let plain = s
        .register_next_from_source(entity("bundle", path, "facade"), "facade", 1, &[])
        .expect("plain");
    assert_eq!((plain.revision, plain.deduplicated), (2, true));
}

/// The PR 16 stale-label unset covers the `ingest.bundle.*` prefix: a new revision
/// without them unsets them (v1 `Unset` rows); a deduplicated call unsets nothing;
/// other attributes are untouched.
#[test]
fn a_new_revision_without_bundle_provenance_unsets_it() {
    let (mut s, _d) = store();
    let path = "n/prov";
    let prov = [
        text_attr("ingest.bundle.publisher", "np-x"),
        text_attr("ingest.bundle.source", "bundle:aa"),
        text_attr("labels.team", "core"),
    ];
    s.register_next_from_source(entity("playbook", path, "v1"), "v1", 1, &prov)
        .expect("v1");
    // Deduplicated: nothing unset.
    let d = s
        .register_next_from_source(entity("playbook", path, "v1"), "v1", 1, &[])
        .expect("dedup");
    assert!(d.deduplicated);
    assert!(s
        .attributes(path)
        .expect("attrs")
        .contains_key("ingest.bundle.publisher"));

    s.register_next_from_source(entity("playbook", path, "v2"), "v2", 1, &[])
        .expect("v2");
    let attrs = s.attributes(path).expect("attrs");
    assert!(
        attrs.keys().all(|n| !n.starts_with("ingest.bundle.")),
        "{attrs:?}"
    );
    assert!(
        attrs.contains_key("labels.team"),
        "not an ingest label: kept"
    );
}
