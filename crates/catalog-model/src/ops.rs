//! The catalog's op/event vocabulary — what one append to a catalog log says.
//!
//! These types are **storage-neutral**: they describe a registration, an attribute
//! write or an edge, and carry no knowledge of how a backend lays them out. They moved
//! here from `catalog_store::datasets` so that a consumer of the catalog (and a future
//! non-EHDB backend) can name them without linking EHDB. `catalog_store::datasets`
//! re-exports every one of them at its old path.
//!
//! ⚠⚠ **These are persisted.** Their serde representation — derives, `#[serde]`
//! attributes, field names and field order — is the stored record format of the
//! `c1…c4` datasets and must stay byte-for-byte identical. What a backend does with
//! them (dataset names, index keys, key prefixes, partitioning) stays in that backend:
//! for EHDB, `catalog_store::datasets`.

use crate::{Attribute, Entity, EntityRef, Relation, ResourceType};
use serde::{Deserialize, Serialize};

/// The sentinel a **reverse-index** attribute row's `index` begins with, so
/// [`AttributeOpKind::name`] can recover the attribute name from it.
///
/// ⚠ The storage layout itself is owned by `catalog_store::datasets` —
/// `REVERSE_KEY_PREFIX` and `reverse_key()` there are what build the key. This copy
/// exists only because the pure helper needs to undo that prefix, and a unit test in
/// `catalog-store` pins the two as equal so they cannot drift.
pub const REVERSE_INDEX_SENTINEL: &str = "\u{1}attr/";

// ---------------------------------------------------------------------------
// c1 — entities
// ---------------------------------------------------------------------------

/// What happened to one catalogued entity.
///
/// The three variants are the event vocabulary the shadow catalog log in
/// `noetl/server` already writes — `catalog.registered` / `.archived` /
/// `.restored`. Inherited deliberately rather than reinvented.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EntityOpKind {
    Registered(Box<Entity>),
    /// Epoch micros UTC.
    Archived {
        at: i64,
    },
    Restored,
    /// A **type-index** row: "a resource of the type named by `index` lives at
    /// `path`".
    ///
    /// Written alongside every register/archive/restore, so `list --type playbook`
    /// is one indexed read. Before this, listing was impossible: the CLI's `list`
    /// printed "a full path listing needs an index this store does not yet keep".
    ///
    /// ⚠ This is what makes the generalized model's central claim checkable. AC3
    /// says adding a resource type must not add a dataset; "list every resource of
    /// type X" is the query that would otherwise force one.
    ///
    /// ⚠⚠ Many paths share one type key — at the catalog's expected size, ~1,600
    /// under `playbook` alone. Same `.last()` hazard as the c3 reverse index, where
    /// it measured 1 of 49.
    TypeIndex {
        index: String,
        path: String,
        /// `false` is a tombstone, written on archive so an archived resource leaves
        /// the listing. Without it the listing would only grow.
        live: bool,
    },
}

impl EntityOpKind {
    /// Whether this is a type-index row.
    pub fn is_type_index(&self) -> bool {
        matches!(self, Self::TypeIndex { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityOp {
    pub op_seq: u64,
    /// Index + partition dimension.
    pub path: String,
    /// ⚠ Load-bearing for the fold: one `path` carries **many versions**, so the
    /// index key does NOT uniquely identify the thing being folded. See
    /// `catalog_store::fold_latest_by`.
    pub version: u32,
    pub op: EntityOpKind,
}

// ---------------------------------------------------------------------------
// c3 — attributes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AttributeOpKind {
    Set(Box<Attribute>),
    Unset {
        name: String,
        /// Which translation to remove. `None` unsets the language-neutral value.
        ///
        /// ⚠ Required: without it, unsetting `category_name` could only mean "remove
        /// every language", and removing one translation would be impossible.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
    },
    /// A **reverse-index** row: "the attribute named by `index` is live on `path`".
    ///
    /// Written alongside every forward `Set`, so that "every resource carrying
    /// attribute X" is one indexed read instead of a scan over every path. The
    /// motivating query is `uses_credential.<alias>` — rotating a keychain alias
    /// means knowing which resources break, and the forward index (keyed by `path`)
    /// cannot answer it.
    ///
    /// ⚠ `index` is stored rather than computed because EHDB's `Dataset::index_key`
    /// returns a borrowed `&str`; there is nowhere to borrow a freshly-formatted
    /// key from.
    ///
    /// ⚠⚠ MANY paths share one reverse key. That makes this the dataset's worst
    /// case for the `.last()` idiom: a naive reverse read returns **one** resource
    /// out of however many carry the attribute — a *partial* answer that looks like
    /// a successful one. Measured on the real corpus before the fix: **1 of 49**.
    /// See `catalog_store::fold_latest_by`.
    Reverse {
        index: String,
        path: String,
        /// `true` mirrors a `Set`, `false` mirrors an `Unset`. A tombstone is
        /// required: without it, unsetting an attribute would leave the resource
        /// in the reverse answer forever, and the reverse index would only ever
        /// grow.
        live: bool,
    },
}

impl AttributeOpKind {
    /// The attribute name this op concerns — the fold's grouping key.
    pub fn name(&self) -> &str {
        match self {
            Self::Set(a) => &a.name,
            Self::Unset { name, .. } => name,
            // The reverse row's name lives in its key, after the sentinel.
            Self::Reverse { index, .. } => index
                .strip_prefix(REVERSE_INDEX_SENTINEL)
                .unwrap_or(index.as_str()),
        }
    }

    /// The language this op concerns, if any.
    pub fn lang(&self) -> Option<&str> {
        match self {
            Self::Set(a) => a.lang.as_deref(),
            Self::Unset { lang, .. } => lang.as_deref(),
            Self::Reverse { .. } => None,
        }
    }

    /// The fold identity: `(name, lang)`.
    ///
    /// ⚠⚠ **Not just the name.** `category_name` in `en` and `de` are two values of one
    /// attribute; folding on the name alone makes the second silently overwrite the
    /// first. Measured before this was keyed correctly: **1 translation where 3 were
    /// written**.
    pub fn fold_key(&self) -> (String, Option<String>) {
        (self.name().to_string(), self.lang().map(str::to_string))
    }

    /// Whether this is a reverse-index row.
    pub fn is_reverse(&self) -> bool {
        matches!(self, Self::Reverse { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributeOp {
    pub op_seq: u64,
    /// The resource path. Also the index + partition dimension for a **forward**
    /// row; for a reverse row the key is in [`AttributeOpKind::Reverse::index`] and
    /// this field is the *answer* the reverse query returns.
    pub path: String,
    pub op: AttributeOpKind,
}

// ---------------------------------------------------------------------------
// c2 — relations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RelationOpKind {
    Asserted(Box<Relation>),
    Retracted {
        to: Box<EntityRef>,
        kind: String,
    },
    /// A **reverse-edge** row: "something at `from_path` points at the target named
    /// by `index`".
    ///
    /// ⚠ The edge identity here is `(from_path, kind)` — the *source* varies under one
    /// reverse key, where the forward fold varies the target. Folding this per
    /// `edge_key()` would be wrong: every caller of one target shares the same
    /// `(to_path, to_version, kind)`, so they would collapse to one.
    ReverseEdge {
        index: String,
        from_path: String,
        kind: String,
        /// `false` is a retraction tombstone, so a removed edge leaves the caller
        /// list instead of accumulating forever.
        live: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RelationOp {
    pub op_seq: u64,
    /// Index + partition dimension: the edge's **source** path.
    pub from_path: String,
    pub op: RelationOpKind,
}

impl RelationOp {
    /// The edge identity this op concerns — the fold's grouping key.
    ///
    /// `(to_path, to_version, kind)`. The target's pinnedness is part of the
    /// identity: an unpinned edge to `a/b` and a pinned edge to `a/b@3` are
    /// different claims, so retracting one must not retract the other.
    pub fn edge_key(&self) -> (String, Option<u32>, String) {
        match &self.op {
            RelationOpKind::Asserted(r) => (
                r.to_entity.path.clone(),
                r.to_entity.version,
                // ⚠⚠ The kind LABEL, never `format!("{:?}", kind)`. `References`
                // carries a `ForeignKey`, so the Debug rendering would put the
                // payload into the edge identity — and then one foreign key
                // re-asserted with corrected metadata becomes a SECOND edge, while a
                // retraction naming it matches nothing. Measured before this fix:
                // 1 FK -> 2 edges, and an unremovable stale edge.
                r.kind.discriminant().to_string(),
            ),
            RelationOpKind::Retracted { to, kind } => (to.path.clone(), to.version, kind.clone()),
            // A reverse row keyed by its own identity, so it can never collapse a
            // forward entry if the two key spaces ever met.
            RelationOpKind::ReverseEdge {
                from_path, kind, ..
            } => (from_path.clone(), None, kind.clone()),
        }
    }

    /// Whether this is a reverse-edge row.
    pub fn is_reverse_edge(&self) -> bool {
        matches!(self.op, RelationOpKind::ReverseEdge { .. })
    }
}

// ---------------------------------------------------------------------------
// c4 — resource types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeOp {
    pub op_seq: u64,
    /// Index + partition dimension. Lowercase, like the type's own name.
    pub name: String,
    pub declared: ResourceType,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reverse_rows_name_is_recovered_from_its_index() {
        let op = AttributeOpKind::Reverse {
            index: format!("{REVERSE_INDEX_SENTINEL}uses_tool.postgres"),
            path: "a/b".into(),
            live: true,
        };
        assert_eq!(op.name(), "uses_tool.postgres");
        assert_eq!(op.fold_key(), ("uses_tool.postgres".to_string(), None));
        assert!(op.is_reverse());
    }
}
