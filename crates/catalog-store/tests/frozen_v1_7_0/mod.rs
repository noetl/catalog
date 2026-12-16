//! **Frozen v1.7.0 (release N) persisted record types** — what a v1.7.0 binary
//! deserializes a c1 / c2 / c3 record into. Copied verbatim from tag `v1.7.0`:
//!
//! * `crates/catalog-model/src/ops.rs` — `EntityOpKind`, `EntityOp` (+ its
//!   `EntityOpWire` and `TryFrom`), `AttributeOpKind`, `AttributeOp`,
//!   `RelationOpKind`, `RelationOp` (re-exported by `catalog_store::datasets`);
//! * `crates/catalog-model/src/entity.rs` — `EntityRef`, `Entity`;
//! * `crates/catalog-model/src/lifecycle.rs` — `Lifecycle` (+ `LifecycleWire` and
//!   the conversions), `VersionMeta` (+ `VersionMetaWire`, `TryFrom`, `validate`
//!   and the media-type / source validators it calls);
//! * `crates/catalog-model/src/relation.rs` — `RelationKind` (incl. `DependsOn`,
//!   `Produces`, `Consumes`), `ForeignKey`, `Cardinality`, `ReferentialAction`,
//!   `Provenance` (incl. `Observed`, `Resolved`), `Relation`;
//! * `crates/catalog-model/src/deps/mod.rs` — `DependencySpec`, `Constraint`,
//!   `DepRole`;
//! * `crates/catalog-model/src/attribute.rs` — `AttributeValue`, `Attribute`;
//! * `crates/catalog-model/src/ids.rs` — `Digest`, `DigestAlg` (validated through
//!   `try_from = "String"`);
//! * `crates/catalog-model/src/typed/trust.rs` — `PublisherId` (validated through
//!   `try_from = "String"`).
//!
//! Derives, `#[serde]` attributes (`deny_unknown_fields`, tagging, `rename_all`,
//! `try_from` / `into`, `default`, `skip_serializing_if`), field names and field
//! order are **exactly** v1.7.0's; doc comments, non-serde impls and helpers no
//! deserialization path reaches are dropped, and error types are simplified to
//! `String` (the error type does not change what reads).
//!
//! ⚠ One leaf is **not** copied: `Lifecycle::Deprecated { replacement:
//! Option<CatalogRef> }` uses the current [`catalog_model::CatalogRef`]. Its
//! definition file (`ids.rs`) is byte-identical to v1.7.0 on this branch
//! (`git diff v1.7.0 -- crates/catalog-model/src/ids.rs` is empty), and no row
//! PR 13 / 14 / 15 writes carries a `Lifecycle` op.
//!
//! **Frozen: never edit these to make a test pass.** If a production row stops
//! reading here, a persisted shape changed and release N can no longer read it.

#![allow(dead_code)]

use serde::{Deserialize, Serialize};

// --- ids.rs ----------------------------------------------------------------

pub const DIGEST_PREFIX: &str = "sha256:";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DigestAlg {
    Sha256,
}

impl DigestAlg {
    pub fn as_str(self) -> &'static str {
        match self {
            DigestAlg::Sha256 => "sha256",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest {
    alg: DigestAlg,
    hex: String,
}

impl Digest {
    pub fn parse(s: &str) -> Result<Self, String> {
        let hex = s
            .strip_prefix(DIGEST_PREFIX)
            .filter(|h| {
                h.len() == 64
                    && h.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or_else(|| format!("invalid digest {s:?}"))?;
        Ok(Digest {
            alg: DigestAlg::Sha256,
            hex: hex.to_string(),
        })
    }
}

impl TryFrom<String> for Digest {
    type Error = String;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<Digest> for String {
    fn from(d: Digest) -> Self {
        format!("{}:{}", d.alg.as_str(), d.hex)
    }
}

// --- typed/trust.rs --------------------------------------------------------

const PUBLISHER_ID_PREFIX: &str = "np-";
const PUBLISHER_ID_HEX_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PublisherId(String);

impl PublisherId {
    pub fn parse(s: &str) -> Result<Self, String> {
        let ok = s.strip_prefix(PUBLISHER_ID_PREFIX).is_some_and(|h| {
            h.len() == PUBLISHER_ID_HEX_LEN
                && h.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        });
        if !ok {
            return Err("a publisher id is 'np-' followed by 32 lowercase hex characters".into());
        }
        Ok(PublisherId(s.to_string()))
    }
}

impl TryFrom<String> for PublisherId {
    type Error = String;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<PublisherId> for String {
    fn from(p: PublisherId) -> Self {
        p.0
    }
}

// --- entity.rs -------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EntityRef {
    pub resource_type: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entity {
    pub resource_type: String,

    pub path: String,

    pub version: u32,

    pub entity_id: i64,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,

    pub content_sha256: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<VersionMeta>,
}

// --- lifecycle.rs ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LifecycleWire", into = "LifecycleWire")]
pub enum Lifecycle {
    Draft,
    Published,
    Deprecated {
        replacement: Option<catalog_model::CatalogRef>,
    },
    Yanked {
        reason: String,
    },
}

impl Lifecycle {
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Lifecycle::Yanked { reason } if reason.trim().is_empty() => {
                Err("a yank needs a non-empty reason".into())
            }
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase", deny_unknown_fields)]
enum LifecycleWire {
    Draft,
    Published,
    Deprecated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replacement: Option<catalog_model::CatalogRef>,
    },
    Yanked {
        reason: String,
    },
}

impl TryFrom<LifecycleWire> for Lifecycle {
    type Error = String;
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

pub const SOURCE_PREFIXES: [&str; 4] = ["git:", "bundle:", "synth:", "server:"];

pub const SOURCE_API: &str = "api";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "VersionMetaWire")]
pub struct VersionMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semver: Option<semver::Version>,
    pub canonical_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest_digest: Option<Digest>,
    pub media_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<PublisherId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl_until: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl VersionMeta {
    pub fn validate(&self) -> Result<(), String> {
        let bad = |field: &str, reason: String| Err(format!("invalid meta {field}: {reason}"));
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
                return bad("source", format!("'{s}' is not a valid source"));
            }
        }
        Ok(())
    }
}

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

pub fn is_valid_server_catalog_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|b| b.is_ascii_digit())
        && !id.starts_with('0')
        && id.parse::<i64>().is_ok_and(|n| n > 0)
}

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
    type Error = String;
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

// --- deps/mod.rs -----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DependencySpec {
    pub constraint: Constraint,
    pub role: DepRole,
    pub optional: bool,
    pub templated: bool,
    pub via: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Constraint {
    Any,
    Revision(u32),
    Semver(semver::VersionReq),
    Tag(String),
    Digest(Digest),
}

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

// --- relation.rs -----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    Invokes,
    DerivesFrom,
    Supersedes,
    Requires,
    Annotates,
    References(ForeignKey),
    DependsOn(DependencySpec),
    Produces,
    Consumes,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Provenance {
    Declared,
    Extracted { at: i64 },
    Observed { execution_id: i64 },
    Resolved { at: i64, lock: Digest },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relation {
    pub from_entity: EntityRef,
    pub to_entity: EntityRef,
    pub kind: RelationKind,
    pub discovered_by: Provenance,
}

// --- attribute.rs ----------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum AttributeValue {
    Text(String),
    Integer(i64),
    Measure(f64),
    Flag(bool),
    Timestamp(i64),
    Ref(EntityRef),
    Json(serde_json::Value),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attribute {
    pub entity_id: i64,
    pub name: String,
    pub value: AttributeValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lang: Option<String>,
}

// --- ops.rs: c1 ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EntityOpKind {
    Registered(Box<Entity>),
    Archived {
        at: i64,
    },
    Restored,
    TypeIndex {
        index: String,
        path: String,
        live: bool,
    },
    Lifecycle {
        to: Lifecycle,
        at: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        actor: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "EntityOpWire")]
pub struct EntityOp {
    pub op_seq: u64,
    pub path: String,
    pub version: u32,
    pub op: EntityOpKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

impl EntityOp {
    pub fn check_actor_placement(&self) -> Result<(), &'static str> {
        if matches!(self.op, EntityOpKind::Lifecycle { .. }) && self.actor.is_some() {
            return Err(
                "a lifecycle op carries its actor inline; the envelope `actor` must be absent",
            );
        }
        Ok(())
    }
}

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

// --- ops.rs: c3 ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AttributeOpKind {
    Set(Box<Attribute>),
    Unset {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
    },
    Reverse {
        index: String,
        path: String,
        live: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributeOp {
    pub op_seq: u64,
    pub path: String,
    pub op: AttributeOpKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

// --- ops.rs: c2 ------------------------------------------------------------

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}
