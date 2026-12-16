//! **Pointer registration, reverse lookup by URI and observed lineage: the
//! non-persisted DTOs and pure helpers** (design/unified-catalog.md §2.7, §3.2
//! `catalog.pointer.registered` / `catalog.lineage.observed`, §3.3; roadmap PR 15).
//!
//! Pure and EHDB-free, like [`crate::tag`] and [`crate::graph`]. The semantics (gate,
//! validation order, crash ordering, replay, self-heal, trust rules) are documented
//! on the reference implementation, `catalog_store::CatalogStore::{register_pointer,
//! pointers_at_uri, record_observed_lineage, produced_by, consumed_by, outputs_of,
//! inputs_of}`. They live here so a consumer (the PR 19/20 API, the PR 22 server
//! client) can name them without linking EHDB.
//!
//! # The persisted shape (no new variant or field)
//!
//! * A pointer revision is the PR 12 publish rows of a `dataset` / `artifact` /
//!   `model` entity whose content is [`crate::DatasetPointer::to_canonical_json`] and
//!   whose `meta.media_type` is [`crate::lifecycle::MEDIA_TYPE_POINTER`].
//! * The URI index is the existing c3 `Set` of an [`crate::Attribute`] named
//!   `sys.at_uri.<uri_hash>` whose value is an [`crate::AttributeValue::Ref`] to the
//!   **pinned** pointer revision, `lang: None`, plus the existing reverse-index row.
//! * An observed lineage edge is the existing c2 `Asserted(Relation { kind:
//!   Produces | Consumes, discovered_by: Observed { execution_id } })` plus its
//!   `ReverseEdge` row.
//!
//! Every one of those rows carries the envelope `actor` (§2.1). None of the types
//! below is persisted.

use serde::{Deserialize, Serialize};

use crate::ids::Digest;
use crate::lifecycle::Lifecycle;

/// The prefix of a URI-index attribute: `sys.at_uri.<uri_hash>` (§2.7).
pub const AT_URI_ATTRIBUTE_PREFIX: &str = "sys.at_uri.";

/// The pointer resource types (§2.7) and the second path segment each one is
/// registered under by `register_pointer` (**ASSUMPTION**, owner sign-off, design
/// §2.7 As built PR 15): `dataset` → `<ns>/datasets/<rest>`, `artifact` →
/// `<ns>/artifacts/<rest>`, `model` → `<ns>/models/<rest>`.
pub const POINTER_RESOURCE_TYPES: [(&str, &str); 3] = [
    ("dataset", "datasets"),
    ("artifact", "artifacts"),
    ("model", "models"),
];

/// Whether `resource_type` is a pointer type (`dataset`, `artifact`, `model`).
/// Exact (the store's canonical lowercase form).
pub fn is_pointer_resource_type(resource_type: &str) -> bool {
    pointer_path_segment(resource_type).is_some()
}

/// The second path segment a pointer of `resource_type` lives under, or `None` for
/// a type that is not a pointer type.
pub fn pointer_path_segment(resource_type: &str) -> Option<&'static str> {
    POINTER_RESOURCE_TYPES
        .iter()
        .find(|(t, _)| *t == resource_type)
        .map(|(_, s)| *s)
}

/// The attribute name of the URI-index row for `uri_hash`: `sys.at_uri.<uri_hash>`.
/// Does not validate the hash.
pub fn at_uri_attribute_name(uri_hash: &str) -> String {
    format!("{AT_URI_ATTRIBUTE_PREFIX}{uri_hash}")
}

/// The hash a `sys.at_uri.<hash>` attribute name carries, when it is a lowercase
/// sha256 hex (64 characters); `None` for any other name.
pub fn uri_hash_of_attribute_name(name: &str) -> Option<&str> {
    name.strip_prefix(AT_URI_ATTRIBUTE_PREFIX).filter(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// What one `register_pointer` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerRegistered {
    pub path: String,
    /// The revision holding the pointer content (newly allocated, or the existing
    /// one on a deduplicated call).
    pub revision: u32,
    /// The content's digest (= its canonical digest = `content_sha256`).
    pub digest: Digest,
    /// `true` when the path already held this content at a live revision and no
    /// c1 row was appended (PR 12 publish dedup).
    pub deduplicated: bool,
    /// `Locator::uri_hash()` of the pointer's locator: the `<hash>` of
    /// `sys.at_uri.<hash>`.
    pub uri_hash: String,
    /// Whether a forward `sys.at_uri.<hash>` row (and its reverse row) was appended.
    pub index_appended: bool,
    /// Whether only a corrective reverse-index row was appended (a crash between the
    /// forward and reverse rows of an earlier call; the replay self-heal).
    pub reverse_repaired: bool,
}

/// One pointer revision registered at a URI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerAtUri {
    pub path: String,
    /// The **highest** revision of `path` registered at the URI.
    pub revision: u32,
    pub resource_type: String,
    /// The legacy soft-delete of that revision. Not filtered: callers decide.
    pub archived: bool,
    /// The revision's folded lifecycle. Not filtered: callers decide.
    pub lifecycle: Lifecycle,
}

/// **Every** pointer path registered at one URI: the full set, never a page (§3.2
/// read rule), sorted by path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointersAtUri {
    /// The canonical (normalized) locator.
    pub uri: String,
    pub uri_hash: String,
    pub count: usize,
    /// Always `true`: the answer is never truncated.
    pub complete: bool,
    pub items: Vec<PointerAtUri>,
}

/// What one `record_observed_lineage` did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageRecorded {
    /// The forward c2 row of the edge: the one this call appended when `changed`,
    /// else the existing one.
    pub op_seq: u64,
    /// Whether a forward row (and its reverse row) was appended.
    pub changed: bool,
    /// Whether only a corrective reverse row was appended (the replay self-heal).
    pub reverse_repaired: bool,
}

/// One observed lineage edge: playbook revision → pointer revision, in one
/// execution.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LineageEdge {
    pub playbook_path: String,
    pub playbook_revision: u32,
    pub pointer_path: String,
    pub pointer_revision: u32,
    /// `produces` or `consumes`.
    pub kind: String,
    pub execution_id: i64,
}

/// **Every** observed lineage edge matching one query (one hop): the full set,
/// never a page (§3.2 read rule), sorted by (playbook path, playbook revision,
/// pointer path, pointer revision, kind, execution id).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineageEdges {
    pub count: usize,
    /// Always `true`: the answer is never truncated.
    pub complete: bool,
    pub items: Vec<LineageEdge>,
}

impl LineageEdges {
    /// Sort, count, mark complete.
    pub fn from_items(mut items: Vec<LineageEdge>) -> Self {
        items.sort();
        items.dedup();
        LineageEdges {
            count: items.len(),
            complete: true,
            items,
        }
    }

    /// The distinct execution ids of the answer, ascending.
    pub fn execution_ids(&self) -> Vec<i64> {
        let mut ids: Vec<i64> = self.items.iter().map(|e| e.execution_id).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pointer_types_map_to_their_path_segment() {
        assert_eq!(pointer_path_segment("dataset"), Some("datasets"));
        assert_eq!(pointer_path_segment("artifact"), Some("artifacts"));
        assert_eq!(pointer_path_segment("model"), Some("models"));
        assert_eq!(pointer_path_segment("Dataset"), None);
        assert_eq!(pointer_path_segment("playbook"), None);
        assert!(is_pointer_resource_type("model"));
        assert!(!is_pointer_resource_type("lock"));
    }

    #[test]
    fn at_uri_names_round_trip_only_for_a_sha256_hex() {
        let h = "a".repeat(64);
        assert_eq!(at_uri_attribute_name(&h), format!("sys.at_uri.{h}"));
        assert_eq!(
            uri_hash_of_attribute_name(&at_uri_attribute_name(&h)),
            Some(h.as_str())
        );
        assert_eq!(uri_hash_of_attribute_name("sys.at_uri.abc"), None);
        assert_eq!(
            uri_hash_of_attribute_name(&format!("sys.at_uri.{}", "A".repeat(64))),
            None
        );
        assert_eq!(uri_hash_of_attribute_name(&format!("sys.tag.{h}")), None);
        assert!(crate::tag::is_reserved_attribute_name(
            &at_uri_attribute_name(&h)
        ));
    }

    #[test]
    fn lineage_edges_are_sorted_deduplicated_and_complete() {
        let e = |p: &str, x: i64| LineageEdge {
            playbook_path: p.into(),
            playbook_revision: 1,
            pointer_path: "ns/datasets/x".into(),
            pointer_revision: 1,
            kind: "produces".into(),
            execution_id: x,
        };
        let edges =
            LineageEdges::from_items(vec![e("b/p", 2), e("a/p", 3), e("b/p", 2), e("a/p", 1)]);
        assert_eq!(edges.count, 3);
        assert!(edges.complete);
        assert_eq!(edges.items[0], e("a/p", 1));
        assert_eq!(edges.execution_ids(), vec![1, 2, 3]);
    }
}
