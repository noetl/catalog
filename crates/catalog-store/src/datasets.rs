//! The four EHDB datasets the catalog appends to.
//!
//! # Why a `c…` namespace and not a `D…` number
//!
//! `ehdb-l0` owns the `d1…d10` space and **all ten slots are taken** — `d7_catalog`
//! already exists there, keyed by `path`, mirroring today's flat `noetl.catalog`
//! row. `dataset.rs` in that crate states adding a dataset is "a deliberate
//! compiled-in change here, never a runtime operation", which governs *its* datasets.
//!
//! `Dataset` is a public trait and `L0Engine<D>` is generic over it, so a downstream
//! crate implements it without touching `ehdb-l0`. Taking `D11` would make this
//! repo's release cadence a constraint on ehdb's, and would falsify ehdb's own
//! `lib.rs` header, which enumerates the fixed set as D1–D10. So: `c1…c4`.
//!
//! # Why four logs and not one
//!
//! The partition key differs. Entity and attribute reads are by `path`; relation
//! reads are by edge endpoint. One log keyed by `path` would make "what references
//! X" a full scan.
//!
//! # What lives here, and what does not
//!
//! The **record types** (`EntityOp`, `AttributeOp`, `RelationOp`, `TypeOp` and their
//! kinds) are storage-neutral and live in `catalog_model::ops`; they are re-exported
//! here so existing imports keep compiling. What stays is the EHDB-specific half: the
//! `Dataset` impls, the dataset names, and the synthetic key layout (prefixes and the
//! functions that build keys from them).

use ehdb_l0::{shard_for_execution, Dataset};

pub use catalog_model::ops::{
    AttributeOp, AttributeOpKind, EntityOp, EntityOpKind, RelationOp, RelationOpKind, TypeOp,
};

pub const DATASET_C1_ENTITY: &str = "c1_catalog_entity";
pub const DATASET_C2_RELATION: &str = "c2_catalog_relation";
pub const DATASET_C3_ATTRIBUTE: &str = "c3_catalog_attribute";
pub const DATASET_C4_TYPE: &str = "c4_catalog_type";

// ---------------------------------------------------------------------------
// c1 — entities
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct EntityDataset;

impl Dataset for EntityDataset {
    type Record = EntityOp;
    const NAME: &'static str = DATASET_C1_ENTITY;

    fn sort_key(r: &EntityOp) -> u64 {
        r.op_seq
    }

    /// Derived from [`Self::index_key`], never from `r.path` — see the same note on
    /// [`AttributeDataset::partition`]. A row partitioned by one value and indexed by
    /// another sends the reader to the wrong shard, which returns **nothing** rather
    /// than erroring.
    fn partition(r: &EntityOp, shard_count: u32) -> u32 {
        shard_for_execution(Self::index_key(r), shard_count)
    }

    fn index_key(r: &EntityOp) -> &str {
        match &r.op {
            EntityOpKind::TypeIndex { index, .. } => index.as_str(),
            _ => &r.path,
        }
    }

    fn read_partition(path: &str, shard_count: u32) -> u32 {
        shard_for_execution(path, shard_count)
    }

    /// ⚠ The ENGINE assigns the ordering key, not this crate.
    ///
    /// `ehdb-l0`'s `Dataset` contract requires records appended in **ascending
    /// `sort_key` order within a partition** — the sparse index, MinMax pruning and
    /// merge all rely on it. A hand-rolled counter cannot satisfy that across a
    /// process restart: it would begin again from its initial value and append
    /// *below* the existing maximum, which the engine accepts without erroring.
    ///
    /// The engine's `global_sequence` is recovered from the manifest on `open`
    /// (`manifest.max_sequence()`), so it is monotonic across reopens by
    /// construction. That is why every write here goes through
    /// `append_writer_assigned` rather than `append_record`.
    fn assign_sort_key(mut record: EntityOp, writer_seq: u64) -> EntityOp {
        record.op_seq = writer_seq;
        record
    }
}

// ---------------------------------------------------------------------------
// c3 — attributes
// ---------------------------------------------------------------------------

/// The prefix that marks a `c3` row as a **reverse-index** row rather than a
/// forward one.
///
/// `\u{1}` (SOH) is used deliberately: a reverse key must be impossible to collide
/// with a real `metadata.path`, because `read_index_after` matches the index key by
/// **exact string equality** (`ehdb-l0` `engine.rs:1489`). A path reading
/// `attr/uses_tool.postgres` would otherwise silently answer a reverse query. A
/// control character cannot appear in a YAML `metadata.path`, and
/// [`AttributeDataset::index_key`] asserts a forward path never starts with it, so
/// the two key spaces are disjoint by construction rather than by convention.
pub const REVERSE_KEY_PREFIX: &str = "\u{1}attr/";

/// The prefix marking a `c1` row as a **type-index** row rather than a forward one.
///
/// Same device as [`REVERSE_KEY_PREFIX`], a separate key space in the same dataset,
/// and for the same reason: `list every resource of type X` cannot be answered from
/// an index keyed by `path`. A distinct sentinel (`type/` vs `attr/`) keeps the two
/// reverse spaces apart even though they live in different datasets — one grep for
/// `\u{1}` finds every synthetic key in the crate.
pub const TYPE_KEY_PREFIX: &str = "\u{1}type/";

/// The prefix marking a `c2` row as a **reverse-edge** row rather than a forward one.
///
/// Third application of the same device. The forward index answers "what does X
/// call"; this answers **"what calls X"**, which is the direction that matters when
/// changing or retiring a resource. Measured on the real corpus:
/// `automation/agents/mcp/firestore` has **2 callers** and neither was reachable
/// without scanning every path in the catalog.
pub const EDGE_TO_KEY_PREFIX: &str = "\u{1}to/";

/// The **type registry** key — one well-known key under which every declared type name
/// is indexed, inside the existing `c4` type dataset.
///
/// ⚠ Why this is needed at all: every read in this store is an EXACT-key lookup
/// (`read_index_after` compares the index key with string equality), and the engine
/// surfaces no full-scan primitive. So a type could be declared, stored, fetched BY
/// NAME and have objects registered against it, while `GET /api/catalog/types` could
/// never mention it — that endpoint looped over noetl's six known names and reported
/// which were present, so a custom type was invisible by construction. That directly
/// contradicted the catalog's central claim that a resource type is data.
///
/// Same shape as the three reverse indexes above: a sentinel key inside an existing
/// dataset, so there is still no fifth `Dataset` impl (AC3).
pub const TYPE_REGISTRY_KEY: &str = "\u{1}alltypes";

/// The reverse-edge key for a target path.
pub fn edge_to_key(to_path: &str) -> String {
    format!("{EDGE_TO_KEY_PREFIX}{to_path}")
}

/// The type-index key for a resource-type name. Lowercased, because
/// `resource_type()` folds on the lowercased name and noetl/server#429 was a real
/// prod bug caused by two spellings of one kind.
pub fn type_key(resource_type: &str) -> String {
    format!("{TYPE_KEY_PREFIX}{}", resource_type.to_lowercase())
}

/// The reverse index key for an attribute name.
pub fn reverse_key(attribute_name: &str) -> String {
    format!("{REVERSE_KEY_PREFIX}{attribute_name}")
}

/// The attribute name a **reverse-index** row concerns, recovered from its key.
///
/// `None` for a forward (`Set`/`Unset`) row — use [`AttributeOpKind::name`] there.
/// This lives here rather than on the moved op type because undoing
/// [`REVERSE_KEY_PREFIX`] is knowledge of this crate's key layout.
pub fn reverse_row_attribute_name(op: &AttributeOpKind) -> Option<&str> {
    match op {
        AttributeOpKind::Reverse { index, .. } => Some(
            index
                .strip_prefix(REVERSE_KEY_PREFIX)
                .unwrap_or(index.as_str()),
        ),
        _ => None,
    }
}

/// A forward entity row's path must not intrude on either synthetic key space.
///
/// Checks BOTH sentinels, not just this dataset's: a single `\u{1}` prefix test
/// would be laxer, and naming both makes the error say which space was hit.
///
/// A free function rather than a method on [`EntityOp`] since the op types moved to
/// `catalog_model::ops`: the guard is about this crate's key layout, so it stays
/// with the prefixes it checks.
pub fn assert_forward_path_is_not_a_synthetic_key(path: &str) -> Result<(), String> {
    for (prefix, what) in [
        (TYPE_KEY_PREFIX, "type-index"),
        (REVERSE_KEY_PREFIX, "reverse-index"),
    ] {
        if path.starts_with(prefix) {
            return Err(format!(
                "resource path {path:?} begins with the {what} sentinel; it would \
                 collide with a synthetic key space and silently answer index queries"
            ));
        }
    }
    Ok(())
}

/// A forward attribute row's path must not intrude on the reverse key space.
///
/// Returns an error rather than panicking, because the path comes from a
/// document's `metadata.path` — untrusted input, not a programming mistake.
pub fn assert_forward_path_is_not_a_reverse_key(path: &str) -> Result<(), String> {
    if path.starts_with(REVERSE_KEY_PREFIX) {
        return Err(format!(
            "resource path {path:?} begins with the reverse-index sentinel; it \
             would collide with the reverse key space and silently answer \
             reverse queries"
        ));
    }
    Ok(())
}

/// **The `c2` reverse-key guard** (design/unified-catalog.md §3.1, roadmap PR 9): a
/// forward relation write's endpoints must not intrude on the reverse-edge key space.
///
/// * `from_path` is the forward row's index key. One beginning with
///   [`EDGE_TO_KEY_PREFIX`] would land *inside* the reverse key space, under the very
///   key `relations_to(<rest>)` reads.
/// * `to_path` is checked too, deliberately. The reverse row is keyed
///   `\u{1}to/<to_path>`, so a `to_path` that already begins with the sentinel would
///   create a nested `\u{1}to/\u{1}to/…` key. That does not collide today, but a
///   synthetic key is never a real resource path, so an edge naming one as its target
///   is a malformed record, and refusing it keeps the key space closed rather than
///   merely non-colliding.
///
/// Returns an error (mapped to `invalid identifier:`, HTTP 400) rather than panicking:
/// the paths come from callers and documents, untrusted input.
pub fn assert_relation_endpoints_are_not_reverse_keys(
    from_path: &str,
    to_path: &str,
) -> Result<(), String> {
    for (path, which) in [(from_path, "from_path"), (to_path, "to_path")] {
        if path.starts_with(EDGE_TO_KEY_PREFIX) {
            return Err(format!(
                "relation {which} {path:?} begins with the reverse-edge sentinel; it \
                 would collide with the c2 reverse key space and silently answer \
                 relations-to queries"
            ));
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub struct AttributeDataset;

impl Dataset for AttributeDataset {
    type Record = AttributeOp;
    const NAME: &'static str = DATASET_C3_ATTRIBUTE;

    fn sort_key(r: &AttributeOp) -> u64 {
        r.op_seq
    }

    /// ⚠ Derived from [`Self::index_key`] rather than from `r.path`, so the
    /// partition and the index key cannot disagree.
    ///
    /// They are two halves of one contract: a reader calls
    /// `read_partition(index_value)` to pick the shard and then matches
    /// `index_key(rec) == index_value` inside it. If a reverse row were partitioned
    /// by its `path` but indexed by its reverse key, the reader would look in the
    /// wrong shard and find **nothing** — a clean empty answer, with no error.
    /// Writing both from one expression removes that possibility.
    fn partition(r: &AttributeOp, shard_count: u32) -> u32 {
        shard_for_execution(Self::index_key(r), shard_count)
    }

    /// The forward key is the resource `path`; a reverse row carries its own key.
    ///
    /// ⚠ A forward path starting with [`REVERSE_KEY_PREFIX`] would land in the
    /// reverse key space and answer reverse queries. It cannot happen — the prefix
    /// is a control character — but "cannot happen" is how silent corruption gets
    /// in, so [`assert_forward_path_is_not_a_reverse_key`] is called on
    /// every forward write.
    fn index_key(r: &AttributeOp) -> &str {
        match &r.op {
            AttributeOpKind::Reverse { index, .. } => index.as_str(),
            _ => &r.path,
        }
    }

    fn read_partition(path: &str, shard_count: u32) -> u32 {
        shard_for_execution(path, shard_count)
    }

    /// ⚠ The ENGINE assigns the ordering key, not this crate.
    ///
    /// `ehdb-l0`'s `Dataset` contract requires records appended in **ascending
    /// `sort_key` order within a partition** — the sparse index, MinMax pruning and
    /// merge all rely on it. A hand-rolled counter cannot satisfy that across a
    /// process restart: it would begin again from its initial value and append
    /// *below* the existing maximum, which the engine accepts without erroring.
    ///
    /// The engine's `global_sequence` is recovered from the manifest on `open`
    /// (`manifest.max_sequence()`), so it is monotonic across reopens by
    /// construction. That is why every write here goes through
    /// `append_writer_assigned` rather than `append_record`.
    fn assign_sort_key(mut record: AttributeOp, writer_seq: u64) -> AttributeOp {
        record.op_seq = writer_seq;
        record
    }
}

// ---------------------------------------------------------------------------
// c2 — relations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct RelationDataset;

impl Dataset for RelationDataset {
    type Record = RelationOp;
    const NAME: &'static str = DATASET_C2_RELATION;

    fn sort_key(r: &RelationOp) -> u64 {
        r.op_seq
    }
    /// Derived from [`Self::index_key`] — see the note on [`AttributeDataset::partition`].
    fn partition(r: &RelationOp, shard_count: u32) -> u32 {
        shard_for_execution(Self::index_key(r), shard_count)
    }

    fn index_key(r: &RelationOp) -> &str {
        match &r.op {
            RelationOpKind::ReverseEdge { index, .. } => index.as_str(),
            _ => &r.from_path,
        }
    }
    fn read_partition(from_path: &str, shard_count: u32) -> u32 {
        shard_for_execution(from_path, shard_count)
    }

    /// ⚠ The ENGINE assigns the ordering key, not this crate.
    ///
    /// `ehdb-l0`'s `Dataset` contract requires records appended in **ascending
    /// `sort_key` order within a partition** — the sparse index, MinMax pruning and
    /// merge all rely on it. A hand-rolled counter cannot satisfy that across a
    /// process restart: it would begin again from its initial value and append
    /// *below* the existing maximum, which the engine accepts without erroring.
    ///
    /// The engine's `global_sequence` is recovered from the manifest on `open`
    /// (`manifest.max_sequence()`), so it is monotonic across reopens by
    /// construction. That is why every write here goes through
    /// `append_writer_assigned` rather than `append_record`.
    fn assign_sort_key(mut record: RelationOp, writer_seq: u64) -> RelationOp {
        record.op_seq = writer_seq;
        record
    }
}

// ---------------------------------------------------------------------------
// c4 — resource types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct TypeDataset;

impl Dataset for TypeDataset {
    type Record = TypeOp;
    const NAME: &'static str = DATASET_C4_TYPE;

    fn sort_key(r: &TypeOp) -> u64 {
        r.op_seq
    }
    fn partition(r: &TypeOp, shard_count: u32) -> u32 {
        shard_for_execution(&r.name, shard_count)
    }
    fn index_key(r: &TypeOp) -> &str {
        &r.name
    }
    fn read_partition(name: &str, shard_count: u32) -> u32 {
        shard_for_execution(name, shard_count)
    }

    /// ⚠ The ENGINE assigns the ordering key, not this crate.
    ///
    /// `ehdb-l0`'s `Dataset` contract requires records appended in **ascending
    /// `sort_key` order within a partition** — the sparse index, MinMax pruning and
    /// merge all rely on it. A hand-rolled counter cannot satisfy that across a
    /// process restart: it would begin again from its initial value and append
    /// *below* the existing maximum, which the engine accepts without erroring.
    ///
    /// The engine's `global_sequence` is recovered from the manifest on `open`
    /// (`manifest.max_sequence()`), so it is monotonic across reopens by
    /// construction. That is why every write here goes through
    /// `append_writer_assigned` rather than `append_record`.
    fn assign_sort_key(mut record: TypeOp, writer_seq: u64) -> TypeOp {
        record.op_seq = writer_seq;
        record
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_dataset_names_are_distinct_and_outside_ehdbs_d_space() {
        let names = [
            EntityDataset::NAME,
            RelationDataset::NAME,
            AttributeDataset::NAME,
            TypeDataset::NAME,
        ];
        let unique: std::collections::BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(unique.len(), 4, "dataset names must be distinct: {names:?}");
        for n in names {
            assert!(
                n.starts_with('c'),
                "{n} must live in the catalog's own `c…` namespace"
            );
            assert!(
                !n.starts_with('d'),
                "{n} would collide with ehdb-l0's D-number space, which is fully \
                 allocated (d1…d10, and d7_catalog already exists)"
            );
        }
    }

    /// A reverse row's attribute name is recovered by undoing this crate's key prefix,
    /// and only here: the storage-neutral op type carries no copy of the layout.
    #[test]
    fn a_reverse_rows_attribute_name_is_recovered_from_its_key() {
        let row = AttributeOpKind::Reverse {
            index: reverse_key("uses_credential.adiona_actor"),
            path: "a/b".into(),
            live: true,
        };
        assert_eq!(
            reverse_row_attribute_name(&row),
            Some("uses_credential.adiona_actor")
        );
        let forward = AttributeOpKind::Unset {
            name: "x".into(),
            lang: None,
        };
        assert_eq!(reverse_row_attribute_name(&forward), None);
    }

    #[test]
    fn an_edge_key_distinguishes_a_pinned_target_from_an_unpinned_one() {
        use catalog_model::{EntityRef, Provenance, Relation, RelationKind};
        let from = EntityRef::pinned("playbook", "parent", 1);
        let unpinned = RelationOp {
            op_seq: 1,
            from_path: "parent".into(),
            op: RelationOpKind::Asserted(Box::new(Relation::new(
                from.clone(),
                EntityRef::latest("playbook", "child"),
                RelationKind::Invokes,
                Provenance::Declared,
            ))),
            actor: None,
        };
        let pinned = RelationOp {
            op_seq: 2,
            from_path: "parent".into(),
            op: RelationOpKind::Asserted(Box::new(Relation::new(
                from,
                EntityRef::pinned("playbook", "child", 3),
                RelationKind::Invokes,
                Provenance::Declared,
            ))),
            actor: None,
        };
        assert_ne!(
            unpinned.edge_key(),
            pinned.edge_key(),
            "an unpinned edge and a pinned one are different claims; sharing a key \
             would let retracting one silently retract the other"
        );
    }
}
