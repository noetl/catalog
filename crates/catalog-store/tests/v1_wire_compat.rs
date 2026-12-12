//! **v1 records are byte-identical on the wire** after the PR 6 reader additions.
//!
//! `RelationOp` gained an optional `actor` envelope field and `RelationKind` /
//! `Provenance` gained v2 variants (design/unified-catalog.md §2.1). v1 writes leave
//! `actor` as `None`, which `skip_serializing_if` omits, so a v1 record must encode to
//! exactly the bytes v1.0.1 wrote. The golden file `fixtures/v1_0_1_relation_ops.jsonl`
//! was produced by the v1.0.1 code itself (see `fixtures/README.md`): one record per
//! line covering every v1 kind × every v1 provenance, a retraction, and both
//! reverse-edge polarities.

use catalog_model::{EntityRef, Provenance, Relation, RelationKind};
use catalog_store::{RelationOp, RelationOpKind};

const GOLDEN: &str = include_str!("fixtures/v1_0_1_relation_ops.jsonl");

#[test]
fn every_v1_0_1_relation_record_reencodes_to_the_same_bytes() {
    let lines: Vec<&str> = GOLDEN.lines().filter(|l| !l.is_empty()).collect();
    // 7 kinds (incl. two FK payloads) × 3 provenances + 1 retraction + 2 reverse rows.
    assert_eq!(lines.len(), 24, "golden denominator");
    for line in lines {
        let op: RelationOp =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("current reader: {line}: {e}"));
        assert_eq!(op.actor, None, "v1 records carry no actor");
        assert!(!op.is_v2(), "a v1.0.1 record must classify as v1: {line}");
        assert_eq!(
            serde_json::to_string(&op).unwrap(),
            line,
            "a v1 record must encode to exactly the v1.0.1 bytes"
        );
    }
}

/// The same property, built by the current code rather than decoded, against a
/// literal captured from v1.0.1 (line 2 of the golden file).
#[test]
fn a_v1_assert_built_today_matches_the_v1_0_1_literal() {
    let op = RelationOp {
        op_seq: 2,
        from_path: "a/parent".into(),
        op: RelationOpKind::Asserted(Box::new(Relation::new(
            EntityRef::pinned("playbook", "a/parent", 3),
            EntityRef::latest("playbook", "a/child"),
            RelationKind::Invokes,
            Provenance::Extracted {
                at: 1_700_000_000_000_000,
            },
        ))),
        actor: None,
    };
    let want = r#"{"op_seq":2,"from_path":"a/parent","op":{"op":"asserted","from_entity":{"resource_type":"playbook","path":"a/parent","version":3},"to_entity":{"resource_type":"playbook","path":"a/child"},"kind":"invokes","discovered_by":{"by":"extracted","at":1700000000000000}}}"#;
    assert_eq!(serde_json::to_string(&op).unwrap(), want);
    assert_eq!(
        GOLDEN.lines().nth(1),
        Some(want),
        "literal is the v1.0.1 bytes"
    );
}

#[test]
fn an_actor_is_omitted_when_none_and_round_trips_when_some() {
    let mut op: RelationOp = serde_json::from_str(GOLDEN.lines().next().unwrap()).unwrap();
    assert!(!serde_json::to_string(&op).unwrap().contains("actor"));

    op.actor = Some("token:publish".into());
    let bytes = serde_json::to_string(&op).unwrap();
    assert!(
        bytes.ends_with(r#","actor":"token:publish"}"#),
        "the envelope field is last on the wire: {bytes}"
    );
    let back: RelationOp = serde_json::from_str(&bytes).unwrap();
    assert_eq!(back, op);
    assert!(back.is_v2());

    // An explicit null reads as None (serde `default`), and re-encodes without it.
    let with_null = GOLDEN
        .lines()
        .next()
        .unwrap()
        .strip_suffix('}')
        .unwrap()
        .to_string()
        + r#","actor":null}"#;
    let back: RelationOp = serde_json::from_str(&with_null).unwrap();
    assert_eq!(back.actor, None);
}

#[test]
fn unknown_fields_are_still_rejected_on_the_envelope() {
    let line = GOLDEN.lines().next().unwrap();
    let bad = line.strip_suffix('}').unwrap().to_string() + r#","actr":"typo"}"#;
    assert!(serde_json::from_str::<RelationOp>(&bad).is_err());
}
