//! **Tags: the reserved `sys.tag.<name>` attributes and the DTOs of the tag
//! operations** (design/unified-catalog.md §2.1, §2.2, §3.2, §3.4; roadmap PR 13).
//!
//! Pure and EHDB-free, like [`crate::publish`]. The semantics (gate, validation,
//! compare-and-swap, crash ordering, self-heal) are documented on the reference
//! implementation, `catalog_store::CatalogStore::{move_tag, remove_tag, tags_of,
//! paths_with_tag, tag_history}`. They live here so a consumer (the PR 19/20 API,
//! the PR 22 server client) can name them without linking EHDB.
//!
//! # The persisted shape (no new variant or field)
//!
//! A tag is the existing c3 `Set` of an [`crate::Attribute`] named
//! `sys.tag.<tag>` whose value is an [`crate::AttributeValue::Ref`] to the **pinned**
//! `(resource_type, path, revision)` it names, `lang: None`, plus the existing
//! reverse-index row; removal is the existing `Unset` plus a reverse tombstone. Every
//! one of those rows carries the envelope `actor` (§2.1), which is what makes it a v2
//! record (and what readers require before they trust it). None of these DTOs is
//! persisted.

use serde::{Deserialize, Serialize};

/// The **reserved attribute namespace** (§2.1): names starting with it are writable
/// only through typed store methods. Generic attribute writes refuse them.
pub const RESERVED_ATTRIBUTE_PREFIX: &str = "sys.";

/// The prefix of a tag attribute: `sys.tag.<tag>` (§2.1, §2.6 PR 8 notes).
pub const TAG_ATTRIBUTE_PREFIX: &str = "sys.tag.";

/// Whether `name` is in the reserved `sys.` namespace (§2.1). Case-sensitive, like
/// every attribute name: `SYS.x` is an ordinary attribute.
pub fn is_reserved_attribute_name(name: &str) -> bool {
    name.starts_with(RESERVED_ATTRIBUTE_PREFIX)
}

/// The attribute name of tag `tag`: `sys.tag.<tag>`. Does not validate `tag`.
pub fn tag_attribute_name(tag: &str) -> String {
    format!("{TAG_ATTRIBUTE_PREFIX}{tag}")
}

/// The tag a `sys.tag.<tag>` attribute name carries, or `None` for any other name.
/// Does not validate the tag (see [`crate::ids::validate_tag_name`]).
pub fn tag_of_attribute_name(name: &str) -> Option<&str> {
    name.strip_prefix(TAG_ATTRIBUTE_PREFIX)
}

/// The outcome of one `move_tag` / `remove_tag` (a compare-and-swap that passed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagChange {
    /// The forward c3 row that now decides the tag: the one this call appended when
    /// `changed`, else the existing one (`None` when the tag has no forward row at
    /// all on this path, i.e. an idempotent removal of a tag that never existed).
    pub op_seq: Option<u64>,
    /// Whether a forward row (`Set` or `Unset`) was appended.
    pub changed: bool,
    /// The revision the tag pointed at before the call (`None`: absent).
    pub previous: Option<u32>,
    /// The revision it points at after the call (`None`: absent).
    pub current: Option<u32>,
    /// Whether a corrective reverse-index row was appended because the reverse row
    /// disagreed with the forward state (a crash between the two rows of an earlier
    /// call). Only ever `true` for that self-heal (design §3.4, PR 13).
    pub reverse_repaired: bool,
}

/// One path carrying a tag, and the revision the tag names there.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaggedPath {
    pub path: String,
    pub revision: u32,
}

/// **Every** path carrying one tag: the full set, never a page (§3.2 read rule:
/// `{count, complete: true, items}`), sorted by path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaggedPaths {
    pub tag: String,
    pub count: usize,
    /// Always `true`: the answer is never truncated.
    pub complete: bool,
    pub items: Vec<TaggedPath>,
}

/// One change of one tag on one path, from the c3 log (`catalog.tag.moved` /
/// `catalog.tag.removed`, §3.2), in `op_seq` order.
///
/// ⚠ **No `at`.** `AttributeOp` has no timestamp and adding one would make the rows
/// unreadable by release N, so the history is ordered by `op_seq` only (an
/// ASSUMPTION recorded in design §3.2 / As built PR 13).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagHistoryEntry {
    pub op_seq: u64,
    /// The revision before this change (`None`: absent).
    pub from: Option<u32>,
    /// The revision after it (`None`: removed).
    pub to: Option<u32>,
    pub actor: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_names_round_trip_through_the_reserved_prefix() {
        assert_eq!(tag_attribute_name("prod"), "sys.tag.prod");
        assert_eq!(tag_of_attribute_name("sys.tag.prod"), Some("prod"));
        assert_eq!(tag_of_attribute_name("sys.semver.1"), None);
        assert_eq!(tag_of_attribute_name("labels.tag"), None);
        assert!(is_reserved_attribute_name("sys.tag.prod"));
        assert!(is_reserved_attribute_name("sys."));
        assert!(!is_reserved_attribute_name("SYS.tag.prod"));
        assert!(!is_reserved_attribute_name("labels.sys"));
        assert!(!is_reserved_attribute_name("sys"));
    }
}
