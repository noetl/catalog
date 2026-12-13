//! **The `CATALOG_V2_WRITES` gate on c1 and c3** (design/unified-catalog.md §3.5,
//! roadmap PR 11). Sibling of `v2_write_gate.rs` (the PR 6 c2 gate), same style.
//!
//! `Entity.meta`, the `Lifecycle` op and the `EntityOp`/`AttributeOp` actor envelopes
//! are readable from this release on, but the store refuses to **write** them while
//! v2 writes are off. A refusal appends **nothing to any of c1..c4**, proved by
//! sequence arithmetic on one probe per dataset (each probe consumes exactly two
//! sequences of its dataset, as in `version_immutability.rs`).
//!
//! The envelope-actor refusals have no public write path yet (the v2 write API is
//! PR 20); they are tested at the private c1/c3 choke points in `store.rs`'s unit
//! tests (`an_actor_on_an_entity_op_is_refused_unless_v2_writes_are_on`,
//! `an_actor_on_an_attribute_op_is_refused_unless_v2_writes_are_on`).

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{
    Attribute, AttributeValue, CatalogError, Digest, DigestStatus, Entity, EntityRef, Lifecycle,
    Provenance, Relation, RelationKind, ResourceType, VersionMeta,
};
use catalog_store::{CatalogStore, StoreConfig};
use std::path::Path;

const PATH: &str = "g/sourced";
const AT: i64 = 1_760_000_000_000_000;
const SRC: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: sourced
  path: g/sourced
  labels:
    team: data
workflow:
  - step: start
    tool:
      - name: call_child
        kind: playbook
        path: g/child
      - name: fetch
        kind: http
        auth:
          credential: openai
"#;

fn open(root: &Path, v2: Option<bool>) -> CatalogStore {
    let cfg = StoreConfig::new(root);
    let cfg = match v2 {
        Some(on) => cfg.with_v2_writes(on),
        None => cfg,
    };
    CatalogStore::open(&cfg).expect("open")
}

fn meta() -> VersionMeta {
    VersionMeta::new(Digest::sha256(b"canonical"), MEDIA_TYPE_PLAYBOOK)
}

fn entity(path: &str, version: u32, content: &str, meta: Option<VersionMeta>) -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: path.into(),
        version,
        entity_id: 42,
        content: Some(content.into()),
        content_sha256: Digest::sha256(content.as_bytes()).hex().to_string(),
        archived_at: None,
        meta,
    }
}

/// One probe write per dataset; returns each probe's first sequence.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Seqs {
    c1: u64,
    c2: u64,
    c3: u64,
    c4: u64,
}

fn probes(s: &mut CatalogStore, n: &mut u32) -> Seqs {
    *n += 1;
    let p = format!("probe/{n}");
    Seqs {
        c1: s.register(entity(&p, 1, "probe", None)).expect("c1 probe"),
        c2: s
            .assert_relation(Relation::new(
                EntityRef::pinned("playbook", &p, 1),
                EntityRef::latest("playbook", "probe/target"),
                RelationKind::Invokes,
                Provenance::Declared,
            ))
            .expect("c2 probe"),
        c3: s
            .set_attribute(
                &p,
                Attribute::new(1, "labels.probe", AttributeValue::Text("p".into())),
            )
            .expect("c3 probe"),
        c4: s
            .declare_type(ResourceType::new(format!("probe{n}"), false, true))
            .expect("c4 probe"),
    }
}

/// Every dataset advanced by exactly one probe's width (2): nothing else appended.
fn assert_nothing_appended(before: Seqs, after: Seqs, what: &str) {
    for (ds, b, a) in [
        ("c1", before.c1, after.c1),
        ("c2", before.c2, after.c2),
        ("c3", before.c3, after.c3),
        ("c4", before.c4, after.c4),
    ] {
        assert_eq!(a - b, 2, "{what}: {ds} must have no row appended");
    }
}

fn assert_refused(err: CatalogError, what: &str) {
    assert!(
        matches!(err, CatalogError::InvalidIdentifier(_)),
        "{err:?} must be InvalidIdentifier (catalog-api maps it to 400)"
    );
    let msg = err.to_string();
    assert!(
        msg.starts_with(&format!("invalid identifier: v2 write refused: {what}"))
            && msg.contains("CATALOG_V2_WRITES"),
        "{msg}"
    );
}

/// Gate off, by default and explicitly: a meta-carrying registration (both entry
/// points) and a lifecycle op are refused, and NOTHING is appended to c1..c4 — not
/// even where the registration would otherwise be a PR 9 same-hash no-op or a
/// PR 10 type conflict. v1 writes keep working.
#[test]
fn with_v2_writes_off_meta_and_lifecycle_writes_are_refused_and_nothing_is_written() {
    for gate in [None, Some(false)] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut s = open(dir.path(), gate);
        assert!(
            !s.v2_writes_enabled(),
            "gate={gate:?} (is CATALOG_V2_WRITES set?)"
        );

        // A v1 registration of the same (path, version, hash) already exists, so a
        // meta-carrying replay would be a PR 9 no-op if the gate ran after the check.
        let v1 = entity("g/existing", 1, "k: v\n", None);
        let v1_seq = s.register(v1.clone()).expect("v1");
        let mut n = 0;
        let mut before = probes(&mut s, &mut n);

        let with_meta = |e: &Entity| {
            let mut e = e.clone();
            e.meta = Some(meta());
            e
        };
        let mut other_type = with_meta(&v1);
        other_type.resource_type = "credential".into();
        let cases: Vec<(&str, Result<u64, CatalogError>, &str)> = vec![
            (
                "register",
                s.register(entity("g/new", 1, "k: v\n", Some(meta()))),
                "`Entity.meta` on a registration",
            ),
            (
                "register (same-hash replay)",
                s.register(with_meta(&v1)),
                "`Entity.meta` on a registration",
            ),
            (
                "register (other type)",
                s.register(other_type),
                "`Entity.meta` on a registration",
            ),
            (
                "register_from_source",
                s.register_from_source(entity(PATH, 1, SRC, Some(meta())), SRC, 1)
                    .map(|r| r.op_seq),
                "`Entity.meta` on a registration",
            ),
            (
                "lifecycle op",
                s.transition_lifecycle(
                    "g/existing",
                    1,
                    Lifecycle::yanked("x").unwrap(),
                    None,
                    "token:admin".into(),
                    AT,
                ),
                "a lifecycle op",
            ),
            (
                // The gate runs first: even an otherwise-invalid request reports it.
                "lifecycle op on an unknown revision",
                s.transition_lifecycle("g/never", 7, Lifecycle::Published, None, String::new(), AT),
                "a lifecycle op",
            ),
        ];
        assert_eq!(cases.len(), 6, "denominator");
        for (what, result, fragment) in cases {
            assert_refused(result.expect_err(what), fragment);
            let after = probes(&mut s, &mut n);
            assert_nothing_appended(before, after, what);
            before = after;
        }

        // The folds agree: nothing v2 is visible.
        assert!(s.versions("g/new").unwrap().is_empty());
        assert!(s.versions(PATH).unwrap().is_empty());
        assert!(s.relations_from(PATH).unwrap().is_empty());
        assert!(s.attributes(PATH).unwrap().is_empty());
        assert_eq!(s.versions("g/existing").unwrap(), vec![v1.clone()]);
        let view = s.revision("g/existing", 1).unwrap().unwrap();
        assert_eq!(view.lifecycle, Lifecycle::Published);
        assert_eq!(view.entity.meta, None);

        // v1 writes are unaffected.
        assert_eq!(s.register(v1.clone()).expect("v1 replay"), v1_seq);
        let r = s
            .register_from_source(entity(PATH, 1, SRC, None), SRC, 1)
            .expect("v1 register_from_source");
        assert!(r.relations >= 1 && r.attributes >= 1, "{r:?}");
        drop(s);

        // Still nothing v2 after a reopen with the gate on.
        let s = open(dir.path(), Some(true));
        assert!(s.versions("g/new").unwrap().is_empty());
        assert_eq!(s.versions(PATH).unwrap()[0].meta, None);
    }
}

/// Gate on: a meta-carrying entity registers through both entry points, lifecycle
/// ops append and fold, and everything reads back after a reopen with the gate OFF.
#[test]
fn with_v2_writes_on_meta_registers_and_lifecycle_ops_fold() {
    let dir = tempfile::tempdir().expect("tempdir");
    {
        let mut s = open(dir.path(), Some(true));
        assert!(s.v2_writes_enabled());
        s.register(entity("g/meta", 1, "k: v\n", Some(meta())))
            .expect("meta registers");
        let r = s
            .register_from_source(entity(PATH, 1, SRC, Some(meta())), SRC, 1)
            .expect("meta registers from source");
        assert!(r.relations >= 1 && r.attributes >= 1, "{r:?}");
        s.transition_lifecycle(
            "g/meta",
            1,
            Lifecycle::Deprecated { replacement: None },
            Some("superseded".into()),
            "token:admin".into(),
            AT,
        )
        .expect("lifecycle op");
    }
    let s = open(dir.path(), Some(false));
    let v = s.revision("g/meta", 1).unwrap().unwrap();
    assert_eq!(v.entity.meta, Some(meta()));
    assert_eq!(v.digest_status, DigestStatus::Meta);
    assert_eq!(v.lifecycle, Lifecycle::Deprecated { replacement: None });
    assert_eq!(s.versions("g/meta").unwrap()[0].meta, Some(meta()));
    assert_eq!(s.latest(PATH).unwrap().unwrap().meta, Some(meta()));
    assert!(!s.relations_from(PATH).unwrap().is_empty());
    assert!(!s.attributes(PATH).unwrap().is_empty());
}

/// Gate on: an invalid `meta` is refused as `invalid identifier:` before any append.
#[test]
fn with_v2_writes_on_an_invalid_meta_is_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), Some(true));
    let mut n = 0;
    let before = probes(&mut s, &mut n);
    let mut bad = meta();
    bad.media_type = "Not A Media Type".into();
    let mut bad_source = meta();
    bad_source.source = Some("http://elsewhere".into());
    for (what, m) in [("media_type", bad), ("source", bad_source)] {
        let e = s
            .register(entity("g/bad", 1, "k: v\n", Some(m.clone())))
            .expect_err(what);
        assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
        assert!(e.to_string().contains(what), "{e}");
        let e = s
            .register_from_source(entity(PATH, 1, SRC, Some(m)), SRC, 1)
            .expect_err(what);
        assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
    }
    assert_nothing_appended(before, probes(&mut s, &mut n), "invalid meta");
}

/// **ASSUMPTION** (PR 9 identity is `content_sha256`): a same-hash replay whose
/// `meta` differs is a silent no-op; the recorded entity (and its meta, or lack of
/// one) wins, and the original sequence is returned.
#[test]
fn with_v2_writes_on_a_same_hash_replay_with_different_meta_is_a_no_op() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut s = open(dir.path(), Some(true));
    let v1 = entity("g/replay", 1, "k: v\n", None);
    let seq = s.register(v1.clone()).expect("v1");
    let mut n = 0;
    let before = probes(&mut s, &mut n);
    let mut with_meta = v1.clone();
    with_meta.meta = Some(meta());
    assert_eq!(s.register(with_meta.clone()).expect("replay"), seq);
    let mut other_meta = with_meta.clone();
    other_meta.meta = Some(VersionMeta::new(
        Digest::sha256(b"other"),
        MEDIA_TYPE_PLAYBOOK,
    ));
    assert_eq!(s.register(other_meta).expect("replay"), seq);
    assert_nothing_appended(before, probes(&mut s, &mut n), "same-hash replay");
    assert_eq!(s.versions("g/replay").unwrap(), vec![v1]);
}
