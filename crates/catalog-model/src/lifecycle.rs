//! Version lifecycle and version metadata (design/unified-catalog.md §2.3).
//!
//! Pure types. Their persisted homes arrived in roadmap PR 11 (the reader release):
//! `Entity.meta: Option<VersionMeta>` and the c1 op
//! `EntityOpKind::Lifecycle { to, at, reason, actor }`, folded at read time by
//! [`crate::revision::RevisionView`] (no lifecycle op ⇒ `Published`). The store
//! writes neither unless `CATALOG_V2_WRITES=on`. The typed facades still carry a
//! [`VersionMeta`] and a [`Lifecycle`] *next to* the entity in
//! [`crate::typed::Parts`]; PR 12's store `publish()` / `import()` is what writes a
//! [`VersionMeta`] into `Entity.meta` (a facade's `Parts::meta` is the caller's
//! input to it). Every published revision starts `Published`: recording an initial
//! `Draft` is deferred (see `catalog_store::CatalogStore::publish`).
//!
//! # Lifecycle
//!
//! ```text
//!   Draft ──▶ Published ──▶ Deprecated ──▶ Yanked
//!                 ▲  │            │           ▲
//!                 │  └────────────┼───────────┘   (Published → Yanked)
//!                 └───────────────┘               (Deprecated → Published)
//! ```
//!
//! Exactly five edges are allowed: `Draft → Published`, `Published → Deprecated`,
//! `Deprecated → Yanked`, `Published → Yanked` and `Deprecated → Published`.
//! [`Lifecycle::Yanked`] is **terminal**: no transition leaves it, and a yanked
//! version that must come back is republished as a new revision.
//!
//! **Self-transitions are refused**, including `Deprecated → Deprecated` with a
//! different replacement and `Yanked → Yanked` with a different reason. A lifecycle
//! op (PR 11) records a *state change*; rewriting the payload of the current state
//! in place would make the op log claim a transition that did not happen and would
//! let a yank reason be silently rewritten. To change a deprecation's replacement,
//! go `Deprecated → Published → Deprecated`, which the log then shows honestly.
//!
//! **`Archived` is not a lifecycle state.** It stays the legacy v1 soft-delete
//! (`Entity.archived_at`), is shown in v2 views as a distinct `archived` flag next
//! to the lifecycle, and — unlike `Yanked` — makes a revision unresolvable by every
//! selector (§2.2, §2.3).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ids::{CatalogRef, Digest};
use crate::typed::PublisherId;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a lifecycle value, a transition or a [`VersionMeta`] was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LifecycleError {
    /// The edge is not one of the five allowed ones (module docs).
    #[error("illegal lifecycle transition {from} -> {to}{hint}")]
    IllegalTransition {
        from: &'static str,
        to: &'static str,
        hint: &'static str,
    },
    /// `Yanked { reason }` with an empty or whitespace-only reason.
    #[error("a yank needs a non-empty reason")]
    EmptyYankReason,
    /// A [`VersionMeta`] field is invalid.
    #[error("invalid version meta field '{field}': {reason}")]
    InvalidMeta { field: &'static str, reason: String },
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// The lifecycle state of one revision (§2.3). See the module docs for the
/// transition graph and why `Archived` is not a state.
///
/// Serialized internally tagged by `state` with a lowercase spelling, which is the
/// stable wire form PR 11 persists (as `EntityOpKind::Lifecycle::to`):
/// `{"state":"draft"}`, `{"state":"published"}`,
/// `{"state":"deprecated","replacement":{"path":"a/b","selector":"2"}}`
/// (replacement omitted when `None`; a [`CatalogRef`] is an object, see
/// `CatalogRefWire`), `{"state":"yanked","reason":"…"}`. A yank with an empty
/// reason does not deserialize. Unknown fields are refused for `deprecated` and
/// `yanked` only: serde lets extra keys through on the unit states (`draft`,
/// `published`). The typed facades close that gap by requiring the content to
/// re-encode byte for byte (`require_canonical`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LifecycleWire", into = "LifecycleWire")]
pub enum Lifecycle {
    /// Written but not yet offered: `Latest` and `Range` never select it.
    Draft,
    /// The normal, selectable state.
    Published,
    /// Still selectable by `Range`; points at a successor when one exists.
    Deprecated { replacement: Option<CatalogRef> },
    /// Terminal. Never selected by `Latest`/`Range`; still resolvable by an exact
    /// `Revision` or `Digest`, so existing pins and locks keep working.
    Yanked { reason: String },
}

/// The five allowed `(from, to)` state names. The single source of truth for
/// [`Lifecycle::can_transition_to`] and its tests.
pub const ALLOWED_TRANSITIONS: [(&str, &str); 5] = [
    ("draft", "published"),
    ("published", "deprecated"),
    ("published", "yanked"),
    ("deprecated", "yanked"),
    ("deprecated", "published"),
];

/// Every state name, in the order of the variants.
pub const LIFECYCLE_STATES: [&str; 4] = ["draft", "published", "deprecated", "yanked"];

impl Lifecycle {
    /// A checked `Yanked`: the reason must not be blank.
    pub fn yanked(reason: impl Into<String>) -> Result<Self, LifecycleError> {
        let l = Lifecycle::Yanked {
            reason: reason.into(),
        };
        l.validate()?;
        Ok(l)
    }

    /// The lowercase state name, the same spelling as the serde `state` tag.
    pub fn state(&self) -> &'static str {
        match self {
            Lifecycle::Draft => "draft",
            Lifecycle::Published => "published",
            Lifecycle::Deprecated { .. } => "deprecated",
            Lifecycle::Yanked { .. } => "yanked",
        }
    }

    /// Whether no transition leaves this state (only `Yanked`).
    pub fn is_terminal(&self) -> bool {
        matches!(self, Lifecycle::Yanked { .. })
    }

    /// The value's own invariants: a yank reason is not blank.
    pub fn validate(&self) -> Result<(), LifecycleError> {
        match self {
            Lifecycle::Yanked { reason } if reason.trim().is_empty() => {
                Err(LifecycleError::EmptyYankReason)
            }
            _ => Ok(()),
        }
    }

    /// Whether `self → to` is one of the five allowed edges **and** `to` is a
    /// valid value. Pure; the store's `transition_lifecycle` (PR 11) applies the
    /// same rule (via [`Lifecycle::transition`]) before writing a lifecycle op.
    pub fn can_transition_to(&self, to: &Lifecycle) -> bool {
        to.validate().is_ok() && edge_allowed(self.state(), to.state())
    }

    /// `to` if `self → to` is allowed, otherwise a descriptive error.
    pub fn transition(self, to: Lifecycle) -> Result<Lifecycle, LifecycleError> {
        to.validate()?;
        if edge_allowed(self.state(), to.state()) {
            return Ok(to);
        }
        let hint = if self.is_terminal() {
            " (yanked is terminal; republish as a new revision)"
        } else if self.state() == to.state() {
            " (self-transitions are not lifecycle changes)"
        } else {
            ""
        };
        Err(LifecycleError::IllegalTransition {
            from: self.state(),
            to: to.state(),
            hint,
        })
    }
}

fn edge_allowed(from: &str, to: &str) -> bool {
    ALLOWED_TRANSITIONS.contains(&(from, to))
}

impl fmt::Display for Lifecycle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.state())
    }
}

/// Serde shape of [`Lifecycle`], validated on the way in.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase", deny_unknown_fields)]
enum LifecycleWire {
    Draft,
    Published,
    Deprecated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replacement: Option<CatalogRef>,
    },
    Yanked {
        reason: String,
    },
}

impl TryFrom<LifecycleWire> for Lifecycle {
    type Error = LifecycleError;
    fn try_from(w: LifecycleWire) -> Result<Self, Self::Error> {
        let l = match w {
            LifecycleWire::Draft => Lifecycle::Draft,
            LifecycleWire::Published => Lifecycle::Published,
            LifecycleWire::Deprecated { replacement } => Lifecycle::Deprecated { replacement },
            LifecycleWire::Yanked { reason } => Lifecycle::Yanked { reason },
        };
        l.validate()?;
        Ok(l)
    }
}

impl From<Lifecycle> for LifecycleWire {
    fn from(l: Lifecycle) -> Self {
        match l {
            Lifecycle::Draft => LifecycleWire::Draft,
            Lifecycle::Published => LifecycleWire::Published,
            Lifecycle::Deprecated { replacement } => LifecycleWire::Deprecated { replacement },
            Lifecycle::Yanked { reason } => LifecycleWire::Yanked { reason },
        }
    }
}

// ---------------------------------------------------------------------------
// Media types
// ---------------------------------------------------------------------------

/// A playbook version: the YAML body.
pub const MEDIA_TYPE_PLAYBOOK: &str = "application/vnd.noetl.playbook+yaml";
/// A `noetl-bundle/1` bundle.
pub const MEDIA_TYPE_BUNDLE: &str = "application/vnd.noetl.bundle";
/// A WASM module (the bytes live in the server's `noetl.plugin_module`).
pub const MEDIA_TYPE_WASM: &str = "application/vnd.noetl.wasm";
/// A canonical-JSON lock (PR 8).
pub const MEDIA_TYPE_LOCK: &str = "application/vnd.noetl.lock+json";
/// A canonical-JSON dataset/object pointer (PR 7).
pub const MEDIA_TYPE_POINTER: &str = "application/vnd.noetl.pointer+json";
/// A canonical-JSON tool definition. Not listed in §2.3; added by PR 5 because
/// [`crate::typed::ToolDef`] content is canonical JSON.
pub const MEDIA_TYPE_TOOL: &str = "application/vnd.noetl.tool+json";

/// The documented `application/vnd.noetl.*` media types.
pub const NOETL_MEDIA_TYPES: [&str; 6] = [
    MEDIA_TYPE_PLAYBOOK,
    MEDIA_TYPE_BUNDLE,
    MEDIA_TYPE_WASM,
    MEDIA_TYPE_LOCK,
    MEDIA_TYPE_POINTER,
    MEDIA_TYPE_TOOL,
];

/// Whether `s` is a syntactically valid media type as [`VersionMeta`] accepts it:
/// lowercase `type/subtype`, each an RFC 6838 restricted name
/// (`[a-z0-9][a-z0-9!#$&^_.+-]{0,126}`), **without parameters**.
///
/// Lowercase only and no parameters because the media type is part of a
/// version's identity: `Application/JSON` and `application/json; charset=utf-8`
/// would be second spellings of one value.
pub fn is_valid_media_type(s: &str) -> bool {
    fn name(n: &str) -> bool {
        let mut b = n.bytes();
        matches!(b.next(), Some(c) if c.is_ascii_lowercase() || c.is_ascii_digit())
            && n.len() <= 127
            && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"!#$&^_.+-".contains(&c))
    }
    match s.split_once('/') {
        Some((t, st)) => name(t) && name(st),
        None => false,
    }
}

// ---------------------------------------------------------------------------
// VersionMeta
// ---------------------------------------------------------------------------

/// The scheme prefixes [`VersionMeta::source`] may start with (§2.3, §3.6). `api` is
/// a whole value, the others need a non-empty remainder.
///
/// `server:` (`server:<catalog_id>`) is the provenance §3.6 gives a revision seeded
/// or shadow-written from noetl/server through the internal `import`. It was added
/// in PR 12, inside the Phase 2a reader release, deliberately: `VersionMeta`
/// validates on deserialize, so every reader must accept the form **before** any
/// writer (PR 20/22) records it. Unlike the other prefixes its remainder is
/// strict: `<catalog_id>` must be a canonical positive decimal integer that fits
/// an `i64` (noetl/server's `catalog_id` is a `BIGINT`) — no sign, no leading
/// zero, not `0` (see [`is_valid_server_catalog_id`]).
pub const SOURCE_PREFIXES: [&str; 4] = ["git:", "bundle:", "synth:", "server:"];

/// The exact `source` value for an API publish.
pub const SOURCE_API: &str = "api";

/// Version metadata (§2.3), persisted as `Entity.meta` (PR 11; written only with
/// `CATALOG_V2_WRITES=on`). The typed facades still carry it next to the entity in
/// [`crate::typed::Parts::meta`]; the store's `publish()` / `import()` (PR 12) is
/// what copies one into the entity it writes.
///
/// Serde: every `Option` field is omitted when `None` and defaults when absent.
/// **Unknown fields are refused** (`deny_unknown_fields`), consistent with
/// [`crate::Entity`], [`crate::Attribute`] and [`crate::ResourceType`]: a field this
/// version of the model does not know is a newer writer's data, and dropping it
/// on a read-modify-write would lose it silently. Upcasting (§3.5, PR 11) is about
/// *older* records (no `meta` at all ⇒ read-time `Published` + lazily computed
/// digest); a newer field is unreadable here by design (reader-before-writer).
///
/// Deserialization also runs [`VersionMeta::validate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "VersionMetaWire")]
pub struct VersionMeta {
    /// Unique per path; immutable once set (ADR-2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semver: Option<semver::Version>,
    /// Server-compatible content digest ([`crate::canonical_digest`] for
    /// playbooks; the module bytes' sha256 for `wasm_module`).
    pub canonical_digest: Digest,
    /// Bundle manifest sha256 (= bundle id) when published from a `.noetl`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<Digest>,
    /// See [`is_valid_media_type`] and the `MEDIA_TYPE_*` constants.
    pub media_type: String,
    /// e.g. `noetl.io/v2`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    /// Set when the version was signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<PublisherId>,
    /// The lock entity this version was published with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<Digest>,
    /// Epoch micros; synthetic/ephemeral playbooks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_until: Option<i64>,
    /// `git:<repo>@<sha>:<path>` | `bundle:<id>` | `api` | `synth:<execution_id>` |
    /// `server:<catalog_id>` (§3.6 import provenance, accepted from PR 12;
    /// `<catalog_id>` a canonical positive decimal `i64`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl VersionMeta {
    /// A minimal meta: digest and media type, everything else `None`.
    pub fn new(canonical_digest: Digest, media_type: impl Into<String>) -> Self {
        VersionMeta {
            semver: None,
            canonical_digest,
            manifest_digest: None,
            media_type: media_type.into(),
            api_version: None,
            publisher: None,
            lock: None,
            ttl_until: None,
            source: None,
        }
    }

    /// The field rules:
    ///
    /// * `media_type` passes [`is_valid_media_type`]. Any syntactically valid
    ///   type is accepted here; each facade additionally pins its own
    ///   `MEDIA_TYPE_*` (a playbook must be [`MEDIA_TYPE_PLAYBOOK`], …).
    /// * `api_version`, when present, is non-empty with no whitespace or control
    ///   characters.
    /// * `ttl_until`, when present, is not negative.
    /// * `source`, when present, is **strictly** `api` or one of `git:`,
    ///   `bundle:`, `synth:`, `server:` followed by a non-empty remainder without
    ///   control characters; for `server:` the remainder must be a canonical
    ///   positive decimal integer fitting an `i64` (no sign, no leading zero, not
    ///   `0`: `server:42` yes, `server:007` / `server:-1` / `server:0` /
    ///   `server:abc` no). Strict because `source` is provenance: a free-form
    ///   value could not be told apart from a typo. The four §2.3 forms plus §3.6's
    ///   `server:<catalog_id>` (PR 12) are all the design defines; another source is
    ///   a design change, not a new string.
    pub fn validate(&self) -> Result<(), LifecycleError> {
        let bad = |field, reason: String| Err(LifecycleError::InvalidMeta { field, reason });
        if !is_valid_media_type(&self.media_type) {
            return bad(
                "media_type",
                format!(
                    "'{}' is not a lowercase type/subtype without parameters",
                    self.media_type
                ),
            );
        }
        if let Some(v) = &self.api_version {
            if v.is_empty() || v.chars().any(|c| c.is_whitespace() || c.is_control()) {
                return bad("api_version", format!("'{v}' is empty or has whitespace"));
            }
        }
        if let Some(t) = self.ttl_until {
            if t < 0 {
                return bad("ttl_until", format!("{t} is negative"));
            }
        }
        if let Some(s) = &self.source {
            if !is_valid_source(s) {
                return bad(
                    "source",
                    format!(
                        "'{s}' is not 'api', git:/bundle:/synth: followed by a location, \
                         or server: followed by a positive decimal catalog id"
                    ),
                );
            }
        }
        Ok(())
    }
}

/// Whether `s` is a valid [`VersionMeta::source`] (see [`VersionMeta::validate`]).
pub fn is_valid_source(s: &str) -> bool {
    if s == SOURCE_API {
        return true;
    }
    if let Some(id) = s.strip_prefix("server:") {
        return is_valid_server_catalog_id(id);
    }
    SOURCE_PREFIXES.iter().any(|p| {
        s.strip_prefix(p)
            .is_some_and(|rest| !rest.is_empty() && !rest.chars().any(char::is_control))
    })
}

/// Whether `id` is a canonical `<catalog_id>` for a `server:` source: ASCII
/// decimal digits only (no sign, no whitespace), no leading zero, positive, and
/// within `i64` (noetl/server's `BIGINT` `catalog_id`).
pub fn is_valid_server_catalog_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_digit())
        && !id.starts_with('0')
        && id.parse::<i64>().is_ok_and(|n| n > 0)
}

/// Serde shape of [`VersionMeta`], validated on the way in.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct VersionMetaWire {
    #[serde(default)]
    semver: Option<semver::Version>,
    canonical_digest: Digest,
    #[serde(default)]
    manifest_digest: Option<Digest>,
    media_type: String,
    #[serde(default)]
    api_version: Option<String>,
    #[serde(default)]
    publisher: Option<PublisherId>,
    #[serde(default)]
    lock: Option<Digest>,
    #[serde(default)]
    ttl_until: Option<i64>,
    #[serde(default)]
    source: Option<String>,
}

impl TryFrom<VersionMetaWire> for VersionMeta {
    type Error = LifecycleError;
    fn try_from(w: VersionMetaWire) -> Result<Self, Self::Error> {
        let m = VersionMeta {
            semver: w.semver,
            canonical_digest: w.canonical_digest,
            manifest_digest: w.manifest_digest,
            media_type: w.media_type,
            api_version: w.api_version,
            publisher: w.publisher,
            lock: w.lock,
            ttl_until: w.ttl_until,
            source: w.source,
        };
        m.validate()?;
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_states() -> Vec<Lifecycle> {
        vec![
            Lifecycle::Draft,
            Lifecycle::Published,
            Lifecycle::Deprecated { replacement: None },
            Lifecycle::Deprecated {
                replacement: Some(CatalogRef::parse("a/b@2").unwrap()),
            },
            Lifecycle::Yanked {
                reason: "cve".into(),
            },
        ]
    }

    #[test]
    fn transition_table_is_exactly_the_five_edges() {
        let states = all_states();
        let mut allowed = 0;
        for from in &states {
            for to in &states {
                let expect = ALLOWED_TRANSITIONS.contains(&(from.state(), to.state()));
                assert_eq!(from.can_transition_to(to), expect, "{from} -> {to}");
                assert_eq!(from.clone().transition(to.clone()).is_ok(), expect);
                if expect {
                    allowed += 1;
                }
            }
        }
        // 5 edges; Deprecated has two payload variants on either side.
        assert_eq!(allowed, 1 + 2 + 1 + 2 + 2);
    }

    #[test]
    fn yanked_is_terminal_and_needs_a_reason() {
        let y = Lifecycle::yanked("bad").unwrap();
        assert!(y.is_terminal());
        for to in all_states() {
            assert!(!y.can_transition_to(&to));
        }
        assert_eq!(
            Lifecycle::yanked("  "),
            Err(LifecycleError::EmptyYankReason)
        );
        assert!(!Lifecycle::Published.can_transition_to(&Lifecycle::Yanked {
            reason: String::new()
        }));
    }

    #[test]
    fn media_type_syntax() {
        for ok in NOETL_MEDIA_TYPES.iter().chain(&["application/json"]) {
            assert!(is_valid_media_type(ok), "{ok}");
        }
        for bad in [
            "",
            "application",
            "Application/json",
            "application/json; charset=utf-8",
            "/json",
            "application/",
            "a/b/c",
        ] {
            assert!(!is_valid_media_type(bad), "{bad}");
        }
    }

    #[test]
    fn source_prefixes_are_strict() {
        for ok in [
            "api",
            "git:repo@abc:p.yaml",
            "bundle:x",
            "synth:42",
            "server:42",
            "server:1",
            "server:9223372036854775807",
        ] {
            assert!(is_valid_source(ok), "{ok}");
        }
        for bad in [
            "",
            "API",
            "git:",
            "bundle:",
            "synth:",
            "server:",
            "Server:1",
            "http://x",
            "apix",
            "server:abc",
            "server:-1",
            "server:+1",
            "server:0",
            "server:007",
            "server: 42",
            "server:42 ",
            "server:4x2",
            "server:9223372036854775808",
        ] {
            assert!(!is_valid_source(bad), "{bad}");
        }
    }
}
