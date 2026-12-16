//! **Pointer registration and reverse lookup by URI** (design/unified-catalog.md
//! §2.7, ADR-1, §3.2 `catalog.pointer.registered`, §3.3 "pointer by URI", §3.4;
//! roadmap PR 15): `register_pointer`, `pointers_at_uri`, the no-rows guard on the
//! v2 publish/import path (D3), the 64 KiB cap, the path/type mapping, reopen
//! durability, `tick()` non-interference and the v1.0.1 fixture.
//!
//! Crash simulations (a lost reverse row, a crash after c1) and forged
//! `sys.at_uri.*` rows need the private append points: they are unit tests in
//! `src/store/pointers.rs`.

use catalog_model::lifecycle::{MEDIA_TYPE_PLAYBOOK, MEDIA_TYPE_POINTER};
use catalog_model::pointer::{check_content_size, MAX_POINTER_CONTENT_BYTES};
use catalog_model::{
    Attribute, AttributeValue, CatalogError, DatasetPointer, Entity, EntityRef, Freshness,
    Lifecycle, Locator, PointerScope, Provenance, PublishRequest, Relation, RelationKind,
    ResourceType, SchemaFingerprint, SchemaFormat,
};
use catalog_store::{CatalogStore, StoreConfig};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const ACTOR: &str = "token:publish";

fn open(root: &Path, v2: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2)).expect("open")
}

fn pointer(uri: &str) -> DatasetPointer {
    DatasetPointer::new(Locator::parse(uri).expect("locator"))
}

fn versioned(uri: &str, version_id: &str) -> DatasetPointer {
    let mut p = pointer(uri);
    p.version_id = Some(version_id.into());
    p
}

fn at(s: &CatalogStore, uri: &str) -> Vec<(String, u32)> {
    s.pointers_at_uri(uri)
        .expect("pointers at uri")
        .items
        .into_iter()
        .map(|i| (i.path, i.revision))
        .collect()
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

/// What advanced between two probes beyond the probe itself (2 per dataset).
fn appended(before: Seqs, after: Seqs) -> [u64; 4] {
    std::array::from_fn(|i| after.0[i] - before.0[i] - 2)
}

/// Run `f`, which must fail, and assert it appended nothing to c1–c4.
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

// ---------------------------------------------------------------------------
// Reverse lookup by URI: set equality, normal forms
// ---------------------------------------------------------------------------

const TYPES: [(&str, &str); 3] = [
    ("dataset", "datasets"),
    ("artifact", "artifacts"),
    ("model", "models"),
];

/// Every spelling here normalizes to one canonical locator per row (same hash);
/// different rows never share a hash.
const URIS: [(&str, &[&str]); 5] = [
    (
        "https://data.acme.com/",
        &[
            "HTTPS://Data.Acme.COM:443",
            "https://data.acme.com",
            "https://DATA.acme.com:443/",
        ],
    ),
    ("s3://bucket/Key", &["S3://bucket/Key"]),
    ("s3://bucket/key", &["s3://bucket/key"]),
    (
        "gs://bucket/obj/part-%C3%A9",
        &["GS://bucket/obj/part-%c3%a9"],
    ),
    (
        "db://warehouse/sales.orders",
        &["DB://warehouse/sales.orders"],
    ),
];

/// 60 pointer paths in four namespaces and three types, spread over five URIs and
/// registered with varying spellings: `pointers_at_uri` equals the expected set
/// for every spelling of every URI, the five hashes are distinct (`s3://bucket/Key`
/// vs `s3://bucket/key` included), and an unregistered URI answers empty.
#[test]
fn reverse_lookup_by_uri_is_the_exact_set_across_many_paths_and_normal_forms() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut want: BTreeMap<&str, BTreeSet<(String, u32)>> = BTreeMap::new();
    let mut i = 0usize;
    for ns in ["alpha", "beta", "gamma", "delta"] {
        for k in 0..15 {
            let (ty, seg) = TYPES[k % 3];
            let (canonical, spellings) = URIS[i % URIS.len()];
            // Register through a non-canonical spelling half of the time.
            let spelled = if i.is_multiple_of(2) {
                canonical
            } else {
                spellings[i % spellings.len()]
            };
            let path = format!("{ns}/{seg}/item-{k}");
            let rec = s
                .register_pointer(ty, &path, &versioned(spelled, &format!("v{i}")), ACTOR)
                .unwrap_or_else(|e| panic!("{path} at {spelled}: {e}"));
            assert_eq!(rec.revision, 1);
            assert!(rec.index_appended && !rec.deduplicated && !rec.reverse_repaired);
            assert_eq!(rec.uri_hash, Locator::parse(canonical).unwrap().uri_hash());
            want.entry(canonical).or_default().insert((path, 1));
            i += 1;
        }
    }
    assert_eq!(i, 60);
    let mut hashes = BTreeSet::new();
    for (canonical, spellings) in URIS {
        let expected: Vec<(String, u32)> = want[canonical].iter().cloned().collect();
        assert_eq!(expected.len(), 12);
        for q in std::iter::once(&canonical).chain(spellings.iter()) {
            let got = s.pointers_at_uri(q).unwrap();
            assert_eq!(got.uri, canonical, "{q}");
            assert!(got.complete);
            assert_eq!(got.count, expected.len());
            let items: Vec<(String, u32)> = got
                .items
                .iter()
                .map(|i| (i.path.clone(), i.revision))
                .collect();
            assert_eq!(items, expected, "set for {q}");
            for item in &got.items {
                assert!(!item.archived);
                assert_eq!(item.lifecycle, Lifecycle::Published);
                let seg = item.path.split('/').nth(1).unwrap();
                let ty = TYPES.iter().find(|(_, s)| *s == seg).unwrap().0;
                assert_eq!(item.resource_type, ty);
            }
            hashes.insert(got.uri_hash);
        }
    }
    assert_eq!(hashes.len(), URIS.len(), "five distinct hashes");
    assert!(at(&s, "s3://bucket/KEY").is_empty());
    assert!(at(&s, "https://data.acme.com/other").is_empty());
    // An invalid locator is refused, never echoed.
    let e = s.pointers_at_uri("s3://user:pw@bucket/k").unwrap_err();
    assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
    assert!(!e.to_string().contains("pw@"), "{e}");
    // The locator form answers alike.
    let loc = Locator::parse("HTTPS://Data.Acme.COM:443").unwrap();
    assert_eq!(
        s.pointers_at_locator(&loc).unwrap(),
        s.pointers_at_uri("https://data.acme.com/").unwrap()
    );
}

/// D4: a new revision at another URI writes the new hash's row and keeps the old
/// one (`path@1` stays at A); the index names the HIGHEST revision registered at a
/// URI; a dedup onto an older revision never moves the row back and appends
/// nothing; yanked / archived revisions are listed with their state (no lifecycle
/// filter).
#[test]
fn a_uri_change_keeps_the_old_row_and_a_dedup_never_moves_it_back() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    let (a, b) = ("s3://bucket/table-a", "s3://bucket/table-b");
    let path = "ns/datasets/t";
    let r1 = s
        .register_pointer("dataset", path, &versioned(a, "w1"), ACTOR)
        .unwrap();
    let r2 = s
        .register_pointer("dataset", path, &versioned(b, "w2"), ACTOR)
        .unwrap();
    assert_eq!((r1.revision, r2.revision), (1, 2));
    assert_eq!(at(&s, a), vec![(path.into(), 1)], "path@1 is still at A");
    assert_eq!(at(&s, b), vec![(path.into(), 2)]);
    let r3 = s
        .register_pointer("dataset", path, &versioned(a, "w3"), ACTOR)
        .unwrap();
    assert_eq!(r3.revision, 3);
    assert!(r3.index_appended);
    assert_eq!(
        at(&s, a),
        vec![(path.into(), 3)],
        "the highest revision at A"
    );
    assert_eq!(at(&s, b), vec![(path.into(), 2)]);

    // Replays of older contents dedup onto their revisions and append nothing.
    for (p, rev) in [
        (versioned(a, "w1"), 1),
        (versioned(b, "w2"), 2),
        (versioned(a, "w3"), 3),
    ] {
        let before = probes(&mut s, &mut n);
        let rec = s.register_pointer("dataset", path, &p, ACTOR).unwrap();
        let after = probes(&mut s, &mut n);
        assert_eq!(rec.revision, rev);
        assert!(rec.deduplicated && !rec.index_appended && !rec.reverse_repaired);
        assert_eq!(appended(before, after), [0; 4]);
    }
    assert_eq!(at(&s, a), vec![(path.into(), 3)], "never moved back to 1");

    // No lifecycle filter: a yanked / archived revision is listed with its state.
    s.transition_lifecycle(
        path,
        3,
        Lifecycle::yanked("bad data").unwrap(),
        None,
        ACTOR.into(),
        5,
    )
    .unwrap();
    s.archive(path, 2, 9).unwrap();
    let got = s.pointers_at_uri(a).unwrap();
    assert_eq!(got.items[0].revision, 3);
    assert!(got.items[0].lifecycle.is_terminal());
    let got = s.pointers_at_uri(b).unwrap();
    assert_eq!((got.items[0].revision, got.items[0].archived), (2, true));
    // A yanked revision is not a dedup target (PR 12): the same content is a new
    // revision, and the row moves up to it.
    let r4 = s
        .register_pointer("dataset", path, &versioned(a, "w3"), ACTOR)
        .unwrap();
    assert_eq!(
        (r4.revision, r4.deduplicated, r4.index_appended),
        (4, false, true)
    );
    assert_eq!(at(&s, a), vec![(path.into(), 4)]);
}

/// A row-count check of one registration: 3 c1 rows (forward, type, digest), 2 c3
/// rows (forward `sys.at_uri`, reverse), nothing to c2/c4; the c3 row is the
/// production shape.
#[test]
fn one_registration_writes_the_publish_rows_and_two_uri_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    let mut p = pointer("r2://bucket/a/b.parquet");
    p.schema = Some(SchemaFingerprint {
        digest: catalog_model::Digest::sha256(b"schema"),
        format: SchemaFormat::Arrow,
        columns: Some(12),
    });
    p.scope = Some(PointerScope::Permanent);
    p.media_type = Some("application/vnd.apache.parquet".into());
    p.freshness = Freshness {
        observed_at: Some(10),
        ..Freshness::default()
    };
    let before = probes(&mut s, &mut n);
    let rec = s
        .register_pointer("artifact", "ns/artifacts/out", &p, " token:publish ")
        .unwrap();
    let after = probes(&mut s, &mut n);
    assert_eq!(appended(before, after), [3, 0, 2, 0]);
    let view = s
        .revision("ns/artifacts/out", rec.revision)
        .unwrap()
        .unwrap();
    assert_eq!(view.entity.resource_type, "artifact");
    let meta = view.entity.meta.as_ref().unwrap();
    assert_eq!(meta.media_type, MEDIA_TYPE_POINTER);
    assert_eq!(meta.canonical_digest, rec.digest);
    assert_eq!(view.entity.content_sha256, rec.digest.hex());
    assert_eq!(
        DatasetPointer::from_canonical_json(view.entity.content.as_deref().unwrap()).unwrap(),
        p
    );
    // The v1 attribute read shows the URI row (no v1 read change).
    let attrs = s.attributes("ns/artifacts/out").unwrap();
    let name = format!("sys.at_uri.{}", rec.uri_hash);
    assert_eq!(
        attrs[&name].value,
        AttributeValue::Ref(EntityRef::pinned("artifact", "ns/artifacts/out", 1))
    );
    assert_eq!(attrs[&name].entity_id, view.entity.entity_id);
    assert_eq!(
        s.resources_with_attribute(&name).unwrap(),
        vec!["ns/artifacts/out".to_string()]
    );
    // The digest index lists it (PR 12).
    assert_eq!(
        s.paths_with_digest(&rec.digest).unwrap(),
        vec![("ns/artifacts/out".to_string(), 1)]
    );
}

// ---------------------------------------------------------------------------
// Refusals: path/type mapping, the pointer, file://, the cap, the gate
// ---------------------------------------------------------------------------

#[test]
fn path_type_mapping_and_input_refusals_append_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    let p = pointer("s3://bucket/k");
    let cases: Vec<(&str, &str, &str, &str)> = vec![
        (
            "dataset",
            "ns/artifacts/x",
            ACTOR,
            "must be registered under <namespace>/datasets/<name>",
        ),
        (
            "artifact",
            "ns/datasets/x",
            ACTOR,
            "<namespace>/artifacts/<name>",
        ),
        ("model", "ns/model/x", ACTOR, "<namespace>/models/<name>"),
        (
            "dataset",
            "ns/datasets",
            ACTOR,
            "<namespace>/datasets/<name>",
        ),
        (
            "dataset",
            "datasets/x",
            ACTOR,
            "<namespace>/datasets/<name>",
        ),
        ("playbook", "ns/datasets/x", ACTOR, "is not a pointer type"),
        ("Dataset", "ns/datasets/x", ACTOR, "is not a pointer type"),
        ("lock", "ns/locks/x", ACTOR, "is not a pointer type"),
        (
            "dataset",
            "system/datasets/x",
            ACTOR,
            "reserved `system` namespace",
        ),
        ("dataset", "ns//datasets/x", ACTOR, "a pointer registration"),
        ("dataset", "ns/datasets/x/", ACTOR, "a pointer registration"),
        ("dataset", "/ns/datasets/x", ACTOR, "a pointer registration"),
        ("dataset", "ns/datasets/x", "  ", "needs a non-empty actor"),
    ];
    for (ty, path, actor, needle) in cases {
        let e =
            refused_appending_nothing(&mut s, &mut n, |s| s.register_pointer(ty, path, &p, actor));
        assert!(
            matches!(e, CatalogError::InvalidIdentifier(_)),
            "{ty} {path}: {e:?}"
        );
        let text = e.to_string();
        assert!(
            text.starts_with("invalid identifier: a pointer registration"),
            "{ty} {path}: {text}"
        );
        assert!(text.contains(needle), "{ty} {path}: {text}");
    }
    // The second segment rule is exact; deeper names are fine.
    s.register_pointer("model", "ns/models/llm/v1", &p, ACTOR)
        .unwrap();
    // PR 10: a path recorded under another type is `already exists:`.
    s.publish(
        PublishRequest::new(
            "playbook",
            "ns/datasets/pb",
            "a: 1\n",
            MEDIA_TYPE_PLAYBOOK,
            ACTOR,
        )
        .unwrap(),
    )
    .unwrap();
    let e = refused_appending_nothing(&mut s, &mut n, |s| {
        s.register_pointer("dataset", "ns/datasets/pb", &p, ACTOR)
    });
    assert!(matches!(e, CatalogError::AlreadyExists(_)), "{e:?}");
}

/// The PR 7 pointer rules on the register path: inline credentials, a bad media
/// type, inconsistent freshness, and `file://` (owner sign-off) — refused before
/// anything is appended, never echoing the value.
#[test]
fn invalid_pointers_and_file_locators_are_refused_before_any_append() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    let base = pointer("s3://bucket/k");
    let mut cred = base.clone();
    cred.version_id = Some("token=sekr1t".into());
    let mut pem = base.clone();
    pem.freshness.sla = Some("-----BEGIN".into());
    let mut media = base.clone();
    media.media_type = Some("Text/CSV".into());
    let mut fresh = base.clone();
    fresh.freshness = Freshness {
        observed_at: Some(10),
        expires_at: Some(5),
        ..Freshness::default()
    };
    for (what, p) in [
        ("credential", cred),
        ("pem", pem),
        ("media", media),
        ("freshness", fresh),
    ] {
        let e = refused_appending_nothing(&mut s, &mut n, |s| {
            s.register_pointer("dataset", "ns/datasets/x", &p, ACTOR)
        });
        let text = e.to_string();
        assert!(
            text.starts_with("invalid identifier: a pointer registration: "),
            "{what}: {text}"
        );
        assert!(
            !text.contains("sekr1t") && !text.contains("BEGIN"),
            "{what}: {text}"
        );
    }
    let e = refused_appending_nothing(&mut s, &mut n, |s| {
        s.register_pointer(
            "dataset",
            "ns/datasets/x",
            &pointer("file:///tmp/x.csv"),
            ACTOR,
        )
    });
    assert!(
        e.to_string()
            .contains("file:// locator is development-only"),
        "{e}"
    );
    assert!(at(&s, "file:///tmp/x.csv").is_empty());
}

fn raw_publish(resource_type: &str, path: &str, content: &str, media_type: &str) -> PublishRequest {
    PublishRequest::new(resource_type, path, content, media_type, ACTOR).expect("digestable")
}

/// **D3, the generic v2 path is closed to pointer types** (round 3, settled):
/// `publish()` and `import()` of a `dataset`/`artifact`/`model` are refused
/// outright with `invalid identifier: … pointer revisions are written only through
/// register_pointer`, appending nothing — valid pointer content with the pointer
/// media type included, so every v2 pointer revision gets the path mapping and the
/// URI index and `pointers_at_uri` is the full set. The refusal is a string
/// compare before any parse: multi-megabyte, unparseable content with a digest
/// that matches nothing gets the same refusal, not a parse or digest error. The
/// gate is still first. Other types are untouched; a v1 `register` is unchanged.
#[test]
fn publish_and_import_of_a_pointer_type_are_refused_outright() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    let good = pointer("s3://bucket/k").to_canonical_json().unwrap();
    let rows = catalog_model::ids::canonical_json(&cases_row());
    let bogus_digest = catalog_model::Digest::sha256(b"not the content");
    let huge_unparseable = format!("{{\"locator\": [{}", "[".repeat(8 * 1024 * 1024));
    let raw = |ty: &str, path: &str, content: &str, digest: Option<&catalog_model::Digest>| {
        match digest {
            Some(d) => PublishRequest {
                resource_type: ty.into(),
                path: path.into(),
                content: content.into(),
                entity_id: 1,
                meta: catalog_model::VersionMeta::new(d.clone(), MEDIA_TYPE_POINTER),
                actor: ACTOR.into(),
            },
            None => raw_publish(ty, path, content, MEDIA_TYPE_POINTER),
        }
    };
    for ty in ["dataset", "artifact", "model"] {
        let path = format!("ns/{ty}s/x");
        // A real pointer revision already at the path: a publish of the same
        // content is refused too (never a dedup onto it).
        s.register_pointer(ty, &path, &pointer("s3://bucket/k"), ACTOR)
            .unwrap();
        let fresh = format!("ns/{ty}s/fresh");
        for (what, target, req_of) in [
            ("valid pointer content", &fresh, 0),
            ("the registered pointer's content", &path, 0),
            ("row-carrying content", &fresh, 1),
            ("multi-megabyte unparseable content", &fresh, 2),
        ] {
            for import in [false, true] {
                let req = match req_of {
                    0 => raw(ty, target, &good, None),
                    1 => raw(ty, target, &rows, None),
                    _ => raw(ty, target, &huge_unparseable, Some(&bogus_digest)),
                };
                let started = std::time::Instant::now();
                let e = refused_appending_nothing(&mut s, &mut n, |s| {
                    if import {
                        s.import(req, 1)
                    } else {
                        s.publish(req)
                    }
                });
                let elapsed = started.elapsed();
                let op = if import { "an import" } else { "a publish" };
                assert_eq!(
                    e.to_string(),
                    format!(
                        "invalid identifier: {op} of {target:?}: a {ty} cannot be published \
                         or imported; pointer revisions are written only through \
                         register_pointer (design/unified-catalog.md §2.7, ADR-1)"
                    ),
                    "{ty} {what}"
                );
                // Generous: a string compare, not a parse of megabytes.
                assert!(elapsed.as_secs() < 10, "{elapsed:?}");
            }
        }
        assert!(s.revisions(&fresh).unwrap().is_empty());
        assert_eq!(s.revisions(&path).unwrap().len(), 1);
    }
    // Other types are untouched by the pointer rule.
    let req = raw_publish("table", "ns/tables/x", &rows, "application/json");
    s.publish(req)
        .expect("a non-pointer type takes any digestable content");
    // A v1 register of a pointer type is unchanged (owner sign-off item).
    s.register(Entity {
        resource_type: "dataset".into(),
        path: "ns/datasets/legacy".into(),
        version: 1,
        entity_id: 1,
        content: Some("rows: [1, 2]".into()),
        content_sha256: "0".repeat(64),
        archived_at: None,
        meta: None,
    })
    .expect("v1 register unchanged");
    // The gate is still first.
    let mut off = open(dir.path(), false);
    for import in [false, true] {
        let req = raw("dataset", "ns/datasets/fresh", &good, None);
        let e = refused_appending_nothing(&mut off, &mut n, |s| {
            if import {
                s.import(req, 1)
            } else {
                s.publish(req)
            }
        });
        assert!(
            e.to_string()
                .starts_with("invalid identifier: v2 write refused:"),
            "{e}"
        );
    }
}

fn cases_row() -> Value {
    json!({"rows": [{"id": 1}]})
}

/// ADR-1's 64 KiB cap on the exact content bytes: the helper accepts 65,536 and
/// refuses 65,537. In the store it guards `register_pointer` (step 5); a valid
/// pointer cannot reach 64 KiB (the locator, `version_id` and `sla` caps keep it
/// far below), and the generic publish/import path refuses pointer types outright.
#[test]
fn the_64_kib_cap_is_enforced_on_the_exact_content_bytes() {
    assert_eq!(MAX_POINTER_CONTENT_BYTES, 65_536);
    assert!(check_content_size(65_536).is_ok());
    let e = check_content_size(65_537).unwrap_err();
    assert_eq!(
        e.to_string(),
        "invalid content: pointer content is 65537 bytes; the cap is 65536 (ADR-1: metadata only)"
    );
}

/// **The actor-trust rule on pointer revisions** (round 3 review, P1): a gated
/// `register()` of a pointer type with a valid pointer `meta` (pointer media type,
/// matching canonical digest) and valid pointer content writes **no envelope
/// actor**, so it is not a pointer revision: it is refused as a lineage target,
/// `register_pointer` refuses to dedup onto it (nothing appended, so it is never
/// indexed), and `pointers_at_uri` never lists it. Changed content allocates a
/// real (actor-carrying) pointer revision, which is listed and accepted.
#[test]
fn an_actor_less_gated_registration_of_a_valid_pointer_is_not_a_pointer_revision() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    let uri = "s3://bucket/actorless";
    let path = "ns/datasets/actorless";
    let content = pointer(uri).to_canonical_json().unwrap();
    let digest = catalog_model::Digest::sha256(content.as_bytes());
    s.register(Entity {
        resource_type: "dataset".into(),
        path: path.into(),
        version: 1,
        entity_id: 77,
        content_sha256: digest.hex().to_string(),
        content: Some(content),
        archived_at: None,
        meta: Some(catalog_model::VersionMeta::new(
            digest.clone(),
            MEDIA_TYPE_POINTER,
        )),
    })
    .expect("a gated register with valid meta");
    // The registration is a well-formed pointer in every respect but the actor.
    let view = s.revision(path, 1).unwrap().unwrap();
    assert_eq!(
        view.entity.meta.as_ref().map(|m| m.media_type.as_str()),
        Some(MEDIA_TYPE_POINTER)
    );
    assert!(DatasetPointer::from_canonical_json(view.entity.content.as_deref().unwrap()).is_ok());

    // Refused as a lineage target.
    let pb = s
        .publish(
            PublishRequest::new("playbook", "ns/app", "p: 1\n", MEDIA_TYPE_PLAYBOOK, ACTOR)
                .unwrap(),
        )
        .unwrap()
        .revision;
    for kind in [RelationKind::Produces, RelationKind::Consumes] {
        let e = refused_appending_nothing(&mut s, &mut n, |s| {
            s.record_observed_lineage(1, ("ns/app", pb), (path, 1), kind, ACTOR)
        });
        assert!(
            e.to_string().starts_with(&format!(
                "invalid identifier: a lineage record: the target {path}@1 is not a pointer \
                 revision"
            )),
            "{e}"
        );
    }
    assert!(s.produced_by(path, None).unwrap().items.is_empty());
    assert!(s.consumed_by(path, None).unwrap().items.is_empty());

    // `register_pointer` would dedup onto it: refused, nothing appended.
    let e = refused_appending_nothing(&mut s, &mut n, |s| {
        s.register_pointer("dataset", path, &pointer(uri), ACTOR)
    });
    assert!(
        e.to_string().starts_with(&format!(
            "invalid identifier: a pointer registration: \"{path}\" revision 1 already holds \
             this content but is not a pointer revision"
        )),
        "{e}"
    );
    // Never listed, also after a reopen (gate on and off).
    assert!(at(&s, uri).is_empty());
    drop(s);
    for gate in [false, true] {
        let s = open(dir.path(), gate);
        assert!(at(&s, uri).is_empty(), "gate {gate}");
    }

    // Changed content allocates revision 2, a real pointer revision.
    let mut s = open(dir.path(), true);
    let rec = s
        .register_pointer("dataset", path, &versioned(uri, "v2"), ACTOR)
        .unwrap();
    assert_eq!((rec.revision, rec.deduplicated), (2, false));
    assert_eq!(at(&s, uri), vec![(path.into(), 2)]);
    s.record_observed_lineage(1, ("ns/app", pb), (path, 2), RelationKind::Produces, ACTOR)
        .expect("an actor-carrying pointer revision is a lineage target");
}

#[test]
fn with_the_gate_off_register_pointer_refuses_first_and_reads_work() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = open(dir.path(), true);
        s.register_pointer("dataset", "ns/datasets/x", &pointer("s3://bucket/k"), ACTOR)
            .unwrap();
    }
    let mut s = open(dir.path(), false);
    let mut n = 0;
    // Even with every other input wrong.
    for (ty, path, uri, actor) in [
        ("dataset", "ns/datasets/y", "s3://bucket/k", ACTOR),
        ("playbook", "system/x", "file:///x", ""),
    ] {
        let e = refused_appending_nothing(&mut s, &mut n, |s| {
            s.register_pointer(ty, path, &pointer(uri), actor)
        });
        assert!(
            e.to_string()
                .starts_with("invalid identifier: v2 write refused: a pointer registration"),
            "{e}"
        );
    }
    assert_eq!(at(&s, "s3://bucket/k"), vec![("ns/datasets/x".into(), 1)]);
}

#[test]
fn registrations_survive_a_reopen_with_the_gate_on_and_off_and_tick_appends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let want = {
        let mut s = open(dir.path(), true);
        for i in 0..5 {
            s.register_pointer(
                "dataset",
                &format!("ns/datasets/d{i}"),
                &versioned("az://container/blob", &format!("{i}")),
                ACTOR,
            )
            .unwrap();
        }
        s.pointers_at_uri("az://container/blob").unwrap()
    };
    assert_eq!(want.count, 5);
    for gate in [false, true] {
        let mut s = open(dir.path(), gate);
        assert_eq!(s.pointers_at_uri("az://container/blob").unwrap(), want);
        let mut n = 0;
        let before = probes(&mut s, &mut n);
        let t = s.tick().unwrap();
        let after = probes(&mut s, &mut n);
        assert_eq!(appended(before, after), [0; 4], "tick appends nothing");
        assert_eq!((t.repaired, t.repair_pending), (0, 0));
        if gate {
            let rec = s
                .register_pointer(
                    "dataset",
                    "ns/datasets/d0",
                    &versioned("az://container/blob", "0"),
                    ACTOR,
                )
                .unwrap();
            assert!(rec.deduplicated && !rec.index_appended && !rec.reverse_repaired);
        }
    }
}

/// A v1 `register` (actor-less, no `meta`) of a pointer type with byte-identical
/// pointer content is **not a pointer revision**: `register_pointer` would dedup
/// onto it, so it is refused with nothing appended (the v1 revision stays
/// unindexed), and `pointers_at_uri` never lists it. Changed content (a
/// `version_id`) allocates a new, real pointer revision that is listed.
#[test]
fn a_v1_registration_with_pointer_content_is_not_a_pointer_revision() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), true);
    let mut n = 0;
    let uri = "s3://bucket/legacy";
    let content = pointer(uri).to_canonical_json().unwrap();
    s.register(Entity {
        resource_type: "dataset".into(),
        path: "ns/datasets/legacy".into(),
        version: 1,
        entity_id: 77,
        content_sha256: catalog_model::Digest::sha256(content.as_bytes())
            .hex()
            .to_string(),
        content: Some(content),
        archived_at: None,
        meta: None,
    })
    .unwrap();
    let e = refused_appending_nothing(&mut s, &mut n, |s| {
        s.register_pointer("dataset", "ns/datasets/legacy", &pointer(uri), ACTOR)
    });
    assert!(
        e.to_string().starts_with(
            "invalid identifier: a pointer registration: \"ns/datasets/legacy\" revision 1 \
             already holds this content but is not a pointer revision"
        ),
        "{e}"
    );
    assert!(at(&s, uri).is_empty(), "the v1 revision is never listed");
    // Changed content allocates revision 2, a real pointer revision.
    let rec = s
        .register_pointer(
            "dataset",
            "ns/datasets/legacy",
            &versioned(uri, "v2"),
            ACTOR,
        )
        .unwrap();
    assert_eq!((rec.revision, rec.deduplicated), (2, false));
    assert_eq!(at(&s, uri), vec![("ns/datasets/legacy".into(), 2)]);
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

/// A **copy** of the checked-in v1.0.1 store (never mutated): register a pointer
/// and an observed lineage edge from a fixture playbook revision (fixtures/parent@2),
/// reopen with the gate on and off; every v1 fold of a fixture path is unchanged
/// (`relations_from` of the lineage source aside, which now lists the edge), and
/// the new reads answer.
#[test]
fn a_pointer_and_lineage_over_a_copy_of_the_v1_0_1_fixture_leave_its_v1_folds_alone() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1_0_1_store");
    let dir = tempfile::tempdir().unwrap();
    let root: PathBuf = dir.path().join("store");
    assert!(copy_dir(&fixture, &root) >= 8);
    let want: Value =
        serde_json::from_str(include_str!("fixtures/v1_0_1_expected_fold.json")).unwrap();
    let paths: Vec<String> = want["paths"].as_object().unwrap().keys().cloned().collect();
    let check = |s: &CatalogStore| {
        for p in &paths {
            let w = &want["paths"][p];
            assert_eq!(
                json!(s.versions(p).unwrap()),
                w["versions"],
                "versions({p})"
            );
            assert_eq!(json!(s.latest(p).unwrap()), w["latest"], "latest({p})");
            assert_eq!(
                json!(s.attributes(p).unwrap()),
                w["attributes"],
                "attributes({p})"
            );
            if p != "fixtures/parent" {
                assert_eq!(
                    json!(s.relations_from(p).unwrap()),
                    w["relations_from"],
                    "relations_from({p})"
                );
            }
        }
        assert_eq!(
            json!(s.resources_of_type("playbook").unwrap()),
            want["resources_of_type"]["playbook"]
        );
    };
    {
        let mut s = open(&root, true);
        check(&s);
        let rec = s
            .register_pointer(
                "dataset",
                "fixtures/datasets/out",
                &pointer("gs://bucket/out"),
                ACTOR,
            )
            .unwrap();
        assert_eq!(rec.revision, 1);
        let l = s
            .record_observed_lineage(
                41,
                ("fixtures/parent", 2),
                ("fixtures/datasets/out", 1),
                RelationKind::Produces,
                ACTOR,
            )
            .unwrap();
        assert!(l.changed);
        check(&s);
    }
    for gate in [false, true] {
        let s = open(&root, gate);
        check(&s);
        assert_eq!(
            at(&s, "gs://bucket/out"),
            vec![("fixtures/datasets/out".into(), 1)]
        );
        let p = s.produced_by("fixtures/datasets/out", Some(1)).unwrap();
        assert_eq!(p.count, 1);
        assert_eq!(p.items[0].playbook_path, "fixtures/parent");
        assert_eq!(p.items[0].playbook_revision, 2);
        assert_eq!(p.execution_ids(), vec![41]);
    }
}
