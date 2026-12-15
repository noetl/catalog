//! **The v1 reader rejects a v2 edge.** The rollback limit of §3.5, stated as a test.
//!
//! `v1` below is a frozen copy of the v1.0.1 serde definitions of the c2 record
//! (`RelationOp`, `RelationOpKind`, `Relation`, `RelationKind`, `ForeignKey`,
//! `Cardinality`, `ReferentialAction`, `Provenance`, `EntityRef`), copied verbatim —
//! derives and `#[serde]` attributes — from tag `v1.0.1` (756f3c6), with doc comments
//! dropped. It is what a v1.0.x binary deserializes a c2 record into.
//!
//! *PR 11 (release N) adds* the c1 and c3 records the same way: `EntityOp`,
//! `EntityOpKind`, `Entity`, `AttributeOp`, `AttributeOpKind`, `Attribute`,
//! `AttributeValue` (from `git show v1.0.1:crates/catalog-model/src/{ops,entity,attribute}.rs`),
//! and the c1/c3 tests at the end of this file: every v1-shaped c1/c3 record the
//! current code writes is readable by v1.0.1, and a `Registered` with `meta`, a
//! `Lifecycle` op, an `EntityOp` with `actor` and an `AttributeOp` with `actor` are
//! rejected.
//!
//! The test proves two things:
//!
//! 1. every record the **current** code writes with v1 shapes is still readable by
//!    that frozen v1 reader: c2 with a v1 kind, a v1 provenance and `actor: None`;
//!    c1 `Registered` (no `meta`) / `Archived` / `Restored` / `TypeIndex` with
//!    `actor: None`; c3 `Set` / `Unset` / `Reverse` with `actor: None`; and
//! 2. a v2 record is **rejected** by it — not skipped, not defaulted: the whole
//!    record fails to deserialize, so a v1 binary reading a log containing one
//!    cannot fold that path at all. v2 records are: a c2 op carrying `DependsOn`,
//!    `Produces`, `Consumes`, `Provenance::Resolved` or an envelope `actor`; a c1
//!    `Registered` with `meta`, a `Lifecycle` op, or an `EntityOp` with an envelope
//!    `actor`; a c3 `AttributeOp` with an envelope `actor`.
//!
//! # Why this makes reader-before-writer and `CATALOG_V2_WRITES` mandatory
//!
//! Because of (2), the first v2 record written to a store root makes that root
//! unreadable to every v1.0.x binary that shares it — including the one a rollback
//! would restore. So the reader types ship first (PR 6, then release N with PR 11),
//! v2 writes stay refused by the store until `CATALOG_V2_WRITES=on`, and that
//! default flips only in the writer release (N+1), after release N has run in every
//! environment sharing the store root (design/unified-catalog.md §3.5, ADR-4).
//! Rolling back past release N once v2 writes are on is not supported.

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{
    Attribute, AttributeValue, Constraint, DepRole, DependencySpec, Digest, Entity, EntityRef,
    ForeignKey, Lifecycle, Provenance, ReferentialAction, Relation, RelationKind, VersionMeta,
};
use catalog_store::{
    AttributeOp, AttributeOpKind, EntityOp, EntityOpKind, RelationOp, RelationOpKind,
};

/// Verbatim v1.0.1 serde shapes (doc comments and impls dropped).
mod v1 {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct EntityRef {
        pub resource_type: String,
        pub path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub version: Option<u32>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum RelationKind {
        Invokes,
        DerivesFrom,
        Supersedes,
        Requires,
        Annotates,
        References(ForeignKey),
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct ForeignKey {
        pub nullable: bool,
        pub cardinality: Cardinality,
        pub on_delete: ReferentialAction,
        pub columns: Vec<String>,
        pub constraint_name: Option<String>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Cardinality {
        OneToOne,
        ManyToOne,
        OneToMany,
        ManyToMany,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum ReferentialAction {
        NoAction,
        Restrict,
        Cascade,
        SetNull,
        SetDefault,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "by", rename_all = "snake_case")]
    pub enum Provenance {
        Declared,
        Extracted { at: i64 },
        Observed { execution_id: i64 },
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Relation {
        pub from_entity: EntityRef,
        pub to_entity: EntityRef,
        pub kind: RelationKind,
        pub discovered_by: Provenance,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    pub enum RelationOpKind {
        Asserted(Box<Relation>),
        Retracted {
            to: Box<EntityRef>,
            kind: String,
        },
        ReverseEdge {
            index: String,
            from_path: String,
            kind: String,
            live: bool,
        },
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct RelationOp {
        pub op_seq: u64,
        pub from_path: String,
        pub op: RelationOpKind,
    }

    // --- c1 (v1.0.1 crates/catalog-model/src/{entity,ops}.rs) -------------------

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Entity {
        pub resource_type: String,

        pub path: String,

        pub version: u32,

        pub entity_id: i64,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub content: Option<String>,

        pub content_sha256: String,

        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub archived_at: Option<i64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    pub enum EntityOpKind {
        Registered(Box<Entity>),
        Archived {
            at: i64,
        },
        Restored,
        TypeIndex {
            index: String,
            path: String,
            live: bool,
        },
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct EntityOp {
        pub op_seq: u64,
        pub path: String,
        pub version: u32,
        pub op: EntityOpKind,
    }

    // --- c3 (v1.0.1 crates/catalog-model/src/{attribute,ops}.rs) ----------------

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "type", content = "value", rename_all = "snake_case")]
    pub enum AttributeValue {
        Text(String),
        Integer(i64),
        Measure(f64),
        Flag(bool),
        Timestamp(i64),
        Ref(EntityRef),
        Json(serde_json::Value),
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Attribute {
        pub entity_id: i64,
        pub name: String,
        pub value: AttributeValue,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub lang: Option<String>,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case")]
    pub enum AttributeOpKind {
        Set(Box<Attribute>),
        Unset {
            name: String,
            #[serde(default, skip_serializing_if = "Option::is_none")]
            lang: Option<String>,
        },
        Reverse {
            index: String,
            path: String,
            live: bool,
        },
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct AttributeOp {
        pub op_seq: u64,
        pub path: String,
        pub op: AttributeOpKind,
    }
}

fn asserted(kind: RelationKind, p: Provenance, actor: Option<&str>) -> RelationOp {
    RelationOp {
        op_seq: 7,
        from_path: "a/parent".into(),
        op: RelationOpKind::Asserted(Box::new(Relation::new(
            EntityRef::pinned("playbook", "a/parent", 1),
            EntityRef::latest("playbook", "a/child"),
            kind,
            p,
        ))),
        actor: actor.map(str::to_string),
    }
}

fn dep() -> DependencySpec {
    DependencySpec {
        constraint: Constraint::Semver("^1.4".parse().unwrap()),
        role: DepRole::ChildPlaybook,
        optional: false,
        templated: false,
        via: "workflow step \"s\", tool \"t1\"".into(),
    }
}

fn v1_provenances() -> Vec<Provenance> {
    vec![
        Provenance::Declared,
        Provenance::Extracted {
            at: 1_700_000_000_000_000,
        },
        Provenance::Observed { execution_id: 9 },
    ]
}

/// (1) Every v1-shaped record the current code writes is readable by v1.0.1, and
/// re-encodes to the same bytes there.
#[test]
fn a_v1_reader_reads_every_v1_shaped_record_the_current_code_writes() {
    let mut ops = Vec::new();
    for k in RelationKind::all_v1()
        .into_iter()
        .chain([RelationKind::References(
            ForeignKey::many_to_one("m")
                .optional()
                .named("r")
                .on_delete(ReferentialAction::Cascade),
        )])
    {
        for p in v1_provenances() {
            ops.push(asserted(k.clone(), p, None));
        }
    }
    ops.push(RelationOp {
        op_seq: 8,
        from_path: "a/parent".into(),
        op: RelationOpKind::Retracted {
            to: Box::new(EntityRef::pinned("playbook", "a/child", 2)),
            kind: "invokes".into(),
        },
        actor: None,
    });
    // A retraction or reverse row naming a v2 LABEL is still v1-readable: the label is
    // a plain string. That is why retraction is not gated (see `retract_relation`).
    for kind in ["references", "depends_on"] {
        ops.push(RelationOp {
            op_seq: 9,
            from_path: "a/parent".into(),
            op: RelationOpKind::ReverseEdge {
                index: "\u{1}to/a/child".into(),
                from_path: "a/parent".into(),
                kind: kind.into(),
                live: false,
            },
            actor: None,
        });
    }
    ops.push(RelationOp {
        op_seq: 10,
        from_path: "a/parent".into(),
        op: RelationOpKind::Retracted {
            to: Box::new(EntityRef::latest("playbook", "a/child")),
            kind: "depends_on".into(),
        },
        actor: None,
    });

    assert!(ops.len() >= 23, "denominator: {}", ops.len());
    for op in &ops {
        assert!(!op.is_v2(), "{op:?} is v1-shaped");
        let bytes = serde_json::to_string(op).unwrap();
        let old: v1::RelationOp = serde_json::from_str(&bytes)
            .unwrap_or_else(|e| panic!("v1.0.1 must read {bytes}: {e}"));
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            bytes,
            "v1.0.1 must re-encode the record to the same bytes"
        );
    }
    println!("v1 reader accepted {} v1-shaped records", ops.len());
}

/// (2) Every v2 shape is rejected by v1.0.1 — and each is v2 by `RelationOp::is_v2`,
/// which is what the store's write gate keys on.
#[test]
fn a_v1_reader_rejects_every_v2_record() {
    let lock = Digest::sha256(b"a lock");
    let v2_ops = [
        (
            "depends_on",
            asserted(RelationKind::DependsOn(dep()), Provenance::Declared, None),
        ),
        (
            "produces",
            asserted(
                RelationKind::Produces,
                Provenance::Observed { execution_id: 1 },
                None,
            ),
        ),
        (
            "consumes",
            asserted(
                RelationKind::Consumes,
                Provenance::Observed { execution_id: 1 },
                None,
            ),
        ),
        (
            "resolved",
            asserted(
                RelationKind::Invokes,
                Provenance::Resolved {
                    at: 1,
                    lock: lock.clone(),
                },
                None,
            ),
        ),
        (
            "actor",
            asserted(RelationKind::Invokes, Provenance::Declared, Some("token:x")),
        ),
        (
            "actor on a reverse row",
            RelationOp {
                op_seq: 1,
                from_path: "a/parent".into(),
                op: RelationOpKind::ReverseEdge {
                    index: "\u{1}to/a/child".into(),
                    from_path: "a/parent".into(),
                    kind: "invokes".into(),
                    live: true,
                },
                actor: Some("token:x".into()),
            },
        ),
    ];
    for (what, op) in v2_ops {
        assert!(op.is_v2(), "{what} must classify as v2");
        let bytes = serde_json::to_string(&op).unwrap();
        // The current reader reads it…
        let back: RelationOp = serde_json::from_str(&bytes).expect("current reader");
        assert_eq!(back, op, "{what} must round-trip under the current reader");
        // …and v1.0.1 cannot.
        let err = serde_json::from_str::<v1::RelationOp>(&bytes)
            .expect_err(&format!("v1.0.1 must REJECT a {what} record: {bytes}"));
        println!("v1.0.1 rejects {what}: {err}");
    }
}

// ---------------------------------------------------------------------------
// c1 / c3 (PR 11)
// ---------------------------------------------------------------------------

fn v1_entity(content: Option<&str>, archived_at: Option<i64>) -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: "a/parent".into(),
        version: 3,
        entity_id: 12,
        content: content.map(str::to_string),
        content_sha256: "c".repeat(64),
        archived_at,
        meta: None,
    }
}

fn entity_op(op: EntityOpKind, actor: Option<&str>) -> EntityOp {
    EntityOp {
        op_seq: 11,
        path: "a/parent".into(),
        version: 3,
        op,
        actor: actor.map(str::to_string),
    }
}

fn attribute_op(op: AttributeOpKind, actor: Option<&str>) -> AttributeOp {
    AttributeOp {
        op_seq: 12,
        path: "a/parent".into(),
        op,
        actor: actor.map(str::to_string),
    }
}

fn v1_entity_ops() -> Vec<EntityOp> {
    let mut ops = Vec::new();
    for content in [None, Some("k: v\n"), Some("")] {
        for archived_at in [None, Some(1_700_000_000_000_000)] {
            ops.push(entity_op(
                EntityOpKind::Registered(Box::new(v1_entity(content, archived_at))),
                None,
            ));
        }
    }
    ops.push(entity_op(EntityOpKind::Archived { at: 5 }, None));
    ops.push(entity_op(EntityOpKind::Restored, None));
    for live in [true, false] {
        ops.push(entity_op(
            EntityOpKind::TypeIndex {
                index: "\u{1}type/playbook".into(),
                path: "a/parent".into(),
                live,
            },
            None,
        ));
    }
    ops
}

fn v1_attribute_ops() -> Vec<AttributeOp> {
    let values = [
        AttributeValue::Text("data".into()),
        AttributeValue::Integer(-7),
        AttributeValue::Measure(2.5),
        AttributeValue::Flag(true),
        AttributeValue::Timestamp(1_700_000_000_000_000),
        AttributeValue::Ref(EntityRef::pinned("playbook", "a/child", 2)),
        AttributeValue::Json(serde_json::json!({"k": [1, 2]})),
    ];
    let mut ops: Vec<AttributeOp> = values
        .into_iter()
        .map(|v| {
            attribute_op(
                AttributeOpKind::Set(Box::new(Attribute::new(12, "labels.x", v))),
                None,
            )
        })
        .collect();
    ops.push(attribute_op(
        AttributeOpKind::Set(Box::new(Attribute::localized(
            12,
            "category_name",
            AttributeValue::Text("Kategorie".into()),
            "de",
        ))),
        None,
    ));
    for lang in [None, Some("de".to_string())] {
        ops.push(attribute_op(
            AttributeOpKind::Unset {
                name: "category_name".into(),
                lang,
            },
            None,
        ));
    }
    for live in [true, false] {
        ops.push(attribute_op(
            AttributeOpKind::Reverse {
                index: "\u{1}attr/labels.x".into(),
                path: "a/parent".into(),
                live,
            },
            None,
        ));
    }
    ops
}

/// (3) Every v1-shaped c1 and c3 record the current code writes (no `meta`, no
/// `Lifecycle`, `actor: None`) is readable by v1.0.1 and re-encodes to the same
/// bytes there — so `Entity.meta`, the new op and the envelope fields changed
/// nothing on the wire for v1 records.
#[test]
fn a_v1_reader_reads_every_v1_shaped_c1_and_c3_record_the_current_code_writes() {
    let entity_ops = v1_entity_ops();
    assert_eq!(entity_ops.len(), 10, "c1 denominator");
    for op in &entity_ops {
        assert!(!op.is_v2(), "{op:?} is v1-shaped");
        let bytes = serde_json::to_string(op).unwrap();
        let old: v1::EntityOp = serde_json::from_str(&bytes)
            .unwrap_or_else(|e| panic!("v1.0.1 must read {bytes}: {e}"));
        assert_eq!(serde_json::to_string(&old).unwrap(), bytes, "same bytes");
    }
    let attribute_ops = v1_attribute_ops();
    assert_eq!(attribute_ops.len(), 12, "c3 denominator");
    for op in &attribute_ops {
        assert!(!op.is_v2(), "{op:?} is v1-shaped");
        let bytes = serde_json::to_string(op).unwrap();
        let old: v1::AttributeOp = serde_json::from_str(&bytes)
            .unwrap_or_else(|e| panic!("v1.0.1 must read {bytes}: {e}"));
        assert_eq!(serde_json::to_string(&old).unwrap(), bytes, "same bytes");
    }
    println!(
        "v1 reader accepted {} c1 and {} c3 v1-shaped records",
        entity_ops.len(),
        attribute_ops.len()
    );
}

/// (4) Every v2 c1/c3 shape is rejected by v1.0.1 — and each is v2 by
/// `EntityOp::is_v2` / `AttributeOp::is_v2`, which the store's c1/c3 gates key on.
#[test]
fn a_v1_reader_rejects_every_v2_c1_and_c3_record() {
    let mut with_meta = v1_entity(Some("k: v\n"), None);
    with_meta.meta = Some(VersionMeta::new(
        Digest::sha256(b"canonical"),
        MEDIA_TYPE_PLAYBOOK,
    ));
    let mut entity_cases: Vec<(String, EntityOp)> = vec![
        (
            "registered with meta".into(),
            entity_op(EntityOpKind::Registered(Box::new(with_meta)), None),
        ),
        (
            "registered with an envelope actor".into(),
            entity_op(
                EntityOpKind::Registered(Box::new(v1_entity(None, None))),
                Some("token:publish"),
            ),
        ),
        (
            "archived with an envelope actor".into(),
            entity_op(EntityOpKind::Archived { at: 1 }, Some("token:publish")),
        ),
    ];
    for to in [
        Lifecycle::Draft,
        Lifecycle::Published,
        Lifecycle::Deprecated { replacement: None },
        Lifecycle::Yanked {
            reason: "cve".into(),
        },
    ] {
        for reason in [None, Some("r".to_string())] {
            entity_cases.push((
                format!("lifecycle -> {to} (reason {reason:?})"),
                entity_op(
                    EntityOpKind::Lifecycle {
                        to: to.clone(),
                        at: 1,
                        reason,
                        actor: "token:admin".into(),
                    },
                    None,
                ),
            ));
        }
    }
    assert_eq!(entity_cases.len(), 11, "c1 denominator");
    for (what, op) in entity_cases {
        assert!(op.is_v2(), "{what} must classify as v2");
        let bytes = serde_json::to_string(&op).unwrap();
        let back: EntityOp = serde_json::from_str(&bytes).expect("current reader");
        assert_eq!(back, op, "{what} must round-trip under the current reader");
        let err = serde_json::from_str::<v1::EntityOp>(&bytes)
            .expect_err(&format!("v1.0.1 must REJECT a {what} record: {bytes}"));
        println!("v1.0.1 rejects {what}: {err}");
    }

    let attribute_cases = [
        (
            "set with an envelope actor",
            attribute_op(
                AttributeOpKind::Set(Box::new(Attribute::new(
                    12,
                    "labels.x",
                    AttributeValue::Text("x".into()),
                ))),
                Some("token:publish"),
            ),
        ),
        (
            "reverse row with an envelope actor",
            attribute_op(
                AttributeOpKind::Reverse {
                    index: "\u{1}attr/labels.x".into(),
                    path: "a/parent".into(),
                    live: true,
                },
                Some("token:publish"),
            ),
        ),
        (
            "unset with an envelope actor",
            attribute_op(
                AttributeOpKind::Unset {
                    name: "labels.x".into(),
                    lang: None,
                },
                Some("token:publish"),
            ),
        ),
    ];
    for (what, op) in attribute_cases {
        assert!(op.is_v2(), "{what} must classify as v2");
        let bytes = serde_json::to_string(&op).unwrap();
        let back: AttributeOp = serde_json::from_str(&bytes).expect("current reader");
        assert_eq!(back, op, "{what} must round-trip under the current reader");
        let err = serde_json::from_str::<v1::AttributeOp>(&bytes)
            .expect_err(&format!("v1.0.1 must REJECT a {what} record: {bytes}"));
        println!("v1.0.1 rejects {what}: {err}");
    }
}

/// (5) PR 12: the rows a publish/import writes. The forward `Registered` row (meta +
/// envelope actor), its type-index row (version 0) and the `\u{1}digest` /
/// `\u{1}semver` index rows (the c1 synthetic-index shape keyed `(path, revision)`,
/// envelope actor) are all v2 and all rejected by the frozen v1.0.1 shapes. Built
/// with the production row builder ([`CatalogStore::publish_rows`]), so the rows are
/// exactly what `publish` appends.
#[test]
fn a_v1_reader_rejects_every_row_a_publish_writes() {
    use catalog_store::datasets::{digest_key, semver_key, type_key};
    use catalog_store::CatalogStore;
    let digest = catalog_model::canonical_digest("k: v\n").unwrap();
    let mut published = v1_entity(Some("k: v\n"), None);
    let mut meta = VersionMeta::new(digest.clone(), MEDIA_TYPE_PLAYBOOK);
    meta.semver = Some(semver::Version::new(1, 0, 0));
    published.meta = Some(meta);
    let rows = CatalogStore::publish_rows(published, "token:publish");
    let names = [
        "publish forward row",
        "publish type-index row",
        "digest index row",
        "semver index row",
    ];
    assert_eq!(rows.len(), names.len());
    // The shapes this test relies on, as production writes them.
    let index_of = |o: &EntityOp| match &o.op {
        EntityOpKind::TypeIndex { index, .. } => index.clone(),
        other => panic!("not an index row: {other:?}"),
    };
    assert_eq!(index_of(&rows[1]), type_key("playbook"));
    assert_eq!(rows[1].version, 0, "a type row is about the path");
    assert_eq!(index_of(&rows[2]), digest_key(&digest));
    assert_eq!(
        index_of(&rows[3]),
        semver_key("a/parent", &semver::Version::new(1, 0, 0))
    );
    for o in &rows {
        assert_eq!(o.actor.as_deref(), Some("token:publish"));
    }
    let cases = names.into_iter().zip(rows);
    for (what, op) in cases {
        assert!(op.is_v2(), "{what} must classify as v2");
        let bytes = serde_json::to_string(&op).unwrap();
        let back: EntityOp = serde_json::from_str(&bytes).expect("current reader");
        assert_eq!(back, op, "{what} must round-trip under the current reader");
        let err = serde_json::from_str::<v1::EntityOp>(&bytes)
            .expect_err(&format!("v1.0.1 must REJECT a {what} record: {bytes}"));
        println!("v1.0.1 rejects {what}: {err}");
    }
}

/// (6) PR 13: the rows a tag move and a tag removal write — the c3 `Set` of
/// `sys.tag.<tag>` (a pinned `Ref`, `lang: None`), its live reverse row, the `Unset`
/// and the reverse tombstone, each with the envelope actor. Built with the
/// production row builders ([`CatalogStore::tag_set_rows`] /
/// [`CatalogStore::tag_unset_rows`]), so they are exactly what `move_tag` /
/// `remove_tag` append. No new persisted variant or field: the **current (release N)**
/// shapes read every one of them, and the frozen v1.0.1 shapes reject every one —
/// only because of the envelope actor (the same payload without it reads in v1.0.1).
#[test]
fn a_v1_reader_rejects_every_row_a_tag_move_or_removal_writes() {
    use catalog_store::datasets::reverse_key;
    use catalog_store::CatalogStore;
    let [set, live] = CatalogStore::tag_set_rows("playbook", "a/parent", "prod", 3, 12, "token:t");
    let [unset, tombstone] = CatalogStore::tag_unset_rows("a/parent", "prod", "token:t");
    // The shapes this test relies on, as production writes them.
    assert_eq!(
        set.op,
        AttributeOpKind::Set(Box::new(Attribute::new(
            12,
            "sys.tag.prod",
            AttributeValue::Ref(EntityRef::pinned("playbook", "a/parent", 3)),
        )))
    );
    for (row, want_live) in [(&live, true), (&tombstone, false)] {
        assert_eq!(
            row.op,
            AttributeOpKind::Reverse {
                index: reverse_key("sys.tag.prod"),
                path: "a/parent".into(),
                live: want_live,
            }
        );
    }
    assert_eq!(
        unset.op,
        AttributeOpKind::Unset {
            name: "sys.tag.prod".into(),
            lang: None,
        }
    );
    let cases = [
        ("tag Set row", set),
        ("tag reverse row", live),
        ("tag Unset row", unset),
        ("tag reverse tombstone", tombstone),
    ];
    for (what, op) in cases {
        assert_eq!(op.actor.as_deref(), Some("token:t"), "{what}");
        assert!(op.is_v2(), "{what} must classify as v2");
        let bytes = serde_json::to_string(&op).unwrap();
        // The current (release N) reader reads it…
        let back: AttributeOp = serde_json::from_str(&bytes).expect("current reader");
        assert_eq!(back, op, "{what} must round-trip under the current reader");
        // …and v1.0.1 cannot,
        let err = serde_json::from_str::<v1::AttributeOp>(&bytes)
            .expect_err(&format!("v1.0.1 must REJECT a {what} record: {bytes}"));
        println!("v1.0.1 rejects {what}: {err}");
        // …only because of the envelope: the same payload without it is v1-shaped.
        let mut bare = op.clone();
        bare.actor = None;
        let bytes = serde_json::to_string(&bare).unwrap();
        let old: v1::AttributeOp = serde_json::from_str(&bytes)
            .unwrap_or_else(|e| panic!("v1.0.1 reads the bare {what} payload {bytes}: {e}"));
        assert_eq!(serde_json::to_string(&old).unwrap(), bytes, "same bytes");
    }
}

/// (7) PR 14: the rows a `record_lock` writes. The lock entity is the publish rows
/// of a `lock` (forward `Registered` with `meta` = lock+json / lock digest, its
/// type-index row and its `\u{1}digest` row), and each `Resolved` edge is a c2
/// `Asserted(DependsOn(spec), Resolved { at, lock })` row plus its `ReverseEdge`
/// row, all with the envelope actor. Built with the production row builders
/// ([`CatalogStore::publish_rows`], [`CatalogStore::resolved_edge_rows`]). No new
/// persisted variant or field: the **current (release N)** shapes read every one,
/// and the frozen v1.0.1 shapes reject every one.
#[test]
fn a_v1_reader_rejects_every_row_a_lock_record_writes() {
    use catalog_model::lifecycle::MEDIA_TYPE_LOCK;
    use catalog_model::{CatalogPath, Lock, LockEntry, Pinned, Revision};
    use catalog_store::datasets::{digest_key, edge_to_key, type_key};
    use catalog_store::CatalogStore;

    // A real lock: a/parent@1 → a/child@2.
    let pin = |path: &str, rev: u32| Pinned {
        resource_type: "playbook".into(),
        path: CatalogPath::parse(path).unwrap(),
        revision: Revision(rev),
        digest: Digest::sha256(path.as_bytes()),
    };
    let root = pin("a/parent", 1);
    let lock = Lock::build(
        root.clone(),
        vec![
            LockEntry {
                pin: pin("a/child", 2),
                required_by: vec![root.path.clone()],
                constraint: dep().constraint,
            },
            LockEntry {
                pin: root.clone(),
                required_by: vec![],
                constraint: Constraint::Any,
            },
        ],
        vec![],
        1_700_000_000_000_000,
    )
    .unwrap();
    let content = lock.to_canonical_json().unwrap();
    let digest = lock.digest().unwrap();
    assert_eq!(catalog_model::canonical_digest(&content).unwrap(), digest);
    let entity = Entity {
        resource_type: "lock".into(),
        path: "a/locks/parent".into(),
        version: 1,
        entity_id: 5,
        content_sha256: digest.hex().to_string(),
        content: Some(content),
        archived_at: None,
        meta: Some(VersionMeta::new(digest.clone(), MEDIA_TYPE_LOCK)),
    };
    let c1 = CatalogStore::publish_rows(entity, "token:publish");
    assert_eq!(c1.len(), 3, "no semver: forward, type-index, digest");
    let index_of = |o: &EntityOp| match &o.op {
        EntityOpKind::TypeIndex { index, .. } => index.clone(),
        other => panic!("not an index row: {other:?}"),
    };
    assert_eq!(index_of(&c1[1]), type_key("lock"));
    assert_eq!(index_of(&c1[2]), digest_key(&digest));
    for (what, op) in ["lock forward row", "lock type-index row", "lock digest row"]
        .into_iter()
        .zip(c1)
    {
        assert_eq!(op.actor.as_deref(), Some("token:publish"), "{what}");
        assert!(op.is_v2(), "{what} must classify as v2");
        let bytes = serde_json::to_string(&op).unwrap();
        let back: EntityOp = serde_json::from_str(&bytes).expect("current reader");
        assert_eq!(back, op, "{what} must round-trip under the current reader");
        let err = serde_json::from_str::<v1::EntityOp>(&bytes)
            .expect_err(&format!("v1.0.1 must REJECT a {what} record: {bytes}"));
        println!("v1.0.1 rejects {what}: {err}");
    }

    let edge = Relation::new(
        EntityRef::pinned("playbook", "a/parent", 1),
        EntityRef::pinned("playbook", "a/child", 2),
        RelationKind::DependsOn(dep()),
        Provenance::Resolved {
            at: 1_700_000_000_000_000,
            lock: digest,
        },
    );
    let [forward, reverse] = CatalogStore::resolved_edge_rows(edge.clone(), "token:publish");
    assert_eq!(forward.op, RelationOpKind::Asserted(Box::new(edge)));
    assert_eq!(
        reverse.op,
        RelationOpKind::ReverseEdge {
            index: edge_to_key("a/child"),
            from_path: "a/parent".into(),
            kind: "depends_on".into(),
            live: true,
        }
    );
    for (what, op) in [
        ("resolved edge forward row", forward),
        ("resolved edge reverse row", reverse),
    ] {
        assert_eq!(op.actor.as_deref(), Some("token:publish"), "{what}");
        assert!(op.is_v2(), "{what} must classify as v2");
        let bytes = serde_json::to_string(&op).unwrap();
        let back: RelationOp = serde_json::from_str(&bytes).expect("current reader");
        assert_eq!(back, op, "{what} must round-trip under the current reader");
        let err = serde_json::from_str::<v1::RelationOp>(&bytes)
            .expect_err(&format!("v1.0.1 must REJECT a {what} record: {bytes}"));
        println!("v1.0.1 rejects {what}: {err}");
    }
}
