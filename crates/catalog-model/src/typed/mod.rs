//! Typed facades over the generic core (design/unified-catalog.md §2.1, §2.4,
//! §2.5, §2.8).
//!
//! `Entity`, `Attribute` and `Relation` stay the storage contract; the store never
//! learns what a "playbook" or a "tool" is. A facade is a typed, validated view of
//! one catalogued version, and converts losslessly to and from the generic
//! [`Parts`]:
//!
//! ```text
//! facade.to_parts()?  ──▶  Parts { entity, attributes, relations, meta, lifecycle }
//! F::from_parts(&parts) ──▶ facade      // from_parts(to_parts(x)?) == x for every valid x
//! ```
//!
//! | facade | `resource_type` | path | `Entity.content` |
//! | :-- | :-- | :-- | :-- |
//! | [`PlaybookVersion`] | `playbook` | any canonical path | the playbook **YAML** ([`PlaybookVersion::body`]) |
//! | [`ToolDef`] | `tool` | `<ns>/tools/<kind>` | canonical JSON of the facade body |
//! | [`WasmModule`] | `wasm_module` | the plugin path, e.g. `system/orchestrate` | canonical JSON |
//! | [`Bundle`] | `bundle` | `<ns>/bundles/<name>` | canonical JSON |
//! | [`PublisherKey`] | `publisher_key` | `<ns>/keys/<publisher id>` | canonical JSON |
//! | [`TrustPolicy`] | `trust_policy` | `<ns>/trust/policy` | canonical JSON |
//! | [`LockVersion`] | `lock` | `<ns>/locks/<root path without its ns>` | the **whole** [`crate::deps::Lock`] canonical JSON (its sha256 is the lock digest) |
//!
//! # Content
//!
//! A playbook's content is its YAML because that is what every playbook entity
//! already stores (`catalog-ingest`, the API), and `meta.canonical_digest` must be
//! [`crate::canonical_digest`] of exactly that text. Every other facade's content
//! is the [`crate::ids::canonical_json`] of its fields **minus** its identity
//! (`path`/`namespace`, `revision`, `meta`, `lifecycle`), which live on the entity
//! and in [`Parts`]. Canonical JSON sorts object keys at every level, so
//! `to_parts` is byte-stable. `content_sha256` is the lowercase hex sha256 of the
//! content bytes, the same convention as `catalog_ingest::sha256_hex`.
//!
//! # Derived attributes and the reserved `sys.` namespace
//!
//! Each facade writes a few **queryable** derived facts as attributes under its own
//! reserved prefix (§2.1 principle 3), so the existing `c3` reverse index can
//! answer e.g. "which tools are gated" without a new dataset:
//! `sys.contract.*` (+ `labels.*`) for playbooks, `sys.tool.*`, `sys.wasm.*`,
//! `sys.bundle.*`, `sys.trust.key.*`, `sys.trust.policy.*` and `sys.lock.*`. The content is the
//! source of truth; `from_parts` re-derives the expected attributes and refuses
//! the parts if any owned attribute is missing, different or unexpected.
//! Attributes outside a facade's prefixes (extraction facts like `uses_tool.*`,
//! store-owned `sys.tag.*`) are not the facade's and are ignored, as are relations:
//! facades emit **no relations** in PR 5 (dependency edges are PR 6/17).
//!
//! The PlaybookVersion's `sys.contract.*` facts are, per §2.4, *not authoritative
//! for admission*: the server stays authoritative.
//!
//! # Validity
//!
//! Facade fields are public (they are the §2 shapes), so an invalid value can be
//! built. Every facade has `validate()`, and `to_parts` returns a `Result` and
//! refuses an invalid facade rather than producing parts `from_parts` would
//! refuse.
//!
//! # Not in this PR
//!
//! Nothing here is persisted by the facades themselves (PR 11 added `Entity.meta`
//! and the lifecycle op as reader types, but `to_parts` still leaves
//! `entity.meta` `None` and carries `meta`/`lifecycle` in [`Parts`]; the store's
//! PR 12 publish writes a caller-supplied `meta` into the entity it appends and
//! records no initial lifecycle; PR 20 persists keys and trust policies). [`PublisherKey`], [`SignatureRef`] and
//! [`TrustPolicy`] are in-memory only: **no signature verification and no config
//! loading** (PR 18).

mod bundle;
mod lock;
mod parts;
mod playbook;
mod tool;
mod trust;
mod wasm;

pub use bundle::{Bundle, BundleCaps, BundlePlaybook, BUNDLES_SEGMENT, BUNDLE_FORMAT};
pub use lock::LockVersion;
pub use parts::{content_sha256, ModelError, Parts};
pub use playbook::{
    body_labels, CredentialAlias, ExecutionContract, Exposure, JsonSchemaRef, PlaybookVersion,
};
pub use tool::{Admission, Capability, Compat, ToolDef, ToolRuntime, TOOLS_SEGMENT};
pub use trust::{
    is_base64, KeyStatus, PublisherId, PublisherKey, SignatureRef, TrustMode, TrustPolicy,
    BUNDLE_SIGNATURE_CONTEXT, KEYS_SEGMENT, ML_DSA_87, TRUST_POLICY_SUFFIX,
};
pub use wasm::{ModuleLocation, WasmModule, WASM_TARGETS};

/// Resource type names the facades write. Every one is declared in
/// [`crate::noetl_resource_types`].
pub mod resource_types {
    pub const PLAYBOOK: &str = "playbook";
    pub const TOOL: &str = "tool";
    pub const WASM_MODULE: &str = "wasm_module";
    pub const BUNDLE: &str = "bundle";
    pub const PUBLISHER_KEY: &str = "publisher_key";
    pub const TRUST_POLICY: &str = "trust_policy";
    pub const LOCK: &str = "lock";
}
