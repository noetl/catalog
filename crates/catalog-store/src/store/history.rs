//! **The history of one path** (design/unified-catalog.md §3.2 "history = the log
//! itself"; PR 21b, the read behind the v2 `audit` route).
//!
//! [`CatalogStore::path_history`] returns every **forward** op recorded under one
//! path in the three path-keyed logs — c1 (entities), c2 (relations, keyed by the
//! edge's source path) and c3 (attributes) — each in log (`op_seq`) order. It is
//! three **exact indexed reads** (`read_index_after(path, 0)`, the reads
//! [`CatalogStore::revisions`], the graph snapshot and [`CatalogStore::attributes`]
//! already make), never a whole-log scan, and it excludes:
//!
//! * c1 synthetic index rows ([`EntityOpKind::TypeIndex`]: the type listing and the
//!   PR 12 `\u{1}digest/` / `\u{1}semver/` revision indexes). Those live under their
//!   own keys, so the indexed read cannot return them; the filter is a backstop, as
//!   in [`CatalogStore::revisions`];
//! * reverse rows (c2 `ReverseEdge`, c3 `Reverse`), likewise under their own keys.
//!
//! What a caller shows of each op (event names, redaction, what to leave out) is the
//! caller's business: the v2 `audit` route maps these ops to §3.2 event names and
//! never shows content or attribute values.
//!
//! # Cost
//!
//! O(ops recorded under the path) in each of the three logs, under the API mutex.
//! ⚠ The c2 read returns **every** forward row keyed by the path, including the PR 15
//! observed-lineage rows of a playbook (one `produces` / `consumes` row per recorded
//! execution), which are deserialized even though the audit route drops them; a
//! playbook with many recorded executions therefore has a proportionally larger
//! history read. A persisted audit index would remove that cost; it is deferred (it
//! would be a persisted-format change).
//!
//! **Nothing here writes**, and nothing returned is persisted: [`PathHistory`] is a
//! read-side container of the existing op records. Reads whatever the v2 gate says.

use super::{from_ehdb, CatalogStore, Result};
use crate::datasets::{AttributeOp, EntityOp, RelationOp};

/// Every forward op recorded under one path, per log, each sorted by `op_seq`
/// ([`CatalogStore::path_history`]). ⚠ The three logs have **separate** `op_seq`
/// spaces: an op of one log is not ordered against an op of another by its
/// `op_seq`. Not persisted.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PathHistory {
    /// c1: `Registered`, `Archived`, `Restored` and `Lifecycle` ops of the path
    /// (every revision), never a type/digest/semver index row.
    pub entities: Vec<EntityOp>,
    /// c2: the path's forward `Asserted` / `Retracted` rows (the path is the edge's
    /// source), never a reverse row. Includes observed-lineage rows.
    pub relations: Vec<RelationOp>,
    /// c3: the path's forward `Set` / `Unset` rows (`sys.*` rows included), never a
    /// reverse row.
    pub attributes: Vec<AttributeOp>,
}

impl PathHistory {
    /// Whether no op at all is recorded under the path.
    pub fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.relations.is_empty() && self.attributes.is_empty()
    }
}

impl CatalogStore {
    /// **Every forward op recorded under `path`** in c1, c2 and c3 (module docs):
    /// three exact indexed reads, synthetic index rows and reverse rows excluded,
    /// each log's ops in `op_seq` order. `path` is used as the exact index key (no
    /// parsing or normalisation here; the caller validates it). A failed read is an
    /// error, never an empty history.
    pub fn path_history(&self, path: &str) -> Result<PathHistory> {
        let mut entities: Vec<EntityOp> = self
            .entities
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| !o.op.is_type_index())
            .collect();
        let mut relations: Vec<RelationOp> = self
            .relations
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| !o.is_reverse_edge())
            .collect();
        let mut attributes: Vec<AttributeOp> = self
            .attributes
            .read_index_after(path, 0)
            .map_err(from_ehdb)?
            .into_iter()
            .filter(|o| !o.op.is_reverse())
            .collect();
        entities.sort_by_key(|o| o.op_seq);
        relations.sort_by_key(|o| o.op_seq);
        attributes.sort_by_key(|o| o.op_seq);
        Ok(PathHistory {
            entities,
            relations,
            attributes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::datasets::{AttributeOpKind, EntityOpKind, RelationOpKind};
    use crate::store::StoreConfig;
    use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
    use catalog_model::{
        Attribute, AttributeValue, Constraint, DepRole, DependencySpec, EntityRef, Lifecycle,
        Provenance, PublishRequest, Relation, RelationKind,
    };

    const ACTOR: &str = "token:publish";

    /// Every kind of forward op is returned once, in `op_seq` order per log; no
    /// synthetic index row (type, digest, semver) and no reverse row ever is; another
    /// path's ops are not mixed in; an unknown path has an empty history.
    #[test]
    fn the_history_is_the_paths_forward_ops_only() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = StoreConfig::new(dir.path()).with_v2_writes(true);
        let mut s = CatalogStore::open(&cfg).unwrap();
        for (path, body) in [
            ("ns/app", "a: 1\n"),
            ("ns/app", "a: 2\n"),
            ("ns/lib", "b\n"),
        ] {
            let req = PublishRequest::new("playbook", path, body, MEDIA_TYPE_PLAYBOOK, ACTOR);
            s.publish(req.unwrap()).unwrap();
        }
        s.move_tag("ns/app", "prod", 1, None, ACTOR).unwrap();
        s.remove_tag("ns/app", "prod", Some(1), ACTOR).unwrap();
        let label = Attribute::new(0, "labels.team", AttributeValue::Text("core".into()));
        s.set_attribute("ns/app", label).unwrap();
        let spec = DependencySpec {
            constraint: Constraint::Any,
            role: DepRole::ChildPlaybook,
            optional: false,
            templated: false,
            via: "v".into(),
        };
        s.assert_relation(Relation::new(
            EntityRef::pinned("playbook", "ns/app", 1),
            EntityRef::latest("playbook", "ns/lib"),
            RelationKind::DependsOn(spec),
            Provenance::Declared,
        ))
        .unwrap();
        let yank = Lifecycle::yanked("superseded").unwrap();
        s.transition_lifecycle("ns/app", 1, yank, None, ACTOR.into(), 7)
            .unwrap();

        let h = s.path_history("ns/app").unwrap();
        assert!(!h.is_empty());
        let c1: Vec<&str> = h
            .entities
            .iter()
            .map(|o| match &o.op {
                EntityOpKind::Registered(_) => "registered",
                EntityOpKind::Lifecycle { .. } => "lifecycle",
                EntityOpKind::Archived { .. } => "archived",
                EntityOpKind::Restored => "restored",
                EntityOpKind::TypeIndex { .. } => "index",
            })
            .collect();
        assert_eq!(c1, ["registered", "registered", "lifecycle"]);
        assert!(h.entities.iter().all(|o| o.path == "ns/app"));
        assert_eq!(h.relations.len(), 1, "{:?}", h.relations);
        assert!(matches!(h.relations[0].op, RelationOpKind::Asserted(_)));
        let c3: Vec<(&str, bool)> = h
            .attributes
            .iter()
            .map(|o| (o.op.name(), matches!(o.op, AttributeOpKind::Set(_))))
            .collect();
        assert_eq!(
            c3,
            [
                ("sys.tag.prod", true),
                ("sys.tag.prod", false),
                ("labels.team", true),
            ]
        );
        for seqs in [
            h.entities.iter().map(|o| o.op_seq).collect::<Vec<_>>(),
            h.relations.iter().map(|o| o.op_seq).collect(),
            h.attributes.iter().map(|o| o.op_seq).collect(),
        ] {
            assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
        }
        assert_eq!(s.path_history("ns/lib").unwrap().entities.len(), 1);
        assert!(s.path_history("ns/nothing").unwrap().is_empty());
    }
}
