//! Dependencies: the payload of [`RelationKind::DependsOn`], the pure resolver
//! and the [`Lock`].
//!
//! [`design/unified-catalog.md`][unified] §2.2, §2.6.
//!
//! * This file: [`DependencySpec`], [`Constraint`], [`DepRole`] — what a
//!   `DependsOn` edge carries (PR 6).
//! * [`lock`]: [`Lock`], [`Pinned`], [`LockEntry`], [`UnresolvedDep`],
//!   [`UnresolvedReason`] — the canonical, content-addressed lock document, its
//!   invariants and [`lock_path`] (PR 8).
//! * [`resolve`](mod@resolve): [`resolve()`] / [`Resolver`] over a [`CandidateSource`] — §2.2
//!   selection, the `DependsOn` closure, the cycle check, `Invokes` cycle
//!   reporting, and the diamond/conflict rule (PR 8; the ASSUMPTIONs are in its
//!   docs and in §2.6's PR 8 note).
//!
//! Everything here is pure and in-memory. Nothing records a lock or writes a
//! `Provenance::Resolved` edge: that is the store's job (PR 14).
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
//! The lock's own wire form is in the [`lock`] module docs.
//!
//! [`RelationKind::DependsOn`]: crate::RelationKind::DependsOn
//! [unified]: https://github.com/noetl/catalog/blob/main/design/unified-catalog.md

pub mod lock;
pub mod resolve;

pub use lock::{
    check_lock_size, is_valid_resource_type, lock_path, Lock, LockEntry, Pinned, UnresolvedDep,
    UnresolvedReason, LOCKS_SEGMENT, LOCK_FORMAT, MAX_LOCK_CONTENT_BYTES, MAX_LOCK_ENTRIES,
    MAX_LOCK_UNRESOLVABLE, MAX_RESOURCE_TYPE_BYTES,
};
pub use resolve::{
    resolve, select_constraint, select_version, Candidate, CandidateSet, CandidateSource,
    DeclaredDep, DepTarget, Resolution, ResolveError, ResolveLimits, Resolver, SelectError,
    DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES,
};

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
/// at tag creation and by the resolver ([`resolve()`]), not by the reader.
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

    /// The snake_case wire tag (`"child_playbook"`, …), as serde writes it.
    pub fn as_str(self) -> &'static str {
        match self {
            DepRole::ChildPlaybook => "child_playbook",
            DepRole::WasmPlugin => "wasm_plugin",
            DepRole::McpServer => "mcp_server",
            DepRole::AgentTool => "agent_tool",
            DepRole::Bundle => "bundle",
            DepRole::Dataset => "dataset",
            DepRole::Credential => "credential",
            DepRole::ToolKind => "tool_kind",
        }
    }

    /// The resource types this role may resolve to (lowercase), the
    /// **conservative** mapping the store applies when recording a lock
    /// (design §2.6, PR 14; an owner sign-off item, §3.7):
    ///
    /// | role             | accepted resource types                |
    /// |------------------|----------------------------------------|
    /// | `child_playbook` | `playbook`                             |
    /// | `wasm_plugin`    | `wasm_module`                          |
    /// | `mcp_server`     | `mcp`                                  |
    /// | `agent_tool`     | `tool`, `mcp`, `playbook`, `agent`     |
    /// | `bundle`         | `bundle`                               |
    /// | `dataset`        | `dataset`, `artifact`, `model`         |
    /// | `credential`     | `credential`                           |
    /// | `tool_kind`      | `tool`                                 |
    pub fn accepted_resource_types(self) -> &'static [&'static str] {
        match self {
            DepRole::ChildPlaybook => &["playbook"],
            DepRole::WasmPlugin => &["wasm_module"],
            DepRole::McpServer => &["mcp"],
            DepRole::AgentTool => &["tool", "mcp", "playbook", "agent"],
            DepRole::Bundle => &["bundle"],
            DepRole::Dataset => &["dataset", "artifact", "model"],
            DepRole::Credential => &["credential"],
            DepRole::ToolKind => &["tool"],
        }
    }

    /// Whether a dependency with this role may resolve to a resource of type
    /// `resource_type`, ASCII case-insensitively
    /// ([`Self::accepted_resource_types`]). Pure; nothing else is consulted.
    pub fn accepts_resource_type(self, resource_type: &str) -> bool {
        self.accepted_resource_types()
            .iter()
            .any(|t| t.eq_ignore_ascii_case(resource_type))
    }
}

impl std::fmt::Display for DepRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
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
            assert_eq!(r.as_str(), w);
            assert_eq!(r.to_string(), w);
            let back: DepRole = serde_json::from_str(&format!("\"{w}\"")).unwrap();
            assert_eq!(&back, r);
        }
    }

    /// The role → resource type mapping (PR 14) is pinned literally, both ways.
    #[test]
    fn role_resource_type_mapping_is_pinned() {
        let table: [(DepRole, &[&str]); 8] = [
            (DepRole::ChildPlaybook, &["playbook"]),
            (DepRole::WasmPlugin, &["wasm_module"]),
            (DepRole::McpServer, &["mcp"]),
            (DepRole::AgentTool, &["tool", "mcp", "playbook", "agent"]),
            (DepRole::Bundle, &["bundle"]),
            (DepRole::Dataset, &["dataset", "artifact", "model"]),
            (DepRole::Credential, &["credential"]),
            (DepRole::ToolKind, &["tool"]),
        ];
        let universe = [
            "playbook",
            "wasm_module",
            "mcp",
            "tool",
            "agent",
            "bundle",
            "dataset",
            "artifact",
            "model",
            "credential",
            "lock",
            "publisher_key",
            "trust_policy",
            "",
            "play book",
        ];
        for (role, accepted) in table {
            assert_eq!(role.accepted_resource_types(), accepted, "{role}");
            for t in universe {
                assert_eq!(
                    role.accepts_resource_type(t),
                    accepted.contains(&t),
                    "{role} vs {t:?}"
                );
            }
        }
    }

    #[test]
    fn role_resource_type_check_ignores_ascii_case_only() {
        assert!(DepRole::ChildPlaybook.accepts_resource_type("PlayBook"));
        assert!(DepRole::WasmPlugin.accepts_resource_type("WASM_MODULE"));
        assert!(DepRole::AgentTool.accepts_resource_type("Agent"));
        assert!(!DepRole::ChildPlaybook.accepts_resource_type("dataset"));
        assert!(!DepRole::ChildPlaybook.accepts_resource_type(" playbook"));
        // Not Unicode case folding: the Kelvin sign is not `k`.
        assert!(!DepRole::ChildPlaybook.accepts_resource_type("PLAYBOO\u{212A}"));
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
