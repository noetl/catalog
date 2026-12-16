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

// --- PR 16: what the ingest write path actually persists --------------------------

/// Every record of one dataset, read raw from the log (every shard-0 row, forward and
/// synthetic), with the store closed.
fn raw_rows<D: ehdb_l0::Dataset>(root: &std::path::Path) -> Vec<D::Record> {
    use ehdb_l0::{FlushPolicy, L0Config, L0Engine, LocalFsSubstrate};
    let name = D::NAME;
    let cfg = L0Config::for_dataset(name, root.join(name))
        .with_shard_count(1)
        .with_seal_max_age(Some(catalog_store::store::SEAL_MAX_AGE))
        .with_flush(FlushPolicy::EveryAppend);
    let sub = std::sync::Arc::new(
        LocalFsSubstrate::new(root.join(name).join("substrate")).expect("substrate"),
    );
    let eng = L0Engine::<D>::open(cfg, sub).expect("engine");
    eng.read_partition_after(0, 0).expect("raw read")
}

/// Decodes each row's persisted JSON with the frozen v1.0.1 type and checks it
/// re-encodes to the same bytes. Returns how many rows were checked.
fn assert_v1_reads<T: serde::Serialize, V: serde::de::DeserializeOwned + serde::Serialize>(
    rows: &[T],
    what: &str,
) -> usize {
    for row in rows {
        let bytes = serde_json::to_string(row).unwrap();
        let old: V = serde_json::from_str(&bytes)
            .unwrap_or_else(|e| panic!("v1.0.1 must read this {what} row {bytes}: {e}"));
        assert_eq!(
            serde_json::to_string(&old).unwrap(),
            bytes,
            "{what}: same bytes"
        );
    }
    rows.len()
}

fn files_of(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).expect("read_dir").flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push((p.clone(), std::fs::read(&p).expect("read")));
            }
        }
    }
    out.sort();
    out
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).expect("mkdir");
    for e in std::fs::read_dir(from).expect("read_dir").flatten() {
        let dst = to.join(e.file_name());
        if e.path().is_dir() {
            copy_tree(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), &dst).expect("copy");
        }
    }
}

/// (6) PR 16: with `CATALOG_V2_WRITES` off, the rows the ingest write path
/// (`register_next_from_source`: forward, type-index, extracted edges and their reverse
/// rows, extracted and informational attributes and their reverse rows) persists over
/// nested and sequence-form playbooks are **all** readable by the frozen v1.0.1 c1/c2/c3
/// shapes — read raw from the log, not rebuilt. Done on a copy of the committed v1.0.1
/// fixture store (whose own rows must stay readable too, and whose committed files are
/// left byte-identical), continuing a fixture path at `max + 1`.
#[test]
fn a_v1_reader_reads_every_row_the_ingest_write_path_persists() {
    use catalog_store::{
        AttributeDataset, CatalogStore, EntityDataset, RelationDataset, StoreConfig,
    };
    let committed =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1_0_1_store");
    let committed_before = files_of(&committed);
    assert!(committed_before.len() >= 8, "fixture precondition");
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("store");
    copy_tree(&committed, &root);

    let nested = r#"
kind: Playbook
metadata:
  path: v1read/nested
  version: "1.0"
workflow:
  - step: outer
    tool:
      - name: seq
        kind: postgres
        auth: v1read_alias
      - name: loop
        kind: iterator
        task:
          - step: inner
            case:
              - then:
                  - tool: { kind: playbook, path: v1read/child }
"#;
    let fixtures =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../catalog-extract/tests/fixtures");
    let mut docs: Vec<(String, String)> = vec![("v1read/nested".into(), nested.into())];
    let mut names: Vec<_> = std::fs::read_dir(&fixtures)
        .expect("fixtures")
        .flatten()
        .map(|e| e.path())
        .collect();
    names.sort();
    for p in names {
        let body = std::fs::read_to_string(&p).expect("read");
        let stem = p
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .replace('.', "_");
        docs.push((format!("v1read/{stem}"), body));
    }
    assert_eq!(docs.len(), 7);

    let (mut relations, mut attributes) = (0, 0);
    {
        let mut s = CatalogStore::open(&StoreConfig::new(&root).with_v2_writes(false))
            .expect("open with the gate off");
        assert!(!s.v2_writes_enabled());
        let info = [Attribute::new(
            0,
            "labels.metadata_version",
            AttributeValue::Text("1.0".into()),
        )];
        let mut register = |s: &mut CatalogStore, path: &str, body: &str, rt: &str| {
            let e = Entity {
                resource_type: rt.into(),
                path: path.into(),
                version: 0,
                entity_id: 0,
                content: Some(body.into()),
                content_sha256: Digest::sha256(body.as_bytes()).hex().to_string(),
                archived_at: None,
                meta: None,
            };
            let r = s
                .register_next_from_source(e, body, 1_765_000_000_000_000, &info)
                .expect("register_next_from_source");
            relations += r.relations;
            attributes += r.attributes;
            r
        };
        for (path, body) in &docs {
            let rt = if body.contains("kind: Subscription") {
                "subscription"
            } else {
                "playbook"
            };
            assert_eq!(register(&mut s, path, body, rt).revision, 1, "{path}");
        }
        // A changed file is revision 2; a fixture path continues at max + 1.
        let edited = format!("{nested}# edited\n");
        assert_eq!(
            register(&mut s, "v1read/nested", &edited, "playbook").revision,
            2
        );
        let parent_max = s
            .revisions("fixtures/parent")
            .expect("revisions")
            .iter()
            .map(|r| r.entity.version)
            .max()
            .expect("fixture parent has revisions");
        let r = register(&mut s, "fixtures/parent", "v: next\n", "playbook");
        assert_eq!(r.revision, parent_max + 1);
        // Round 2: a new revision without `labels.metadata_version` (a semver or an
        // absent `metadata.version`) unsets the stale label with a v1 `Unset` row.
        let semver = edited.replace("version: \"1.0\"", "version: 1.2.3");
        let e = Entity {
            resource_type: "playbook".into(),
            path: "v1read/nested".into(),
            version: 0,
            entity_id: 0,
            content: Some(semver.clone()),
            content_sha256: Digest::sha256(semver.as_bytes()).hex().to_string(),
            archived_at: None,
            meta: None,
        };
        let r = s
            .register_next_from_source(e, &semver, 1_765_000_000_000_000, &[])
            .expect("semver revision");
        assert_eq!((r.revision, r.deduplicated), (3, false));
        assert!(!s
            .attributes("v1read/nested")
            .expect("attrs")
            .contains_key("labels.metadata_version"));
    }
    assert!(
        relations >= 2 && attributes >= 10,
        "rows were written: {relations} {attributes}"
    );

    let c1 = raw_rows::<EntityDataset>(&root);
    let c2 = raw_rows::<RelationDataset>(&root);
    let c3 = raw_rows::<AttributeDataset>(&root);
    assert!(c1.iter().all(|o| !o.is_v2()) && c3.iter().all(|o| !o.is_v2()));
    let n1 = assert_v1_reads::<_, v1::EntityOp>(&c1, "c1");
    let n2 = assert_v1_reads::<_, v1::RelationOp>(&c2, "c2");
    let n3 = assert_v1_reads::<_, v1::AttributeOp>(&c3, "c3");
    let unsets: Vec<_> = c3
        .iter()
        .filter(|o| {
            o.path == "v1read/nested"
                && matches!(&o.op, AttributeOpKind::Unset { name, lang: None } if name == "labels.metadata_version")
        })
        .collect();
    assert_eq!(
        unsets.len(),
        1,
        "the stale-label unset is persisted once, as a v1 row"
    );
    let tombstones = c3
        .iter()
        .filter(|o| {
            matches!(&o.op, AttributeOpKind::Reverse { path, live: false, .. } if path == "v1read/nested")
        })
        .count();
    assert_eq!(tombstones, 1, "and its reverse tombstone");
    println!("v1.0.1 read every raw row after the ingest path: c1={n1} c2={n2} c3={n3}");
    let new_paths = c1.iter().filter(|o| o.path.starts_with("v1read/")).count();
    assert!(
        new_paths >= 2 * 8,
        "forward + type-index rows of 8 registrations: {new_paths}"
    );

    // The committed fixture itself is untouched (it reopens identically:
    // `v1_0_1_fixture_reopen.rs`).
    assert_eq!(files_of(&committed), committed_before);
}
