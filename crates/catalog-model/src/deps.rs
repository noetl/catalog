//! Dependency declarations: the payload of [`RelationKind::DependsOn`].
//!
//! [`design/unified-catalog.md`][unified] §2.6. This module holds **only the data
//! types** a `DependsOn` edge carries. The resolver, the cycle check and `Lock` are
//! PR 8; pointers and locators are PR 7.
//!
//! ⚠⚠ **These are persisted** (inside a c2 `Asserted` record) once v2 writes are on.
//! Their serde form is a stored record format: field names, tag spellings and the
//! [`Constraint`] text forms must not change. Every struct refuses unknown fields,
//! so an old reader fails loudly rather than dropping a field it does not know.
//!
//! Wire forms (JSON):
//!
//! ```text
//! DependencySpec  {"constraint":<Constraint>,"role":<DepRole>,"optional":false,"templated":false,"via":"…"}
//! Constraint      "any" | {"revision":3} | {"semver":"^1.4"} | {"tag":"prod"} | {"digest":"sha256:<64 hex>"}
//! DepRole         "child_playbook" | "wasm_plugin" | "mcp_server" | "agent_tool"
//!                 | "bundle" | "dataset" | "credential" | "tool_kind"
//! ```
//!
//! [`RelationKind::DependsOn`]: crate::RelationKind::DependsOn
//! [unified]: https://github.com/noetl/catalog/blob/main/design/unified-catalog.md

use crate::Digest;
use serde::{Deserialize, Serialize};

/// What one resource declares it depends on, as the source said it.
///
/// The edge carrying this is stored **unpinned** (`to_entity.version == None`)
/// with `Provenance::Extracted` or `Declared`; resolution later writes a second,
/// pinned edge with `Provenance::Resolved` (§2.6). This payload is a property *of*
/// the edge, never part of its identity: the edge key stays
/// `(to_path, to_version, "depends_on")`, exactly as for `References`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencySpec {
    /// What the source asked for.
    pub constraint: Constraint,
    /// What kind of thing is depended on.
    pub role: DepRole,
    /// The dependency may be absent without refusing a publish.
    pub optional: bool,
    /// The reference is a template (`{{ ctx.selected_playbook }}`): recorded, never
    /// resolved, and listed in a lock's `unresolvable` set (§2.6).
    pub templated: bool,
    /// Where in the source the reference was found, e.g.
    /// `workflow step "s", tool "t1"` (`catalog_extract::Via::location`).
    pub via: String,
}

/// The version constraint a dependency declares.
///
/// ⚠ `Revision` is a bare `u32`, not [`crate::Revision`]: §2.6 fixes the wire form
/// as `{"revision":3}`, and this payload records what the source said without the
/// validation a resolver applies (`Revision(0)` is representable here and simply
/// never matches). `Tag` is likewise stored as written; tag-name rules are applied
/// at tag creation and by the resolver (PR 8), not by the reader.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Constraint {
    /// No constraint: whatever `Latest` resolves to.
    Any,
    /// An exact revision (`@3`).
    Revision(u32),
    /// A semver range (`@^1.4`), stored as its text form.
    Semver(semver::VersionReq),
    /// A tag name (`@prod`).
    Tag(String),
    /// An exact content digest (`@sha256:…`).
    Digest(Digest),
}

/// What kind of resource a dependency names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepRole {
    ChildPlaybook,
    WasmPlugin,
    McpServer,
    AgentTool,
    Bundle,
    Dataset,
    Credential,
    ToolKind,
}

impl DepRole {
    /// Every role, for exhaustive iteration.
    pub const ALL: [DepRole; 8] = [
        DepRole::ChildPlaybook,
        DepRole::WasmPlugin,
        DepRole::McpServer,
        DepRole::AgentTool,
        DepRole::Bundle,
        DepRole::Dataset,
        DepRole::Credential,
        DepRole::ToolKind,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(constraint: Constraint) -> DependencySpec {
        DependencySpec {
            constraint,
            role: DepRole::ChildPlaybook,
            optional: false,
            templated: false,
            via: "workflow step \"s\", tool \"t1\"".into(),
        }
    }

    /// The wire forms are a stored format; pin them literally.
    #[test]
    fn constraint_wire_forms_are_pinned() {
        let d = Digest::sha256(b"x");
        let cases = [
            (Constraint::Any, r#""any""#.to_string()),
            (Constraint::Revision(3), r#"{"revision":3}"#.to_string()),
            (
                Constraint::Semver("^1.4".parse().unwrap()),
                r#"{"semver":"^1.4"}"#.to_string(),
            ),
            (
                Constraint::Tag("prod".into()),
                r#"{"tag":"prod"}"#.to_string(),
            ),
            (
                Constraint::Digest(d.clone()),
                format!(r#"{{"digest":"{d}"}}"#),
            ),
        ];
        for (c, want) in cases {
            assert_eq!(serde_json::to_string(&c).unwrap(), want);
            let back: Constraint = serde_json::from_str(&want).unwrap();
            assert_eq!(back, c);
        }
    }

    #[test]
    fn every_role_round_trips_with_a_snake_case_tag() {
        let want = [
            "child_playbook",
            "wasm_plugin",
            "mcp_server",
            "agent_tool",
            "bundle",
            "dataset",
            "credential",
            "tool_kind",
        ];
        for (r, w) in DepRole::ALL.iter().zip(want) {
            assert_eq!(serde_json::to_string(r).unwrap(), format!("\"{w}\""));
            let back: DepRole = serde_json::from_str(&format!("\"{w}\"")).unwrap();
            assert_eq!(&back, r);
        }
    }

    #[test]
    fn a_spec_has_a_pinned_wire_form() {
        let s = spec(Constraint::Revision(2));
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"constraint":{"revision":2},"role":"child_playbook","optional":false,"templated":false,"via":"workflow step \"s\", tool \"t1\""}"#
        );
    }

    #[test]
    fn unknown_fields_and_bad_values_are_refused() {
        let ok =
            r#"{"constraint":"any","role":"bundle","optional":true,"templated":false,"via":"v"}"#;
        assert!(serde_json::from_str::<DependencySpec>(ok).is_ok());
        for bad in [
            // unknown field
            r#"{"constraint":"any","role":"bundle","optional":true,"templated":false,"via":"v","x":1}"#,
            // missing field
            r#"{"constraint":"any","role":"bundle","optional":true,"via":"v"}"#,
            // unknown role
            r#"{"constraint":"any","role":"nope","optional":true,"templated":false,"via":"v"}"#,
            // bad digest
            r#"{"constraint":{"digest":"sha256:XYZ"},"role":"bundle","optional":true,"templated":false,"via":"v"}"#,
            // bad semver
            r#"{"constraint":{"semver":"not a range"},"role":"bundle","optional":true,"templated":false,"via":"v"}"#,
            // negative revision
            r#"{"constraint":{"revision":-1},"role":"bundle","optional":true,"templated":false,"via":"v"}"#,
        ] {
            assert!(
                serde_json::from_str::<DependencySpec>(bad).is_err(),
                "must refuse {bad}"
            );
        }
    }
}
