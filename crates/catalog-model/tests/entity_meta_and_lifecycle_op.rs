//! `Entity.meta`, the c1 `Lifecycle` op, the `EntityOp`/`AttributeOp` actor envelopes
//! and the read-time `RevisionView` upcast (design/unified-catalog.md §2.1, §2.3,
//! §3.5; roadmap PR 11, the reader release).

use catalog_model::ids::{canonical_digest, CatalogRef, Digest};
use catalog_model::lifecycle::{Lifecycle, VersionMeta, MEDIA_TYPE_PLAYBOOK};
use catalog_model::ops::{AttributeOp, AttributeOpKind, EntityOp, EntityOpKind};
use catalog_model::revision::{digest_of, fold_lifecycle};
use catalog_model::{Attribute, AttributeValue, DigestStatus, Entity, RevisionView};

const AT: i64 = 1_760_000_000_000_000;

fn entity(content: Option<&str>) -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: "a/b".into(),
        version: 3,
        entity_id: 11,
        content: content.map(str::to_string),
        content_sha256: "0".repeat(64),
        archived_at: None,
        meta: None,
    }
}

fn meta() -> VersionMeta {
    VersionMeta::new(Digest::sha256(b"canonical"), MEDIA_TYPE_PLAYBOOK)
}

fn states() -> Vec<Lifecycle> {
    vec![
        Lifecycle::Draft,
        Lifecycle::Published,
        Lifecycle::Deprecated { replacement: None },
        Lifecycle::Deprecated {
            replacement: Some(CatalogRef::parse("a/b@4").unwrap()),
        },
        Lifecycle::Yanked {
            reason: "CVE-2026-1".into(),
        },
    ]
}

fn lifecycle_op(to: Lifecycle, reason: Option<&str>) -> EntityOp {
    EntityOp {
        op_seq: 9,
        path: "a/b".into(),
        version: 3,
        op: EntityOpKind::Lifecycle {
            to,
            at: AT,
            reason: reason.map(str::to_string),
            actor: "token:admin".into(),
        },
        actor: None,
    }
}

// ---------------------------------------------------------------------------
// Wire shapes
// ---------------------------------------------------------------------------

/// The exact bytes v1.0.1 wrote for a registration (its `Entity` had no `meta` and
/// its `EntityOp` no `actor`).
const V1_REGISTERED: &str = r#"{"op_seq":1,"path":"a/b","version":3,"op":{"op":"registered","resource_type":"playbook","path":"a/b","version":3,"entity_id":11,"content":"k: v\n","content_sha256":"0000000000000000000000000000000000000000000000000000000000000000"}}"#;

#[test]
fn a_v1_registration_is_byte_identical_and_reads_back_without_meta_or_actor() {
    let op = EntityOp {
        op_seq: 1,
        path: "a/b".into(),
        version: 3,
        op: EntityOpKind::Registered(Box::new(entity(Some("k: v\n")))),
        actor: None,
    };
    assert!(!op.is_v2());
    assert_eq!(serde_json::to_string(&op).unwrap(), V1_REGISTERED);
    let back: EntityOp = serde_json::from_str(V1_REGISTERED).unwrap();
    assert_eq!(back, op);
}

#[test]
fn a_registration_with_meta_round_trips_and_is_v2() {
    let mut e = entity(None);
    e.meta = Some(meta());
    let op = EntityOp {
        op_seq: 1,
        path: "a/b".into(),
        version: 3,
        op: EntityOpKind::Registered(Box::new(e)),
        actor: None,
    };
    assert!(op.is_v2() && op.op.is_v2());
    let bytes = serde_json::to_string(&op).unwrap();
    assert!(
        bytes.contains(r#""meta":{"canonical_digest":"sha256:"#),
        "{bytes}"
    );
    assert!(!bytes.contains("actor"), "{bytes}");
    assert_eq!(serde_json::from_str::<EntityOp>(&bytes).unwrap(), op);
}

#[test]
fn the_lifecycle_op_has_the_documented_wire_shape() {
    let op = lifecycle_op(Lifecycle::yanked("cve").unwrap(), Some("cve"));
    assert_eq!(
        serde_json::to_string(&op).unwrap(),
        r#"{"op_seq":9,"path":"a/b","version":3,"op":{"op":"lifecycle","to":{"state":"yanked","reason":"cve"},"at":1760000000000000,"reason":"cve","actor":"token:admin"}}"#
    );
    // `reason: None` is omitted; the actor is inline and the envelope stays absent.
    let op = lifecycle_op(Lifecycle::Published, None);
    assert_eq!(
        serde_json::to_string(&op).unwrap(),
        r#"{"op_seq":9,"path":"a/b","version":3,"op":{"op":"lifecycle","to":{"state":"published"},"at":1760000000000000,"actor":"token:admin"}}"#
    );
}

#[test]
fn every_lifecycle_state_round_trips_inside_the_op_with_and_without_a_reason() {
    let mut n = 0;
    for to in states() {
        for reason in [None, Some("because")] {
            let op = lifecycle_op(to.clone(), reason);
            assert!(op.is_v2() && op.op.is_lifecycle());
            let bytes = serde_json::to_string(&op).unwrap();
            assert_eq!(bytes.contains(r#""reason":"because""#), reason.is_some());
            let back: EntityOp = serde_json::from_str(&bytes).unwrap();
            assert_eq!(back, op, "{bytes}");
            n += 1;
        }
    }
    assert_eq!(n, 10, "denominator");
}

#[test]
fn an_invalid_lifecycle_payload_is_refused_on_read() {
    let good = serde_json::to_string(&lifecycle_op(Lifecycle::yanked("x").unwrap(), None)).unwrap();
    // A yank with an empty or blank reason does not deserialize (Lifecycle's
    // validated serde runs inside the op).
    for blank in ["", "   "] {
        let bad = good.replace(r#""reason":"x""#, &format!(r#""reason":"{blank}""#));
        assert_ne!(bad, good);
        assert!(serde_json::from_str::<EntityOp>(&bad).is_err(), "{bad}");
    }
    // An unknown state, a missing actor and a missing `at` are refused.
    for bad in [
        good.replace(r#""state":"yanked""#, r#""state":"archived""#),
        good.replace(r#","actor":"token:admin""#, ""),
        good.replace(r#","at":1760000000000000"#, ""),
    ] {
        assert_ne!(bad, good);
        assert!(serde_json::from_str::<EntityOp>(&bad).is_err(), "{bad}");
    }
}

#[test]
fn envelope_actors_are_absent_when_none_last_when_some_and_make_the_record_v2() {
    let mut eop: EntityOp = serde_json::from_str(V1_REGISTERED).unwrap();
    eop.actor = Some("token:publish".into());
    let bytes = serde_json::to_string(&eop).unwrap();
    assert!(bytes.ends_with(r#","actor":"token:publish"}"#), "{bytes}");
    assert!(eop.is_v2());
    assert_eq!(serde_json::from_str::<EntityOp>(&bytes).unwrap(), eop);

    let mut aop = AttributeOp {
        op_seq: 2,
        path: "a/b".into(),
        op: AttributeOpKind::Set(Box::new(Attribute::new(
            11,
            "labels.team",
            AttributeValue::Text("data".into()),
        ))),
        actor: None,
    };
    let v1 = serde_json::to_string(&aop).unwrap();
    assert_eq!(
        v1,
        r#"{"op_seq":2,"path":"a/b","op":{"op":"set","entity_id":11,"name":"labels.team","value":{"type":"text","value":"data"}}}"#
    );
    assert!(!aop.is_v2());
    aop.actor = Some("token:publish".into());
    let bytes = serde_json::to_string(&aop).unwrap();
    assert!(bytes.ends_with(r#","actor":"token:publish"}"#), "{bytes}");
    assert!(aop.is_v2());
    assert_eq!(serde_json::from_str::<AttributeOp>(&bytes).unwrap(), aop);
    // An explicit null reads as None and re-encodes as the v1 bytes.
    let null = v1.strip_suffix('}').unwrap().to_string() + r#","actor":null}"#;
    let back: AttributeOp = serde_json::from_str(&null).unwrap();
    assert_eq!(serde_json::to_string(&back).unwrap(), v1);
}

#[test]
fn unknown_fields_are_still_refused() {
    let entity_extra = V1_REGISTERED.replace(r#""entity_id":11"#, r#""entity_id":11,"bogus":1"#);
    let envelope_extra = V1_REGISTERED.replacen(r#"{"op_seq":1"#, r#"{"bogus":1,"op_seq":1"#, 1);
    for bad in [entity_extra, envelope_extra] {
        assert!(serde_json::from_str::<EntityOp>(&bad).is_err(), "{bad}");
    }
    let attr = r#"{"bogus":1,"op_seq":2,"path":"a/b","op":{"op":"unset","name":"x"}}"#;
    assert!(serde_json::from_str::<AttributeOp>(attr).is_err());
}

#[test]
fn v1_payloads_are_not_v2() {
    for kind in [
        EntityOpKind::Registered(Box::new(entity(None))),
        EntityOpKind::Archived { at: 1 },
        EntityOpKind::Restored,
        EntityOpKind::TypeIndex {
            index: "\u{1}type/playbook".into(),
            path: "a/b".into(),
            live: false,
        },
    ] {
        assert!(!kind.is_v2() && !kind.is_lifecycle(), "{kind:?}");
    }
}

// ---------------------------------------------------------------------------
// RevisionView (read-time upcast)
// ---------------------------------------------------------------------------

fn registered(e: Entity) -> EntityOpKind {
    EntityOpKind::Registered(Box::new(e))
}

fn to(l: Lifecycle) -> EntityOpKind {
    EntityOpKind::Lifecycle {
        to: l,
        at: AT,
        reason: None,
        actor: "token:admin".into(),
    }
}

#[test]
fn no_lifecycle_op_upcasts_to_published() {
    let v = RevisionView::fold(&[registered(entity(None))]).unwrap();
    assert_eq!(v.lifecycle, Lifecycle::Published);
    assert!(!v.archived && v.archived_at.is_none());
    assert_eq!(v, RevisionView::upcast(entity(None)));
}

#[test]
fn the_digest_comes_from_meta_then_content_then_is_legacy_raw_only() {
    // meta present: its digest, even though the content would compute another.
    let mut e = entity(Some("k: v\n"));
    e.meta = Some(meta());
    let v = RevisionView::upcast(e);
    assert_eq!(v.digest_status, DigestStatus::Meta);
    assert_eq!(v.canonical_digest, Some(Digest::sha256(b"canonical")));

    // No meta, YAML content: computed lazily with canonical_digest.
    let yaml = "b: 2\na: 1   # comment\n";
    let v = RevisionView::upcast(entity(Some(yaml)));
    assert_eq!(v.digest_status, DigestStatus::Computed);
    assert_eq!(v.canonical_digest, Some(canonical_digest(yaml).unwrap()));
    assert_eq!(
        v.canonical_digest,
        Some(canonical_digest("a: 1\nb: 2\n").unwrap()),
        "formatting never changes the canonical digest"
    );

    // No meta, no content (projected away or a body-less v1 record).
    let v = RevisionView::upcast(entity(None));
    assert_eq!(v.digest_status, DigestStatus::LegacyRawOnly);
    assert_eq!(v.canonical_digest, None);

    // No meta, content that is not one YAML document: legacy-raw-only, never an
    // invented digest.
    for bad in ["a: [unclosed", "a: 1\na: 2\n", "--- 1\n--- 2\n"] {
        assert!(canonical_digest(bad).is_err(), "{bad:?} must be refused");
        assert_eq!(
            digest_of(&entity(Some(bad))),
            (None, DigestStatus::LegacyRawOnly),
            "{bad:?}"
        );
    }
}

#[test]
fn digest_status_serializes_with_the_spec_spelling() {
    for (s, want) in [
        (DigestStatus::Meta, "meta"),
        (DigestStatus::Computed, "computed"),
        (DigestStatus::LegacyRawOnly, "legacy-raw-only"),
    ] {
        assert_eq!(serde_json::to_value(s).unwrap(), want);
        assert_eq!(s.as_str(), want);
    }
    let v = serde_json::to_value(RevisionView::upcast(entity(None))).unwrap();
    assert_eq!(v["digest_status"], "legacy-raw-only");
    assert_eq!(v["lifecycle"], serde_json::json!({"state": "published"}));
    assert_eq!(v["archived"], false);
}

#[test]
fn archived_is_a_distinct_flag_and_never_yanked() {
    let e = || registered(entity(None));
    // Archived, no lifecycle op: archived + Published, not Yanked.
    let v = RevisionView::fold(&[e(), EntityOpKind::Archived { at: 5 }]).unwrap();
    assert!(v.archived);
    assert_eq!(v.archived_at, Some(5));
    assert_eq!(v.lifecycle, Lifecycle::Published);

    // Yanked, not archived.
    let y = Lifecycle::yanked("bad").unwrap();
    let v = RevisionView::fold(&[e(), to(y.clone())]).unwrap();
    assert!(!v.archived);
    assert_eq!(v.lifecycle, y);

    // Both axes, in either order; a restore clears archived and keeps the yank.
    for ops in [
        vec![e(), to(y.clone()), EntityOpKind::Archived { at: 6 }],
        vec![e(), EntityOpKind::Archived { at: 6 }, to(y.clone())],
    ] {
        let v = RevisionView::fold(&ops).unwrap();
        assert!(v.archived && v.archived_at == Some(6));
        assert_eq!(v.lifecycle, y);
        let mut restored = ops.clone();
        restored.push(EntityOpKind::Restored);
        let v = RevisionView::fold(&restored).unwrap();
        assert!(!v.archived && v.archived_at.is_none());
        assert_eq!(v.lifecycle, y, "a restore never reverses a yank");
    }
}

#[test]
fn the_latest_lifecycle_op_wins_and_other_ops_never_reset_it() {
    let dep = Lifecycle::Deprecated { replacement: None };
    let ops = vec![
        registered(entity(None)),
        to(dep.clone()),
        EntityOpKind::TypeIndex {
            index: "\u{1}type/playbook".into(),
            path: "a/b".into(),
            live: true,
        },
        to(Lifecycle::Published),
        EntityOpKind::Archived { at: 1 },
        EntityOpKind::Restored,
        to(dep.clone()),
    ];
    assert_eq!(fold_lifecycle(&ops), dep);
    assert_eq!(RevisionView::fold(&ops).unwrap().lifecycle, dep);
    assert_eq!(fold_lifecycle(&ops[..4]), Lifecycle::Published);
    assert_eq!(fold_lifecycle(&ops[..1]), Lifecycle::Published, "upcast");
}

#[test]
fn the_latest_registration_is_the_entity_and_no_registration_is_no_view() {
    let mut newer = entity(Some("k: 2\n"));
    newer.entity_id = 12;
    let v = RevisionView::fold(&[registered(entity(None)), registered(newer.clone())]).unwrap();
    assert_eq!(v.entity, newer);
    assert_eq!(v.digest_status, DigestStatus::Computed);

    assert!(RevisionView::fold(&[]).is_none());
    assert!(RevisionView::fold(&[
        EntityOpKind::Archived { at: 1 },
        to(Lifecycle::yanked("x").unwrap())
    ])
    .is_none());
}
