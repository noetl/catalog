//! **The v1 reader rejects a v2 edge.** The rollback limit of §3.5, stated as a test.
//!
//! `v1` below is a frozen copy of the v1.0.1 serde definitions of the c2 record
//! (`RelationOp`, `RelationOpKind`, `Relation`, `RelationKind`, `ForeignKey`,
//! `Cardinality`, `ReferentialAction`, `Provenance`, `EntityRef`), copied verbatim —
//! derives and `#[serde]` attributes — from tag `v1.0.1` (756f3c6), with doc comments
//! dropped. It is what a v1.0.x binary deserializes a c2 record into.
//!
//! The test proves two things:
//!
//! 1. every record the **current** code writes with v1 shapes (a v1 kind, a v1
//!    provenance, `actor: None`) is still readable by that frozen v1 reader; and
//! 2. a record carrying `DependsOn`, `Produces`, `Consumes`, `Provenance::Resolved`
//!    or an envelope `actor` is **rejected** by it — not skipped, not defaulted: the
//!    whole record fails to deserialize, so a v1 binary reading a c2 log containing
//!    one cannot fold that path at all.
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

use catalog_model::{
    Constraint, DepRole, DependencySpec, Digest, EntityRef, ForeignKey, Provenance,
    ReferentialAction, Relation, RelationKind,
};
use catalog_store::{RelationOp, RelationOpKind};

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
