//! **Dependency extraction arms** (roadmap PR 17, design/unified-catalog.md §4.1).
//!
//! [`find_dependencies`] reads what a playbook *depends on* — the declarations a
//! `RelationKind::DependsOn` edge would carry — and reports them with their
//! [`DependencySpec`]. It is **pure and report-only**: nothing here is persisted, and
//! registration ([`crate::find_references`], `catalog-store`'s `register_from_source` /
//! `register_next_from_source`) is unchanged by it. Persisting `DependsOn` edges needs an
//! envelope actor (§2.1: every v2 op carries one) and the per-revision fold of PR 14, so
//! it is deferred to a follow-up after #47.
//!
//! # The arms
//!
//! Every arm reads a **tool position** from the shared PR 16 walker
//! (`walk_tools`: one walk, [`crate::MAX_WALK_DEPTH`], document order), except
//! `keychain[]`, which is a root key. Only shapes evidenced upstream or in the design
//! are recognised; each arm cites its evidence.
//!
//! | arm | shape | target type | role |
//! | :-- | :-- | :-- | :-- |
//! | child playbook | `kind: playbook\|playbooks` with `path` and/or `args.path`; optional `version` / `digest` (and `args.version` / `args.digest` when `args` names the child) | `playbook` | [`DepRole::ChildPlaybook`] |
//! | catalog id | `kind: playbook` with `catalog_id` and/or `args.catalog_id` | — (counted, never emitted) | — |
//! | wasm | `kind: wasm` with `plugin: {path, version, entry}` | `wasm_module` | [`DepRole::WasmPlugin`] |
//! | mcp | `kind: mcp` with `server: mcp/<path>[@selector]` | `mcp` | [`DepRole::McpServer`] |
//! | agent | `kind: agent` with `tools: [{playbook: REF} \| {mcp: mcp/<path>[@selector]}]` | `playbook` / `mcp` | [`DepRole::AgentTool`] |
//! | tool credential | a tool's own scalar `auth: <alias>` | `credential` | [`DepRole::Credential`] |
//! | keychain | root `keychain[]` entries' `credential` / `auth` | `credential` | [`DepRole::Credential`] |
//! | literal locators | `script.uri`, `script.source`, transfer `source`/`target`, python `source`, `result.store`, `spec.result.store` | — ([`FoundLocator`], report-only) | — |
//!
//! `optional` is always `false`: no upstream shape declares optionality.
//!
//! # Constraints (§2.2 grammar, via `catalog_model::ids`)
//!
//! A version text (a YAML string, or a non-negative YAML integer written as its
//! decimal text) is classified by [`VersionSelector::parse`]:
//!
//! | source | [`Constraint`] |
//! | :-- | :-- |
//! | absent, `null`, `latest` | `Any` |
//! | all digits (`3`, `version: 3`) | `Revision(3)` |
//! | full semver `1.4.2` | `Semver(=1.4.2)` (build metadata dropped, as a lock root does) |
//! | comparator `^1.4` | `Semver(^1.4)` |
//! | tag `prod` | `Tag("prod")` |
//! | `sha256:<64 hex>` (as `version`, or as `digest:`) | `Digest` |
//!
//! **Never guessed.** Each of these is **skipped and counted** in
//! [`DependencyCounts::ambiguous`]:
//!
//! * a partial or invalid version (`2.0`, `v1`), an invalid digest, or both `version`
//!   and `digest`;
//! * a selector both inline and in a field (`path: a/b@3` with `version: 4`;
//!   `noetl://p/a@2` with `version: 3`; a templated `{{ x }}@3` with a field). With
//!   a field, **any** `@` in the reference text counts, even one inside `{{ … }}`
//!   (`{{ a@b }}` with `version: 3`): what the rendered text carries is not guessed;
//! * conflicting target fields: `path` and `catalog_id`; a top-level target and an
//!   `args.path` / `args.catalog_id` that **differ** (identical values are one
//!   reference); `module` and `plugin`; an agent item with both `playbook` and `mcp`;
//! * a selector in both places (`version` and `args.version`, `digest` and
//!   `args.digest`) whose values differ;
//! * a **present** reference field that is not a string (a number, a list, a
//!   mapping) in any arm: the `path`, a `server`, an agent `tools[]` ref,
//!   `plugin.path`, and a credential `auth` / `credential` that is neither a string
//!   nor a mapping (a mapping is an inline credential, never read);
//! * a target that is neither a canonical catalog path (optionally behind the §2.2
//!   `catalog://` prefix) nor a `noetl://` peer (`gs://b/x`, `child`), and a playbook
//!   reference whose **path portion** names a **file** (`gmail/list_unread.yaml`: a
//!   `.yaml` / `.yml` suffix before any selector, so `lib/child@prod.yaml` is the tag
//!   `prod.yaml`, not a file; owner item: whether a file binding maps to a catalog
//!   path).
//!
//! The literal parts of a reference are checked **before** templating is: a
//! templated version does not excuse an invalid literal path, an inline selector, or
//! a literal version or digest that fails the grammar. That holds **inside** a
//! templated reference text too: it is split at its last `@` outside `{{ … }}`, a
//! literal selector part must pass the §2.2 grammar (`{{ x }}@2.0` is ambiguous) and a
//! literal path part must be a catalog target (`Bad Path@{{ v }}` is ambiguous). A
//! **templated** catalog path part is checked on its fixed fragments, against what no
//! rendering can change in `CatalogPath`'s rules: a literal `#`, `%`, `\`, control or
//! format character; an empty, `.`/`..` or whitespace-edged fixed segment; a fixed
//! namespace (or a templated namespace's fixed prefix) outside ASCII `[A-Za-z0-9_.-]`;
//! for an `mcp` target, a fixed namespace other than `mcp` or a templated namespace
//! whose fixed prefix is not a prefix of `mcp` (`bad{{ x }}/srv`, `kubernetes-{{ env }}`).
//! So `Bad Path/{{ x }}` is ambiguous, while `{{ a }}/b` and `lib/{{ x }}` are not. A
//! `://` is a scheme separator only **outside** `{{ … }}`, so `Bad Path/{{ x |
//! default('a://b') }}` is checked as a path (and is ambiguous). Any `://` after a
//! leading scheme, inside braces or not, is then refused by the emission gate
//! (below), so `lib/{{ x | default('a://b') }}` is ambiguous too.
//!
//! **Whitespace.** A reference is read and recorded **trimmed** (§2.2: `parse_ref`
//! trims), in every arm: `" noetl://p/a"` is the peer `noetl://p/a`, `" {{ x }}"` and
//! `"{{ x }}"` are one target, and `server: " mcp/foo "` is `mcp/foo`. (Credential
//! aliases are the exception, below: never trimmed.) A **literal selector field**
//! (`version`, `digest`, `plugin.version`, `args.version`) is **not** trimmed: it is
//! classified as written, so a padded one (`version: " 3"`) is ambiguous. A
//! templated field is recorded trimmed.
//!
//! **`catalog://`.** The §2.2 reference grammar is `ref = [ "catalog://" ] ( path [
//! "@" selector ] | digest ) [ "#" digest ]` (`catalog-model/src/ids.rs:11`), and the
//! prefix is "parsed and dropped" (`CATALOG_SCHEME_PREFIX`, ids.rs:81). So
//! `catalog://lib/a@3` is the catalog path `lib/a` at revision 3, and
//! `catalog://{{ ctx.path }}` is templated with the text `{{ ctx.path }}`: the prefix
//! is dropped in both, so one reference never has two spellings. A `catalog://` that
//! wraps another URI is ambiguous.
//!
//! # Targets: local path, remote peer, template
//!
//! [`FoundDependency::path`] is what `to_entity.path` would be, matching PR 8's
//! [`catalog_model::DepTarget`] classification ([`FoundDependency::declared_dep`]):
//!
//! * a canonical catalog path ([`catalog_model::CatalogPath`]) → `DepTarget::Path`;
//! * a literal `noetl://…` reference, **kept verbatim** (trimmed) →
//!   `DepTarget::RemotePeer` (never resolved by the catalog, §2.2). The `remote:` key of a playbook tool is
//!   the server's call *mode* (`import` / `delegate`, noetl/tools `PlaybookConfig`),
//!   not a reference, and is not read. **Only a `playbook` target** (a child
//!   playbook, an agent `tools[].playbook`) may be a peer: for a WASM plugin, an MCP
//!   `server:` or an agent `tools[].mcp`, a `noetl://` reference (literal or
//!   templated, `noetl://{{ x }}`) is ambiguous. A peer must start with the
//!   **literal** scheme `noetl://` and hold no whitespace, control or format
//!   character; a templated one must also have fixed fragments that can form a
//!   well-formed source (no fixed empty authority, `noetl:///{{ x }}`; a literal
//!   `#` fragment must be a literal `sha256:` digest). A peer with an `@` or a
//!   `#sha256:` expectation plus a `version` / `digest` field is ambiguous (two
//!   selectors or expectations). A peer (literal or templated) whose **authority**
//!   (between `noetl://` and the next `/`) holds `@` or `:` — userinfo such as
//!   `noetl://admin:hunter2@peer/lib/a` or `noetl://user@peer/lib/a` — or that
//!   [`catalog_model::refuse_inline_credentials`] refuses is ambiguous and **never
//!   emitted**: userinfo takes precedence over an inline selector reading;
//! * **templated**: `{{` anywhere in the selected reference value (the path, the
//!   version, the digest, `args.*`, `plugin.path`/`plugin.version`, `server`, an agent
//!   `tools[]` ref) → `templated: true`, [`Constraint::Any`], and the path is the text
//!   as written (each part trimmed) — the reference text plus `@<version>` /
//!   `@<digest>` text when those are present (`a/b@{{ v }}`) — so `templated ⇔ DepTarget::Template` holds (PR 8).
//!   Only after the literal parts passed (above). A templated reference whose
//!   literal scheme is not `noetl` (`gs://{{ b }}/x`) is not a catalog target and is
//!   ambiguous. A **templated scheme** (`{{ s }}://p/a`, `gs{{ x }}://p/a`) is
//!   ambiguous in every arm: it may render a peer, a source locator or any other
//!   scheme, and which one is never guessed. A `catalog://` prefix is dropped from
//!   the recorded text (above).
//!
//! **Credentials are the exception.** A credential alias is a name in the keychain,
//! not a catalog path, so a credential dependency's path is the alias only and
//! [`FoundDependency::declared_dep`] returns `None` for it. A **templated** alias is
//! skipped, exactly as PR 16's `credential_alias` skips it for the `uses_credential.*`
//! facts (it names a binding, not a credential), and counted in
//! [`DependencyCounts::credential_templated`]. An alias that looks like a connection
//! string or a pasted secret — its **original, untrimmed** scalar contains `://`, `:`
//! or whitespace anywhere, leading and trailing included (`postgres://u:p@h`,
//! `user:pass`, `" hunter2 "`, `"pg\tok"`), or that [`catalog_model::CredentialRef::alias`]
//! refuses (a JWT, `token=…`, a PEM marker, a quote or control character, over 256
//! bytes) — is **never emitted** and is counted in
//! [`DependencyCounts::credential_rejected`]; it is never trimmed into a plain name.
//! The same rule applies to a tool's `auth` and to `keychain[]`. (PR 16's
//! `uses_credential.*` facts still trim, unchanged.) Only the alias is ever read:
//! never a keychain `map` value, provider data, or a mapping-form (inline) `auth`.
//!
//! # The emission gate
//!
//! Whatever an arm decided, a dependency is emitted only if one last, general check
//! passes (added in review round 9, after the round-8 reviews found the gaps;
//! extended in round 10 to locators, raw names and exact-name keys). It runs for every arm (child playbook,
//! wasm, mcp, agent, credential), literal and templated, on the **full recorded path
//! text**, on the **location** (`spec.via`) and on the **raw step and tool names**
//! the location is formatted from. The dependency is not emitted, and is counted in
//! [`DependencyCounts::ambiguous`] ([`DependencyCounts::credential_rejected`] for a
//! credential), when:
//!
//! * the path, the location, or a raw step / tool name is **credential-shaped**
//!   (`credential_shaped`): [`catalog_model::refuse_inline_credentials`] refuses it
//!   (userinfo, signed-URL markers, a credential `key=value` pair such as
//!   `lib/token=hunter2`, `lib/{{ x }}?token=hunter2` or `a/b@{{ v }}&sig=abc`, PEM,
//!   a JWT, percent-encoded forms included), **or** some `key=` in it, read as the run
//!   of ASCII `[A-Za-z0-9_-]` right before the `=` (so a quote, a space and the
//!   template braces `{{` / `}}` are separators), or a `_` / `-` delimited suffix of
//!   that run, is a key `refuse_inline_credentials` refuses. That catches exact-name
//!   keys a formatted location or a template boundary would hide: the step
//!   `api_key=hunter2` (formatted `workflow step "api_key=hunter2"`) and
//!   `lib/{{ x }}_api_key=hunter2`;
//! * the location or a raw name holds a `://` (in any percent-decoding);
//! * the path holds a **nested URI**: a `://` other than one leading `<scheme>://`
//!   (`noetl://peer/lib/https://admin:hunter2@host/x`, `noetl://{{ p }}/lib/https://…`),
//!   in any percent-decoding;
//! * the path (or a percent-decoding of it) holds `?` or `&` and is **not** a literal
//!   (untemplated) valid [`CatalogPath`]. A literal catalog path may carry them
//!   (`lib/report?view=full` is emitted; a credential-shaped one such as
//!   `lib/report?token=x` was refused above); a peer, a template
//!   (`lib/{{ x }}?view=full`) or an alias that is not a catalog path is refused,
//!   conservatively.
//!
//! Ordinary templated paths (`lib/{{ x }}`, `{{ a }}/b`) pass. The arms' own checks
//! (peer userinfo, `CredentialRef::alias`, …) still run first; the gate is the
//! backstop that no shape-specific rule can miss.
//!
//! **Locators** go through the same gate (`Collector::locator`): after
//! [`Locator::parse`] accepted one, it is reported only if its text is not
//! credential-shaped and holds no nested URI (in any percent-decoding), and its
//! location and the raw step / tool names pass as above. A refused locator is not
//! reported and is counted in [`DependencyCounts::locators_unparsed`], so the locator
//! identity still holds. A locator's own query (`https://h/x?view=full`) is kept.
//!
//! # Dedup and conflicts
//!
//! Declarations are grouped by target **path alone**, not by `(target_type, path)`.
//! The reason is the persisted edge identity: `RelationOp::edge_key`
//! (`crates/catalog-model/src/ops.rs:373`; its `Asserted` arm, lines 375-385) is
//! `(to_entity.path,
//! to_entity.version, kind label)`. It reads `to_entity.path` and never
//! `to_entity.resource_type` (`crates/catalog-model/src/entity.rs:21`), and it omits
//! the constraint and the role too. Two `DependsOn` edges from one playbook to
//! `mcp/clash` as an `mcp` and as a `playbook` therefore share one edge key, and the
//! per-key fold would keep only one of them. Grouping by type would hand that fold
//! two claims for one key, so they are grouped by path, and a type disagreement is a
//! conflict like any other.
//!
//! A group whose members agree on everything but `via` (target type, constraint,
//! role, optional, templated) collapses to its first member in document order
//! ([`DependencyCounts::duplicates_collapsed`]). A group whose members disagree is
//! **dropped entirely** ([`DependencyCounts::conflicting_dropped`]); one is never
//! picked silently.
//!
//! # Counts
//!
//! ```text
//! candidates == emitted + ambiguous + catalog_id_unmapped + credential_templated
//!             + credential_rejected + duplicates_collapsed + conflicting_dropped
//! locator_candidates == locators + locators_templated + locators_unparsed
//! templated <= emitted            (templated is a subset of emitted, not a skip)
//! ```
//!
//! [`DependencyCounts::accounts_for_every_candidate`] checks both identities.
//!
//! # Deferred (owner items)
//!
//! Persisting `DependsOn` (after #47, with an envelope actor); mapping a `catalog_id`
//! to a catalog path (needs the `server:<catalog_id>` index, PRs 19/22); locator
//! `Consumes`/`Produces` edges (pointer work); whether an agent's file binding
//! (`playbook: gmail/list_unread.yaml`) names a catalog path (counted ambiguous
//! until then); the `kind: Mcp` document's
//! `spec.tools[].playbook`; agent `framework: noetl` `entrypoint`; nested `auth`
//! beneath a tool (`script.source.auth`, transfer `source.auth`); and the bundle
//! manifest arm (PR 18).

use catalog_model::ids::{is_format_char, CATALOG_SCHEME_PREFIX, MAX_PATH_BYTES, MAX_REF_BYTES};
use catalog_model::{
    parse_ref, refuse_inline_credentials, CatalogPath, Constraint, CredentialRef, DeclaredDep,
    DepRole, DepTarget, DependencySpec, Digest, Locator, LocatorScheme, ParsedRef, SourceRef,
    VersionSelector,
};
use serde_yaml::Value;

use crate::{walk_tools, Via, REFERENCING_TOOL_KINDS};

/// Everything [`find_dependencies`] found in one document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyExtraction {
    /// Declarations that would become `DependsOn` edges, deduplicated, in document
    /// order.
    pub dependencies: Vec<FoundDependency>,
    /// Literal dataset/object locators, report-only (no edge; `Consumes`/`Produces`
    /// mapping is deferred to the pointer work).
    pub locators: Vec<FoundLocator>,
    /// The denominators. See the module docs for the identities.
    pub counts: DependencyCounts,
    /// Whether some `workflow:` branch was deeper than [`crate::MAX_WALK_DEPTH`] and
    /// was not walked.
    pub truncated: bool,
}

/// One dependency declaration: what a `DependsOn` edge to `target_type:path` would
/// carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundDependency {
    /// Where it was found, e.g. `workflow step "s", tool "t", path`. Equal to
    /// `spec.via`.
    pub location: String,
    /// The resource type of the target: `playbook`, `wasm_module`, `mcp`,
    /// `credential`.
    pub target_type: String,
    /// The target as `to_entity.path` would hold it: a canonical catalog path, a
    /// verbatim `noetl://` peer reference, the template text as written, or (for a
    /// credential) the alias.
    pub path: String,
    /// The edge payload. `spec.via == location`.
    pub spec: DependencySpec,
}

impl FoundDependency {
    /// This declaration as PR 8's [`DeclaredDep`]: `Template` when templated, a
    /// `RemotePeer` for a `noetl://` reference, a `Path` otherwise. `None` for a
    /// credential alias, which is not a catalog path.
    pub fn declared_dep(&self) -> Option<DeclaredDep> {
        let target = if self.spec.templated {
            DepTarget::Template(self.path.clone())
        } else if self.spec.role == DepRole::Credential {
            return None;
        } else if self.path.starts_with("noetl://") {
            DepTarget::RemotePeer(SourceRef::parse(&self.path).ok()?)
        } else {
            DepTarget::Path(CatalogPath::parse(&self.path).ok()?)
        };
        Some(DeclaredDep {
            target,
            spec: self.spec.clone(),
        })
    }
}

/// A literal locator found in a tool's configuration. Report-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoundLocator {
    /// Where it was found, e.g. `workflow step "s", script.uri`.
    pub location: String,
    /// The literal as written. It passed [`Locator::parse`] and the emission gate
    /// (module docs), so neither it nor `location` carries inline credential material.
    pub text: String,
    /// Its scheme.
    pub scheme: LocatorScheme,
}

/// The denominators of one extraction (module docs: the identities).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DependencyCounts {
    /// Reference-shaped values an arm looked at.
    pub candidates: usize,
    /// Dependencies returned (after dedup and conflict removal).
    pub emitted: usize,
    /// Of `emitted`, those with `templated: true`. A subset, not a skip.
    pub templated: usize,
    /// Skipped: the reference or its version could not be read without guessing.
    pub ambiguous: usize,
    /// Skipped: a `catalog_id` (literal or templated) cannot be mapped to a catalog
    /// path without the store.
    pub catalog_id_unmapped: usize,
    /// Skipped: a templated credential alias (PR 16's `credential_alias` rule).
    pub credential_templated: usize,
    /// Skipped: a literal credential alias whose untrimmed text contains `://`, `:` or
    /// whitespace (leading/trailing included), or that [`CredentialRef::alias`]
    /// refuses (a JWT, `token=…`, a PEM marker, a quote or control character, over 256
    /// bytes), which looks like a connection string or a pasted secret rather than a
    /// keychain name. Never emitted.
    pub credential_rejected: usize,
    /// Skipped: an identical declaration of an already emitted target.
    pub duplicates_collapsed: usize,
    /// Skipped: every declaration of a target its declarations disagree about.
    pub conflicting_dropped: usize,
    /// String values in the locator fields.
    pub locator_candidates: usize,
    /// Of `locator_candidates`, those reported as a [`FoundLocator`].
    pub locators: usize,
    /// Of `locator_candidates`, templated (not literal) ones.
    pub locators_templated: usize,
    /// Of `locator_candidates`, literals [`Locator::parse`] refused, or that the
    /// emission gate refused (credential material in the text, the location or the
    /// step / tool names; a nested URI).
    pub locators_unparsed: usize,
}

impl DependencyCounts {
    /// Every skip category, summed.
    pub fn skipped(&self) -> usize {
        self.ambiguous
            + self.catalog_id_unmapped
            + self.credential_templated
            + self.credential_rejected
            + self.duplicates_collapsed
            + self.conflicting_dropped
    }

    /// Both identities of the module docs hold, and `templated <= emitted`.
    pub fn accounts_for_every_candidate(&self) -> bool {
        let located = self.locators + self.locators_templated + self.locators_unparsed;
        self.candidates == self.emitted + self.skipped()
            && self.templated <= self.emitted
            && self.locator_candidates == located
    }

    /// Field-wise sum, for corpus totals.
    pub fn accumulate(&mut self, o: &DependencyCounts) {
        self.candidates += o.candidates;
        self.emitted += o.emitted;
        self.templated += o.templated;
        self.ambiguous += o.ambiguous;
        self.catalog_id_unmapped += o.catalog_id_unmapped;
        self.credential_templated += o.credential_templated;
        self.credential_rejected += o.credential_rejected;
        self.duplicates_collapsed += o.duplicates_collapsed;
        self.conflicting_dropped += o.conflicting_dropped;
        self.locator_candidates += o.locator_candidates;
        self.locators += o.locators;
        self.locators_templated += o.locators_templated;
        self.locators_unparsed += o.locators_unparsed;
    }
}

/// Every dependency declaration and literal locator in this source.
///
/// Like [`crate::find_references`], a `kind: Subscription` is not read as a playbook
/// (its references stay the existing `Invokes`/`Requires` edges) and yields an empty
/// extraction; every other kind, including an absent one, is read as a playbook:
/// root `keychain[]` and `workflow:` in the order they appear in the document.
///
/// `Err` only when the document does not parse. Deterministic: the same source
/// always yields the same value.
pub fn find_dependencies(source: &str) -> Result<DependencyExtraction, serde_yaml::Error> {
    let doc: Value = serde_yaml::from_str(source)?;
    let kind = doc
        .get("kind")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .unwrap_or_default();

    let mut c = Collector::default();
    let mut truncated = false;
    if kind != "subscription" {
        if let Some(root) = doc.as_mapping() {
            for (k, v) in root {
                match k.as_str() {
                    Some("keychain") => keychain(v, &mut c),
                    Some("workflow") => {
                        truncated |= walk_tools(v, |step, tool| tool_arms(step, tool, &mut c))
                    }
                    _ => {}
                }
            }
        }
    }
    Ok(c.finish(truncated))
}

// ------------------------------------------------------------------------ collecting

/// What one candidate came to.
enum Outcome {
    Emit {
        target_type: &'static str,
        path: String,
        constraint: Constraint,
        templated: bool,
    },
    Ambiguous,
    CatalogIdUnmapped,
    CredentialTemplated,
    CredentialRejected,
}

#[derive(Default)]
struct Collector {
    raw: Vec<FoundDependency>,
    locators: Vec<FoundLocator>,
    counts: DependencyCounts,
    /// Set while the arms read a tool whose **raw** step or tool name may carry
    /// credential material ([`location_may_carry_credentials`]): every candidate and
    /// locator found there is refused by the gate, whatever the formatted location
    /// shows.
    names_refused: bool,
}

impl Collector {
    fn candidate(&mut self, location: String, role: DepRole, outcome: Outcome) {
        self.counts.candidates += 1;
        // The one emission gate, for every arm (module docs, "The emission gate").
        let names_refused = self.names_refused;
        let outcome = match outcome {
            Outcome::Emit {
                target_type,
                ref path,
                ..
            } if names_refused || may_carry_credentials(path, &location) => {
                if target_type == "credential" {
                    Outcome::CredentialRejected
                } else {
                    Outcome::Ambiguous
                }
            }
            other => other,
        };
        match outcome {
            Outcome::Emit {
                target_type,
                path,
                constraint,
                templated,
            } => self.raw.push(FoundDependency {
                spec: DependencySpec {
                    constraint,
                    role,
                    optional: false,
                    templated,
                    via: location.clone(),
                },
                location,
                target_type: target_type.to_string(),
                path,
            }),
            Outcome::Ambiguous => self.counts.ambiguous += 1,
            Outcome::CatalogIdUnmapped => self.counts.catalog_id_unmapped += 1,
            Outcome::CredentialTemplated => self.counts.credential_templated += 1,
            Outcome::CredentialRejected => self.counts.credential_rejected += 1,
        }
    }

    fn locator(&mut self, location: String, text: &str) {
        self.counts.locator_candidates += 1;
        if is_templated(text) {
            self.counts.locators_templated += 1;
            return;
        }
        match Locator::parse(text) {
            // The emission gate (module docs): a parsed locator is still refused when
            // its text, its location or the raw names could carry credentials, and
            // counted with the unparsed ones so the locator identity holds.
            Ok(_) if self.names_refused || locator_may_carry_credentials(text, &location) => {
                self.counts.locators_unparsed += 1
            }
            Ok(l) => {
                self.counts.locators += 1;
                self.locators.push(FoundLocator {
                    location,
                    text: text.to_string(),
                    scheme: l.scheme(),
                });
            }
            Err(_) => self.counts.locators_unparsed += 1,
        }
    }

    /// Dedup by target **path alone**, then the final counts. Not by `(target_type,
    /// path)`: `RelationOp::edge_key` (`catalog-model/src/ops.rs:373`) never reads
    /// `to_entity.resource_type`, so two types at one path would share one edge key
    /// (module docs, "Dedup and conflicts").
    fn finish(mut self, truncated: bool) -> DependencyExtraction {
        let mut groups: std::collections::BTreeMap<&str, Vec<usize>> = Default::default();
        for (i, d) in self.raw.iter().enumerate() {
            groups.entry(d.path.as_str()).or_default().push(i);
        }
        let mut keep = vec![false; self.raw.len()];
        for idxs in groups.values() {
            let first = &self.raw[idxs[0]];
            if idxs.iter().all(|&i| same_declaration(&self.raw[i], first)) {
                keep[idxs[0]] = true;
                self.counts.duplicates_collapsed += idxs.len() - 1;
            } else {
                self.counts.conflicting_dropped += idxs.len();
            }
        }
        let dependencies: Vec<FoundDependency> = self
            .raw
            .into_iter()
            .zip(keep)
            .filter_map(|(d, k)| k.then_some(d))
            .collect();
        self.counts.emitted = dependencies.len();
        self.counts.templated = dependencies.iter().filter(|d| d.spec.templated).count();
        DependencyExtraction {
            dependencies,
            locators: self.locators,
            counts: self.counts,
            truncated,
        }
    }
}

/// Equal in everything but `via`/`location` (what `edge_key` cannot tell apart).
fn same_declaration(a: &FoundDependency, b: &FoundDependency) -> bool {
    a.target_type == b.target_type
        && a.spec.constraint == b.spec.constraint
        && a.spec.role == b.spec.role
        && a.spec.optional == b.spec.optional
        && a.spec.templated == b.spec.templated
}

/// The emission gate (review round 9): whether a dependency about to be emitted
/// could carry credential material in its recorded `path` or its `location`
/// (= `spec.via`). Applied in [`Collector::candidate`] to every arm, literal and
/// templated, after the arm's own checks, so no shape-specific rule is needed:
///
/// * the location may carry credentials ([`location_may_carry_credentials`]);
/// * the path is [`credential_shaped`] (userinfo, signed-URL markers, a credential
///   `key=value` pair such as `lib/token=x`, `a@{{ v }}&sig=x` or
///   `lib/{{ x }}_api_key=x`, PEM, JWT; percent-encoded forms included);
/// * the path, or any round of its percent-decoding, holds a **nested URI**: a
///   `://` that is not the single leading `<scheme>://`
///   (`noetl://peer/lib/https://admin:pw@host/x`, `lib/https://x`);
/// * or it holds a `?` or `&` and is not a **literal** (untemplated) valid
///   [`CatalogPath`]. A literal catalog path may carry them (`lib/report?view=full`;
///   a credential-shaped query was refused above); a peer reference, a template
///   (`lib/{{ x }}?view=full`, although `CatalogPath` would accept that text) or an
///   alias that is not a catalog path is refused, conservatively.
fn may_carry_credentials(path: &str, location: &str) -> bool {
    if location_may_carry_credentials(location) || credential_shaped(path) {
        return true;
    }
    let views = percent_views(path);
    let literal_catalog_path = !is_templated(path) && CatalogPath::parse(path).is_ok();
    views.iter().any(|v| has_nested_uri(v))
        || (views.iter().any(|v| v.contains(['?', '&'])) && !literal_catalog_path)
}

/// The emission gate for a locator that [`Locator::parse`] accepted: its location
/// may carry credentials ([`location_may_carry_credentials`]), its text is
/// [`credential_shaped`], or its text (in any percent-decoding) holds a nested URI
/// (`https://safe/x?next=https://admin:pw@host/x`). A locator's own query is kept.
fn locator_may_carry_credentials(text: &str, location: &str) -> bool {
    location_may_carry_credentials(location)
        || credential_shaped(text)
        || percent_views(text).iter().any(|v| has_nested_uri(v))
}

/// Whether a location, or a raw step / tool name it is formatted from, may carry
/// credential material: it is [`credential_shaped`], or it holds a `://` in any
/// percent-decoding (no location this crate formats carries one).
fn location_may_carry_credentials(text: &str) -> bool {
    credential_shaped(text) || percent_views(text).iter().any(|v| v.contains("://"))
}

/// Whether `text` is credential-shaped: [`refuse_inline_credentials`] refuses it, or,
/// in any round of its percent-decoding, some `key=` in it names a credential key.
///
/// The key is the run of ASCII `[A-Za-z0-9_-]` right before each `=`, so a quote, a
/// space, a `/`, a `.` and the template braces `{{` / `}}` all end it: the formatted
/// location `workflow step "api_key=hunter2"` yields `api_key`, which a whole-text
/// check reads as the key `workflow step "api_key` and misses. The run and each of its
/// suffixes after a `_` or `-` are tried (`_api_key` → `api_key`, `key`), each as a
/// `key=x` path segment, so [`refuse_inline_credentials`] decides by its own lists
/// (exact names such as `api_key`, `sig`, `pwd`, `auth`, and the `…token` /
/// `…secret` / `…password` suffixes). Over-refusing a name such as `monkey_auth=1` is
/// the safe direction.
fn credential_shaped(text: &str) -> bool {
    if refuse_inline_credentials(text).is_err() {
        return true;
    }
    let key_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    percent_views(text).iter().any(|view| {
        let lower = view.to_ascii_lowercase();
        lower.match_indices('=').any(|(eq, _)| {
            let before = &lower[..eq];
            let start = before
                .char_indices()
                .rev()
                .find(|&(_, c)| !key_char(c))
                .map_or(0, |(i, c)| i + c.len_utf8());
            let key = &before[start..];
            std::iter::once(0)
                .chain(key.match_indices(['_', '-']).map(|(i, _)| i + 1))
                .any(|i| names_credential_key(&key[i..]))
        })
    })
}

/// Whether [`refuse_inline_credentials`] refuses `key` as the key of a `key=value`
/// path segment (its exact names and suffixes). An empty key names nothing.
fn names_credential_key(key: &str) -> bool {
    !key.is_empty() && refuse_inline_credentials(&format!("{key}=x")).is_err()
}

/// Whether `s` holds a `://` other than one leading `<scheme>://` (a non-empty
/// ASCII `[A-Za-z0-9+.-]` scheme).
fn has_nested_uri(s: &str) -> bool {
    let Some(i) = s.find("://") else {
        return false;
    };
    let scheme = &s[..i];
    let leading = !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    !leading || s[i + 3..].contains("://")
}

/// `s` and up to three rounds of its percent-decoding (stopping at a fixpoint), as
/// [`refuse_inline_credentials`] inspects them.
fn percent_views(s: &str) -> Vec<String> {
    fn hex(b: u8) -> Option<u8> {
        (b as char).to_digit(16).map(|d| d as u8)
    }
    let mut views = vec![s.to_string()];
    for _ in 0..3 {
        let b = views.last().expect("non-empty").as_bytes();
        let mut out = Vec::with_capacity(b.len());
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                    out.push((h << 4) | l);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        let next = String::from_utf8_lossy(&out).into_owned();
        if views.last().is_some_and(|v| *v == next) {
            break;
        }
        views.push(next);
    }
    views
}

// ---------------------------------------------------------------------- field reading

fn is_templated(s: &str) -> bool {
    s.contains("{{")
}

/// A key's value, with an explicit YAML `null` read as absent.
fn present<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.get(key).filter(|x| !x.is_null())
}

/// A scalar field as reference text.
enum Field {
    Absent,
    Text(String),
    /// Present but not something this field can hold.
    Invalid,
}

/// A string field: a string, else [`Field::Invalid`].
fn string_field(v: Option<&Value>) -> Field {
    match v {
        None => Field::Absent,
        Some(Value::String(s)) => Field::Text(s.clone()),
        Some(_) => Field::Invalid,
    }
}

/// A version field: a string, or a non-negative integer as its decimal text
/// (noetl/tools `PlaybookConfig.version` is an integer). A negative or fractional
/// number, a bool or a collection is [`Field::Invalid`].
fn version_field(v: Option<&Value>) -> Field {
    match v {
        None => Field::Absent,
        Some(Value::String(s)) => Field::Text(s.clone()),
        Some(Value::Number(n)) => match n.as_u64() {
            Some(u) => Field::Text(u.to_string()),
            None => Field::Invalid,
        },
        Some(_) => Field::Invalid,
    }
}

/// A §2.2 selector as a [`Constraint`]. `None` when the class has no constraint form.
fn selector_constraint(sel: VersionSelector) -> Option<Constraint> {
    Some(match sel {
        VersionSelector::Latest => Constraint::Any,
        VersionSelector::Revision(r) => Constraint::Revision(r.get()),
        VersionSelector::Semver(v) => {
            // An exact semver is the range `=v`, build metadata dropped (build
            // metadata has no precedence, ADR-2; a lock root does the same).
            let mut exact = format!("={}.{}.{}", v.major, v.minor, v.patch);
            if !v.pre.is_empty() {
                exact.push('-');
                exact.push_str(v.pre.as_str());
            }
            match VersionSelector::parse(&exact) {
                Ok(VersionSelector::Range(req)) => Constraint::Semver(req),
                _ => return None,
            }
        }
        VersionSelector::Range(req) => Constraint::Semver(req),
        VersionSelector::Tag(t) => Constraint::Tag(t),
        VersionSelector::Digest(d) => Constraint::Digest(d),
    })
}

/// A version text classified by the §2.2 grammar. `None` is ambiguous.
fn version_constraint(text: &str) -> Option<Constraint> {
    selector_constraint(VersionSelector::parse(text).ok()?)
}

/// A literal reference: the target path, the selector written inline after `@`
/// (`None` when there is none), and the **path portion** of the text (without its
/// selector), which is what the playbook file rule ([`names_a_file`]) reads.
struct Literal {
    path: String,
    inline: Option<Constraint>,
    path_part: String,
    /// A `noetl://` remote peer reference (only a `playbook` target may be one).
    peer: bool,
}

/// Whether a target type may name a `noetl://` remote peer. Only a child playbook (and
/// an agent `tools[].playbook`, the same target) calls a peer; a WASM plugin or an MCP
/// server is resolved in the local catalog, so a peer reference there is ambiguous.
fn peer_allowed(target_type: &str) -> bool {
    target_type == "playbook"
}

/// Read a literal (non-templated) reference text. `None` is ambiguous: not a
/// canonical catalog path (with an optional §2.2 selector and no `#` expectation),
/// and not a `noetl://` peer reference.
///
/// The optional `catalog://` prefix is §2.2 reference syntax: `ref = [ "catalog://" ]
/// ( path [ "@" selector ] | digest ) [ "#" digest ]` (`catalog-model/src/ids.rs:11`;
/// `CATALOG_SCHEME_PREFIX`, ids.rs:81-83: "Parsed and dropped: the canonical
/// rendering never carries it"; `parse_ref` parses it as a [`catalog_model::CatalogRef`],
/// ids.rs:1188-1190). So `catalog://lib/a@3` is the catalog path `lib/a` at revision 3,
/// exactly as `lib/a@3` is, and a `catalog://` that wraps another URI is refused.
fn literal_target(text: &str) -> Option<Literal> {
    match parse_ref(text).ok()? {
        ParsedRef::Catalog(r) => {
            if r.expect.is_some() {
                return None;
            }
            let path = r.path?.to_string();
            let inline = if text.contains('@') {
                Some(selector_constraint(r.selector)?)
            } else {
                None
            };
            Some(Literal {
                path_part: path.clone(),
                path,
                inline,
                peer: false,
            })
        }
        // A peer reference is kept verbatim; the catalog never resolves it (§2.2). Its
        // `@…` is a selector the *peer* resolves, so it is not classified here; it is
        // still an inline selector (`Some(Any)`), so a `version` / `digest` field on
        // top of it is ambiguous like `a/b@3` + `version`. An `@` or `:` in the
        // authority (userinfo, `noetl://admin:pw@peer/a/b`) is never a selector: the
        // whole peer is ambiguous and never emitted ([`peer_may_carry_credentials`],
        // which also runs [`refuse_inline_credentials`]). A `#sha256:…`
        // expectation fragment counts too: a field on top of it would be a second
        // integrity expectation that may disagree (as a catalog ref with a `#` is
        // ambiguous above). The text is recorded **trimmed**, as `parse_ref` reads it,
        // so `" noetl://p/a"` is the peer `noetl://p/a`
        // ([`FoundDependency::declared_dep`] classifies it). Whitespace, control or
        // format characters inside it are ambiguous ([`peer_chars_ok`]), as for a
        // templated peer.
        ParsedRef::Source(s) if s.scheme() == "noetl" => {
            let trimmed = text.trim();
            if !peer_chars_ok(trimmed) || peer_may_carry_credentials(trimmed) {
                return None;
            }
            let path_part = split_selector(trimmed, true).map_or(trimmed, |(p, _)| p);
            Some(Literal {
                path: trimmed.to_string(),
                inline: (trimmed.contains('@') || s.expect().is_some()).then_some(Constraint::Any),
                path_part: path_part.to_string(),
                peer: true,
            })
        }
        // Any other source URI (`gs://`, `db://`, …) names content outside the
        // catalog: not a catalog dependency.
        ParsedRef::Source(_) => None,
    }
}

/// Whether the **path portion** of a playbook reference (the text without its
/// selector) names a **file** (`gmail/list_unread.yaml`): a `.yaml` / `.yml` suffix.
/// Never read on the selector, so `lib/child@prod.yaml` (the §2.2 tag `prod.yaml`) is
/// not a file. Whether such a binding maps to a catalog path is an owner item; until
/// then it is ambiguous.
fn names_a_file(path_part: &str) -> bool {
    let lower = path_part.trim_end().to_ascii_lowercase();
    lower.ends_with(".yaml") || lower.ends_with(".yml")
}

/// The byte offsets of every `@` **outside** template braces (`{{ … }}`), and whether
/// a `/` outside braces follows the last of them. An `@` inside `{{ … }}` is template
/// text (`{{ a@b }}`), never a selector separator.
fn bare_ats(text: &str) -> (Vec<usize>, bool) {
    let b = text.as_bytes();
    let (mut depth, mut i) = (0usize, 0usize);
    let mut ats = Vec::new();
    let mut slash_after_last = false;
    while i < b.len() {
        if b[i..].starts_with(b"{{") {
            depth += 1;
            i += 2;
            continue;
        }
        if depth > 0 && b[i..].starts_with(b"}}") {
            depth -= 1;
            i += 2;
            continue;
        }
        if depth == 0 {
            match b[i] {
                b'@' => {
                    ats.push(i);
                    slash_after_last = false;
                }
                b'/' => slash_after_last = true,
                _ => {}
            }
        }
        i += 1;
    }
    (ats, slash_after_last)
}

/// Split a reference text at its **last `@` outside template braces** into (path
/// part, selector part). `None` when there is no such `@`.
///
/// For a `noetl://` peer (`peer: true`) the `@` is a selector only when no `/`
/// follows it: no §2.2 selector contains a `/`, so in `noetl://user@peer/a/b` the
/// `@` is userinfo (and such a peer is refused before it is ever split,
/// [`peer_may_carry_credentials`]). For a catalog reference the last bare `@` is
/// always the split (a second one left in the path part makes it invalid).
fn split_selector(text: &str, peer: bool) -> Option<(&str, &str)> {
    let (ats, slash_after_last) = bare_ats(text);
    let at = *ats.last()?;
    if peer && slash_after_last {
        return None;
    }
    Some((&text[..at], &text[at + 1..]))
}

/// Validate the **literal parts** of a templated reference text, and return the text
/// to record (`None` is ambiguous). `field_present`: a `version` / `digest` field is
/// set too.
///
/// * An optional `catalog://` prefix (§2.2, see [`literal_target`]) is dropped, as a
///   literal one is, so `catalog://{{ ctx.path }}` records `{{ ctx.path }}`; a
///   `catalog://` that wraps another URI is ambiguous.
/// * A literal non-`noetl` scheme (`gs://{{ b }}/x`) names content outside the
///   catalog: ambiguous. A scheme is read at the first `://` **outside** `{{ … }}`
///   only ([`find_outside_braces`]); a literal `/` before it is ambiguous.
/// * A templated scheme (`{{ s }}://p/a`, `gs{{ x }}://p/a`) is ambiguous: it may
///   render a peer, a locator or any other scheme, and which one is never guessed.
/// * A literal `noetl://` scheme is a remote peer: ambiguous unless the target is a
///   `playbook` ([`peer_allowed`]) and its fixed fragments can form a well-formed
///   `noetl://` source ([`templated_peer_ok`]: `noetl:///{{ x }}` is ambiguous).
/// * The text is split at its last `@` outside `{{ … }}` ([`split_selector`]). A
///   selector part that is literal must pass the §2.2 grammar (`{{ x }}@2.0` is
///   ambiguous); a peer's selector is the peer's to resolve and is not classified,
///   as for a literal peer. With a field too there may be two selectors: ambiguous
///   on any `@` in the text, conservatively, even one inside `{{ … }}` (`{{ a@b }}`
///   with `version: 3`) and as for a literal peer's userinfo.
/// * A path part that is literal must be accepted by [`literal_target`] with no
///   inline selector of its own (`Bad Path@{{ v }}` is ambiguous); a templated path
///   part must not hold a second bare `@`. An `mcp` path part that is literal must
///   be an `mcp/…` path ([`mcp_ref`]'s rule), and a playbook path part must not name a
///   file ([`names_a_file`]).
/// * A catalog path part that is templated must have **fixed fragments** that some
///   rendering could make a canonical path ([`fixed_fragments_can_be_canonical`]):
///   `Bad Path/{{ x }}` is ambiguous (its namespace is fixed and holds a space),
///   `{{ a }}/b` and `lib/{{ x }}` are not.
///
/// The text is read and recorded **trimmed** (§2.2: `parse_ref` trims a reference),
/// so `" {{ x }}"` and `"{{ x }}"` are one target.
fn templated_target(target_type: &str, text: &str, field_present: bool) -> Option<String> {
    let trimmed = text.trim();
    let (body, prefixed) = match trimmed.strip_prefix(CATALOG_SCHEME_PREFIX) {
        Some(rest) => (rest, true),
        None => (trimmed, false),
    };
    let mut peer = false;
    // Only a `://` **outside** `{{ … }}` is a scheme separator: in `Bad Path/{{ x |
    // default('a://b') }}` it is template text, and the path checks below apply.
    if find_outside_braces(body, "://").is_some() {
        // `CatalogRef::parse`: "a catalog:// reference cannot wrap another URI".
        if prefixed {
            return None;
        }
        // Only the literal scheme `noetl` is a peer. A templated scheme (`{{ s
        // }}://p/a`, `gs{{ x }}://p/a`) may render a peer, a source locator or any
        // other scheme: which one is not this crate's guess, so it is ambiguous. Any
        // other literal scheme (`gs://{{ b }}/x`), or a literal `/` before the `://`
        // (not a scheme; as a catalog path an empty segment), is ambiguous too.
        // The first bare `://` is the one right after a literal `noetl`.
        if !body.starts_with("noetl://") {
            return None;
        }
        // A peer is meaningful for a `playbook` target only ([`peer_allowed`]), and
        // its fixed fragments must be able to form a well-formed `noetl://` source.
        if !peer_allowed(target_type) || !templated_peer_ok(body, field_present) {
            return None;
        }
        peer = true;
    }
    // A field plus **any** `@` in the text, even one inside `{{ … }}` (`{{ a@b }}`
    // with `version: 3`), is ambiguous: whether the rendered text carries a selector
    // of its own is not this crate's guess.
    if field_present && body.contains('@') {
        return None;
    }
    let (ats, slash_after_last) = bare_ats(body);
    // In a catalog reference a bare `/` after the last bare `@` puts a `/` in the
    // selector (no §2.2 selector has one) or an `@` in the path: invalid either way.
    if !peer && !ats.is_empty() && slash_after_last {
        return None;
    }
    let (path_part, selector) = match split_selector(body, peer) {
        Some((p, s)) => (p, Some(s)),
        None => (body, None),
    };
    if let Some(sel) = selector {
        if !is_templated(sel) && !peer {
            version_constraint(sel)?;
        }
    }
    if is_templated(path_part) {
        if !peer && !bare_ats(path_part).0.is_empty() {
            return None;
        }
        if target_type == "playbook" && names_a_file(path_part) {
            return None;
        }
        if !peer && !fixed_fragments_can_be_canonical(target_type, path_part) {
            return None;
        }
    } else {
        let lit = literal_target(path_part)?;
        if lit.peer && !peer_allowed(target_type) {
            return None;
        }
        // A peer path part's `@` is userinfo (the split took any selector); a
        // catalog path part with an `@` would be a second selector.
        if lit.inline.is_some() && !peer {
            return None;
        }
        if target_type == "playbook" && names_a_file(&lit.path_part) {
            return None;
        }
        if target_type == "mcp" && !is_mcp_path(&lit.path) {
            return None;
        }
    }
    Some(body.to_string())
}

/// Whether a `noetl://` peer text (trimmed, literal or templated) may carry inline
/// credentials, so it must never be emitted (a peer is recorded verbatim):
///
/// * its **authority** (the text after `noetl://` up to the first `/` or `#` outside
///   `{{ … }}`, template text included) contains `@` or `:`: userinfo
///   (`noetl://admin:hunter2@peer/lib/a`, `noetl://user@peer/lib/a`) or a port-like
///   `host:…`. Userinfo takes precedence over an inline selector: `noetl://peer@3`
///   (no path) is refused too, never read as a selector;
/// * or [`refuse_inline_credentials`] refuses it (userinfo, signed-URL markers,
///   credential-bearing `key=value` segments, PEM markers, JWTs).
///
/// Conservative: such a peer is ambiguous, never trimmed into a "clean" one.
fn peer_may_carry_credentials(text: &str) -> bool {
    let Some(rest) = text.strip_prefix("noetl://") else {
        return false;
    };
    let location = split_outside_braces(rest, '/')[0];
    let authority = split_outside_braces(location, '#')[0];
    authority.contains(['@', ':']) || refuse_inline_credentials(text).is_err()
}

/// Whether a `noetl://` peer text holds no whitespace, control or Unicode format
/// character. A peer is recorded verbatim (trimmed), so such a character would be
/// part of the instance name or path; conservatively, it is ambiguous.
fn peer_chars_ok(text: &str) -> bool {
    !text
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || is_format_char(c))
}

/// Whether a **templated** `noetl://` peer text (`body`, trimmed, starting literally
/// with `noetl://`) could render to a well-formed `noetl://` source
/// ([`SourceRef::parse`]'s rules), judged only on its fixed fragments:
///
/// * no literal whitespace, control or format character ([`peer_chars_ok`]), and no
///   more literal bytes than [`MAX_REF_BYTES`];
/// * a literal `#` outside `{{ … }}` starts the expectation fragment (`SourceRef`
///   reads after the **last** `#`): the text after the last one must be literal and
///   a `sha256:` digest, and a `version` / `digest` field on top of it is ambiguous
///   (two integrity expectations, as for a literal peer);
/// * the authority (the location up to its first `/` outside `{{ … }}`) must not be a
///   fixed empty text: `noetl:///{{ x }}` and `noetl://#…` never render a source.
///
/// A templated authority or path is accepted (`noetl://{{ peer }}/a`): a rendering
/// may still fix it. An `@` selector is the peer's to resolve, as for a literal peer.
fn templated_peer_ok(body: &str, field_present: bool) -> bool {
    let Some(rest) = body.strip_prefix("noetl://") else {
        return false;
    };
    if peer_may_carry_credentials(body) {
        return false;
    }
    let literal = literal_text(body);
    if !peer_chars_ok(&literal) || literal.len() > MAX_REF_BYTES {
        return false;
    }
    let hashes = split_outside_braces(rest, '#');
    let location = match hashes.as_slice() {
        [_] => rest,
        [.., frag] => {
            if field_present || is_templated(frag) || Digest::parse(frag).is_err() {
                return false;
            }
            &rest[..rest.len() - frag.len() - 1]
        }
        [] => return false,
    };
    let authority = split_outside_braces(location, '/')[0];
    !authority.is_empty()
}

/// Whether a **templated** catalog path part (`lib/{{ x }}`, `{{ a }}/b`) could
/// render to a canonical [`CatalogPath`], judged only on what no rendering can change
/// (`catalog-model/src/ids.rs` `validate_path`). A template may render to any text,
/// `/` included, so only these are certain:
///
/// * a literal character the path grammar never allows anywhere: a control or
///   Unicode format character, `@` (checked by the caller), `#`, `%`, `\`;
/// * more literal bytes than [`MAX_PATH_BYTES`];
/// * a **fixed segment** (between two literal `/`, or a string end, with no template
///   in it) that is empty (a leading, trailing or doubled `/`), `.` or `..`, or that
///   starts or ends with whitespace;
/// * a templated segment whose literal text before its first `{{` starts with
///   whitespace, or whose literal text after its last `}}` ends with it (the rendered
///   segment starts / ends with that character whatever the template renders);
/// * the **namespace**: when the first segment is fixed, it must be ASCII
///   `[A-Za-z0-9_.-]+` (and `mcp` for an `mcp` target, [`mcp_ref`]'s rule); when it
///   is templated, its literal text before the first `{{` is certainly in the
///   namespace and must be ASCII `[A-Za-z0-9_.-]` too (and a prefix of `mcp` for an
///   `mcp` target).
///
/// Anything a rendering could still fix is accepted (`{{ a }}/b`, `lib/{{ x }}`,
/// `{{ x }}` alone, which may render `a/b`).
fn fixed_fragments_can_be_canonical(target_type: &str, path_part: &str) -> bool {
    let literal = literal_text(path_part);
    if literal
        .chars()
        .any(|c| c.is_control() || is_format_char(c) || matches!(c, '@' | '#' | '%' | '\\'))
    {
        return false;
    }
    if literal.len() > MAX_PATH_BYTES {
        return false;
    }
    let ns_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let segments = split_outside_braces(path_part, '/');
    for (i, seg) in segments.iter().enumerate() {
        if is_templated(seg) {
            let head = &seg[..seg.find("{{").unwrap_or(0)];
            let tail = seg.rfind("}}").map_or("", |j| &seg[j + 2..]);
            if head.starts_with(char::is_whitespace) || tail.ends_with(char::is_whitespace) {
                return false;
            }
            if i == 0 && !head.chars().all(ns_char) {
                return false;
            }
            // The rendered namespace starts with `head`, so for an `mcp` target it
            // must be a prefix of `mcp` (`m{{ x }}/a` may be, `bad{{ x }}/srv` and
            // `kubernetes-{{ env }}` never are). Only the head is certain: a template
            // may render a `/`, so the text after it may fall outside the namespace.
            if i == 0 && target_type == "mcp" && !"mcp".starts_with(head) {
                return false;
            }
        } else {
            if seg.is_empty() || *seg == "." || *seg == ".." {
                return false;
            }
            if seg.starts_with(char::is_whitespace) || seg.ends_with(char::is_whitespace) {
                return false;
            }
            if i == 0 && (!seg.chars().all(ns_char) || (target_type == "mcp" && *seg != "mcp")) {
                return false;
            }
        }
    }
    true
}

/// The text outside template braces (`{{ … }}`), concatenated.
fn literal_text(text: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if rest.starts_with("{{") {
            depth += 1;
            rest = &rest[2..];
        } else if depth > 0 && rest.starts_with("}}") {
            depth -= 1;
            rest = &rest[2..];
        } else {
            if depth == 0 {
                out.push(c);
            }
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

/// The byte offset of the first `pat` that starts **outside** template braces
/// (`{{ … }}`), if any.
fn find_outside_braces(text: &str, pat: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("{{") {
            depth += 1;
            i += 2;
            continue;
        }
        if depth > 0 && rest.starts_with("}}") {
            depth -= 1;
            i += 2;
            continue;
        }
        if depth == 0 && rest.starts_with(pat) {
            return Some(i);
        }
        i += rest.chars().next().expect("not at the end").len_utf8();
    }
    None
}

/// Split `text` at every `sep` outside template braces (`{{ … }}`).
fn split_outside_braces(text: &str, sep: char) -> Vec<&str> {
    let mut parts = Vec::new();
    let (mut depth, mut start) = (0usize, 0usize);
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if rest.starts_with("{{") {
            depth += 1;
            i += 2;
            continue;
        }
        if depth > 0 && rest.starts_with("}}") {
            depth -= 1;
            i += 2;
            continue;
        }
        let c = rest.chars().next().expect("not at the end");
        if depth == 0 && c == sep {
            parts.push(&text[start..i]);
            start = i + c.len_utf8();
        }
        i += c.len_utf8();
    }
    parts.push(&text[start..]);
    parts
}

/// One selector written in two places (`version` and `args.version`): equal values
/// are one selector; different values, or an invalid one, are [`Field::Invalid`]
/// (ambiguous: which one the server honours is not this crate's guess).
fn merge(a: Field, b: Field) -> Field {
    match (a, b) {
        (Field::Absent, x) | (x, Field::Absent) => x,
        (Field::Text(x), Field::Text(y)) if x == y => Field::Text(x),
        _ => Field::Invalid,
    }
}

/// The shared reference rule of every non-credential arm: `text` is the selected
/// reference, `version` / `digest` the optional selector fields.
///
/// ⚠ Order matters: every **literal** part is validated before templating is
/// considered, so a templated part never excuses an invalid literal one (an inline
/// selector plus a field, a literal version or digest outside the grammar, a literal
/// path that is not a catalog target, a playbook file path) — including the literal
/// parts **inside** a templated reference text ([`templated_target`]).
fn reference(target_type: &'static str, text: &Field, version: &Field, digest: &Field) -> Outcome {
    let text = match text {
        Field::Text(t) => t,
        Field::Absent | Field::Invalid => return Outcome::Ambiguous,
    };
    let (v, d) = match (version, digest) {
        (Field::Invalid, _) | (_, Field::Invalid) => return Outcome::Ambiguous,
        // Two selectors: which one the server honours is not this crate's guess.
        (Field::Text(_), Field::Text(_)) => return Outcome::Ambiguous,
        (Field::Text(v), Field::Absent) => (Some(v), None),
        (Field::Absent, Field::Text(d)) => (None, Some(d)),
        (Field::Absent, Field::Absent) => (None, None),
    };
    let field_present = v.is_some() || d.is_some();

    // 1. The selector field, when written literally, must pass the grammar.
    let field = match (v, d) {
        (Some(s), None) | (None, Some(s)) if is_templated(s) => None,
        (Some(v), None) => match version_constraint(v) {
            Some(c) => Some(c),
            None => return Outcome::Ambiguous,
        },
        (None, Some(d)) => match Digest::parse(d) {
            Ok(d) => Some(Constraint::Digest(d)),
            Err(_) => return Outcome::Ambiguous,
        },
        // `(None, None)`; two selectors were refused above.
        _ => None,
    };

    // 2. The reference text: its literal parts, templated or not.
    let target = if is_templated(text) {
        match templated_target(target_type, text, field_present) {
            Some(written) => Err(written),
            None => return Outcome::Ambiguous,
        }
    } else {
        let Some(lit) = literal_target(text) else {
            return Outcome::Ambiguous;
        };
        // A `noetl://` peer is meaningful for a `playbook` target only.
        if lit.peer && !peer_allowed(target_type) {
            return Outcome::Ambiguous;
        }
        // The file rule reads the path portion only, never the selector.
        if target_type == "playbook" && names_a_file(&lit.path_part) {
            return Outcome::Ambiguous;
        }
        // A selector both inline and in a field (templated or not).
        if lit.inline.is_some() && field_present {
            return Outcome::Ambiguous;
        }
        Ok(lit)
    };

    // `target` is `Err(text to record)` for a templated reference text, `Ok(literal)`
    // otherwise.
    let field_templated = [v, d].into_iter().flatten().any(|s| s.contains("{{"));
    let mut written = match target {
        Err(written) => written,
        // A literal path with a templated field: the path as the literal maps it (a
        // `catalog://` prefix dropped), plus the field text below.
        Ok(lit) if field_templated => lit.path,
        // 3. Literal throughout.
        Ok(lit) => {
            return Outcome::Emit {
                target_type,
                path: lit.path,
                constraint: field.or(lit.inline).unwrap_or(Constraint::Any),
                templated: false,
            };
        }
    };

    // 4. Templated: recorded as written (each part trimmed), `Any`.
    for s in [v, d].into_iter().flatten() {
        written.push('@');
        written.push_str(s.trim());
    }
    Outcome::Emit {
        target_type,
        path: written,
        constraint: Constraint::Any,
        templated: true,
    }
}

// --------------------------------------------------------------------------- the arms

/// Every arm that reads one tool position.
fn tool_arms(step: Option<&str>, tool: &Value, c: &mut Collector) {
    if tool.as_mapping().is_none() {
        return;
    }
    let tool_name = tool.get("name").and_then(Value::as_str);
    // The emission gate reads the raw names too: formatting quotes them
    // (`workflow step "api_key=hunter2"`), which can hide an exact-name key.
    c.names_refused = [step, tool_name]
        .into_iter()
        .flatten()
        .any(location_may_carry_credentials);
    let base = Via::PlaybookTool {
        step: step.unwrap_or("<unnamed>").to_string(),
        tool: tool_name.map(str::to_string),
    }
    .location();
    let kind = tool
        .get("kind")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .unwrap_or_default();

    if REFERENCING_TOOL_KINDS.contains(&kind.as_str()) {
        child_playbook(tool, &base, c);
    }
    match kind.as_str() {
        "wasm" => wasm_plugin(tool, &base, c),
        "mcp" => mcp_server(tool, &base, c),
        "agent" => agent_tools(tool, &base, c),
        _ => {}
    }
    tool_credential(tool, &base, c);
    locators(tool, &kind, &base, c);
    c.names_refused = false;
}

/// **Child playbook.** `kind: playbook` (and the retired plural `playbooks`, which
/// [`crate::find_references`] also reads) with `path` or `catalog_id` at the top
/// level and/or under `args`; optional `version` and `digest`.
///
/// Evidence: noetl/tools `src/tools/playbook.rs` `PlaybookConfig {path, catalog_id,
/// version, args, remote, digest}`; noetl/docs `reference/playbook/steps/playbook.md`
/// ("`path` or `catalog_id` … `version` picks a version"); design §4.1 row 1 and §2.6
/// (`args.catalog_id: "{{ … }}"`).
///
/// ⚠ **Both holders are read, and neither wins.** Upstream `args` is the child's
/// *workload* (playbook.md: "`input` / `args` / `payload` — the child's workload"),
/// so an `args.path` next to a `path` may be a payload field or a second reference;
/// which one the server honours is not this crate's guess. So: a target in one
/// holder only is that reference; the **same** target (same field, equal value; two
/// strings compared trimmed, so `" lib/a"` and `"lib/a"` agree) in both is one
/// reference (location: the top-level field); **different** targets are
/// one ambiguous candidate.
///
/// The selector follows the same rule. The top-level `version` / `digest` are always
/// read; `args.version` / `args.digest` are read too when `args` names the child (it
/// holds `path` or `catalog_id`), and a selector in both places is one selector if
/// the values are equal and ambiguous if they differ (an exact text comparison, so
/// `3` and `"3"` agree). When only the top level names the child, `args.version` is
/// workload and not read.
fn child_playbook(tool: &Value, base: &str, c: &mut Collector) {
    let args = tool.get("args");
    let top = child_target(tool);
    let in_args = args.and_then(child_target);
    let args_names_child = in_args.is_some();
    let role = DepRole::ChildPlaybook;
    let (target, prefix) = match (top, in_args) {
        // No reference field at all: malformed, and not a candidate (as in
        // `find_references`, extraction never judges a document).
        (None, None) => return,
        (Some(t), None) => (t, ""),
        (None, Some(a)) => (a, "args."),
        (Some(t), Some(a)) if t.same_as(&a) => (t, ""),
        // Named by the fields that conflict, e.g. `catalog_id|args.catalog_id`.
        (Some(t), Some(a)) => {
            let at = format!("{base}, {}|args.{}", t.field(), a.field());
            c.candidate(at, role, Outcome::Ambiguous);
            return;
        }
    };
    let at = |field: &str| format!("{base}, {prefix}{field}");
    let selector = |key: &str, read: fn(Option<&Value>) -> Field| -> Field {
        let own = read(present(tool, key));
        match args {
            Some(a) if args_names_child => merge(own, read(present(a, key))),
            _ => own,
        }
    };
    match target {
        ChildTarget::Conflicting => c.candidate(at("path+catalog_id"), role, Outcome::Ambiguous),
        ChildTarget::CatalogId(_) => {
            c.candidate(at("catalog_id"), role, Outcome::CatalogIdUnmapped)
        }
        ChildTarget::Path(p) => {
            let outcome = reference(
                "playbook",
                &string_field(Some(p)),
                &selector("version", version_field),
                &selector("digest", string_field),
            );
            c.candidate(at("path"), role, outcome);
        }
    }
}

/// The child reference one holder (the tool, or its `args`) names.
#[derive(PartialEq)]
enum ChildTarget<'a> {
    Path(&'a Value),
    CatalogId(&'a Value),
    /// Both `path` and `catalog_id`.
    Conflicting,
}

impl ChildTarget<'_> {
    /// The field(s) this target was read from, for a location.
    fn field(&self) -> &'static str {
        match self {
            ChildTarget::Path(_) => "path",
            ChildTarget::CatalogId(_) => "catalog_id",
            ChildTarget::Conflicting => "path+catalog_id",
        }
    }

    /// Whether two holders name the **same** target: the same field, and equal
    /// values. Two strings are compared **trimmed** (a reference is read trimmed,
    /// §2.2), so `path: " lib/a"` and `args.path: "lib/a"` are one target; any other
    /// values are compared exactly.
    fn same_as(&self, other: &Self) -> bool {
        fn same(a: &Value, b: &Value) -> bool {
            match (a.as_str(), b.as_str()) {
                (Some(x), Some(y)) => x.trim() == y.trim(),
                _ => a == b,
            }
        }
        match (self, other) {
            (ChildTarget::Path(a), ChildTarget::Path(b))
            | (ChildTarget::CatalogId(a), ChildTarget::CatalogId(b)) => same(a, b),
            (ChildTarget::Conflicting, ChildTarget::Conflicting) => true,
            _ => false,
        }
    }
}

fn child_target(m: &Value) -> Option<ChildTarget<'_>> {
    match (present(m, "path"), present(m, "catalog_id")) {
        (None, None) => None,
        (Some(p), None) => Some(ChildTarget::Path(p)),
        (None, Some(id)) => Some(ChildTarget::CatalogId(id)),
        (Some(_), Some(_)) => Some(ChildTarget::Conflicting),
    }
}

/// **WASM plugin.** `kind: wasm` with `plugin: {path, version, entry}`; `entry` goes
/// into the location only, and only when it is a plain identifier
/// ([`is_plain_entry`]). The local `module:` form names a file next to the
/// playbook, not a catalog entity, and is not a candidate; both `module` and `plugin`
/// is an error upstream and is ambiguous here.
///
/// Evidence: noetl/docs `cli/wasm.md` ("`plugin: { path, version, entry? }` names a
/// module in the server's plug-in registry … Giving both `module:` and `plugin:` is an
/// error"); design §2.5 ("Worker `plugin:{path,version}` resolves only among
/// `wasm_module` entities") and §4.1 row 2.
fn wasm_plugin(tool: &Value, base: &str, c: &mut Collector) {
    let Some(plugin) = present(tool, "plugin") else {
        return;
    };
    let mut location = format!("{base}, plugin");
    if let Some(entry) = plugin
        .get("entry")
        .and_then(Value::as_str)
        .filter(|e| is_plain_entry(e))
    {
        location.push_str(&format!(" entry {entry:?}"));
    }
    let outcome = if present(tool, "module").is_some() || plugin.as_mapping().is_none() {
        Outcome::Ambiguous
    } else {
        reference(
            "wasm_module",
            &string_field(present(plugin, "path")),
            &version_field(present(plugin, "version")),
            &Field::Absent,
        )
    };
    c.candidate(location, DepRole::WasmPlugin, outcome);
}

/// Longest WASM `entry` copied into a location ([`is_plain_entry`]).
const MAX_ENTRY_BYTES: usize = 64;

/// Whether a WASM `plugin.entry` is a plain identifier: 1..=[`MAX_ENTRY_BYTES`] bytes
/// of ASCII `[A-Za-z0-9_.-]`. Only such an entry is copied into the location (and so
/// into `spec.via`, which is persisted once `DependsOn` writes land); any other entry
/// (control characters, whitespace, a URI, a pasted secret, an overlong text) is
/// omitted from it. The entry never affects the dependency itself.
fn is_plain_entry(entry: &str) -> bool {
    !entry.is_empty()
        && entry.len() <= MAX_ENTRY_BYTES
        && entry
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// **MCP server.** `kind: mcp` with `server: mcp/<path>[@selector]`, the catalog path
/// of a `kind: Mcp` resource. A bare logical name (`server: kubernetes`, which the
/// worker uses for reporting and an environment lookup) is **not** a catalog path and
/// not a candidate; mapping it to `mcp/<name>` would be a guess. A literal that looks
/// like a URI or a path but is not `mcp/…` (`https://…`, `team/x`) is a candidate
/// and ambiguous, never silently dropped.
///
/// Evidence: noetl/docs `operations/ollama_bridge.md` (`server: mcp/ollama`),
/// `architecture/mcp_catalog_architecture.md` (`kind: Mcp` at `path: mcp/kubernetes`),
/// `reference/tools/mcp.md` (`server`: "Logical MCP server name"); design §4.1 row 3.
///
/// A present `server` that is not a string is a candidate and ambiguous. The same
/// rule ([`mcp_ref`]) reads an agent's `tools[].mcp`.
fn mcp_server(tool: &Value, base: &str, c: &mut Collector) {
    let Some(outcome) = mcp_ref(present(tool, "server")) else {
        return;
    };
    c.candidate(format!("{base}, server"), DepRole::McpServer, outcome);
}

/// The MCP reference rule shared by `server:` and an agent's `tools[].mcp`. `None`
/// (not a candidate) when absent, or a literal bare logical name (`kubernetes`,
/// `ollama`): a string that is not `mcp/…`, with or without the §2.2 `catalog://`
/// prefix ([`literal_target`]), judged on the trimmed text (`" mcp/foo "` is a
/// candidate, like `mcp/foo`), and that does not look like a reference
/// ([`looks_like_reference`]). A templated string or an `mcp/…` path goes through
/// [`reference`]; any other present value (a number, a list, a mapping) is
/// ambiguous. A literal `noetl://` peer reference is not a logical name: it is a
/// candidate, and [`reference`] counts it ambiguous (an MCP server is never a remote
/// peer, [`peer_allowed`]). Any other literal that looks like a URI or a path
/// (`https://…`, `catalog://kubernetes`, `/srv/mcp`, `team/x`) is a candidate and
/// ambiguous: it is not a logical name, and not an `mcp/…` catalog path either.
fn mcp_ref(v: Option<&Value>) -> Option<Outcome> {
    let text = match v? {
        Value::String(s) if !is_templated(s) && !is_mcp_path(s) && !is_peer_ref(s) => {
            return looks_like_reference(s).then_some(Outcome::Ambiguous);
        }
        Value::String(s) => Field::Text(s.clone()),
        _ => return Some(Outcome::Ambiguous),
    };
    Some(reference("mcp", &text, &Field::Absent, &Field::Absent))
}

/// Whether a literal MCP value that is not an `mcp/…` path looks like a URI or a
/// path reference rather than a bare logical name: it contains `/` anywhere (which
/// covers `://` and a leading `/`) or `:` anywhere (a scheme-shaped value with no
/// slash, `mcp:foo`, `urn:x`).
fn looks_like_reference(s: &str) -> bool {
    s.contains(['/', ':'])
}

/// Whether a literal reference parses as a `noetl://` peer reference (as
/// [`literal_target`] reads one).
fn is_peer_ref(s: &str) -> bool {
    matches!(parse_ref(s), Ok(ParsedRef::Source(src)) if src.scheme() == "noetl")
}

/// Whether a literal MCP reference is an `mcp/…` path, with or without the §2.2
/// `catalog://` prefix.
/// Read on the **trimmed** text (§2.2: surrounding whitespace is not part of a
/// reference), so `" mcp/foo "` is `mcp/foo`.
fn is_mcp_path(s: &str) -> bool {
    let s = s.trim();
    s.strip_prefix(CATALOG_SCHEME_PREFIX)
        .unwrap_or(s)
        .starts_with("mcp/")
}

/// **Agent tools.** `kind: agent` with `tools: [{playbook: REF} | {mcp: REF}, …]`. The
/// items are read **inside** the agent tool, never as walker positions (PR 16 rule).
///
/// Evidence: noetl/tools `src/tools/agent.rs` (`AgentToolSpec.binding`, "e.g.
/// `playbook: path.yaml`"; the unit test binds `"playbook": "gmail/list_unread.yaml"`);
/// noetl/docs `reference/tools/agent.md` ("A playbook-bound `tools:` entry
/// (`playbook: <path>`)"); design §4.1 row 4 (`playbook:` or `mcp:`).
///
/// `mcp:` follows the `server:` rule ([`mcp_ref`]): `mcp/<path>[@selector]` or
/// templated is a candidate, a logical name (`mcp: kubernetes`) is not, another
/// URI- or path-looking literal (`mcp: team/x`) is a candidate and ambiguous. A
/// `playbook:` naming a file (`gmail/list_unread.yaml`, the upstream unit test's
/// shape) is ambiguous, not a catalog path ([`reference`]; an owner item).
fn agent_tools(tool: &Value, base: &str, c: &mut Collector) {
    let Some(items) = tool.get("tools").and_then(Value::as_sequence) else {
        return;
    };
    for (i, item) in items.iter().enumerate() {
        if item.as_mapping().is_none() {
            continue;
        }
        let (key, outcome) = match (present(item, "playbook"), present(item, "mcp")) {
            (None, None) => continue,
            (Some(_), Some(_)) => {
                c.candidate(
                    format!("{base}, tools[{i}]"),
                    DepRole::AgentTool,
                    Outcome::Ambiguous,
                );
                continue;
            }
            (Some(p), None) => {
                let text = string_field(Some(p));
                let outcome = reference("playbook", &text, &Field::Absent, &Field::Absent);
                ("playbook", outcome)
            }
            (None, Some(m)) => match mcp_ref(Some(m)) {
                Some(outcome) => ("mcp", outcome),
                None => continue,
            },
        };
        let location = format!("{base}, tools[{i}].{key}");
        c.candidate(location, DepRole::AgentTool, outcome);
    }
}

/// **A tool's own credential alias**: a scalar `auth:`, with PR 16's
/// `credential_alias` rule for what is not a candidate (empty or blank) and what is
/// templated, but checked on the **untrimmed** scalar ([`alias_outcome`]). A
/// mapping-form `auth` is an inline credential and is never read; any other present
/// non-string `auth` (a number, a list) is a candidate and ambiguous. A literal alias
/// that is not a plain name is rejected, never emitted.
fn tool_credential(tool: &Value, base: &str, c: &mut Collector) {
    let outcome = match tool.get("auth") {
        None | Some(Value::Null) | Some(Value::Mapping(_)) => return,
        Some(Value::String(raw)) => match alias_outcome(raw) {
            Some(outcome) => outcome,
            None => return,
        },
        Some(_) => Outcome::Ambiguous,
    };
    c.candidate(format!("{base}, auth"), DepRole::Credential, outcome);
}

/// A scalar credential alias, judged on its **original** text (never trimmed first,
/// so `" hunter2 "` cannot pass as `hunter2`):
///
/// * empty or blank → `None`, not a candidate (it names nothing; PR 16's rule);
/// * templated (`{{`) → [`Outcome::CredentialTemplated`] (a binding, not a name;
///   checked before whitespace, since `{{ x }}` contains spaces);
/// * containing whitespace anywhere (leading, trailing, a tab, a newline), `:` or
///   `://` → [`Outcome::CredentialRejected`]: a connection string
///   (`postgres://u:p@h`), a `user:password` pair or a pasted secret, none of which
///   may reach the output;
/// * refused by [`CredentialRef::alias`] (inline secret material such as a JWT, a
///   `token=…` pair or a PEM marker; a control, format or quote character; longer
///   than 256 bytes) → [`Outcome::CredentialRejected`] too (the error, which never
///   echoes the value, is discarded);
/// * otherwise the alias itself, emitted.
fn alias_outcome(raw: &str) -> Option<Outcome> {
    if raw.trim().is_empty() {
        return None;
    }
    if is_templated(raw) {
        return Some(Outcome::CredentialTemplated);
    }
    let plain = !raw.contains("://")
        && !raw.contains(':')
        && !raw.chars().any(char::is_whitespace)
        && CredentialRef::alias(raw).is_ok();
    Some(if plain {
        Outcome::Emit {
            target_type: "credential",
            path: raw.to_string(),
            constraint: Constraint::Any,
            templated: false,
        }
    } else {
        Outcome::CredentialRejected
    })
}

/// **Keychain.** Root `keychain[]` entries: the scalar `credential` (the registered
/// credential the entry reads) and `auth` (the alias that authenticates to its
/// provider), read in the entry's document order. Never `name` (a local binding),
/// `map` (secret paths), `provider`, or anything else. A mapping `credential` /
/// `auth` is an inline credential and is not read; another non-string value is
/// ambiguous; a templated alias is
/// `credential_templated`; a literal one that is not a plain name is
/// `credential_rejected` ([`alias_outcome`]).
///
/// Evidence: noetl/server `orchestrate-core/src/playbook.rs` `KeychainDef {name,
/// credential: "Credential reference", provider, auth: "Credential alias used to
/// authenticate to provider", map, …}`; noetl/docs `reference/dsl/dsl_specification.md`
/// (`credential: pg_k8s # a registered credential`); design §4.1 row 6.
fn keychain(v: &Value, c: &mut Collector) {
    let Some(entries) = v.as_sequence() else {
        return;
    };
    for (i, entry) in entries.iter().enumerate() {
        let Some(map) = entry.as_mapping() else {
            continue;
        };
        // In the entry's **document order**, so when `auth` is written before
        // `credential` and both name one alias, the kept (first) location is `auth`.
        for (key, value) in map {
            let field = match key.as_str() {
                Some(f @ ("credential" | "auth")) => f,
                _ => continue,
            };
            let outcome = match value {
                // Null, or a mapping (an inline credential): never read.
                Value::Null | Value::Mapping(_) => continue,
                Value::String(raw) => match alias_outcome(raw) {
                    Some(outcome) => outcome,
                    None => continue,
                },
                // A number, a list, …: present, not an alias.
                _ => Outcome::Ambiguous,
            };
            c.candidate(
                format!("keychain[{i}].{field}"),
                DepRole::Credential,
                outcome,
            );
        }
    }
}

/// **Literal locators** (report-only). String values of `script.uri` and
/// `script.source` (any tool), `source`/`target` of a `kind: transfer`, `source` of a
/// `kind: python`, and `result.store` / `spec.result.store`.
///
/// Evidence: noetl/docs `reference/tools/python.md` and `reference/script_execution.md`
/// (`script: {uri: gs://…, source: {type: gcs}}`); design §4.1 row 7 (`script.source`,
/// `python.source`, `transfer.source/target`, `result.store`). Upstream transfer
/// `source`/`target` and `result.store` are mappings today, so those positions only
/// ever see a string written in the §4.1 shape.
fn locators(tool: &Value, kind: &str, base: &str, c: &mut Collector) {
    let mut fields: Vec<(&str, Option<&Value>)> = Vec::new();
    if let Some(script) = tool.get("script").filter(|s| s.as_mapping().is_some()) {
        fields.push(("script.uri", script.get("uri")));
        fields.push(("script.source", script.get("source")));
    }
    if kind == "transfer" {
        fields.push(("source", tool.get("source")));
        fields.push(("target", tool.get("target")));
    }
    if kind == "python" {
        fields.push(("source", tool.get("source")));
    }
    fields.push(("result.store", result_store(Some(tool))));
    fields.push(("spec.result.store", result_store(tool.get("spec"))));
    for (name, v) in fields {
        if let Some(Value::String(s)) = v {
            c.locator(format!("{base}, {name}"), s);
        }
    }
}

/// `holder.result.store`, when present.
fn result_store(holder: Option<&Value>) -> Option<&Value> {
    holder?.get("result")?.get("store")
}
