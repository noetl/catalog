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

use crate::lifecycle::Lifecycle;
use crate::{Attribute, Entity, EntityRef, Relation, ResourceType};
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// c1 — entities
// ---------------------------------------------------------------------------

/// What happened to one catalogued entity.
///
/// `Registered` / `Archived` / `Restored` are the event vocabulary the shadow catalog
/// log in `noetl/server` already writes — `catalog.registered` / `.archived` /
/// `.restored`. Inherited deliberately rather than reinvented. `Lifecycle` is the one
/// v2 op (design/unified-catalog.md §2.1, roadmap PR 11).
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
    ///
    /// # The same shape carries the v2 revision indices (PR 12)
    ///
    /// This is the c1 **synthetic index row**: "under the synthetic key `index`, the
    /// answer is `path`" — the type listing is its first use. PR 12's `publish` /
    /// `import` write the `\u{1}digest/<sha256hex>` and `\u{1}semver/<path>\u{1f}<semver>`
    /// rows of design §3.1 in this same shape (no new persisted variant, §2.1),
    /// distinguished by the key prefix, which the backend owns
    /// (`catalog_store::datasets`):
    ///
    /// * a **type** row carries `EntityOp.version == 0` (it is about the path, not a
    ///   version) and `live: false` is its archive tombstone;
    /// * a **digest/semver** row carries the **revision** in `EntityOp.version`, so it
    ///   is keyed `(path, revision)` exactly as §3.1 says; it is always `live: true`,
    ///   is append-only (never tombstoned or rewritten), and always carries the
    ///   envelope `actor` (§2.1), so a v1.0.x binary cannot read it.
    ///
    /// Every row of this shape is indexed by its own `index` key, so none of them
    /// ever reaches a fold keyed by a resource path (`versions`, `latest`,
    /// `revisions`, the PR 9 / PR 10 checks), and the type listing reads only
    /// `\u{1}type/` keys.
    TypeIndex {
        index: String,
        path: String,
        /// `false` is a tombstone, written on archive so an archived resource leaves
        /// the listing. Without it the listing would only grow. (Revision-index rows
        /// are always `true`.)
        live: bool,
    },
    /// **v2: a lifecycle transition of one revision** (`catalog.version.lifecycle_changed`,
    /// §2.1, §3.2). The only definition of this op.
    ///
    /// Wire shape (internally tagged like its siblings):
    /// `{"op":"lifecycle","to":{"state":"yanked","reason":"cve"},"at":1700000000000000,"reason":"cve","actor":"token:admin"}`.
    ///
    /// * `to` deserializes through [`Lifecycle`]'s validated serde, so a yank with an
    ///   empty reason does not read.
    /// * `at` is epoch micros UTC, the op's own timestamp (as `Archived { at }`).
    /// * `reason` is **omitted when `None`** (`skip_serializing_if`) and defaults when
    ///   absent, like every other optional field in these records. It is the
    ///   operator's free-text note for the change; `Yanked { reason }` carries the
    ///   yank's own reason inside `to` as well (the two may differ, §3.2).
    /// * `actor` is **inline and required**: a lifecycle op is v2-only, and §2.1 puts
    ///   its actor in its own payload and leaves the [`EntityOp::actor`] envelope
    ///   absent ("every v2 op carries actor in exactly one place").
    ///
    /// ⚠ Not a [`Self::Registered`] record: it never changes the entity, its type or
    /// its content, so the v1 folds (`versions()`, `latest()`, the PR 9 / PR 10
    /// checks, the type index) skip it. A v1.0.x binary cannot read it at all.
    Lifecycle {
        to: Lifecycle,
        at: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        actor: String,
    },
}

impl EntityOpKind {
    /// Whether this is a type-index row.
    pub fn is_type_index(&self) -> bool {
        matches!(self, Self::TypeIndex { .. })
    }

    /// Whether this is a lifecycle op.
    pub fn is_lifecycle(&self) -> bool {
        matches!(self, Self::Lifecycle { .. })
    }

    /// Whether a v1.0.x reader would reject this payload: a `Lifecycle` op, or a
    /// `Registered` entity carrying `meta`. (The envelope `actor` is checked by
    /// [`EntityOp::is_v2`].)
    pub fn is_v2(&self) -> bool {
        match self {
            Self::Registered(e) => e.is_v2(),
            Self::Lifecycle { .. } => true,
            Self::Archived { .. } | Self::Restored | Self::TypeIndex { .. } => false,
        }
    }
}

/// ⚠ Deserializes through [`EntityOpWire`] (same fields, same
/// `deny_unknown_fields`, so every valid record reads exactly as before), which
/// refuses a `Lifecycle` op that **also** carries an envelope `actor` (§2.1: "every
/// v2 op carries actor in exactly one place").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "EntityOpWire")]
pub struct EntityOp {
    pub op_seq: u64,
    /// Index + partition dimension.
    pub path: String,
    /// ⚠ Load-bearing for the fold: one `path` carries **many versions**, so the
    /// index key does NOT uniquely identify the thing being folded. See
    /// `catalog_store::fold_latest_by`.
    pub version: u32,
    pub op: EntityOpKind,
    /// **v2 audit envelope** (§2.1): who wrote this op, from `X-NoETL-Actor`.
    ///
    /// ⚠⚠ Absent on the wire when `None`, and v1 writes always leave it `None`, so a
    /// v1 record is byte-identical to what v1.0.1 wrote. A record carrying it is
    /// unreadable by a v1.0.x binary, so the store refuses to write `Some` unless
    /// `CATALOG_V2_WRITES=on`. A [`EntityOpKind::Lifecycle`] op carries its actor
    /// inline and leaves this `None`. Mirrors [`RelationOp::actor`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

impl EntityOp {
    /// Whether a v1.0.x reader would **reject** this record: it carries an envelope
    /// `actor`, registers an entity with `meta`, or is a `Lifecycle` op. Mirrors
    /// [`RelationOp::is_v2`]; the store's c1 write gate keys on it.
    pub fn is_v2(&self) -> bool {
        self.actor.is_some() || self.op.is_v2()
    }

    /// `Err` when the actor is in two places: a `Lifecycle` op (actor inline) that
    /// also carries the envelope `actor` (§2.1). Enforced on deserialize and by the
    /// store's c1 append.
    pub fn check_actor_placement(&self) -> Result<(), &'static str> {
        if self.op.is_lifecycle() && self.actor.is_some() {
            return Err(
                "a lifecycle op carries its actor inline; the envelope `actor` must be absent",
            );
        }
        Ok(())
    }
}

/// The wire shape of [`EntityOp`], field for field; validated into it by
/// [`EntityOp::check_actor_placement`].
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntityOpWire {
    op_seq: u64,
    path: String,
    version: u32,
    op: EntityOpKind,
    #[serde(default)]
    actor: Option<String>,
}

impl TryFrom<EntityOpWire> for EntityOp {
    type Error = &'static str;

    fn try_from(w: EntityOpWire) -> Result<Self, Self::Error> {
        let op = EntityOp {
            op_seq: w.op_seq,
            path: w.path,
            version: w.version,
            op: w.op,
            actor: w.actor,
        };
        op.check_actor_placement()?;
        Ok(op)
    }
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
    ///
    /// ⚠ For a [`Self::Reverse`] row this is the row's `index` **verbatim**: the
    /// attribute name is encoded in that key by the backend's storage layout, which
    /// this storage-neutral crate deliberately does not know. A backend recovers the
    /// bare name with its own helper (for EHDB,
    /// `catalog_store::datasets::reverse_row_attribute_name`). Reverse rows are never
    /// folded — readers drop them before [`Self::fold_key`] is used.
    pub fn name(&self) -> &str {
        match self {
            Self::Set(a) => &a.name,
            Self::Unset { name, .. } => name,
            Self::Reverse { index, .. } => index,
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
    /// **v2 audit envelope** (§2.1), as [`EntityOp::actor`] and [`RelationOp::actor`]:
    /// absent on the wire when `None` (every v1 write), refused by the store unless
    /// `CATALOG_V2_WRITES=on` when `Some`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

impl AttributeOp {
    /// Whether a v1.0.x reader would **reject** this record. `AttributeOpKind` gained
    /// no v2 variant, so only the envelope `actor` makes a c3 record v2.
    pub fn is_v2(&self) -> bool {
        self.actor.is_some()
    }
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
    /// **v2 audit envelope** (§2.1): who wrote this op, from `X-NoETL-Actor`.
    ///
    /// ⚠⚠ Absent on the wire when `None` (`skip_serializing_if`), and v1 writes
    /// always leave it `None`, so a v1 record is **byte-identical** to what v1.0.1
    /// wrote (pinned by `catalog-store/tests/v1_wire_compat.rs`). A record that
    /// carries it is unreadable by a v1.0.x binary (`deny_unknown_fields`), so the
    /// store refuses to write `Some` unless `CATALOG_V2_WRITES=on` (§3.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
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

    /// Whether a v1.0.x reader would **reject** this record: it carries an
    /// `actor`, or asserts an edge with a v2 kind or provenance.
    ///
    /// `Retracted` and `ReverseEdge` carry the kind as a plain label string, so they
    /// are v1-readable whatever label they name.
    ///
    /// # The v1 reader rejects a v2 edge
    ///
    /// Why reader-before-writer and `CATALOG_V2_WRITES` are mandatory
    /// (design/unified-catalog.md §3.5, ADR-4): the v1.0.1 serde shapes refuse every
    /// v2 record outright. Below, `V1Op`/`V1Kind` are the v1.0.1 envelope and kind
    /// definitions, trimmed to what this example needs (the full verbatim copy is in
    /// `catalog-store/tests/v1_reader_rejects_v2_records.rs`).
    ///
    /// ```
    /// use catalog_model::ops::{RelationOp, RelationOpKind};
    /// use catalog_model::{EntityRef, Provenance, Relation, RelationKind};
    /// use serde::Deserialize;
    ///
    /// // v1.0.1: `#[serde(deny_unknown_fields)] struct RelationOp { op_seq, from_path, op }`
    /// #[derive(Deserialize)]
    /// #[serde(deny_unknown_fields)]
    /// #[allow(dead_code)]
    /// struct V1Op { op_seq: u64, from_path: String, op: V1OpKind }
    /// #[derive(Deserialize)]
    /// #[serde(tag = "op", rename_all = "snake_case")]
    /// #[allow(dead_code)]
    /// enum V1OpKind { Asserted(V1Rel) }
    /// #[derive(Deserialize)]
    /// #[allow(dead_code)]
    /// struct V1Rel { from_entity: serde_json::Value, to_entity: serde_json::Value, kind: V1Kind, discovered_by: serde_json::Value }
    /// #[derive(Deserialize)]
    /// #[serde(rename_all = "snake_case")]
    /// #[allow(dead_code)]
    /// enum V1Kind { Invokes, DerivesFrom, Supersedes, Requires, Annotates, References(serde_json::Value) }
    ///
    /// let op = |kind, actor: Option<&str>| RelationOp {
    ///     op_seq: 1,
    ///     from_path: "a/b".into(),
    ///     op: RelationOpKind::Asserted(Box::new(Relation::new(
    ///         EntityRef::pinned("playbook", "a/b", 1),
    ///         EntityRef::latest("playbook", "a/c"),
    ///         kind,
    ///         Provenance::Declared,
    ///     ))),
    ///     actor: actor.map(str::to_string),
    /// };
    /// let v1_reads = |o: &RelationOp| {
    ///     serde_json::from_str::<V1Op>(&serde_json::to_string(o).unwrap()).is_ok()
    /// };
    ///
    /// let v1 = op(RelationKind::Invokes, None);
    /// assert!(!v1.is_v2() && v1_reads(&v1));
    ///
    /// for v2 in [op(RelationKind::Produces, None), op(RelationKind::Invokes, Some("token:x"))] {
    ///     assert!(v2.is_v2());
    ///     assert!(!v1_reads(&v2), "a v1.0.x binary cannot read this record");
    /// }
    /// ```
    pub fn is_v2(&self) -> bool {
        self.actor.is_some()
            || match &self.op {
                RelationOpKind::Asserted(r) => r.is_v2(),
                RelationOpKind::Retracted { .. } | RelationOpKind::ReverseEdge { .. } => false,
            }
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
    fn a_reverse_rows_name_is_its_backend_index_verbatim() {
        let op = AttributeOpKind::Reverse {
            index: "some-backend-key".into(),
            path: "a/b".into(),
            live: true,
        };
        assert_eq!(op.name(), "some-backend-key");
        assert_eq!(op.lang(), None);
        assert!(op.is_reverse());
    }

    const LIFECYCLE: &str = r#"{"op_seq":1,"path":"a/b","version":1,"op":{"op":"lifecycle","to":{"state":"published"},"at":1,"actor":"token:admin"}"#;

    #[test]
    fn a_lifecycle_op_with_an_envelope_actor_does_not_deserialize() {
        let ok: EntityOp = serde_json::from_str(&format!("{LIFECYCLE}}}")).expect("valid");
        assert_eq!(ok.actor, None);
        // Valid records round-trip byte-for-byte through the wire struct.
        assert_eq!(
            serde_json::to_string(&ok).unwrap(),
            format!("{LIFECYCLE}}}")
        );
        let err = serde_json::from_str::<EntityOp>(&format!(r#"{LIFECYCLE},"actor":"token:x"}}"#))
            .expect_err("actor in two places");
        assert!(err.to_string().contains("envelope `actor`"), "{err}");
        // deny_unknown_fields is kept.
        assert!(serde_json::from_str::<EntityOp>(&format!(r#"{LIFECYCLE},"x":1}}"#)).is_err());
        // A v1 payload with an envelope actor still reads.
        let archived: EntityOp = serde_json::from_str(
            r#"{"op_seq":1,"path":"a/b","version":1,"op":{"op":"archived","at":1},"actor":"token:x"}"#,
        )
        .expect("v1 op + envelope");
        assert_eq!(archived.actor.as_deref(), Some("token:x"));
    }
}
