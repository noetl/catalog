# NoETL Unified Catalog: Architecture Design and Roadmap

| | |
| :-- | :-- |
| **Status** | Accepted design |
| **Date** | 2026-12-11 |
| **Applies to** | noetl/catalog `main` at `f355b12` (crate code identical to release v1.0.1 at `756f3c6`) |
| **Decisions** | §8, ADR-1 to ADR-5, all Accepted (2026-12-11) |
| **Builds on** | [`catalog-model.md`](catalog-model.md) (the design spec; this document extends it and does not replace it) |

**Naming note.** The persisted field today is `Entity.version: u32` (`crates/catalog-model/src/entity.rs`). This document calls that number the **revision** to keep it apart from the optional semver label introduced in ADR-2. No field is renamed on the wire.

## 0. Executive summary

- **Extend the existing design; do not replace it.** noetl/catalog@f355b12 is already a generic, event-sourced entity/attribute/relation (EAV) catalog on EHDB. It has four datasets (`c1` entities through `c4` types), and adding a resource type costs rows, not schema (AC3). The unified catalog adds exactly ten new resource types as data: `tool`, `wasm_module`, `bundle` (§2.5), `schema` (§2.4), `lock` (§2.6), `dataset`, `artifact`, `model` (§2.7, ADR-1), `publisher_key` and `trust_policy` (§2.8). The existing types (`playbook`, `credential`, `mcp`, `agent`, `memory`, `subscription`) are unchanged. All ten are declared in `noetl_types` by PR 5 (typed facades and resource-type declarations). It adds typed facades in `catalog-model` and a few additive op/relation variants. **No fifth dataset.**
- **Version identity has two parts (ADR-2).** The storage key stays `(path, revision: u32)` (today's `Entity.version`), which stays wire-compatible with the server's integer `version` and `catalog_id`. A semver label is attached at most once per revision and is immutable. Both resolve through one deterministic reference grammar that is a superset of the server's existing `PlaybookRef` (`a/b`, `a/b@3`, `@latest`, `@sha256:…`) plus exact semver (`@1.2.0`), tags (`@prod`) and semver ranges (`@^1.2`); ambiguous inputs are rejected. The only exception to store-allocated revisions is a privileged, internal-scope `import` operation used for server seeding and shadow writes, which accepts only the next expected revision or an idempotent replay (ADR-2).
- **Fix three existing gaps before building on them:**
  1. **Published versions are mutable today.** Re-registering `(path, version)` silently replaces the body (latest-op-wins fold, no guard in `CatalogStore::register`). Ingest also defaults every document without `metadata.version` to version 1.
  2. **Two digests disagree.** The catalog's `content_sha256` hashes raw bytes. The server's `sha256:` digest hashes sorted-key JSON (noetl/server: `orchestrate-core/src/catalog.rs:73`).
  3. **Paths are not namespaced by type.** `c1` is keyed by `path` alone, so a `tool` and a `playbook` at the same path would merge their version histories.
- **Dependencies become first-class edges.** A new `RelationKind::DependsOn(DependencySpec)` carries a semver/digest constraint. Publish resolves the full dependency closure into an immutable, content-addressed `lock` entity. The lock is compatible with the CLI's `.noetl` bundle manifest (`playbooks[].digest`, `children[]`) and with the server's execution-time pins (`execution_catalog_pin`).
- **Disambiguate the two plugin systems.** The CLI's `plugin://name@semver` refers to a signed YAML `.noetl` bundle (resource type `bundle`). The worker's `plugin: {path, version}` refers to a WASM module in `noetl.plugin_module` (resource type `wasm_module`). Today both are called "plugin"; the catalog keeps them as separate types with a shared trust model.
- **Datasets and objects are catalogued as metadata-only pointers (ADR-1).** A record holds a locator URI from the server's allowlisted schemes, an immutable version or snapshot ID, a schema fingerprint, a credential **alias or `SecretRef`** (never a value) and lineage edges. It never holds rows, column lists or raw secrets, and pointer content is capped at 64 KiB. This sharpens the README's "two catalogs" rule rather than relaxing it: a pointer is noetl's own object, like the playbook that reads the data.
- **Lineage reuses existing provenance.** `Provenance::Observed { execution_id }` already exists. New `Produces`/`Consumes` edges, observed from completion events whose `reference` envelope follows the reference-only result model, give produced-by/consumed-by queries through the existing `c2` reverse index.
- **The integration boundary stays clean (ADR-3).** catalog-server remains a separate internal service. noetl/server is its client and stays the only public facade (noetl/ai-meta: `agents/rules/data-access-boundary.md`). No in-process linking of `catalog-store`, and no EHDB-library catalog. The server gains a flag-gated shadow dual-write and comparator (design spec phase P4) with explicit idempotency, reconciliation and failure semantics. Existing server `/api/catalog/register|list|resource|…` wire shapes do not change (AC10). New capabilities go under `/api/catalog/v2/*` on catalog-server.
- **The 5-crate structure and EHDB boundary are kept.** Everything new in the domain model is EHDB-free in `catalog-model`. Only `catalog-store` grows EHDB code. No `catalog-client` crate is added: consumers own their HTTP client and reuse `catalog-model` DTOs.
- **Schema changes roll out reader first, then writer.** Every persisted-format change ships first as a release that can read the new variants, with writes off behind a flag. The writer is enabled one release later, so a one-release rollback always works.
- **The roadmap is 26 mandatory small PRs — PRs 1, 2, R, 4–25 and 22a — in 6 phases, with Phase 2 cut as two releases (2a reader, 2b writer).** PR 1 adds this design, with its accepted ADRs, as `design/unified-catalog.md` (docs-only, so no release). PR 2 adds characterization tests that pin today's gaps (`test:`, so no release). PR R is the mandatory release-pipeline change, which needs explicit owner approval (ADR-4) (ADR-4). PR 3 is folded into PR 1 and is not counted; it survives only as an optional future split of §8 into `design/adr/*.md`. Every `feat:`/`fix:`, schema, security, deploy and release step is an explicit owner-approval checkpoint.
- **Release pipeline (ADR-4).** `release.yml` builds amd64 and arm64 images on GitHub runners, and the CI `image` job builds a Docker image on every PR; both predate the 2026-11-27 build-placement policy (noetl/ai-meta `agents/rules/build-placement.md`). The accepted direction is host-native builds (amd64 on the AMD box, MS-A2; arm64 on the Mac Studio via `~/.cargo-queue`, or on Spark) with GitHub keeping only the `rust` check and a lightweight smoke test. **This document does not change any workflow.** The workflow change is a separate, explicitly owner-approved PR that must land before any `feat:`/`fix:` PR (PR 4 onward) merges.
- **Tenancy (ADR-5).** The namespace is the first path segment now, with canonicalized parsing and authorization; per-tenant store roots come later. No tenant field is added to `Entity`. Every path, including tools, bundles, locks and pointers, starts with its namespace (`<ns>/tools/<kind>`, `<ns>/bundles/<name>`, `<ns>/locks/<rest>`, `<ns>/datasets/…`). Builtin tool definitions live in a reserved, global, read-only `system` namespace.

## 1. Gap analysis: noetl/catalog today vs current NoETL system needs

Line references into noetl/catalog are against `f355b12`. References into other repos name the repo and use the commits listed in §9.

| Need | Where it comes from (repo: file) | Catalog today | Gap |
|---|---|---|---|
| Immutable published versions | noetl/server CAS dedup `services/catalog_cas.rs`; noetl/ai-meta `docs/rfc/distributed-playbook-catalog.md` §3 | `CatalogStore::register` (`store.rs:155`) appends unconditionally. The fold is latest-op-wins per version, so re-registering `path@1` replaces it. Ingest uses `metadata.version` as an integer or `1` (`catalog-ingest/src/lib.rs:298-302`) | **Critical.** No immutability and no revision allocation; the caller picks the version. String versions like `"1.0"` (dynamic execution spec §6.1) collapse to 1 |
| Canonical content digest shared with server | noetl/server `orchestrate-core/src/catalog.rs:73` (sha256 of sorted-key JSON, `sha256:` prefix); noetl/worker `PlaybookConfig.digest` under `NOETL_CATALOG_PINNING` | `content_sha256` = sha256 of raw bytes (`catalog_ingest::sha256_hex`, used by the `register_object` handler) | Two digest algorithms, so pinning by digest can't round-trip between server and catalog |
| Reference grammar (`a/b@3`, `@latest`, `@sha256:`, URIs) | noetl/server `PlaybookRef`/`plan()` in `catalog_cas`; RFC §3.3 | An `(resource_type, path, version: Option<u32>)` entity reference only | No parser, no digest refs, no semver ranges |
| Semver and tags/aliases (`latest`, `prod`) | noetl/cli bundle `Manifest.version` (semver, `src/bundle/mod.rs:60`); `plugin://name@<semver req>` (`src/bundle/plugin.rs:33`); noetl/docs `gui/catalog-ux.md` (tags, pins) | None. "Latest" means highest non-archived u32 | No semver, no movable tags, no tag history |
| Lifecycle (draft/published/deprecated/yanked) | noetl/server soft-archive (`archived_at`); ephemeral TTL + `catalog.playbook.deregistered` (dynamic execution spec §6) | `EntityOpKind::Archived { at }` / `Restored` only (`ops.rs:32-35`) | No deprecate/yank, no TTL for synthetic ephemeral playbooks |
| Playbook→playbook dependencies | noetl/tools `PlaybookConfig{path,catalog_id,version,digest,remote}` (`src/tools/playbook.rs:20`); spec child refs as `path`, `args.path`, `args.catalog_id` | `Invokes` edges extracted from `tool.kind: playbook\|playbooks` + `path` only (`catalog-extract/src/lib.rs:335-367`) | Misses `catalog_id`, `args.path`, `args.catalog_id`, `version`, `digest`, agent `tools[].playbook`, `noetl://<peer>/…` |
| Playbook→tool / plugin dependencies | noetl/worker `wasm_config_to_ref` (`src/executor/command.rs:3424`), `plugin:{path,version,entry}`; `kind: Mcp` + `server: mcp/<path>` (`src/executor/mcp.rs`) | `uses_tool.<kind>` flag attributes | No edge to a specific WASM module or MCP resource, and no version constraint. `collect_playbook_facts` (`catalog-extract/src/lib.rs:407-460`) reads only a mapping-form `tool:` on each top-level step, so sequence-form tools are missed, and `tests/playbook_facts.rs` has no case for it |
| Tool definitions and compatibility | noetl/server `ToolKind` (27 variants, gates, `retirement()`; `orchestrate-core/src/playbook.rs:50-105,128,396`); noetl/tools registry is string-keyed (`src/registry.rs:14`); noetl/docs `reference/tools/index.md` | `TOOL_KINDS`, a list of 25 (`constraints.rs:53`), which deliberately excludes `mcp` and `agent` as tool kinds (noetl/ai-meta#447); no tool entity | The list has no gating or retirement state and can drift from the server's `ToolKind`. No input schemas, no worker/server compatibility ranges. No tool manifest format exists anywhere in the fleet |
| WASM modules | noetl/server `noetl.plugin_module(path,version,digest,media_type,bytes)`, `GET /api/internal/plugins/{path}`; noetl/worker `PluginKey{path,version,digest}` (`src/plugin.rs:193`); noetl/ehdb D9 `WasmStore` publish/bind/resolve (`crates/ehdb-l0/src/wasm.rs`) | Not modelled | No catalog record, capability declaration or digest verification. The worker trusts the server ETag and never hashes the bytes |
| Signed bundles and trust | noetl/cli `noetl-bundle/1`, ML-DSA-87, `np-` publisher IDs, `Policy{Open,Trusted,DenyAll}` (`src/bundle/sign.rs:220,304`) | Not modelled | No publisher keys, signatures or trust policy. The server never receives bundles |
| Lockfile / resolution | Not found anywhere: the CLI pins in-process only; the server pins per execution (`execution_catalog_pin`) | None | No publish-time lock, closure or cycle check |
| Reverse deps / impact | Credential rotation (`uses_credential.*`) | `relations_to`, `resources_with_attribute` (full set + count) | Reverse queries are one hop only, with no transitive closure or version-aware impact |
| Dataset/object pointers | ResultRef (dynamic tool-set spec §8.2, §9); noetl/tools `noetl-locator` `noetl://<tenant>/<project>/datasets/<path>@<v>`; noetl/server URI schemes (`orchestrate-core/src/catalog.rs:148`); `noetl.registry` kinds `dataset/model/eval/release` with `artifact_uri`, `lineage` (`src/db/queries/registry.rs`) | None. The README excludes business data | No pointer type, locator model or schema fingerprint |
| Lineage | `noetl.registry.lineage` JSONB (unread); `parent_execution_id`/`child_execution_id` | `RelationKind::DerivesFrom` and `Provenance::Observed { execution_id }` exist (`relation.rs`) but nothing writes them | No producer/consumer edges and no ingestion of observed facts |
| Secret references only | noetl/ai-meta `agents/rules/execution-model.md`; noetl/server `secret_material::scan`; noetl/ehdb `SecretRef::parse("provider://path#version")` (`crates/ehdb-l0/src/secret_ref.rs:18`); noetl/worker `src/scrub.rs` | Extraction skips mapping-form `auth` and templated aliases | A direct `POST /api/catalog/objects` with `content` can store inline secrets: no scan |
| AuthZ | noetl/server `RequireInternalApiToken`; noetl/gateway admin-vs-user RBAC (`src/authorization.rs`) | One internal bearer token for writes; reads open. `catalog-api/src/lib.rs:27-29` says `by_attribute` is an exception, but the handler (`handlers.rs:625`) has no guard | No scopes. Doc and code disagree. Sensitive reverse reads are unauthenticated |
| Multi-tenancy | noetl/gateway: none. noetl/ehdb `TenantId`/`NamespaceName` only in the reference lineage; `noetl-locator` has tenant/project | None | No namespace or tenant dimension |
| Server integration | design spec AC10, P4/P5 | AC10 open. No server code links or calls the catalog | No client, dual-write or comparator. The server uses its own Postgres + CAS + shadow EHDB tier |
| Provenance timestamp units | `Provenance::Extracted { at }` documented as epoch **micros** (`relation.rs:199-200`) | The API passes `as_secs()` (`handlers.rs:243-246`, `handlers.rs:825-828`) | Unit bug: stored values are seconds |
| Single resource type per path | — | `c1` forward key = `path`; *as built (PR 10)*, `register`/`register_from_source` refuse a path under any type other than the one recorded for it (§3.4) | Closed for new writes. A legacy pre-PR-10 path already recorded under two types reads unchanged and is frozen for new registrations |
| EHDB currency | noetl/ehdb is at v0.17.1 | Pinned v0.15.1 (`Cargo.toml`, `ehdb-l0`/`ehdb-core`), shared with server/worker | Not a blocker. A bump must move together with server/worker (`FORMAT_VERSION` coupling) |

## 2. Unified catalog domain model (catalog-model, EHDB-free)

### 2.1 Principles

1. **The generic core stays the storage contract.** `Entity`, `Attribute`, `Relation` and `ResourceType` remain the persisted shapes. A new `catalog_model::typed` module provides **typed facades** (`PlaybookVersion`, `ToolDef`, `WasmModule`, `Bundle`, `DatasetPointer`, `Lock`, …). Each facade has `fn to_parts(&self) -> Parts { entity, attributes, relations }` and `fn from_parts(..) -> Result<Self, ModelError>`. Facades are pure. The store never learns what a "playbook" is (README principle).
2. **Persisted-format additions are additive and few.** The design adds exactly:
   - one optional field `Entity.meta: Option<VersionMeta>`
   - one new c1 op `EntityOpKind::Lifecycle { to: Lifecycle, at: i64, reason: Option<String>, actor: String }` (the only definition of this op; §3.2 and §6 refer to it)
   - one optional audit field `actor: Option<String>` on the `EntityOp`, `AttributeOp` and `RelationOp` envelopes (`#[serde(default, skip_serializing_if = "Option::is_none")]`)
   - three new `RelationKind` variants: `DependsOn`, `Produces`, `Consumes`
   - one new `Provenance` variant: `Resolved`

   Everything else is an attribute naming convention or a resource-type row.

   **Every v2 op carries `actor`, in exactly one place.** `actor` comes from `X-NoETL-Actor`, defaulting to `token:<scope>` (§6). A `Lifecycle` op carries it in its own payload and leaves the envelope field absent. Every other op written by a v2 operation (publish/import `Registered` and its `TypeIndex` and synthetic rows, tag `Set`/`Unset`, dependency, lock, lineage and signature edges and attributes) carries it in the envelope `actor`. v1 writes leave the envelope field absent, so v1 records are unchanged on the wire. `at` is the op's own timestamp (epoch micros), as today.
3. **Reserved attribute namespace.** Names starting with `sys.` are writable only through typed store methods; generic `set_attribute` refuses them. Examples: `sys.tag.<name>`, `sys.semver.<semver>`, `sys.at_uri.<urihash>`. Using reserved names means the existing `c3` reverse index answers "who carries tag prod" and "which pointer is at URI X" without a new dataset.

   *As built (PR 13) — **owner sign-off requested (v1 tightening)**:* `CatalogStore::set_attribute`, `unset_attribute` and `unset_localized_attribute` — and so the v1 `POST /api/catalog/attributes` and `DELETE /api/catalog/attributes/{*path}?name=…[&lang=…]` routes — refuse any name starting with `sys.` (case-sensitive) with `invalid identifier: attribute "<name>" is in the reserved `sys.` namespace …` (HTTP 400), **whatever `CATALOG_V2_WRITES` says**, before anything is appended. Before PR 13 a v1 caller could write any name, so this is a behaviour tightening of a v1 write path (no existing test wrote a `sys.*` name through the generic path, so none changed). `register_from_source` (extraction, ingest) **drops** an extracted `sys.*` name rather than writing or counting it (today's extractor emits none: its names are all `labels.*`, `spec.*`, `uses_tool.*`, `uses_credential.*`). v1 **reads** are unchanged: `attributes()`, `resources_with_attribute()` and their routes keep showing `sys.tag.*` rows (no v1 read wire change). The only typed writer today is the tag pair `move_tag`/`remove_tag`; the typed facades' `sys.contract.*`/`sys.lock.*`/… attributes are not written by the store yet (PRs 14/15/17). Tag rows carry the envelope `actor` (§2.1 item 2), and tag reads ignore a `sys.tag.*` row without it, since an older binary's generic write could have forged one.

### 2.2 Identity, references, digests

```rust
/// `<namespace>/<rest>`; the namespace is the first path segment (ADR-5).
pub struct CatalogPath(String);            // canonical form only; case preserved; no '\u{1}' prefix; no '..'; ≤ 512 bytes
pub struct Revision(pub u32);              // monotonic per path, allocated by the store; sole exception: internal-scope `import` (ADR-2); persisted as Entity.version
pub struct Digest { alg: DigestAlg, hex: String }   // "sha256:<64 lowercase hex>"; private fields, read via alg()/hex(), valid by construction
pub enum DigestAlg { Sha256 }

pub enum VersionSelector {
    Latest,                                 // newest Published, non-yanked
    Revision(Revision),                     // a/b@3   (server-compatible)
    Semver(semver::Version),                // a/b@1.4.2
    Range(semver::VersionReq),              // a/b@^1.4
    Tag(String),                            // a/b@prod
    Digest(Digest),                         // a/b@sha256:… or bare sha256:… (bare: 409 ambiguous if >1 path matches)
}
pub struct CatalogRef {
    pub resource_type: Option<String>,      // inferred from path when absent
    pub path: Option<CatalogPath>,          // None only for bare-digest refs
    pub selector: VersionSelector,
    pub expect: Option<Digest>,             // trailing "#sha256:…" integrity assertion (RFC §3.3)
}
```

**Invariants:**
- `CatalogRef::parse` accepts a strict superset of the server's `PlaybookRef` grammar for catalog-local forms, **except** for these non-canonical forms the server's `validate_path`/`parse` accepts and the catalog refuses (ADR-5 canonical paths; `tests/ref_server_compat.rs` checks each one against the server grammar):
  - single-segment paths (`a`);
  - empty segments and a trailing `/` (`a//b`, `a/b/`);
  - `.` segments (`a/./b`; the server refuses only `..`);
  - whitespace at the start or end of a segment (`a /b`);
  - `%` and `\` anywhere in the path;
  - a namespace outside ASCII `[A-Za-z0-9_.-]+`, which includes a `:` in the namespace and any non-ASCII namespace;
  - Unicode format characters (category Cf: zero-width space/joiners, bidi overrides, BOM, …) anywhere in the path;
  - `@+3` (a revision is unsigned decimal digits);
  - a reference longer than 2048 bytes after trimming (the server bounds only the path).

  Outside the namespace, NFC and NFD spellings stay two distinct paths (known limitation; no normalization). PR 22 seeding/shadow import must report every server path the catalog refuses rather than drop it. A bare path and `@latest` both parse to `Latest` (the server's `Default` vs `Latest` pinning distinction is not kept), so `CatalogRef`'s `Display` must never be used to rebuild a server reference.
- `noetl://<instance>/…` and `gs://`/`db://`/… source URIs are parsed into `SourceRef` and passed to the server. They are never resolved by catalog-server, because peer import is a server concern.
- **Selector classification is deterministic (ADR-2)** and depends only on the text after `@`:
  - all decimal digits → `Revision` (so `@3` is always revision 3, never semver `3.0.0`);
  - `sha256:<64 hex>` → `Digest`;
  - a full `MAJOR.MINOR.PATCH[-pre][+build]` → `Semver`;
  - a string starting with a comparator (`^`, `~`, `=`, `<`, `>`, `*`) → `Range`;
  - `latest` → `Latest`;
  - otherwise a tag name matching `[a-z][a-z0-9._-]*`, at most 128 bytes, that does not start with `v`/`V` followed by a digit (`v1`, `v1.2.3` read as versions and are refused, never tags).
  Anything else, including partial versions such as `2.0` or `1.4`, is **rejected as ambiguous** with a hint (`@2` for a revision, `@2.0.0` for an exact semver, `@^2.0` for a range). Tag names that would classify as any other selector are refused at tag creation, so one input string never has two meanings. The `VersionSelector` variants are unchecked; `VersionSelector::tag` is the checked constructor, and serializing a selector whose text would not parse back to itself (`Tag("3")`, `Revision(0)`) is an error.
- When several candidates match one selector, the winner is fixed: `Range` picks the highest matching semver among `Published`/`Deprecated` revisions; `Latest` picks the highest `Published` revision. When a ref carries both a selector and `expect`, the selected revision must match the expected digest or resolution fails; it never falls back.
- `Range` and `Latest` never select `Yanked` or `Draft` revisions.
- `Revision` and `Digest` resolve every `Draft`, `Published`, `Deprecated` and `Yanked` revision, so existing pins and locks keep working after a yank.
- **Legacy archived (v1 `Archived`, not `Restored`) revisions are not resolvable by any selector**, including `Revision` and `Digest`. This is the deliberate difference from `Yanked`. An archived revision stays reachable only by entity ID (the existing v1 semantics) and is shown in v2 views with its own `archived` flag, never as `Yanked` (§2.3).
- **Digest references are scoped by path.** Dedup is per path (§2.3), but the `\u{1}digest/<sha256hex>` index in `c1` is global: its rows are keyed `(path, revision)` and folded per path, so one digest can map to a revision at each of several paths. A path may hold several revisions with one digest (an import replaying the server's history, or a republish after a yank/archive); the fold then picks the **highest** indexed revision for that path (deterministic, PR 12; lifecycle/archive are not applied by the index, so PR 19's resolve must apply them). `a/b@sha256:…` resolves within `a/b` only. A bare `sha256:…` reference resolves only when the digest matches exactly one path; if it matches more than one, resolution is rejected as `409 ambiguous` with the candidate paths listed, and the caller must qualify it as `path@sha256:…`.
- **Every path starts with its namespace (ADR-5)**, and the resource-type segment, when a type uses one, comes second: `<ns>/tools/<kind>`, `<ns>/bundles/<name>`, `<ns>/locks/<rest>`, `<ns>/datasets/<…>`. The namespace `system` is **reserved, global and read-only**: it holds builtin and seeded definitions (builtin `ToolDef` rows, system WASM modules such as `system/orchestrate`), is readable from every namespace, and is writable only by internal-scope seeding, never by `publish`.
- `canonical_digest(yaml) -> Digest` must be byte-identical to noetl/server `orchestrate-core/src/catalog.rs:73`. **ASSUMPTION:** that function's exact rules for YAML→JSON number and string normalization are not re-derived here. PR 4 imports the server's test vectors as fixtures, and the parity test is the contract.
- `content_sha256` (raw bytes) is kept: it is AC9's body-less identity. `meta.canonical_digest` is added next to it, and the two are never conflated.

### 2.3 Version metadata and lifecycle

```rust
pub struct VersionMeta {                     // Entity.meta, #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semver: Option<semver::Version>,     // unique per path; immutable once set (ADR-2)
    pub canonical_digest: Digest,            // server-compatible
    pub manifest_digest: Option<Digest>,     // bundle manifest sha256 (= bundle id) when published from a .noetl
    pub media_type: String,                  // "application/vnd.noetl.playbook+yaml", ".bundle", ".wasm", ".lock+json", ".pointer+json"
    pub api_version: Option<String>,         // "noetl.io/v2" (schema spec §17.1)
    pub publisher: Option<PublisherId>,      // "np-<32 hex>" (noetl/cli sign.rs) when signed
    pub lock: Option<Digest>,                // the lock entity this version was published with
    pub ttl_until: Option<i64>,              // epoch micros; synthetic/ephemeral playbooks (dynamic execution spec §6)
    pub source: Option<String>,              // "git:<repo>@<sha>:<path>" | "bundle:<id>" | "api" | "synth:<execution_id>" | "server:<catalog_id>" (PR 12; canonical positive decimal i64)
}
pub enum Lifecycle { Draft, Published, Deprecated { replacement: Option<CatalogRef> }, Yanked { reason: String } }
```

**Invariants:**
- The content of `(path, revision)` is immutable once written.
- A second publish of identical `canonical_digest` **at the same path** returns the existing revision (idempotency, matching the server's CAS dedup). A different digest gets the next revision. Dedup never crosses paths: the same content published at two paths gets a revision at each (see the digest-index rule in §2.2).
- A semver label is set at most once per revision and is unique per path. Publishing a semver already bound to a different digest is refused, never re-pointed.
- Lifecycle transitions are `Draft → Published → Deprecated → Yanked`, plus `Published → Yanked` and `Deprecated → Published`.
- `Yanked` is **terminal**: no lifecycle transition leaves it, and no op undoes it. A yanked version that must come back is republished as a new revision.
- `Archived` remains the legacy soft-delete. It is **not** a `Lifecycle` state and is never shown as `Yanked`: v2 views display it as a distinct `archived: true` flag (with `archived_at`) next to the revision's lifecycle. Unlike a yanked revision, an archived revision is not resolvable by any selector (§2.2). The legacy `Restored` op applies **only** to legacy archives (a v1 `Archived` record); it never reverses a `Lifecycle{Yanked}` op, and the store refuses `Restored` on a revision whose latest lifecycle op is `Yanked`.

**PR 5 implementation note.** Self-transitions (including `Deprecated → Deprecated` with a new replacement) are refused. `VersionMeta` refuses unknown fields, accepts any lowercase `type/subtype` media type without parameters (each facade pins its own `application/vnd.noetl.*` type), and accepted only four `source` forms; PR 12 adds `server:<catalog_id>`, so the five forms above are accepted.

*As built (PR 11):*
- **Persisted shapes (readable from release N).** `Entity.meta` is `#[serde(default, skip_serializing_if)]` and is the last field of `Entity`. The lifecycle op is `EntityOpKind::Lifecycle { to, at, reason, actor }`:
  - `to` uses `Lifecycle`'s validated serde, so an empty yank reason does not read;
  - `reason` is omitted when `None`;
  - `actor` is inline and the envelope is absent.
- **Writing them.** The store writes either only with `CATALOG_V2_WRITES=on` (§3.5).
- **The typed facades are unchanged.** `typed::Parts` still carries `meta` and `lifecycle` next to the entity, and `to_parts` leaves `entity.meta` `None`. PR 12's `publish()` persists `meta` into the entity; recording an initial lifecycle (a `Draft` start) stays **deferred** (see *As built (PR 12)* below). So `Draft` still cannot be reached through the store: every revision starts `Published` (the upcast) and `Published → Draft` is illegal.
- **v2 views.** `catalog_model::RevisionView` is the read-time v2 view of one revision. It shows the folded lifecycle next to a distinct `archived`/`archived_at` flag, never as `Yanked`.
- **Independent axes (ASSUMPTION).** Archive and lifecycle are independent: an archived revision may change lifecycle, and archive/restore never reset it. The `Restored`-on-yanked refusal above is built in PR 12.

*As built (PR 12):*
- **`CatalogStore::publish(PublishRequest)` / `import(PublishRequest, revision)`** (`catalog_model::{PublishRequest, Published}`) are where `meta` moves into the entity. Dedup is decided from the path's forward `Registered` rows (never the index alone): a revision "holds" the content when its canonical digest matches — **computed from its body** when it has one (a stored `meta.canonical_digest` is never trusted over the body; it is used only when the body is absent) — or, for a legacy revision with no digest, its `content_sha256` does. Only resolvable revisions count: `Published`, `Deprecated` (and `Draft`) revisions that are not archived (restored ones count again; legacy v1 revisions count). A **yanked** or **legacy-archived** (archived, not restored) revision is skipped, so identical content published again gets a **new** revision (§2.3 "republished as a new revision"; §2.2 archived revisions are unresolvable). A hit returns it with `deduplicated: true`; when several eligible revisions hold it, the highest. Semver uniqueness still counts **every** revision, so a yanked revision's label is never reused.
- **ASSUMPTION (same digest, semver):** no semver or exactly the recorded one is the idempotent dedup; a different semver, or a semver for a revision recorded without one, is `already exists:`. Semver labels compare ignoring build metadata (ADR-2). Consequence: a (legacy or v2) revision recorded without a semver can never later get a label unless the content changes (or that revision is yanked or archived, so the republish becomes a new revision).
- **Initial lifecycle:** none is written; every published revision starts `Published`. A `Draft` start is **deferred**: a separate lifecycle row after the forward row could be lost in a crash (a draft would then resolve as `Latest`), and one written before it could be inherited by the next revision with that number. Making it crash-proof needs a field in the `Registered` record, an owner decision.
- **`server:<catalog_id>`** is now a fifth accepted `VersionMeta.source` form (§3.6). It is added in the reader release on purpose: `VersionMeta` validates on read, so readers must accept it before PR 20/22 write it. `<catalog_id>` must be a canonical positive decimal integer that fits an `i64` (noetl/server's `BIGINT`): no sign, no leading zero, not `0` (`server:42` is accepted; `server:`, `server:abc`, `server:-1`, `server:0`, `server:007` are refused). **ASSUMPTION:** the store accepts the `server:` source on `publish` too, not only on `import`; restricting who may claim server provenance is the callers' authorization (PR 20).
- **Semver labels are selectable.** Publish and import refuse (`invalid identifier:`, nothing written) a semver whose exact reference `<path>@<semver>` does not parse back (`CatalogRef::parse`) as that path with a `Semver` selector equal to the label, including the 2048-byte reference limit, so every recorded label can be resolved by `path@semver`.
- **Legacy content dedups permanently unindexed.** Content already held by a resolvable legacy v1 revision dedups onto it and nothing is appended, so that revision never gets `\u{1}digest`/`\u{1}semver` rows (the `tick()` repair only indexes v2 forward rows) and `paths_with_digest` does not list it.
- **`Restored` on a yanked revision** is refused (`invalid state: restore refused: …`, nothing appended, whatever the gate). The v1 restore route maps it to 500 today; PR 20 should map it to 409. Archiving a yanked revision stays allowed.
- **Raw meta registrations:** `register` with `meta` (gate on, PR 11) still writes no index rows and does not verify the digest; since PR 12 it refuses a semver already bound to another version of the path. The `tick()` repair ignores such rows (they carry no envelope actor).
- **Orphan archives are never inherited (PR 12 review; no behaviour tightening).** The legacy `archive()` / `restore()` stay **permissive**, as in v1: archiving a version that was never registered appends an orphan `Archived{v}` (the v1 `DELETE /api/catalog/objects/{path}?version=N` route checks only that the path has *some* live version and answers **200**, so its wire behaviour is unchanged and `store_err` is not involved). Refusing such an archive was rejected: v1 stores may already hold orphans written before this release, so it would not protect existing data, and `store_err` would map the `not found:` refusal to 500. Instead revision allocation treats any version above `max` that already carries forward ops as **taken**: `publish` skips past it (the skipped number stays a permanent hole), and `import` of such a revision is refused with `invalid state: import refused: …` (500 today, 409 in PR 20), appending nothing. So a new revision is never born archived. No owner approval is needed (v1 behaviour is unchanged); the skip is a refinement of `max + 1` allocation.
- **Known limits:** `publish` computes the digest over the content, so a `wasm_module` whose `meta.canonical_digest` is the digest of bytes held elsewhere cannot be published yet. A publish writes no extraction edges/attributes, does not scan for secrets and does not refuse the `system` namespace (PR 20).

### 2.4 Playbooks and their execution contract

```rust
pub struct PlaybookVersion {
    pub path: CatalogPath, pub revision: Revision, pub meta: VersionMeta, pub lifecycle: Lifecycle,
    pub params: Option<JsonSchemaRef>,       // workload/args schema; derived (types of workload defaults) or declared
    pub outputs: Option<JsonSchemaRef>,      // result contract when declared
    pub contract: ExecutionContract,
    pub labels: BTreeMap<String, String>,    // metadata.labels (already extracted as `labels.*`)
}
pub struct ExecutionContract {
    pub tool_kinds: BTreeSet<String>,        // what the server will admit (ToolKind spelling)
    pub gated_kinds: BTreeSet<String>,       // subset needing NOETL_TOOL_KIND_MCP / _AGENT
    pub credentials: BTreeSet<CredentialAlias>,
    pub executable: bool,                    // from ResourceType
    pub min_server: Option<semver::VersionReq>,   // e.g. orchestrate-core grammar digest / server version
    pub exposes: Vec<Exposure>,              // metadata.expose.mcp / .agent
}
pub struct JsonSchemaRef { pub digest: Digest, pub inline: Option<serde_json::Value> }
```

`params`, `outputs` and `contract` are derived at extraction and stored as `sys.contract.*` attributes. A large schema body is held as the content of a small `schema` entity referenced by `Ref`.

**Contract schemas are not business-data schemas.** `JsonSchemaRef` and `schema` entities hold **contract schemas** only: the JSON Schema of a playbook's inputs/outputs or a tool's config/input/output. These describe noetl's own objects and are ordinary catalog content, like the playbook YAML they are derived from, so an inline body or a `schema` entity is allowed. ADR-1's "no schema bodies" rule is scoped to **dataset/object pointer schemas** (the shape of business data behind a `dataset`/`artifact`/`model` pointer), which are held only as a `SchemaFingerprint` (§2.7). A `schema` entity must never hold a business-data schema, and a pointer must never reference a `schema` entity for its data shape.

These facts are not authoritative for admission: the server stays authoritative (spec "8.3 Server responsibilities").

### 2.5 Tools, MCP and plugins

```rust
pub struct ToolDef {                         // resource_type "tool", path "<ns>/tools/<kind>"; builtins at "system/tools/<kind>"
    pub kind: String,                        // "http" | "postgres" | … (ToolKind serde spelling)
    pub admission: Admission,                // Enabled | Gated{env: String} | Retired{since: String}
    pub runtime: ToolRuntime,
    pub config_schema: Option<JsonSchemaRef>,// from the /api/dsl/schema generated grammar
    pub input_schema: Option<JsonSchemaRef>, // agent/mcp tools carry one today
    pub output_schema: Option<JsonSchemaRef>,
    pub capabilities: Vec<Capability>,
    pub compat: Compat,
}
pub enum ToolRuntime { Builtin, Http, Postgres, DuckDb, Python, Mcp { server: CatalogRef }, Cli, Container { image_digest: Option<Digest> },
                       Wasm { module: CatalogRef }, Subprocess, Agent }
pub enum Capability { NetHost(String), EventPublish, ResultPut, ObjectPut, Credential(CredentialAlias), FsRead(String), Env(String) }
pub struct Compat { pub server: Option<semver::VersionReq>, pub worker: Option<semver::VersionReq>, pub noetl_tools: Option<semver::VersionReq> }

pub struct WasmModule {                      // resource_type "wasm_module", path = plugin path e.g. "system/orchestrate"
    pub entry_points: Vec<String>,           // "run", "run_state"
    pub target: String,                      // "wasm32-wasip1" | "wasm32-unknown-unknown"
    pub abi: String,                         // "noetl-core-abi/1": alloc/run(ptr,len)->i64, imports noetl::{emit,event_publish,result_put,object_put}
    pub capabilities: Vec<Capability>,       // declared; today the worker grants all four imports
    pub byte_len: u64,                       // bytes live in server noetl.plugin_module, never in the catalog
    pub location: Locator,                   // e.g. noetl://…/plugins/<path>@<rev> or ehdb d9
}
pub struct Bundle {                          // resource_type "bundle", path "<ns>/bundles/<name>"
    pub format: String,                      // "noetl-bundle/1"
    pub entry: String, pub noetl_min: semver::Version,
    pub playbooks: Vec<BundlePlaybook>,      // {path, digest, children}
    pub capabilities: BundleCaps,            // {tools, hosts}
    pub signature: Option<SignatureRef>,
}
pub struct McpServer { pub url_ref: CredentialedUrl, pub tools: Vec<McpToolDecl> }  // resource_type "mcp" (existing type)
```

**Invariants:**
- A resource type is not a tool kind (noetl/ai-meta#447). The catalog's `tool` type describes a kind; it never makes a kind admissible.
- `ToolDef` rows for builtins are seeded from the server's `GET /api/dsl/tools` into the reserved `system` namespace (`system/tools/<kind>`) and are read-only mirrors. A namespace may publish its own non-builtin tool definitions under `<ns>/tools/<kind>`, but never one whose `kind` shadows a `system` builtin.
- Bundle `plugin://name@req` resolves only among `bundle` entities. Worker `plugin:{path,version}` resolves only among `wasm_module` entities.
- A `wasm_module` version without a `canonical_digest` of its bytes can't be published.

**PR 5 implementation notes.** Facades other than `PlaybookVersion` also carry `path` and `revision` (and, except keys and trust policies, optional `meta`/`lifecycle`); a `PlaybookVersion` also carries its YAML `body`, which is the entity content. Other facades' content is their canonical JSON without those identity fields. `WasmModule.meta` is required, which enforces the canonical-digest invariant. `WasmModule.location` is a minimal `ModuleLocation(String)` stand-in until PR 7's `Locator`. (PR 7 status: the switch is **not** done; it is an open item awaiting owner sign-off, see §2.7 PR 7 notes. PR 7 does add the inline-credential check to `ModuleLocation`.) The builtin tool-kind set is a parameter of `ToolDef::check_not_shadowing`, never a list in the model. `to_parts` returns `Result<Parts, ModelError>` (not `Parts` as in §1): it validates the facade first. A JSON facade's `from_parts` also requires the content to be exactly what `to_parts` would write (`non-canonical encoding` otherwise), so the round-trip holds byte for byte. `ToolDef` content uses the media type `application/vnd.noetl.tool+json`, which §2.3 does not list. `PlaybookVersion.labels` is derived from the body's `metadata.labels` (values stringified) and must match it; the `labels.*` attributes stay owned by `catalog-extract`, with typed values, so the facade neither emits nor reads them. A playbook body's `kind` must be `Playbook` (case-insensitive).

### 2.6 Dependencies, resolution and locks

```rust
pub struct DependencySpec {                  // payload of RelationKind::DependsOn
    pub constraint: Constraint,              // what the source said
    pub role: DepRole,                       // ChildPlaybook | WasmPlugin | McpServer | AgentTool | Bundle | Dataset | Credential | ToolKind
    pub optional: bool,
    pub templated: bool,                     // `{{ ctx.selected_playbook }}`: recorded, never resolved
    pub via: String,                         // "workflow step \"s\", tool \"t1\"" (existing catalog_extract::Via::location)
}
pub enum Constraint { Any, Revision(u32), Semver(semver::VersionReq), Tag(String), Digest(Digest) }
// PR 6 wire forms (catalog_model::deps): "any" | {"revision":3} | {"semver":"^1.4"} | {"tag":"prod"} | {"digest":"sha256:…"};
// DepRole is snake_case ("child_playbook", …). Revision is a bare u32 and Tag is stored as written (no validation on read);
// the resolver (PR 8) applies the selector rules.

pub struct Lock {                            // resource_type "lock", path "<ns>/locks/<root path without its ns>", ns = root's namespace; content = canonical JSON
    pub format: String,                      // "noetl-lock/1"
    pub root: Pinned,
    pub entries: Vec<LockEntry>,             // topologically sorted, root last
    pub unresolvable: Vec<UnresolvedDep>,    // sorted by (required_by, location); empty when the closure is complete
    pub resolved_at: i64, pub resolver: String,   // catalog-model version (MODEL_VERSION)
}
pub struct Pinned { pub resource_type: String, pub path: CatalogPath, pub revision: Revision, pub digest: Digest }
pub struct LockEntry { pub pin: Pinned, pub required_by: Vec<CatalogPath>, pub constraint: Constraint }
pub struct UnresolvedDep {
    pub required_by: Pinned,                 // the version that declares the dependency
    pub constraint: String,                  // the source constraint text as written, e.g. "{{ ctx.selected_playbook }}"
    pub location: String,                    // DependencySpec.via, e.g. "workflow step \"s\", tool \"t1\""
    pub reason: UnresolvedReason,
}
pub enum UnresolvedReason { Templated, OptionalMissing, RemotePeer /* noetl://<peer>/… */ }
```

**Invariants:**
- Each declared edge is stored unpinned, with its constraint, and with `Provenance::Extracted` or `Declared`. This keeps today's "an unpinned reference is not silently pinned" rule.
- Resolution writes a **second** edge to the pinned target with `Provenance::Resolved { at, lock: Digest }`. Edge identity already includes the target version (`RelationOp::edge_key`, `ops.rs:221`), so both edges coexist.
- `DependsOn` closures must be acyclic. Publishing refuses a cycle and reports the path.
- `Invokes` cycles, meaning recursive playbooks, are allowed but reported. `Relation::is_self_edge` (`relation.rs:246`) is already deliberately permissive.
- Templated or dynamic refs (`args.catalog_id: "{{ … }}"`) are `templated: true` and excluded from the closure. They are listed in `Lock.unresolvable` with the source constraint, its location and the reason, so a lock never claims more completeness than it has. A required (non-optional) dependency that is not templated and fails to resolve refuses the publish; it is never moved to `unresolvable`.
- Lock content is canonical JSON. The lock's digest equals its `content_sha256`, so it is content-addressed and deduplicates automatically.

**PR 8 implementation notes.** Everything is in `catalog_model::deps` (`lock`, `resolve`) plus the `typed::LockVersion` facade. It is pure and in-memory: nothing in it records a lock or writes a `Resolved` edge (the store does, PR 14 *as built* below), and nothing here serves `/resolve/batch` or `/locks` (PR 19).

- **Candidate input.** The resolver reads a `CandidateSource`: per path, every revision as a `Candidate` with its resource type, revision, digest, optional semver, `Lifecycle`, `archived` flag, tags, `DependsOn` declarations (`DeclaredDep` = `DependencySpec` + `DepTarget::{Path, RemotePeer(noetl://…), Template(text as written)}`) and `Invokes` target paths. Each path's candidates are validated before use: unique revisions, semvers unique ignoring build metadata (ADR-2), each valid tag on at most one revision (a tag is one `sys.tag.<name>` `Ref` per path), and `templated ⇔ Template` target. Duplicate digests at one path are allowed (legacy catalogs have them, `entity.rs:71-75`, until PR 9 closes the overwrite gap). Stored tag names that fail `validate_tag_name` are ignored, since they can never match. `CandidateSet` is the in-memory source. Output never depends on candidate or declaration order, because candidates are sorted by revision and declarations by (target, canonical constraint, role, `via`, flags), and every map is a `BTreeMap`.
- **Selection** follows §2.2 exactly. `Constraint::Any` is `Latest`. `Constraint::Semver` is `Range`. `Revision(0)` never matches. A `Tag` is checked with `validate_tag_name` and never matches when invalid. Digest selection is scoped to the path. A root's `resource_type`, when set, filters candidates. A bare-digest root counts only paths with a *resolvable* (non-archived) match when deciding whether it is ambiguous. Every path the digest index reports is still validated, and an invalid one refuses the resolution rather than being skipped.
  - **ASSUMPTION** (§2.2 and §2.3 are silent on duplicates): when several revisions of one path share a digest, digest selection picks one fixed winner, **the highest non-archived revision with that digest**, in any lifecycle state. It fails only when every revision with the digest is archived. A bare-digest root applies the same rule per path.
  - **ASSUMPTION** (§2.2 is silent): an exact `Semver(v)` selector and a `Tag` resolve in every lifecycle state except archived, like `Revision`. A semver label is an immutable per-path identity (ADR-2). A tag is an explicit operator pointer, so one left on a yanked revision still names it. §2.2 restricts only `Range` and `Latest`.
- **ASSUMPTION: diamonds and conflicts.** Each declaration resolves independently under the fixed §2.2 rules, with no backtracking or unification, and **a lock pins one revision per path**. If several declarations select the same revision of a path, the lock has one entry per distinct constraint, and each entry's `required_by` lists every path declaring it with that constraint (identical constraints merge). If they select different revisions, resolution fails with a `Conflict` error naming both selections. A dependency on another revision of the root's own path is also a conflict. Reasons: the `.noetl` bundle's `manifest.json` (`noetl-bundle/1`, §4.1: `playbooks[]` unique by path with one `digest`, `children[]` by path) and the server's execution pins both identify a child by path, so two revisions of one path in one lock would leave "which one runs" undefined. Backtracking would make the winner depend on search order rather than on §2.2's fixed rules. One entry per constraint keeps what each declaration asked for in `LockEntry.constraint`.
- **Closure and cycles.** A depth-first walk over the sorted declarations. A `DependsOn` cycle is refused with `ResolveError::Cycle`, whose path starts and ends at the cycle's smallest path (`a → b → a`). Templated, optional-missing and remote-peer (`noetl://`) dependencies go to `unresolvable`, with `constraint` set to the text as written (`path[@constraint]` for a missing optional). A required, non-templated, local dependency that fails to resolve refuses with `RequiredDependency`, naming the declaring pin, the target and its `via` location. `Invokes` edges are not pinned. Cycles through at least one `Invokes` edge among closure members are returned in `Resolution.invokes_cycles`: one per strongly connected component, as the shortest cycle through the component's smallest path. `Invokes` targets outside the `DependsOn` closure are ignored.
- **Limits.** `ResolveLimits` defaults to 4096 paths (`DEFAULT_MAX_NODES`, about 2.5× the expected catalog) and a longest `DependsOn` chain of 32 edges (`DEFAULT_MAX_DEPTH`, the §3.3 closure-query default). A lock cannot be truncated, so exceeding either is an error (`TooManyNodes` / `TooDeep`).
- **Lock form.** Entries are in a *canonical* topological order: dependencies first, ties broken by the smallest path (Kahn), then a path's entries by the canonical JSON of their constraint, with the root entry last. The root entry has empty `required_by` and records the root reference as a constraint: `Latest → "any"`, and an exact semver `v → "=v"` with build metadata dropped. The root entry's constraint is informational; its pin is authoritative. `unresolvable` is sorted by `(required_by.path, required_by.revision, location, constraint, reason)` without duplicates. Requiring the canonical order makes equal closures byte-equal. `Lock::validate` checks every invariant, and plain serde deserialization runs it too:
  - `format` is `noetl-lock/1`; `resolver` is a semver; `resolved_at ≥ 0`;
  - one pin per path; no duplicate `(path, constraint)`; sorted `required_by` naming in-lock paths;
  - an entry's constraint agrees with its pin;
  - `unresolvable.required_by` is a pinned version;
  - at most 16,384 entries, 16,384 unresolvable dependencies and 8 MiB of canonical JSON. `from_canonical_json` checks the size before parsing and refuses non-canonical bytes.

  The UnresolvedReason wire form is `templated | optional_missing | remote_peer`. A golden test pins the bytes and digest.
- **Facade.** `LockVersion { revision, meta, lifecycle, lock }` has resource type `lock`, path `lock_path(root)` = `<ns>/locks/<root rest>`, and content equal to the whole lock's canonical JSON, so `content_sha256` is the lock digest. When present, `meta.media_type` is `application/vnd.noetl.lock+json` and `meta.canonical_digest` is the lock digest; the two coincide because the content is already canonical JSON. Derived attributes are `sys.lock.{root, root_digest, entries, unresolvable, complete}`. It emits no relations.
- **Not checked here.** `DepRole` is not matched against the target's resource type. Checking `ChildPlaybook → playbook` and similar pairs is left to extraction and the store (PRs 14 and 17). *As built (PR 14):* the store now checks it when recording a lock (role check, below); the resolver itself still does not.

*As built (PR 14) — dependency graph and lock recording (store: `crates/catalog-store/src/store/graph.rs`; non-persisted DTOs: `catalog_model::graph`):*
- **No new persisted variant or field.** A recorded lock is written with existing shapes that release N (v1.7.0) already reads: the PR 12 publish rows of a `lock` entity (c1 `Registered` with `meta`, its `\u{1}type/lock` row and its `\u{1}digest` row) and, per `Resolved` edge, a c2 `Asserted(Relation { kind: DependsOn(spec), discovered_by: Resolved { at, lock } })` row plus its `ReverseEdge` row, every row with the envelope `actor`. `tests/v1_reader_rejects_v2_records.rs` builds these rows with the production builders (`CatalogStore::publish_rows`, `CatalogStore::resolved_edge_rows`) and shows the current shapes reading them and the frozen v1.0.1 shapes rejecting them.
- **The lock entity** (D1): resource type `lock`, path `lock_path(root)`, `meta.media_type = application/vnd.noetl.lock+json`, `meta.canonical_digest` = the lock digest = `content_sha256` (checked: `canonical_digest(content) == sha256(content)` before anything is appended), recorded through the PR 12 publish path, so the same content at the same path deduplicates onto the existing live (not yanked, not archived) revision, per PR 12 publish semantics (§3.4 as built: after the lock revision is yanked or archived, re-recording the same content issues a new lock revision; owner sign-off, §3.7). **ASSUMPTION:** its `entity_id` is derived from the digest (the first 60 bits as an `i64`): `record_lock` has no caller snowflake, and a deterministic id keeps a replay identical.
- **Effective constraint (review round 3).** The adapter hands the resolver each declaration on a canonical path with its **effective** constraint, the one the declared closure and `rdeps` select by: `{"revision":n}` for a non-templated declaration pinned by `to_entity.version = n`, whatever its spec's constraint says; otherwise the spec's own constraint. So `LockEntry.constraint` is that effective constraint (a declaration `DependsOn { constraint: any }` pinned to `t@1` is locked as `{"revision":1}` at `t@1`, never at latest), and differently pinned declarations of one revision stay distinct: two live pins of one path in one closure are a version conflict (`invalid state: lock refused:`, one pin per path) rather than collapsing into one declaration. The locked closure, the declared closure and `rdeps` therefore agree for a lock recorded from the current declarations.
- **The `Resolved` edges** (D1): one per (non-root lock entry, path in its `required_by`), from the declaring pinned revision to the entry's pin, carrying that revision's own **original** `DependencySpec` (the declaration whose target is the entry's path and whose **effective** constraint is the entry's; the smallest by role, `via`, flags, then original constraint when several), `Provenance::Resolved { at: resolved_at, lock: digest }`.
- ⚠ **Role check (review round 4; owner sign-off on the mapping).** `record_lock` refuses, before anything is appended to c1–c4, any **resolved** declaration (one whose effective constraint selected a lock entry; `unresolvable` ones are exempt) whose `DependencySpec.role` does not accept the selected pin's resource type: `invalid state: lock refused: dependency role <role> does not accept resource type <type> (<from> -> <to>, <via>)`. **Every** resolved declaration of the pin is checked, not only the one the edge carries, so a valid declaration does not excuse an invalid one. The mapping is the pure, EHDB-free `catalog_model::DepRole::accepts_resource_type` (ASCII case-insensitive), deliberately **conservative**: `child_playbook → playbook`; `wasm_plugin → wasm_module`; `mcp_server → mcp`; `agent_tool → tool | mcp | playbook | agent`; `bundle → bundle`; `dataset → dataset | artifact | model`; `credential → credential`; `tool_kind → tool`. The resolver and the graph queries (`closure`, `rdeps`) do **not** apply it: they walk a mismatched declaration as before (a query never refuses on a role).
- ⚠ **Owner sign-off: forged locks via public publish (PR 20).** `publish` accepts resource type `lock` at any path today, so a publisher could place a well-formed lock document at `lock_path(root)` that locked mode (`closure(…, Locked { lock_digest })`) then serves as authoritative for that digest. PR 14 does not change `publish`; **PR 20 should refuse public publishes of the `lock` type** (only `record_lock` writes locks).
- ⚠ **Owner sign-off (D1c): no `sys.lock.*` attributes and no `meta.lock`.** The `typed` facades describe `sys.lock.*` c3 attributes, but c3 folds per **path** (`(name, lang)`), so an attribute could describe only one lock revision of the path; the lock content is the authority and its digest is in `meta`. Nothing writes `meta.lock` on the root entity either.
- ⚠ **Owner sign-off (D2): no declaration API.** PR 14 adds no typed writer for declared `DependsOn` edges. Declarations are what the generic gated `assert_relation` (PR 6) and extraction (PR 17) write.
- **The declared graph is folded per source revision** (D3): `RelationOp::edge_key` omits the source revision, so the v1 `relations_from` fold collapses `a@1 → t` and `a@2 → t`. The graph reads use a private read-side fold of the source path's raw c2 ops keyed `(from revision, to_path, to_version, kind, resolved?)`; the v1 reads are untouched (a test shows `relations_from` unchanged). ⚠ **Owner sign-off:** *one declaration per (revision, target, kind)*: a later `Asserted` row with the same key replaces the earlier one, its `DependencySpec` included; a declared and a `Resolved` edge never collapse into each other. A `Retracted` row (no source revision) removes its key from **every** revision of the source, like the v1 fold. **ASSUMPTION:** an `Asserted` row with an unpinned source belongs to no revision and is ignored by the graph reads. ⚠ **Trust rule (owner sign-off):** a `Resolved` edge counts only when its row carries the envelope `actor` (only `record_lock` writes one; an actor-less `Resolved` row could come from a generic `assert_relation`, so it can neither add nor supersede an edge); declared `depends_on`/`invokes` edges count with or without an actor. **Declarations only (review round 1):** a `depends_on` row with `Provenance::Observed` (execution evidence, §2.3) is dropped from the fold input, so it never becomes a declaration, never supersedes a `Declared`/`Extracted` one with the same key, and is never walked, locked or counted as a dependent; the fold keeps `Declared`/`Extracted` `depends_on` rows (declaration view) and trusted `Resolved` rows (resolved-edge view). `invokes` rows are kept whatever their provenance (no `DependencySpec`; an observed call is a real call).
- **`CandidateSource` adapter** (D4): a private `StoreCandidates` builds each path's `Candidate`s from `revisions(path)` (digest, semver, lifecycle, archived), `tags_of(path)` and the D3 fold, cached per call. The trait is infallible, so the **first store error is captured and fails the call** (never an empty answer). Likewise an **invalid path reported by the digest index** for a bare-digest root is captured (`invalid state: the digest index reports an invalid path …`) and fails the call after resolution, never skipped (so the digest cannot resolve to another path instead; review round 6). **ASSUMPTION:** a revision with no digest (`legacy-raw-only`) is not a candidate (it cannot be pinned); a declaration whose target is neither a canonical path nor a `noetl://` reference is unresolvable: an optional one is listed in `Lock.unresolvable` as `optional_missing`, a required one refuses the lock. A **templated** declaration with blank target text is still a template: listed as `templated` with the placeholder `<empty>`, optional or not, and never refuses the lock (review round 6); a blank malformed target is listed as `<empty>` too.

### 2.7 Pointers to datasets, objects and artifacts (ADR-1)

```rust
pub struct DatasetPointer {                  // resource_type "dataset" | "artifact" | "model"
    pub locator: Locator,
    pub version_id: Option<String>,          // S3 versionId / GCS generation / Iceberg snapshot-id / EHDB op_seq / table watermark
    pub content_digest: Option<Digest>,      // when immutable (objects, result refs)
    pub schema: Option<SchemaFingerprint>,
    pub media_type: Option<String>,          // application/vnd.apache.arrow.file, application/json, …
    pub auth: Option<CredentialRef>,         // reference only
    pub freshness: Freshness,
    pub scope: Option<String>,               // step | execution | workflow | permanent (result_storage.md)
}
pub enum Locator {                           // normalized; credentials in authority are refused (server rule)
    Noetl(String),        // noetl://<tenant>/<project>/<datasets|results|models>/<path>[@v]  (noetl-locator)
    Gs(String), S3(String), Az(String), MinioHttp(String), R2(String),
    Https(String), Db { alias: CredentialAlias, schema: String, table: String },   // db://<alias>/<schema>.<table>
    Ehdb(String),         // ehdb://catalog/<id> | ehdb d9/d5 object key
    File(String),         // dev only; refused by policy in non-dev namespaces
    Iceberg { catalog: String, namespace: String, table: String },    // ASSUMPTION: new scheme; not in the server allowlist yet
    Nats { bucket: String, key: String },                              // ResultRef type "nats"
}
pub struct SchemaFingerprint { pub digest: Digest, pub format: String /* arrow|jsonschema|sql-ddl-digest */, pub columns: Option<u32> }
pub enum CredentialRef { Alias(CredentialAlias), Secret(String /* provider://path#version, EHDB SecretRef grammar */) }
pub struct Freshness { pub ttl_micros: Option<i64>, pub expires_at: Option<i64>, pub observed_at: Option<i64>, pub sla: Option<String> }
```

**Invariants:**
- **Metadata only (ADR-1).** No payload, no rows, no schema bodies and no column names of the pointed-to data go into EHDB. A pointer's data schema is represented only by its fingerprint digest and an optional column *count*. (Contract schemas of playbooks and tools are a separate thing; see §2.4.) Pointer content is capped at 64 KiB.
- A `Locator` string must pass `refuse_inline_credentials()`, which rejects userinfo, `token=`/`sig=`/`X-Amz-Signature` query keys and PEM markers. This mirrors EHDB `SecretRef::parse` heuristics and the server's URI authority rule.
- `CredentialRef` is a non-secret reference (an alias or `provider://path#version`). Resolving it to a value is never a catalog operation, and reading which pointers use a given credential is a `read-sensitive` query (§6).
- `sys.at_uri.<sha256(normalized locator)>` gives reverse lookup by URI.
- A pointer version with a `content_digest` is immutable. A mutable table pointer is a series of revisions, each with a `version_id` watermark.

**Lineage** uses `RelationKind::Produces` (execution-owning playbook version → pointer version) and `Consumes` (playbook version → pointer, constraint optional). Provenance is `Declared`/`Extracted` (from YAML) or `Observed { execution_id }` (from events).

**PR 7 implementation notes.** Everything is in `catalog_model::pointer`. It is pure: nothing dereferences a locator, resolves a credential or writes to the store. The rules are mirrored from noetl/server@d946ad25 (`SOURCE_SCHEMES`, the `PlaybookRef::parse` source arm, `catalog_sources.rs`), noetl/tools@740a2c2 (`noetl-locator`) and noetl/ehdb@6dbd16d (`SecretRef::parse`).

- **Locator shape.** `Locator` is a struct with private fields, not the enum sketched above, so it is valid by construction. `LocatorScheme` names the §2.7 variants, and typed accessors (`db_table`, `iceberg_table`, `noetl_parts`, `bucket`, `key`, `host`) expose the parts. Its serde form is the canonical string, and deserialization goes through `Locator::parse`.
- **Scheme set.** Accepted: the server's `SOURCE_SCHEMES` minus plaintext `http`, which is refused (`REFUSED_SERVER_SCHEMES`). Added as catalog-only (`CATALOG_ONLY_SCHEMES`): `r2` (ASSUMPTION; the server reaches R2 through `minio+https`), `iceberg` (ASSUMPTION, §9) and `nats` (ResultRef). `iceberg` is a parsed scheme accepted by plain `Locator::parse`; ASSUMPTION is a documentation label, not a gate (no cargo feature, no opt-in parse flag), so `iceberg://` pointers can be persisted before §9 settles the scheme. A test pins this; gating it is an owner decision. `MinioHttp` covers both `minio+http` (in-cluster plaintext, which the server allowlists) and `minio+https`.
- **Grammars.**
  - `noetl` uses the noetl-locator grammar, restricted to the kinds `datasets|results|models`. `@` may appear only as the version suffix of the last segment, so the server's `noetl://<instance>/…@2` peer form is refused.
  - `db://<alias>/<schema>.<table>` has no query: the server's `?path=` row lookup is a playbook-source form.
  - `ehdb` is `ehdb://catalog/<positive id>` or `ehdb://<dataset>/<key>`.
  - `file:///<abs>` is accepted by the model and flagged by `is_dev_only()`. Refusing it outside dev namespaces is store/API policy (PRs 15/20).
  - Bucket and container names follow each provider's rules and are refused, never lowercased, when they break them. MinIO allows 1–2 byte bucket names, because the server's own config uses `pb`.
- **Normal form.** The scheme is lowercased. The host is lowercased for `https` and `minio+*`, and the default port is dropped. An IPv6 literal is written in RFC 5952 form. An empty `https` path becomes `/`. Percent-escape hex is uppercased. Nothing else is rewritten, and identifiers keep their case. So `parse(display(x)) == x`. `uri_hash()` is the lowercase sha256 hex of the canonical string, the `<hash>` of `sys.at_uri.<hash>`, which PR 15 writes.
- **Refusals.**
  - Inputs longer than 2048 bytes.
  - Anything outside printable ASCII (IDN hosts must be punycode), the characters `"'<>{}|^` and backtick, fragments, and query strings except on `https`.
  - Malformed `%` escapes, and `%` escapes that encode an unreserved character (so `%2E%2E` is refused), `/`, `\`, `%` or a control character.
  - Empty, `.` and `..` segments.
  - Everything `refuse_inline_credentials` catches. It checks the raw string and up to three percent-decoding rounds for:
    - `@` in any URI authority, including `noetl://` (stricter than the server, whose `noetl` exemption exists only for its `@version` form);
    - signed-URL markers (`X-Amz-*`, `X-Goog-*`, `AWSAccessKeyId`, anywhere);
    - credential keys (`token`, `sig`, `signature`, `access_token`, `api_key`/`apikey`, `password`, `secret`, …) as query keys and as `key=value` path segments, plus `sv` (Azure SAS) and `key` (Google API key) in queries only. Keys are also compared after folding `-` to `_`, and refused when they end in `token`, `secret`, `password`, `passwd` or `signature` (GitLab `private_token`, `api_token`, `sas_token`, `x-auth-token`, `client-secret`, …) or equal `authorization`, `auth` or `jwt`;
    - PEM markers;
    - EHDB's JWT shape, narrowed to `eyJ…` tokens.

    The rules are tried in that precedence, each over every decoded view.
- **Host rules** apply to `https` and `minio+*` as defense in depth for downstream fetchers. They are syntactic only (DNS rebinding is the fetcher's concern).
  - The port must be 1–65535 with no leading zero.
  - A host whose last label is numeric must be a canonical dotted quad. This refuses `2130706433`, `0x7f.0.0.1`, `0177.0.0.1` and `127.1`.
  - An `https` host must be a public FQDN. Refused: single labels, `localhost` and the special-use or private suffixes (`.internal`, `.local`, `.home.arpa`, …), and private, loopback, link-local, CGNAT, documentation, multicast and reserved IPv4/IPv6 ranges, including every IPv4-embedding IPv6 form, the IPv6 documentation (`2001:db8::/32`, `3fff::/20`), benchmarking (`2001:2::/48`), ORCHID (`2001:10::/28`) and SRv6 (`5f00::/16`) prefixes, and the Azure WireServer address `168.63.129.16`.
  - MinIO hosts are in-cluster by design. They refuse only metadata (including Azure WireServer `168.63.129.16`), link-local, unspecified, multicast and reserved addresses, and metadata host names: `metadata`, `metadata.google.internal`, `instance-data`, and any `*.internal` name whose first label is one of those (`instance-data.ec2.internal`).
- **Credentials.** `SecretRef` mirrors EHDB `SecretRef::parse` (512 bytes, material markers, JWT, explicit `[a-z-]+` provider, userinfo). It is stricter in that it refuses whitespace, quotes, queries, empty or `.`/`..` segments, an empty `#`, and any `%` (so `%2e%2e` or `%2F` cannot smuggle traversal past a resolver that percent-decodes). `CredentialRef` serializes externally tagged (`{"alias":…}` / `{"secret":…}`), because an alias and a `provider://` string are not reliably distinguishable. Deserialization re-checks an alias against the material rules and refuses `://` in it. `CredentialAlias` itself (PR 5) is unchanged.
- **DatasetPointer.** It refuses unknown fields at every level (the no-rows guard). `scope` is a closed `PointerScope` enum rather than `Option<String>`. `SchemaFormat` is `arrow|jsonschema|sql-ddl-digest`. `version_id` (at most 256 bytes) and `freshness.sla` (at most 128) are reference strings that must pass `refuse_inline_credentials`. `media_type` uses the §2.3 syntax. In `freshness`, values are non-negative, `expires_at ≥ observed_at`, and when all three are set `expires_at == observed_at + ttl_micros`. **Deserialization validates**: `DatasetPointer` and `Freshness` deserialize through unchecked wire structs (`deny_unknown_fields`) and a `TryFrom` that runs `validate()`, so plain `serde_json::from_str`/`from_value` (the path a server consuming these DTOs takes, PR 22a) refuses exactly what `to_canonical_json` refuses, with the same never-echo errors. `to_canonical_json`/`from_canonical_json` are the content encoding. `from_canonical_json` refuses content over 64 KiB before parsing, non-canonical content and any re-encoding mismatch. The store-side cap is PR 15. No typed facade yet: its derived attribute would be the store-owned `sys.at_uri.*` (PR 15).
- **Errors never echo input.** Each error names the rule that tripped. serde messages that could quote input (`invalid type`, `unknown variant`, `unknown field`) are reduced to their category.
- **Left to the PR 20 publish-time secret-material scan** (pinned by tests, so closing either gap is a visible change):
  - Known vendor token prefixes in a path segment or a query *value* (`ghp_…`, `github_pat_…`, `glpat-…`, `xox[abpr]-…`, `AKIA…`/`ASIA…`, `sk_live_…`). They are fixed-prefix patterns, but the list churns with every vendor and belongs with the publish-time scan.
  - Bare base64 key bodies without a `-----BEGIN` / `PRIVATE KEY` marker, including a PEM body split across fields (for example `version_id` and `freshness.sla`). Each field is checked on its own and by shape; the per-field length caps and character sets limit this but do not prevent it.
- **`WasmModule.location` now refuses inline credentials.** `ModuleLocation::new` (its only constructor, which serde also goes through) runs `refuse_inline_credentials`, so userinfo, signed-URL markers, credential keys, PEM markers and JWTs are refused, as §6 item 3 requires. A persisted `WasmModule` whose location carries a credential no longer decodes; that is intended.
- **OPEN ITEM (owner sign-off required): replacing `ModuleLocation` with `Locator`.** The PR 5 note planned this switch for PR 7, and PR 7 does **not** make it. `Locator` refuses or rewrites values that `ModuleLocation` accepts today (a `noetl://…/plugins/…` location uses a kind outside the pointer kinds, and a schemeless string has no scheme), so the switch would change or refuse persisted `WasmModule` content. Whether and when to switch, and how to migrate those values, is a compatibility decision for the owner. Until it is made, `ModuleLocation` remains the type and the deferral is a tracked roadmap item, not a spec change.

*As built (PR 15) — pointer registration, `sys.at_uri.*` and observed lineage (store: `crates/catalog-store/src/store/pointers.rs`; non-persisted DTOs and pure helpers: `catalog_model::lineage`):*
- **No new persisted variant or field.** A pointer revision is exactly the PR 12 publish rows (`CatalogStore::publish_rows`) of a `dataset` / `artifact` / `model` entity: content = `DatasetPointer::to_canonical_json`, `meta.media_type = application/vnd.noetl.pointer+json`, `meta.canonical_digest` = sha256 of the content = `content_sha256`, plus its type row and `\u{1}digest` row. The URI index is the existing c3 `Set(sys.at_uri.<uri_hash> = Ref(EntityRef::pinned(type, path, revision)))` (`lang: None`; the value is the pinned `Ref`, never the URI string) plus its reverse row, like a PR 13 tag. A lineage edge is the existing c2 `Asserted(Relation { from: pinned playbook revision, to: pinned pointer revision, kind: Produces | Consumes, discovered_by: Observed { execution_id } })` plus its `ReverseEdge`. Every row carries the envelope `actor`. `tests/v1_reader_rejects_v2_records.rs` builds them with the production builders (`publish_rows`, `pointer_uri_rows`, `lineage_edge_rows`): **frozen, verbatim copies of the v1.7.0 (release N) persisted types** (`tests/frozen_v1_7_0/mod.rs`, review round 2 — never the current types, which would round-trip an accidental new field) read every one and re-encode it to the same JSON, as they do every PR 12–14 row (publish, tag, lock, `Resolved` edge); the frozen v1.0.1 shapes reject every one; and a test shows the frozen v1.7.0 reader rejects a row with one extra field or an unknown variant.
- **No `sys.schema.digest`** (owner sign-off, D1): c3 folds one value per `(path, name)`, so it could describe only one pointer revision; the schema fingerprint lives in the pointer content, which is the authority (the reason PR 14 writes no `sys.lock.*`). The §3.2 table's `sys.schema.digest` is therefore not written.
- **`CatalogStore::register_pointer(resource_type, path, &DatasetPointer, actor) -> PointerRegistered { path, revision, digest, deduplicated, uri_hash, index_appended, reverse_repaired }`** (no semver parameter, conservative). Check order and errors in §3.4 as built. **ASSUMPTIONS (owner sign-off):** the path/type mapping `dataset → <ns>/datasets/<rest>`, `artifact → <ns>/artifacts/<rest>`, `model → <ns>/models/<rest>` (exact lowercase types; `system` namespace refused); `entity_id` derived deterministically from path and digest (first 60 bits of `sha256(path NUL digest)`, as PR 14's lock id); `file://` locators refused by the store outright (a dev-namespace policy is deferred to PR 20).
- **The 64 KiB cap on write.** Enforced on the exact canonical content bytes with the model's `check_content_size` (65,536 accepted, 65,537 refused): `invalid identifier: a pointer registration: pointer content is N bytes; the cap is 65536 (ADR-1: metadata only)`. A valid pointer cannot reach the cap (locator ≤ 2,048 bytes, `version_id` ≤ 256, `sla` ≤ 128), so the cap is tested on the model helper's boundary. Since review round 3 the generic `publish`/`import` refuse pointer types outright (D3 below) — before the content is canonicalized, parsed or hashed — so the round 2 raw-size preflight on that path is gone: a multi-megabyte body for a pointer type is refused by a string compare on the resource type.
- **D3, the bypass closure (settled in review round 3, conservative).** v2 `publish()` / `import()` of a `dataset` / `artifact` / `model` are **refused outright** — whatever the content or `meta`, valid pointer content included — with `invalid identifier: a publish|an import of "<path>": a <type> cannot be published or imported; pointer revisions are written only through register_pointer (design/unified-catalog.md §2.7, ADR-1)`, nothing appended. The gate is still checked first; the refusal follows it immediately, before the content is parsed, canonicalized or hashed and before any read. So **every v2 pointer revision is written by `register_pointer`**, with the D2 path mapping and its `sys.at_uri` URI index (and its replay self-heal), and no row-carrying content reaches a pointer type through any v2 write. (Round 2 accepted pointer content through `publish`/`import`; such revisions got no URI row and could sit outside the D2 mapping, so `pointers_at_uri`'s full-set claim was false and no replay could heal them — review round 3.) **Pointer revision (actor-trust rule, review round 3):** a revision is a pointer revision only when the **exact `Registered` row of `(path, revision)`** — the one its view folds — carries the envelope `actor`, its type is a pointer type, its `meta.media_type` is `application/vnd.noetl.pointer+json` and its content decodes as a pointer (`CatalogStore::pointer_revision`, the one definition used by `pointers_at_uri`'s confirmation, the lineage target check and `register_pointer`'s dedup check). **Owner sign-off:** a v1 `register` of these types is unchanged, and its revisions are never pointer revisions — neither a v1 registration (no `meta`, no actor) nor a gated `register()` that carries a valid pointer `meta` and content (no envelope actor). So `pointers_at_uri` never lists one (even when a trusted `sys.at_uri` row names it), `record_observed_lineage` refuses one as a target, and a `register_pointer` whose publish would dedup onto such byte-identical content is refused (`invalid identifier: a pointer registration: "<path>" revision N already holds this content but is not a pointer revision …`, nothing appended; register changed content, e.g. a `version_id`, to allocate a new revision) rather than indexing a revision no read would confirm (review rounds 1 and 3).
- **Lineage** (`record_observed_lineage`, `produced_by`, `consumed_by`, `outputs_of`, `inputs_of`): one edge per call, one-hop reads; see §3.3/§3.4 as built. **ASSUMPTION (owner sign-off):** the source is a `playbook` revision and the target a **pointer revision** (an actor-carrying `Registered` row, a pointer type, the pointer media type and content that decodes as a pointer — so not a v1-registered or actor-less gated-registered `dataset`/`artifact`/`model`, conservative, review rounds 1 and 3); `Produces`/`Consumes` are both written playbook → pointer. Declared/extracted lineage (from YAML) is PR 17; multi-hop is PR 19.

### 2.8 Publishers, signatures, trust

```rust
pub struct PublisherKey { pub id: PublisherId, pub alg: String /* "ML-DSA-87" */, pub public_key_b64: String, pub status: KeyStatus }
pub enum KeyStatus { Active, Revoked { at: i64, reason: String } }   // revocation does not exist in the CLI today
pub struct SignatureRef { pub publisher: PublisherId, pub context: String /* "noetl-bundle/v1" */, pub over: Digest /* manifest */, pub sig_b64: String }
pub struct TrustPolicy { pub namespace: String, pub mode: TrustMode }  // mirrors the CLI Policy
pub enum TrustMode { Open, Trusted(Vec<PublisherId>), DenyAll }
```

**Invariants:**
- `PublisherId` = `"np-" + hex(sha256(pk))[..32]`, which is self-certifying and identical to noetl/cli `src/bundle/sign.rs`.
- The catalog stores only public keys.
- A signed bundle version is published only if its signature verifies and the namespace's `TrustPolicy` admits the publisher.
- **Where trust comes from, by phase.** PR 5 adds `PublisherKey` and `TrustPolicy` as in-memory typed facades only (no verification, no loading, no persistence). PR 18 adds signature verification and enforces the policy at `bundle:` ingest, loading keys and per-namespace policies from a static config file (`CATALOG_TRUST_CONFIG`). A missing or unreadable file means `DenyAll`. PR 20 adds persisted administration (`publisher_key` entities, a per-namespace `trust_policy` record, and the `/keys` and `/trust` admin endpoints). From then on the persisted state is authoritative, and the config file only seeds it once into an empty store. Signature enforcement therefore never runs without a trust source.

**PR 5 path conventions** (PR 20 may finalize them): `publisher_key` at `<ns>/keys/<publisher id>`, `trust_policy` at `<ns>/trust/policy`. `public_key_b64` is kept as a syntax-checked opaque string; catalog-model has no base64 decoder, so `PublisherId::from_public_key(&[u8])` is the derivation and PR 18 checks it against the decoded key.

### 2.9 Entity diagram

```mermaid
classDiagram
    class ResourceType {
      +String name
      +bool executable
      +bool catalogued
      +Option supertype
    }
    class Entity {
      +String resource_type
      +String path
      +u32 version (revision)
      +i64 entity_id
      +String content_sha256
      +Option meta
      +Option archived_at
    }
    class VersionMeta {
      +Option semver
      +Digest canonical_digest
      +Option manifest_digest
      +String media_type
      +Option publisher
      +Option lock
      +Option ttl_until
    }
    class Attribute {
      +i64 entity_id
      +String name
      +AttributeValue value
    }
    class Relation {
      +EntityRef from
      +EntityRef to
      +RelationKind kind
      +Provenance discovered_by
    }
    class DependencySpec {
      +Constraint constraint
      +DepRole role
      +bool optional
      +bool templated
    }
    class PlaybookVersion
    class ToolDef
    class WasmModule
    class Bundle
    class DatasetPointer
    class Lock
    class PublisherKey
    class TrustPolicy
    ResourceType "1" --> "*" Entity : types
    Entity "1" --> "0..1" VersionMeta : meta
    Entity "1" --> "*" Attribute : describes
    Entity "1" --> "*" Relation : from
    Relation --> DependencySpec : DependsOn payload
    PlaybookVersion ..|> Entity : facade
    ToolDef ..|> Entity : facade
    WasmModule ..|> Entity : facade
    Bundle ..|> Entity : facade
    DatasetPointer ..|> Entity : facade
    Lock ..|> Entity : facade
    PublisherKey ..|> Entity : facade
    TrustPolicy ..|> Entity : facade
    PlaybookVersion --> PlaybookVersion : Invokes / DependsOn
    PlaybookVersion --> WasmModule : DependsOn
    PlaybookVersion --> ToolDef : Requires
    PlaybookVersion --> DatasetPointer : Consumes / Produces
    Bundle --> PlaybookVersion : contains
    Bundle --> PublisherKey : signed by
    PlaybookVersion --> Lock : published with
    TrustPolicy --> PublisherKey : admits
```

## 3. Event-sourced storage and schema design (catalog-store on EHDB)

### 3.1 Datasets: still four (AC3 holds)

| Dataset | Forward key | Existing synthetic keys | **New** synthetic keys (same sentinel scheme, `\u{1}`) |
|---|---|---|---|
| `c1_catalog_entity` | `path` | `\u{1}type/<kind>` | `\u{1}digest/<sha256hex>` → rows keyed `(path, revision)`, folded per path (global; §2.2); `\u{1}semver/<path>\u{1f}<semver>` → revision |
| `c2_catalog_relation` | `from_path` | `\u{1}to/<path>` | none: `DependsOn`/`Produces`/`Consumes` reuse forward and reverse edges |
| `c3_catalog_attribute` | `path` | `\u{1}attr/<name>` | none: tags (`sys.tag.*`), URI index (`sys.at_uri.*`) and contract facts reuse the reverse attribute index |
| `c4_catalog_type` | type name | `\u{1}alltypes` | none: new types are rows |

The `ac3_dataset_count_is_fixed` test stays green.

*As built (PR 9):* the `c2` reverse key space is guarded. `assert_relation` and `retract_relation` refuse a `from_path` **or** `to_path` that begins with `\u{1}to/`, with `invalid identifier:` (HTTP 400), before any row is appended (`datasets::assert_relation_endpoints_are_not_reverse_keys`). `to_path` is checked too: the reverse row is keyed `\u{1}to/<to_path>`, so a sentinel target would create a nested synthetic key. `register_from_source` drops, and does not count, an extracted edge that fails the check, because extraction never gates a registration. See [Architecture](../docs/wiki/Architecture.md).

*As built (PR 12) — **owner approval requested for the row shape**:* the `\u{1}digest/<sha256hex>` and `\u{1}semver/<path>\u{1f}<semver>` rows reuse the existing c1 synthetic-index shape `EntityOpKind::TypeIndex { index, path, live }`. **No new persisted variant is added (§2.1 unchanged).** A type row keeps `EntityOp.version = 0`. A digest/semver row carries the **revision** in `EntityOp.version`, so it is keyed `(path, revision)`. It is always `live: true`, append-only and never rewritten, and it always carries the envelope `actor` (§2.1). The c1 gate treats any row under these keys as v2. The semver key drops build metadata (`MAJOR.MINOR.PATCH[-pre]`, ADR-2 uniqueness). `\u{1f}` cannot occur in a canonical `CatalogPath` (no control characters) or in a semver, so the key splits one way only. Every row is indexed by its own key, so none reaches a path-keyed fold or the type listing. Forward entity paths beginning with either new sentinel are refused. Reads: `paths_with_digest` (folded per path) and `revision_by_semver`. Only publish/import (and their repair) write index rows. A legacy revision, or a raw meta `register`, is not indexed, so a PR 19 bare-digest resolve must decide whether to also consult forward rows. AC3 is still 4.

### 3.2 Domain events → store ops

External event names follow the server's dotted style (`catalog.registered`, `execution.catalog_snapshot`). They are what `/api/catalog/v2` returns in audit views and what the server shadow log may mirror.

| Domain event | Payload (fields) | Store op(s) |
|---|---|---|
| `catalog.registered` (existing) | resource_type, path, revision, entity_id, content_sha256, meta? | c1 `Registered(Entity)` + `TypeIndex` (+ `\u{1}digest`, `\u{1}semver` rows when written by `publish`/`import` or the `tick()` repair; a raw `register` carrying `meta` writes none, §3.1) |
| `catalog.archived` / `catalog.restored` (existing) | path, revision, at | c1 `Archived{at}` / `Restored` |
| `catalog.version.lifecycle_changed` | path, revision, from, to, reason, actor, at | c1 **new** `Lifecycle{to, at, reason, actor}` (§2.1) |
| `catalog.tag.moved` | path, tag, from_revision?, to_revision, actor, at (*as built, PR 13: no `at`; see below*) | c3 `Set(sys.tag.<tag> = Ref(pinned))` + reverse row; history = the c3 log itself |
| `catalog.tag.removed` | path, tag, actor, at (*as built, PR 13: no `at`*) | c3 `Unset` + reverse tombstone |
| `catalog.dependency.declared` | from (pinned), to (unpinned), DependencySpec, provenance | c2 `Asserted(Relation{kind: DependsOn})` + `ReverseEdge` |
| `catalog.lock.recorded` | root pin, lock digest, entries count | c1 `Registered(lock entity)` + c2 `Asserted(... Provenance::Resolved)` per entry |
| `catalog.pointer.registered` | pointer facade fields | c1 `Registered` (type dataset/artifact/model) + c3 `sys.at_uri.*`, `sys.schema.digest` (*as built, PR 15: `sys.schema.digest` is **not** written*, owner sign-off; see As built below and §2.7) |
| `catalog.lineage.observed` | execution_id, playbook pin, pointer pin, direction | c2 `Asserted(Produces\|Consumes, Observed{execution_id})` |
| `catalog.signature.attached` | path, revision, SignatureRef, verified_at | c3 `Set(sys.sig.<publisher>)` (Json, opaque) + c2 `Requires → publisher_key` |
| `catalog.key.revoked` | publisher id, reason | c1 `Lifecycle{to: Yanked{reason}, at, reason, actor}` on the `publisher_key` entity |
| `catalog.playbook.deregistered` (spec) | path, revision, reason "ttl" | c1 `Lifecycle{to: Yanked{reason:"ttl"}, at, reason:"ttl", actor:"system:ttl-reaper"}` written by the tick reaper |

Aggregate and stream layout are unchanged: one logical stream per `path` in each dataset, partitioned by `index_key` (store `shard_count = 1`, single writer).

*As built (PR 13), tag rows:*
- **No new persisted variant or field.** `catalog.tag.moved` is the existing c3 `AttributeOpKind::Set(Attribute { name: "sys.tag.<tag>", value: Ref(EntityRef::pinned(<resource type>, path, revision)), lang: None, entity_id: <the target revision's entity_id> })` followed by the existing `Reverse { index: "\u{1}attr/sys.tag.<tag>", path, live: true }`; `catalog.tag.removed` is `Unset { name: "sys.tag.<tag>", lang: None }` followed by the reverse tombstone (`live: false`). `<resource type>` is the target revision's recorded type, lowercased (the store's canonical form). Release N (v1.7.0) reads every one of these shapes; `tests/v1_reader_rejects_v2_records.rs` shows the current shapes reading them and the frozen v1.0.1 shapes rejecting them, only because of the envelope actor.
- **Actor in the envelope.** Both the forward and the reverse row carry `AttributeOp.actor` (§2.1 item 2: "tag `Set`/`Unset` in the envelope actor"), stored trimmed.
- **ASSUMPTION (owner note): no `at`.** `AttributeOp` has no timestamp, and adding one would be a new persisted field that release N cannot read, so PR 13 neither takes nor stores a caller-supplied `at`. The history is the c3 log ordered by `op_seq` (`CatalogStore::tag_history` returns `{op_seq, from, to, actor}`). A wall-clock time for tag events, if the owner wants one, needs a persisted-format change in a later reader/writer cycle.

*As built (PR 14), lock rows (`catalog.lock.recorded`):*
- **No new persisted variant or field.** The lock entity is exactly the PR 12 publish rows (`CatalogStore::publish_rows`) of a `lock` entity at `lock_path(root)`; each `Resolved` edge is the existing c2 `Asserted(Relation { from: <declaring revision, pinned>, to: <entry pin>, kind: DependsOn(<the declaring revision's spec>), discovered_by: Resolved { at: resolved_at, lock: <digest> } })` followed by its `ReverseEdge { index: "\u{1}to/<to path>", from_path, kind: "depends_on", live: true }` (`CatalogStore::resolved_edge_rows`). Every row carries the envelope `actor` (stored trimmed).
- **Row counts.** A lock of *e* entries whose non-root entries are required by *r* (entry, path) pairs appends 3 c1 rows (no semver) and 2·*r* c2 rows, nothing to c3 or c4 (no `sys.lock.*`, §2.6 as built). A deduplicated replay appends nothing.
- **Event fields.** The domain event's "root pin, lock digest, entries count" are the `LockRecorded` result (`root`, `digest`, `entries`), not a stored record.

*As built (PR 15), pointer and lineage rows (`catalog.pointer.registered`, `catalog.lineage.observed`):*
- **No new persisted variant or field** (§2.7 as built). `catalog.pointer.registered` is the PR 12 publish rows of the pointer entity (3 c1 rows: forward, type, digest; no semver) followed by `Set(sys.at_uri.<uri_hash> = Ref(pinned(type, path, revision)))` and its reverse row `Reverse { index: "\u{1}attr/sys.at_uri.<uri_hash>", path, live: true }` (2 c3 rows) — **not** `sys.schema.digest` (owner sign-off, §2.7 as built). A deduplicated replay appends nothing (or only a missing c3 row, §3.4). `catalog.lineage.observed` is `Asserted(Relation { Produces | Consumes, Observed { execution_id } })` plus `ReverseEdge { index: "\u{1}to/<pointer path>", from_path: <playbook path>, kind: "produces" | "consumes", live: true }` (2 c2 rows). Every row carries the envelope `actor`, stored trimmed.
- **`sys.at_uri` is append-only** (D4): never `Unset`, never tombstoned. A URI change writes the new hash's row and keeps the old one.
- **Event fields.** The domain events' fields are the `PointerRegistered` / `LineageRecorded` results, not stored records (as for PR 13/14).

- Every multi-record key is folded with `fold_latest_by` keyed by the true identity: per revision in c1, `(name, lang)` in c3, `edge_key()` in c2.
- Results are never taken with `.last()`, which keeps the "1 of 49" lesson.
- Every new read returns `{count, complete: true, items}`.

### 3.3 Projections and indices (all folds, no new storage)

| Query | Projection |
|---|---|
| resolve by ref | c1 forward fold per revision + Lifecycle (archived revisions excluded); `\u{1}digest` folded per path, filtered to the ref's path, or for a bare digest required to match exactly one path (else `409 ambiguous`); `\u{1}semver`; c3 `sys.tag.*` on path |
| list by type | existing `\u{1}type/<kind>` |
| tags of a path / paths with tag | c3 forward / `\u{1}attr/sys.tag.<tag>` |
| dependency closure | BFS over c2 forward edges `DependsOn`/`Invokes` (pinned edges for a lock, unpinned for "as declared") |
| reverse deps / impact | BFS over `\u{1}to/<path>` reverse edges; version-aware filter in memory |
| pointer by URI | `\u{1}attr/sys.at_uri.<hash>` |
| lineage (produced-by / consumed-by) | c2 reverse edges on the pointer path filtered by `Produces`/`Consumes` |

*As built (PR 13), tags:* `tags_of(path) -> BTreeMap<tag, revision>` folds the path's c3 forward rows per tag (latest wins), counting only **trusted** rows: name `sys.tag.<tag>` with a tag that passes `validate_tag_name`, `lang: None`, the envelope `actor` present, and for a `Set` a pinned `Ref` (revision > 0) to the same path (tags never cross paths). `paths_with_tag(tag) -> TaggedPaths { tag, count, complete: true, items: [{path, revision}] }` is the full set sorted by path (the §3.2 read rule; a struct rather than PR 12's bare `Vec<(path, revision)>` so it carries `count`/`complete`). Its candidates are every path the `\u{1}attr/sys.tag.<tag>` reverse index ever named (live or tombstoned) plus every path with an actor-carrying forward `sys.tag.<tag>` row, taken from an in-memory index of the c3 log (scanned once after open in bounded batches, then incrementally from a watermark; nothing persisted); each candidate is then **confirmed against `tags_of`**, so a stale, missing or forged reverse row never changes the answer — including a crash after the forward row of a path's first tag. `tag_history(path, tag)` lists the trusted rows of one tag in `op_seq` order. All three read whatever the gate says; `paths_with_tag`/`tag_history` refuse an invalid tag name with `invalid identifier:`. Tags are **not** added to `RevisionView` (PR 19) and there is no `CandidateSource` adapter yet (PRs 14/19).

**Cost (`paths_with_tag`).** The first call after open scans the **whole c3 log** once (O(c3 ops), every attribute row of every path, not only tag rows), draining each shard in bounded batches (`read_partition_after_limited`, 1,024 records) and keeping only `(tag, path)` pairs of actor-carrying `sys.tag.*` forward rows, so peak memory is not the whole log; it still runs under the API mutex (the scan-cache lock, inside a request that holds the API mutex), so that first call blocks other catalog requests for its duration. After that an in-memory watermark limits each call to newly appended c3 ops. Every call also reads the tag's whole reverse key and one `tags_of` (a read of the candidate's c3 forward rows) per candidate path. Like `tick()`'s first scan (§3.4 lifecycle *Cost*) this is accepted at the expected scale (about 1,600 objects); a persisted index would be a new storage format and is out of scope.

*As built (PR 14), dependency closure and reverse impact:* inherent `CatalogStore::closure(path, revision, mode, depth) -> DependencyClosure` and `CatalogStore::rdeps(path, revision: Option<u32>, depth) -> ReverseDependencies` (DTOs in `catalog_model::graph`, not persisted). Both read whatever the gate says, are deterministic (sorted nodes, edges, leaves and cycles) and return `count`, `edge_count`, `depth_reached`, `truncated` and `complete = !truncated`.
- **Depth and size (D6).** `depth` defaults to 32 (`DEFAULT_GRAPH_DEPTH`); ⚠ **owner sign-off:** more than 32 (`MAX_GRAPH_DEPTH`) is **refused** (`invalid identifier: … depth 33 is more than the 32 maximum …`, 400), never clamped. At a node at the depth limit, an edge (in rdeps, a dependent) whose other end is **already a node of the answer** is still listed, and a cycle it closes is reported (so `a → b → a` at depth 1 is complete, with both edges and the cycle). Only an edge that would add a **new** node beyond the limit, or a new node past the 4,096-node cap (`MAX_GRAPH_NODES` = the resolver's `DEFAULT_MAX_NODES`), makes the answer `truncated` (the edge to a node left out is omitted too). This is deterministic: the walks are breadth-first, so every node within the limit is in before any node at the limit is expanded. A node at the limit whose only edges are leaves (templated, `noetl://`, malformed, unselectable; in locked mode the lock's `unresolvable` entries) does **not** truncate, and its leaves are listed. The 4,096 cap cannot be bypassed: the capped variants are private (in-crate tests only).
- **Declared mode** (`GraphMode::Declared`): breadth-first over each revision's declared `depends_on` (`Declared`/`Extracted` provenance) and `invokes` edges from the D3 per-revision fold (§2.6 as built), each target **selected now** with the resolver's §2.2 rules (`select_constraint`: a target **pinned** by `to_entity.version = n` — a pinned declared `depends_on` or a pinned `invokes` — as `{"revision":n}`, whatever the declaration's constraint says, exactly as `rdeps` counts a pinned edge; else a `depends_on` by its constraint and an `invokes` as latest). The edge's reported `constraint` is that selection constraint (`{"revision":n}` for a pinned target). A pin to a missing revision is an `unselectable` leaf, never a fallback. `record_lock` resolves each declaration by the **same** effective constraint (§2.6 as built), so for one revision the declared closure, `rdeps` and a lock recorded from the same declarations agree on every pinned target. Templated, `noetl://`, malformed, optional-missing and unselectable targets are **leaves** in `unresolved` (`templated | remote_peer | invalid_target | optional_missing | unselectable`), never errors. A leaf's `target` renders exactly as the lock's `UnresolvedDep.constraint` does (review round 6): template text and a `noetl://` peer URI verbatim (never `uri@constraint`, whatever the constraint), a blank templated or malformed target as `<empty>`, so declared and locked modes report identical targets. Cycles (an `invokes` recursion, or a `depends_on` cycle a declaration can contain) are listed in `cycles`, never refused. `Resolved` edges are not walked. Locked-mode edges carry `role: None` and `optional: false` (`GraphEdge.optional` doc): a lock entry records only the pin and the constraint.
- **Locked mode** (`GraphMode::Locked { lock_digest }`): ⚠ **owner sign-off:** the caller names the lock **digest** explicitly (there is no "latest lock" selection); it must be a recorded lock revision at `lock_path(path)` whose root is `path@revision` (else `not found:`). The nodes and edges are the **lock document's** (the lock is authoritative, not the `Resolved` edges, which a crash can leave incomplete), each edge with `Resolved { at, lock }` provenance; the lock's `unresolvable` entries are the leaves. Only the lock revisions whose recorded canonical digest is `lock_digest` are parsed (the parsed document's digest is still re-checked), never every lock revision of the path per query. A test shows the locked closure equal to the lock document, and (review round 3) equal to the declared closure for a pinned declaration. ⚠ **Owner sign-off (PR 20):** public `publish` still accepts resource type `lock` at any path, so a publisher could place a well-formed lock at `lock_path(root)` that locked mode serves as authoritative for its digest; PR 20 should refuse public publishes of the `lock` type (§2.6 as built, §3.7).
- **Reverse impact.** Candidates for a target are every source path its `\u{1}to/<path>` reverse rows ever named (live or tombstoned) plus every source path with a forward `depends_on`/`invokes` row naming it, from an in-memory index of the c2 log (`EdgeScan`: scanned once after open in bounded batches of 1,024, then incrementally from a watermark; nothing persisted, like PR 13's tag index; brought up to date **once per `rdeps` call**, before the walk, so each per-target lookup is a plain in-memory map read — review round 5). **Every candidate is confirmed against its D3 forward fold**, so a stale, forged or missing reverse row (a crash between an edge's forward and reverse rows) never changes the answer. **Dependents are registered revisions (review round 5):** an edge counts only when its source `(path, revision)` has a `Registered` op, so a raw or forged forward row from a revision (or path) that was never registered adds no phantom node. With a revision, an edge whose target is **pinned** (`to_entity.version`: a `Resolved` edge, a pinned declaration, a pinned `invokes`) counts only when it pins that revision, its constraint not consulted; an **unpinned** declared `depends_on` when its constraint selects that revision now; an unpinned `invokes` when latest is that revision. Untrusted (actor-less) `Resolved` edges never count. Asked without a revision, the root node `(path, None)` stands for every revision of the path: a revision of the path that depends on the path is the root itself (listed once) and is reported as the self-cycle `[path, path]`.
- **Cost (measured).** Per path reached: three indexed reads (c1 revisions, c3 tags, c2 forward rows), cached for the call, plus the target's reads for selection; per `rdeps` target, one reverse-key read and one in-memory `EdgeScan` map read (the index is refreshed once per call: one tail read per c2 shard); all under the API mutex. The first `rdeps` after open also scans the **whole c2 log** once. **`record_lock` edge build** (step 5): each snapshot indexes its declarations by `(revision, target path, effective constraint)` once, so each resolved edge's declaration lookup is one map read (O(E) per lock, not O(E²) — review round 5). On the 1,600-node synthetic graph of `tests/dependency_graph.rs` (20 layers × 80 nodes, 2,700 edges, debug build, Apple Silicon): seeding took ≈ 41 s (≈ 4 ms per fsynced append); a declared closure of 150–220 nodes took ≈ 210–260 ms; `rdeps` of 1–130 nodes took ≈ 1–530 ms, the first one (including the c2 scan) ≈ 160 ms. **The first `rdeps` after open** costs O(c2 ops): it drains every c2 shard once in batches of 1,024 under the API mutex (later calls read only rows appended since). **`record_lock` replay** (step 7) costs no forward c2 read (each source path's trusted `Resolved` identities, for the exact-identity check, are computed from the same forward rows its snapshot already read in step 4; review round 6) and at most one c2 read per distinct target path (its reverse key, only when an edge is already present), each read **once per call** and updated in memory with the call's own appends, plus two appends per missing edge and one per repaired reverse row; all under the single writer. Both results are checked against a brute-force walk of the same graph.

Closure sizes are small: about 1,600 resources are expected (comment in `store.rs`). In-memory BFS over the folds is therefore acceptable, and depth is capped (default 32) with an explicit `truncated` flag. **No cached projection is introduced**, because of the read-your-writes problem with TTL caches ([design spec §7](catalog-model.md#7-read-your-writes), noetl/server `catalog_read.rs`).

*As built (PR 15), pointer by URI and lineage:* inherent reads, no gate (they read with `CATALOG_V2_WRITES` off), deterministic, full sets (`count`, `complete: true`, sorted items), DTOs in `catalog_model::lineage`.
- **`pointers_at_uri(uri) -> PointersAtUri { uri, uri_hash, count, complete, items: [{path, revision, resource_type, archived, lifecycle}] }`** (and `pointers_at_locator(&Locator)`). The URI is parsed and normalized by `Locator::parse` (an invalid one is `invalid identifier:`, never echoed), so every spelling of one normal form answers alike (`HTTPS://Data.Acme.COM:443` = `https://data.acme.com/`) and different keys never do (`s3://b/Key` ≠ `s3://b/key`). Per path, the item is the **highest confirmed** revision registered at that URI. Candidates: every path the `\u{1}attr/sys.at_uri.<hash>` reverse key ever named plus every path with an actor-carrying forward `sys.at_uri.<hash>` row from the in-memory c3 scan (PR 13's `TagScan`, generalised: one watermarked pass fills both tag and URI candidates; nothing persisted). Each trusted (actor-carrying, `lang: None`, pinned `Ref` to the same path) row's revision is **confirmed first** — a pointer revision (§2.7 as built: its exact `Registered` row carries the envelope actor, a pointer type, `meta.media_type` = `application/vnd.noetl.pointer+json`, content that decodes) with a locator hashing to the queried hash — and only then is the highest confirmed revision per path taken (review round 1: collapsing to the highest row first let a higher stale, forged or malformed row mask a valid lower revision). So a missing, stale or forged row never changes the answer. **The full set (review round 3):** every v2 pointer revision is written by `register_pointer` (the generic `publish`/`import` refuse pointer types, D3), which writes the URI row right after c1 and heals a crash on replay, so no pointer revision exists without a path to its URI row. ⚠ **No lifecycle filtering** (owner sign-off, split decision): yanked or archived revisions are listed with `archived` / `lifecycle`; callers decide.
- **`produced_by(pointer, revision?)` / `consumed_by(pointer, revision?)` / `outputs_of(playbook, revision)` / `inputs_of(playbook, revision)` -> LineageEdges { count, complete, items: [{playbook_path, playbook_revision, pointer_path, pointer_revision, kind, execution_id}] }`**, one hop (no depth; multi-hop is PR 19), one item per edge identity, sorted, execution ids listed (`execution_ids()`). All four answer from the **lineage index** (review round 1), an in-memory, watermarked fold of the c2 log kept in PR 14's `EdgeScan` as a **separate structure that `rdeps` never reads**, filled by the same pass: per source path, the live trusted identities of the **lineage fold** with the `op_seq` that first recorded each; target path → the source paths that ever had one (a superset, confirmed against the per-source identities on read); and per `(\u{1}to/<target>, source, kind)` the latest lineage reverse row's `live` and the latest actor-carrying one's. Into a pointer: the sources of the target, each confirmed against its live identities. Out of a playbook revision: its live identities. Reverse rows never decide an answer. **The lineage fold** keys by `(from revision, to path, to revision, kind, execution_id)` (`RelationOp::edge_key` omits the source revision and the execution, PR 14 lesson); only actor-carrying `Observed` `Produces`/`Consumes` rows with both ends pinned count (a forged actor-less row from a generic `assert_relation` is ignored); a `Retracted { to, kind }` removes every identity towards that pin and kind, as the v1 fold does.
- **Not in the dependency graph (D6).** `Produces`/`Consumes` never enter `closure`, `rdeps` or `record_lock` (`kind_label` covers `depends_on`/`invokes` only); a test shows all three answers identical before and after lineage writes.
- **Cost.** `pointers_at_uri`: one reverse-key read, the incremental c3 scan (the first call after open scans the whole c3 log once, as `paths_with_tag`), then per candidate one c3 and one c1 indexed read. Per candidate path, `pointers_at_uri` tries the trusted revisions highest first, one c1 indexed read each, until one confirms. `register_pointer`'s replay self-heal decision reads the **same incremental c3 scan** (which also keeps the latest actor-carrying `sys.at_uri` reverse row per `(hash, path)`), never every reverse row under the hash: N replays of N paths sharing one URI are O(N log N) plus the new rows, not O(N²) under the writer (review round 2). `produced_by`/`consumed_by`/`outputs_of`/`inputs_of` (and `record_observed_lineage`'s replay and self-heal decisions): **the first lineage or `rdeps` call after open scans c2 once** (bounded batches); **afterwards each call reads only the ops after the watermark** (one tail read per shard, O(new ops), including this store's own appends) and answers from memory — never a rescan of a source's or a target's whole history, which grew with every execution (review round 1: recording was quadratic). All under the API mutex; nothing persisted.
  - **Memory (review round 2).** The lineage index keeps **every live trusted lineage identity** in memory, unbounded: one entry per `(playbook path, playbook revision, pointer path, pointer revision, kind, execution_id)` — i.e. it grows with every recorded execution (roughly one `BTreeMap` entry of two short strings plus ~24 bytes per edge, order 100–200 bytes per edge including map overhead, so ~100–200 MB per million recorded edges), plus one target → sources set per pointer path and one entry per lineage reverse key `(\u{1}to/<pointer>, playbook, kind)`. The c3 scan likewise keeps, per `sys.at_uri` hash, the candidate paths and the latest actor-carrying reverse row per `(hash, path)` (O(registered pointer paths × URIs)). Rebuilt from the log after every open; nothing persisted. **Follow-up** if execution volume grows: bound or page the in-memory lineage index (e.g. a persisted per-pointer lineage index or an LRU over sources), together with the per-path graph index below.
  - **Lineage rows and the dependency graph reads (review round 2).** Lineage forward rows live under the **playbook's** path in c2 (one `Asserted` row per recorded execution and edge), and the graph reads key c2 by source path. `path_snapshot` (used by `closure`, `rdeps` confirmation and `record_lock`) now drops every non-graph row (`produces`, `consumes`, any kind but `depends_on` / `invokes`, and their retractions) **before** cloning or folding, so the folds and the cloned set no longer grow with executions; the answers are unchanged (a test compares them with lineage rows present and absent). ⚠ **Still O(recorded executions):** the indexed c2 read of a playbook path itself returns (deserializes) every lineage row under it, in `path_snapshot` and in the v1 `relations_from` (which also returns them, as v1 always listed every live edge). **Follow-up (PR 19):** a per-path graph index (graph kinds only, e.g. a separate key or a watermarked in-memory per-path cache) if execution volume makes that read significant.

### 3.4 Idempotency and concurrency

- EHDB `ehdb-l0` has no expected-version append, and only D1 has dedupe (noetl/ehdb `crates/ehdb-l0/src/dataset.rs:194`). Catalog writes are therefore serialized behind the existing API mutex (`SharedRepository = Arc<Mutex<…>>` in `catalog-api/src/lib.rs`), and the following check-then-append steps are atomic under that single writer:
  - **publish**: if **this** path already holds digest `<d>` at a resolvable revision (not yanked, not archived), return that revision (the highest, if several). Rows for other paths are ignored (dedup is per path). ⚠ **Spec amendment, pending owner sign-off (PR 12):** the words "at a resolvable revision (not yanked, not archived) … (the highest, if several)" were added to this normative bullet in PR 12 (it previously said only "already holds digest `<d>`"). The change follows from §2.3 (a yanked revision is republished as a new revision) and §2.2 (archived revisions are unresolvable), but it is a rewrite of the spec, not only an as-built note, so it needs the same owner approval as the row shape below. *As built (PR 12):* decided from the path's forward rows, not the index alone (§2.3 As built). Otherwise allocate `max(revision)+1` and append a `\u{1}digest/<d>` row keyed `(path, revision)`.
  - **import** (internal scope only, ADR-2 exception): the caller supplies `revision`. It is accepted only if `revision == max(revision)+1` (the next expected one), or if `(path, revision)` already exists with the same `canonical_digest` (idempotent replay, returns `deduplicated: true`). The same revision with a different digest is refused (`already exists:`), and a gap (`revision > max+1`) is refused with the expected revision in the error, so the caller can back-fill in order. An earlier revision of the path already holding the same digest does **not** block `revision == max+1` (the server's history is replayed as is; §7 row 12, ADR-2).
  - **tag move**: the request carries `expected: Option<Revision>`, and a mismatch returns a `409`-style `InvalidState`. This is compare-and-swap under the mutex.

    *As built (PR 13):* inherent `CatalogStore::move_tag(path, tag, revision, expected: Option<u32>, actor) -> TagChange { op_seq, changed, previous, current, reverse_repaired }` and `remove_tag(path, tag, expected, actor)`; no trait method, no HTTP route (PR 20), no CLI (PR 24).
    - **CAS semantics.** `expected: None` means "the tag must currently be absent" (create-only); `Some(r)` means "it must currently point at `r`". A mismatch is `invalid state: tag compare-and-swap conflict: expected <absent|revision n>, found <absent|revision m> …` and nothing is appended (`catalog-api` would map it to 500 today; PR 20 maps it to 409). An **unconditional move** is a read (`tags_of`) followed by the CAS with the value read, retried on conflict. Moving to the revision the tag already names, with a matching `expected`, is a no-op (`changed: false`, the existing row's `op_seq`). Removing an absent tag with `expected: None` is an idempotent success (`changed: false`, nothing appended); any other removal mismatch is a conflict.
    - **Check order** (move; removal skips the revision and target-state steps), nothing appended before step 8, all under the single writer: 1 the gate (`invalid identifier: v2 write refused: a tag move|a tag removal …`, 400, before any read and whatever else is wrong); 2 the path (a canonical `CatalogPath`, so no synthetic key); 3 the actor (the shared `validate_actor` rules); 4 the tag (`validate_tag_name`: `[a-z][a-z0-9._-]*`, at most 128 bytes, nothing that reads as another selector — `latest`, `3`, `1.2.3`, `v1`, `V2`, `^1`, `sha256:…`), `revision ≠ 0`, `expected ≠ Some(0)`, and `<path>@<tag>` parsing back (`CatalogRef::parse`) as that path with a `Tag` selector equal to the tag (with paths ≤ 512 and tags ≤ 128 bytes this always fits the 2048-byte reference limit, so it is a backstop); 5 existence (`not found:` — the move needs a `Registered` op for `(path, revision)`, the removal any `Registered` op for the path); 6 the target (`invalid state:`): a currently **archived** revision (legacy archive, not restored) and a revision whose latest lifecycle is **Yanked** are refused, `Draft`/`Published`/`Deprecated` are accepted — **skipped for the no-op** (the tag already names `revision` and `expected` equals it): nothing moves, so confirming (and self-healing) a tag that survived a later archive or yank of its revision is not refused, while every real move onto an archived or yanked revision still is, and is refused here before the CAS (so a stale `expected` on such a move still reads as the target refusal); 7 the CAS; 8 append the forward row, then the reverse row (or, for the no-op, at most the self-heal row).
    - **ASSUMPTION (owner sign-off): yanked/archived targets and surviving tags.** Pointing a tag at a yanked or archived revision is refused (step 6). But an existing tag is **not** removed or moved by a later archive or yank of its revision: it survives (`tags_of` unchanged), and per the PR 8 resolver a tag on a yanked revision still resolves while one on an archived revision does not. It can still be removed, moved off it, or confirmed by a no-op move (step 6 is skipped for the no-op).
    - **Crash ordering and self-heal (D6).** Forward row first, then reverse row (§3.4 "crash ordering"). Reads never trust reverse rows alone (§3.3 as built). `move_tag`/`remove_tag` **self-heal**, only on their no-op branches (a no-op move; an idempotent removal of an absent tag): when the folded **actor-carrying** reverse row for `(tag, path)` (the latest reverse row for the path that carries an envelope `actor`) disagrees with the forward state, the call appends only the corrective reverse row (with the call's actor) and reports `reverse_repaired: true`; a second call appends nothing. A real move or removal never reads the reverse index: it appends a fresh reverse row anyway, which becomes the latest. **Actor-less reverse rows are ignored and never touched**, consistent with `tags_of` ignoring actor-less forward rows: a forged actor-less `Set` + live reverse pair (an older binary's generic v1 write) stays visible to both v1 reads (`attributes()` and `resources_with_attribute`) rather than having its reverse row tombstoned, which would make the two v1 reads disagree. A refused call (any step 1–7) heals nothing.
    - **Cost (self-heal read).** The self-heal reads every row under `\u{1}attr/sys.tag.<tag>` (all paths that ever carried the tag, O(rows for that tag)) under the single writer; that is why only the no-op branches read it. A real change costs one read of the path's c1 history, one of its c3 forward rows, and two appends. `tick()` is **not** changed for tags: it stays the c1 publish-index repair, and a test shows it appends nothing after tag operations.
  - **lifecycle**: only legal transitions are accepted (§2.3).
  - **lock record** — *as built (PR 14):* inherent `CatalogStore::record_lock(root: &CatalogRef, resolved_at: i64, actor: &str, limits: ResolveLimits) -> LockRecorded { lock_path, revision, digest, op_seq, deduplicated, root, entries, edges, edges_appended, reverse_repaired, unresolvable }`; no trait method, no HTTP route (PR 19/20), no CLI.
    - **Check order** (D5), nothing appended before step 6, all under the single writer: 1 the gate (`invalid identifier: v2 write refused: a lock record …`, 400, before any read); 2 the actor (shared `validate_actor` rules) and `resolved_at ≥ 0` (`invalid identifier:`); 3 the root: ⚠ **owner sign-off:** a root in the reserved `system` namespace or a root that is itself a `lock` (by the reference's type or any recorded revision's type) is refused (`invalid identifier: a lock record: …`), and the lock path must be a valid `CatalogPath`; checked again on the resolved pin (a bare-digest root has no path before resolution); 4 resolve with the PR 8 resolver over the store (§2.6 as built), each declaration by its **effective** constraint (`{"revision":n}` for a declaration pinned to `n`), which is what `LockEntry.constraint` records (the `Resolved` edge keeps the original `DependencySpec`); 5 build the lock, check `canonical_digest(content) == sha256(content)`, validate the `LockVersion` facade and build every `Resolved` edge, applying the **role check** (§2.6 as built: a resolved declaration whose `DepRole` does not accept the pin's resource type is `invalid state: lock refused: dependency role <role> does not accept resource type <type> (<from> -> <to>, <via>)`); 6 the lock entity (PR 12 publish path, which also applies the PR 10 type rule and digest dedup onto the existing live (not yanked, not archived) revision, per PR 12 publish semantics); 7 the edges, each forward then reverse.
    - **Error prefixes.** A root that selects nothing is `not found: a lock record: …` (404); a malformed reference or an invalid root tag `invalid identifier: a lock record: …` (400); a cycle, a version conflict, a required dependency that does not resolve, too deep / too many nodes, an ambiguous bare digest, a dependency role that does not accept the pin's resource type, inconsistent candidates or a lock-build failure `invalid state: lock refused: <detail>` (a cycle names its path: `lock refused: DependsOn cycle: ns/a -> ns/b -> ns/a`; `catalog-api` would map it to 500 today, PR 19/20 decide the v2 status). A failed store read fails the call. Templated, optional-missing and remote-peer dependencies go to `Lock.unresolvable` and are returned in `LockRecorded.unresolvable`.
    - **Crash ordering and replay self-heal.** The lock entity is written first (it is authoritative), then each edge forward-then-reverse. A replay with the same inputs dedups the entity, skips every edge whose **exact identity** — `(from path, from revision, to path, to revision, DependencySpec, Resolved { at, lock })` — is among **all** the source's trusted forward rows (retractions honoured; not only the D3 fold's latest per key, so replaying an older lock after a newer one, or a revision declaring one target twice, e.g. unpinned `any` plus pinned `{"revision":3}`, appends nothing), appends the missing ones (`edges_appended`) and re-appends a reverse row whose latest row (or latest actor-carrying row) for `(from, depends_on)` is not live (`reverse_repaired`); a second replay appends nothing. The edges of one call are deduplicated by identity before writing (`LockRecorded.edges` counts distinct edges). **Spec drift (review round 4):** the identity includes the full `DependencySpec`, so if a declaration's `via` or `role` changes while its (effective) constraint does not, a replay with the same `resolved_at` deduplicates the lock entity (same content, same digest) but appends a **second** `Resolved` edge with the same `(at, lock)` and the new spec; the D3 fold keeps the later one, and a further replay appends nothing (idempotent again). `tick()` is unchanged and repairs no edges; the reads never depend on the reverse rows (§3.3 as built).
    - ⚠ **Owner sign-off: caller-supplied `resolved_at` and its churn.** The store has no clock, so `resolved_at` (epoch micros) comes from the caller and is part of the lock **content**: re-locking the same closure with another `resolved_at` writes a new lock revision and a new set of `Resolved` edges (the D3 fold keeps one `Resolved` edge per (revision, target), so the latest lock's edge supersedes the earlier one in the graph reads; the earlier lock document stays readable by digest, and replaying the earlier lock appends nothing, since replay presence is decided by exact identity, not by the fold). Callers that want dedup must reuse `resolved_at`.
    - ⚠ **Owner sign-off: lock dedup after a yank or archive (review round 5; behaviour kept).** The same lock content dedups onto the existing live (not yanked, not archived) revision, per PR 12 publish semantics: a yanked or (legacy-)archived lock revision is never handed back as the current lock. So re-recording identical content (same closure, same `resolved_at`) after the lock revision was yanked or archived **issues a fresh lock revision** (`deduplicated: false`, 3 c1 rows), while its `Resolved` edges, which carry the same lock digest and `resolved_at`, dedup by exact identity and append nothing new (`edges_appended: 0`). Consistent with PR 12 (§2.3: a yanked revision is republished as a new revision). A test shows it (`a_yanked_lock_is_re_recorded_as_a_new_revision_and_appends_no_edges`).
    - **Lock lifecycle.** Lock entities start `Published`; nothing yanks or archives them automatically.
  - **pointer registration** — *as built (PR 15):* inherent `CatalogStore::register_pointer(resource_type, path, &DatasetPointer, actor) -> PointerRegistered`; no trait method, no HTTP route (PR 20), no CLI.
    - **Check order**, nothing appended before step 6, all under the single writer: 1 the gate (`invalid identifier: v2 write refused: a pointer registration …`, before any read); 2 the actor (shared `validate_actor`); 3 the type (`dataset`/`artifact`/`model`) and path (canonical, not `system`, second segment `datasets`/`artifacts`/`models` per type); 4 `DatasetPointer::validate` and no `file://`; 5 the canonical content, the 64 KiB cap on its exact bytes, the `from_canonical_json` round-trip guard, and sha256 = canonical digest (else `invalid state: pointer refused: …`); 6 the PR 12 publish (PR 10 type rule `already exists:`, per-path digest dedup onto a live revision); 7 the `sys.at_uri` forward row, then its reverse row. Step 6 goes through the internal publish path that admits pointer types (the public `publish`/`import` refuse them, D3). Between 6 and 7, a publish that deduplicated onto a revision that is not a pointer revision (byte-identical content registered by a v1 `register` without `meta`, or by a gated `register()` with a pointer `meta` but no envelope actor) is refused with `invalid identifier: a pointer registration: … is not a pointer revision …` and nothing appended (§2.7 as built).
    - **Error prefixes.** Every input refusal is `invalid identifier: a pointer registration: …` (400); a path recorded under another type is `already exists: resource type conflict: …` (409, PR 10). Errors never echo pointer values.
    - **`sys.at_uri` semantics (D4, owner sign-off: append-only, never unset).** For each `(path, uri_hash)` the index names the highest revision of the path registered at that URI. A `Set` is written only when the highest **confirmed** trusted revision for `(path, uri_hash)` (each trusted row confirmed as in §3.3, so an unconfirmable higher row is ignored) is absent or lower, so a dedup onto an older revision never moves it back; a new revision at another URI never unsets the old hash (`path@1` stays at its URI; no lost unset on a crash).
    - **Crash ordering and replay self-heal.** c1, then the c3 forward row, then the reverse row. A replay deduplicates the publish and re-checks the forward row: a crash after c1 gets both c3 rows; a crash after the forward row gets only the reverse row (`reverse_repaired`, when the latest actor-carrying reverse row is not live; actor-less rows are ignored, never healed). That reverse-row state comes from the watermarked in-memory c3 scan (`TagScan`, generalised; updated by this store's own appends on the next refresh), so a replay never reads every row under `\u{1}attr/sys.at_uri.<hash>` (review round 2). A second replay appends nothing. The answer of `pointers_at_uri` never depends on the reverse row (§3.3). `tick()` is unchanged and repairs no c3 row.
    - **D3 bypass closure.** `publish()` / `import()` of a pointer type are refused outright (§2.7 as built; review round 3), checked right after the v2 gate and before the input validation (so before the content is parsed, canonicalized or hashed) and before any read of the path; nothing is appended. Only `register_pointer` writes pointer revisions.
  - **observed lineage** — *as built (PR 15):* inherent `CatalogStore::record_observed_lineage(execution_id: i64, from: (path, revision), to: (path, revision), kind: RelationKind, actor) -> LineageRecorded { op_seq, changed, reverse_repaired }`, one edge per call.
    - **Check order**, nothing appended before every check passed: 1 the gate (`invalid identifier: v2 write refused: a lineage record …`); 2 the actor; 3 `execution_id > 0`, `kind` `Produces`/`Consumes` only, both paths canonical, revisions not 0 (`invalid identifier: a lineage record: …`); 4 both ends registered (`not found: a lineage record: …`), the source a `playbook` and the target a pointer type (`invalid identifier:`) and a **pointer revision** — its exact `Registered` row carries the envelope actor, its content decodes as a pointer and it carries `meta.media_type` `application/vnd.noetl.pointer+json`, so a v1-registered or actor-less gated-registered `dataset`/`artifact`/`model` is refused (`invalid identifier: a lineage record: the target <path>@<rev> is not a pointer revision …`, review rounds 1 and 3); 5 forward row, then reverse row. Lineage onto an archived or yanked pointer is allowed (historical evidence).
    - **Replay identity** (owner sign-off: `execution_id` is part of it): `(source path+revision, target path+revision, kind, execution_id)` over all trusted forward rows of the source, retractions honoured — decided from the lineage index (§3.3 as built), as is the reverse-row health, so a write costs O(new c2 ops since the last call) after the first call since open, not a rescan of the source's and target's histories. A present identity appends nothing (`changed: false`, the original `op_seq`), except a missing or stale reverse row (`reverse_repaired`). Different executions, or one execution from two source revisions, are distinct edges. **Trust rule (owner sign-off):** only actor-carrying rows count, so a generic gated `assert_relation` (actor-less) can neither add nor block an observed edge.
- *As built (PR 9), v1 `register` / `register_from_source`:* the immutability check runs before any append, under the same single writer. The **same** `(path, version)` + `content_sha256` is a no-op: nothing is appended to any dataset, and the call returns the original forward `op_seq`. `register_from_source` returns `relations: 0, attributes: 0`, the counts appended by that call. A **different** hash is `already exists: "<path>" version <n> …` (HTTP 409); content is never echoed, and nothing is appended, not even extraction rows. "Existing" means the latest `Registered` op for that version, folded per version. It is not `versions()`, which drops archived and restored versions. **Archived versions count**: archive never frees a `(path, version)`, and a same-hash replay does not restore it. **ASSUMPTION** (spec-literal reading of §7 row 9): `content_sha256` equality alone is the identity, so a same-hash replay with a different `entity_id` or projected-away `content` is a silent no-op, and the recorded entity wins. *(Amended by PR 10:)* a same-hash replay under a different `resource_type` is no longer a no-op; the type check runs first and refuses it. **ASSUMPTION:** in a pre-PR-9 store that holds several `Registered` ops for one version (the old overwrite), the latest one, which is the one `latest()` serves, is compared and its `op_seq` returned. No persisted format changed. **Not healed by a replay:** the no-op is decided from the forward row alone, so a registration that crashed half-way (forward row written, type-index row or some extraction edges/attributes missing) stays half-written when it is replayed with the same hash; the replay appends nothing and reports zero counts. Archive followed by restore re-appends the type-index row (both call `refresh_type_index`), which repairs only that row. Re-deriving missing type-index rows and extraction edges from forward rows is deferred to the `tick()` repair pass below. Ingest over unchanged files is idempotent. A changed file with an unchanged `metadata.version` is **not** a run failure: ingest records it as a `version conflict` skip (`SkipReason::VersionConflict`, carrying `path@version` and the file, never content), keeps going with the remaining files, and `scanned == registered + skipped` still holds. This lasts until PR 16 stops using `metadata.version` as the revision.
- *As built (PR 10), one resource type per path:* `register` / `register_from_source` refuse a path under any `resource_type` other than the one recorded for it. The check runs **before** the immutability check, under the same single writer, over one read of the path's `c1` forward history. "Recorded" is the set of types on **every `Registered` op ever written for the path**: every version, archived or restored, and every historical op of a version, including pre-PR-9 overwrites. It is never `versions()`/`latest()` and never the `\u{1}type/<kind>` rows, so archiving every version never frees a path, and no lifecycle state (including PR 11's yank, which is a lifecycle op, not a `Registered` record) can free it. Types compare in the store's canonical form, lowercase via `str::to_lowercase` (the same normalisation `type_key` uses for the listing), not trimmed; the API trims and lowercases and ingest lowercases `kind` before calling. The refusal is `CatalogError::AlreadyExists` (no new variant), rendered by `catalog_model::TypeConflict` as `already exists: resource type conflict: path "<path>" is recorded as resource type(s) ["<t>"]; refusing to register it as "<requested>" …` (HTTP 409). It never carries content, and `TypeConflict::from_error` recovers the fields. Nothing is appended to any dataset. Ingest records it as a `type conflict` skip (`SkipReason::TypeConflict`: path, requested type, recorded types, file) and continues. Ingest declares a document's type in `c4` (and reports it in `new_types`) only after its registration succeeds, so a file skipped for a type or version conflict appends nothing to `c4`, on any run. No persisted format changed. **ASSUMPTION** (spec-literal "every type ever registered"): the requested type must equal *every* recorded type, so a legacy pre-PR-10 path already recorded under two types accepts no further registration of any type, not even a same-hash replay. Its reads, reopen, archive and restore are unchanged and nothing is rewritten. The check is O(path history) under the mutex, with no cache (§7 risks).
- An optional `Idempotency-Key` header on v2 writes is held in a bounded in-memory map. It is a convenience only: content-digest dedup is the real guarantee.
- **Crash ordering keeps today's rule:** the forward row is written first, then the synthetic rows. A repair pass in `tick()` re-derives missing `\u{1}digest`/`\u{1}semver` rows from forward rows, and the repair is idempotent. *Deferred (PR 9 follow-up):* the same pass is where a half-written v1 registration (missing type-index row, partial extraction edges/attributes) gets repaired, since a same-hash `register` replay is a no-op and does not heal it.
- *As built (PR 12):*
  - **Order.** Publish and import check the gate, then their inputs, then the PR 10 type rule, then dedup and semver over one read of the path's forward history, and only then append. They append forward row → type-index row → digest row → semver row, each with the envelope actor. `revision = max(version of every Registered op ever written for the path) + 1`, skipping any revision that already carries an orphan archive/restore op (§2.3 As built).
  - **Import creates only live revisions (ASSUMPTION).** §3.6 server-export rows carry `archived_at`, but `import` always writes `archived_at: None`: its PR 12 scope is next-revision append or same-digest replay. Seeding an archived server row is `import` followed by `archive(path, revision, at)` by the caller (PR 20/22). A crash between the two leaves a live revision; the caller's idempotent replay (the import answers `deduplicated: true`) then archives it, and a replayed import never un-archives a revision.
  - **Legacy dedup.** Content already held by a resolvable legacy v1 revision dedups onto it permanently; that revision stays without digest/semver index rows (§2.3 As built).
  - **Import outcomes.** A same-content replay is deduplicated. Different content at the revision is `already exists:` (409). An earlier revision already holding the content does **not** block the next revision (§3.4 above, §7 row 12, ADR-2), so a path may hold several revisions with one digest; `paths_with_digest` reports the highest. A gap is `invalid state: import gap: …`, and the message names the expected revision (and notes when that revision is already taken by an orphan archive/restore op, so the path cannot be imported past `max`). A hole below `max` is `invalid state: import hole: …`. `max + 1` already carrying an orphan archive/restore op is `invalid state: import refused: …`. All three `invalid state` refusals are 500 via `catalog-api` today; PR 20 maps them to 409. Revision 0 is `invalid identifier:`.
  - **Repair.** `tick()` runs a repair pass after seal/merge/reclaim. It scans the raw c1 log with `ehdb-l0`'s `read_partition_after` (not the type index, which a crash may have skipped) for **v2 forward rows** (`Registered` + `meta` + envelope actor). It re-derives their missing digest/semver rows, plus a type-index row when the path's type-index rows, folded (latest wins), are absent or disagree with its current state — computed from `latest()` exactly as archive/restore compute it. So a stale tombstone (all revisions archived, then a publish that crashed after its forward row) is superseded, and an archived path is never resurrected. Repair rows carry the actor `system:repair`. The pass is idempotent and never touches v1 rows.
  - **Shards.** The scan covers every shard (`0..shard_count`); the watermark is the engine's global sort key, so one maximum across shards is sound. A unit test runs it with `shard_count = 8`, paths spread over several shards, an incremental second tick, and a reopen.
  - **Cost.** The first tick after open scans the whole c1 log once (O(c1 ops); about 1,600 objects expected) plus one indexed read per distinct key. It drains each shard in bounded batches (`read_partition_after_limited`, 1,024 records) and keeps only each v2 row's type and `meta`, never the body, so peak memory is not the whole log; it still runs under the API mutex. After that an in-memory watermark limits each tick to newly appended ops.
  - **Gate off.** With v2 writes off nothing is written. The missing rows are reported as `Ticked::repair_pending` (alongside the new `Ticked::repaired`), and the watermark does not advance. The tick metrics and the `/tick` JSON fields are unchanged, so nothing alerts on a non-zero `repair_pending` yet; a caller must log or export it for an operator to notice.
  - **Repair errors.** A repair error (failed read or append) makes `tick()` return `Err` after seal/merge/reclaim already ran; `POST /api/catalog/tick` then answers with that error instead of the counts. The watermark does not advance, so the next tick retries (idempotent).
  - **Still deferred:** repairing half-written v1 registrations, as described above.

### 3.5 Schema evolution and upcasting

- Records use `deny_unknown_fields` and tagged enums. **An old binary can't read a new variant or field.** Rollout therefore follows a fixed rule:
  - **Earlier reader step (Phase 1 release, PR 6):** the relation/provenance reader types ship first: `RelationKind::{DependsOn, Produces, Consumes}`, `Provenance::Resolved` and the optional `RelationOp.actor` envelope field (§2.1) become deserializable, and the store refuses to write them unless `CATALOG_V2_WRITES=on`. Phase 1 itself does not require that release to have reached every environment.
    - *As built (PR 6):* the gate sits at the single c2 append point and runs before any row is written, so a refusal leaves neither a forward nor a reverse row. It refuses an `Asserted` record with a v2 kind or `Resolved` provenance, and any record with an envelope `actor`. The error is `invalid identifier: v2 write refused: …` (HTTP 400 via `catalog-api`). `Retracted` and `ReverseEdge` rows are **not** gated: they carry the kind as a plain string, so v1 can read them for any label, and retracting a v2 edge keeps the reverse index consistent. Only the exact value `on` enables writes, and `StoreConfig::with_v2_writes` overrides the environment. The v1 HTTP relation routes accept only v1 kinds.
  - **Release N (Phase 2a reader, PR 11):** adds the remaining reader types: `Entity.meta` with `#[serde(default)]`, `EntityOpKind::Lifecycle` and the optional `EntityOp.actor` / `AttributeOp.actor` envelope fields. Writes stay disabled behind `CATALOG_V2_WRITES=off`. Release N is the **first release that can read every persisted v2 variant**, and the Phase 2a exit criterion (§7) requires it to have run in every environment that shares the store root. So release N is the first point at which reading persisted v2 records is guaranteed everywhere, and it is the rollback floor once v2 writes are on.
    - *As built (PR 11):*
      - **The gate.** The PR 6 gate now covers c1 and c3. Every c1 row goes through one append point (`append_entity`) and every c3 row through another (`append_attribute`). Each refuses, unless v2 writes are on, a record that a v1.0.x reader rejects (`EntityOp::is_v2` / `AttributeOp::is_v2`): a `Registered` entity with `meta`, a `Lifecycle` op, or any envelope `actor`. The error and status are the same as PR 6's (`invalid identifier: v2 write refused: …`, 400). PR 6's c2 semantics are unchanged.
      - **Registrations.** `register` / `register_from_source` refuse a meta-carrying entity before the PR 10/PR 9 checks and before any row, so nothing is appended to c1–c4.
      - **With the gate on:**
        - `meta` must pass `VersionMeta::validate`.
        - No `\u{1}digest`/`\u{1}semver` row is written and no revision is allocated (PR 12).
        - **ASSUMPTION:** the PR 9 identity stays `content_sha256`, so a same-hash replay with a different `meta` is a no-op and the recorded entity wins.
      - **`CatalogStore::transition_lifecycle(path, version, to, reason, actor, at)`** checks, in order:
        1. the gate;
        2. the inputs (`invalid identifier:`): actor non-empty after trimming and bounded; reason non-blank when given; `at` not negative; `to` valid;
        3. existence: any `Registered` op for `(path, version)`, archived or not, else `not found:`;
        4. `Lifecycle::transition` from the folded state (`Published` when there is no op), else `invalid state:`. `catalog-api` maps that to 500 today; this PR adds no route, and PR 20 must map it to 409.

        `at` is caller-supplied, as for `archive`, because the store has no clock.
      - **Fold rules.** The v1 folds ignore lifecycle ops, and every `match` on `EntityOpKind` names the variant explicitly. `versions()` drops lifecycle ops from its fold input; otherwise a lifecycle op would become a version's latest op and hide the entity. `latest()`, the PR 9/PR 10 checks, `refresh_type_index` and the type listing never treat a lifecycle op as a registration or an archive. A yank therefore never frees a `(path, version)` or a path's type.
      - **v1 reads unchanged (ASSUMPTION).** v1 reads and the v1 HTTP routes are unchanged by lifecycle in this release, so a yanked revision still appears in them. Lifecycle-aware selection is PR 19's resolve.
      - **v2 reads.** `CatalogStore::revisions(path)` / `revision(path, version)` return `RevisionView`s, archived revisions included and sorted by version. They are folded per version, not `.last()`, and read whatever the gate says.
      - **Upcast.** No lifecycle op means `Published`. The digest comes from `meta` (`digest_status: "meta"`), else is computed from `content` (`"computed"`), else is absent (`"legacy-raw-only"`). Content that `canonical_digest` refuses, i.e. anything that is not one YAML document, is also `"legacy-raw-only"`: a second digest definition is never invented.
      - **Tests.** The frozen v1.0.1 fixture reopens and folds identically, and every revision upcasts to `Published` (`tests/v1_0_1_fixture_upcast.rs`). `tests/v1_reader_rejects_v2_records.rs` now also holds the verbatim v1.0.1 c1/c3 shapes and shows each new record rejected.
    - *As built (PR 12):* `publish`, `import` and every digest/semver index row are v2 writes under the same gate (`invalid identifier: v2 write refused: a publish|an import …`, 400, nothing appended to c1–c4). The gate runs before every other check. `tick()`'s repair writes v2 rows only when the gate is on. `CATALOG_V2_WRITES` stays off by default; flipping it was planned for PR 13 and is now split out (see *As built (PR 13)* below). `tests/v1_reader_rejects_v2_records.rs` also shows the frozen v1.0.1 shapes rejecting each row a publish writes.
  - **Release N+1 (Phase 2b writer):** flips the default only after N has run in every environment that shares the store root.
    - *As built (PR 13) — **owner sign-off: the flip is split out**:* PR 13 keeps `CATALOG_V2_WRITES` **off by default** (owner operator instruction: the flip must not merge before v1.7.0, release N, runs in every environment that shares a store root). Parsing is unchanged: only the exact value `on` (surrounding ASCII whitespace ignored) enables writes; unset, `off`, `ON`, `true`, `1`, … leave them off, and `StoreConfig::with_v2_writes` still overrides the environment. `tests/v2_writes_env.rs` shows unset and `off` refusing a tag move and an explicit `on` enabling it. `move_tag`/`remove_tag` are v2 writes under the same gate (`invalid identifier: v2 write refused: a tag move|a tag removal …`, 400, nothing appended to c1–c4), checked before every other step; the tag reads work with the gate off. **The default flip is a separate one-line activation PR**, taken after fleet confirmation that release N runs everywhere, with a store snapshot (a copy of `CATALOG_STORE_ROOT`) at the owner's discretion; that PR is the one-way storage step and the rollback boundary.
    - *As built (PR 14):* the gate and its parsing are unchanged and `CATALOG_V2_WRITES` stays **off** by default. `record_lock` is a v2 write under the same gate and refuses first (`invalid identifier: v2 write refused: a lock record …`, nothing appended to c1–c4); `tests/v2_writes_env.rs` shows unset and `off` refusing it. `closure`/`rdeps` read with the gate off. Nothing PR 14 writes is a new shape (§2.6 as built), so v1.7.0 (release N) reads every row; `tests/v1_reader_rejects_v2_records.rs` shows the frozen v1.0.1 shapes rejecting them, as for every v2 row. There is **no rollback-against-N+1 test** in PR 14: rolling back from a store written by N+1 is the activation PR's boundary (§3.5 as built, PR 13), and a lock-carrying store copy of the v1.0.1 fixture is shown to keep its v1 folds identical (`tests/lock_recording.rs`).
    - *As built (PR 15):* the gate and its parsing are unchanged and `CATALOG_V2_WRITES` stays **off** by default. `register_pointer` and `record_observed_lineage` are v2 writes under the same gate and refuse first (`invalid identifier: v2 write refused: a pointer registration|a lineage record …`, nothing appended to c1–c4); `tests/v2_writes_env.rs` shows unset and `off` refusing both and `on` enabling both; `pointers_at_uri` and the lineage reads work with the gate off. D3 refuses the v2 `publish`/`import` of `dataset`/`artifact`/`model` outright (§2.7 as built, review round 3: pointer revisions are written only through `register_pointer`), which no released binary has written (v2 writes have never been on). Nothing PR 15 writes is a new shape, so v1.7.0 (release N) reads every row — **proven against frozen, verbatim v1.7.0 copies of the persisted types** (`tests/frozen_v1_7_0/mod.rs`, review round 2: every PR 12–15 production row deserializes there and re-encodes to the same JSON, and the frozen reader is shown to reject one extra field or unknown variant) —; `tests/v1_reader_rejects_v2_records.rs` shows the frozen v1.0.1 shapes rejecting them. **Cost (as built PR 15, review round 2):** lineage rows grow with recorded executions under the playbook's c2 path, so the c2 read of a playbook path — in the dependency graph reads and in the v1 `relations_from` — still grows with executions (the graph folds skip them before cloning; §3.3 as built, follow-up PR 19), and the in-memory lineage index holds every live lineage identity (§3.3 as built, memory). A pointer and a lineage edge recorded over a copy of the v1.0.1 fixture leave its v1 folds identical (`tests/pointers_at_uri.rs`). As for PR 14, there is no rollback-against-N+1 test: that is the activation PR's boundary.
- **Upcasting is read-time only.** v1.0.x `Registered` records without `meta` are presented in v2 views as `Lifecycle::Published`, with `canonical_digest` computed lazily from `content` when present. Otherwise the digest is absent and marked `digest_status: "legacy-raw-only"`. Nothing is rewritten in place, so the log stays append-only.
- Tests: a frozen v1.0.1 store fixture (produced in the style of `tests/reopen_durability.rs`) must reopen and fold identically under every new release. A "v1 reader rejects v2 record" test documents the rollback limit explicitly.
- `FORMAT_VERSION` (EHDB) is untouched. The EHDB pin stays at v0.15.1. Moving to v0.17.1 is a separate, owner-approved, fleet-coordinated change.

### 3.6 Migration from v1.0.x data and from the server

1. **In-place catalog data:** nothing to migrate (upcast on read).
2. **Seed from server:** a one-shot `catalog ingest --source server-export:<file>` reads a server export with `path, version, kind, content, digest, archived_at`. It writes through the internal-scope **`import`** operation (ADR-2 exception, §3.4) with `revision = server version`, so `catalog_id`↔`(path, revision)` parity holds, and records `meta.source = "server:<catalog_id>"` (`<catalog_id>` a canonical positive decimal integer; PR 12 refuses any other form). Rows are imported per path in ascending version order. Server version gaps (for example a deleted row) are refused by `import`, never silently filled; they are listed in the seeding report and surfaced as divergence by the PR 22 comparator. *As built (PR 12), ASSUMPTION:* `import` creates only live revisions, so a row with `archived_at` is seeded as `import` then `archive(path, revision, archived_at)`; a crash between the two is healed by the seeder's idempotent replay (§3.4 As built). Seeding never uses `publish`, which would allocate its own revisions. **ASSUMPTION:** no server export endpoint exists today. The noetl/server `catalog-log/backfill` route exists (`src/handlers/catalog_log.rs`), and the export would be produced through it or by a read-only SQL dump run by the owner.
3. **`noetl.registry` (dataset/model/eval/release + lineage)** is **not** migrated in this roadmap, consistent with [design spec §9](catalog-model.md#9-the-noetlregistry-question). The `dataset`/`model` resource types are shaped so that a later import is a mapping: `artifact_uri` becomes a `Locator`, and `lineage` becomes `DerivesFrom` edges.

### 3.7 Owner approval needed

- Every persisted-format change: PRs 6, 11, 12, 13, 14, 15. (PR 13 adds no new persisted variant or field; it starts writing existing shapes with the envelope actor.)
- The `CATALOG_V2_WRITES` default flip: a separate one-line activation PR after PR 13 (§3.5 as built), after fleet confirmation of release N.
- The PR 13 v1 tightening: generic attribute writes refuse the reserved `sys.` namespace (§2.1 as built).
- PR 14 (no new persisted variant or field; it starts writing `lock` entities and `Resolved` edges with the envelope actor), sign-off items: no `sys.lock.*` attributes and no `meta.lock` (D1c, §2.6 as built); public `publish` still accepts the `lock` type at any path, so a publisher could place a well-formed lock at `lock_path(root)` that locked mode serves as authoritative — PR 20 should refuse public publishes of the `lock` type (§2.6, §3.3 as built); no declaration API (D2); one declaration per (revision, target, kind) and the `Resolved`-edge actor trust rule (D3); caller-supplied `resolved_at` and its re-lock churn, the lock dedup onto the existing live (not yanked, not archived) revision, per PR 12 publish semantics (re-recording identical content after the lock revision was yanked or archived issues a new lock revision; its `Resolved` edges append nothing new), the error prefixes, and the `system`-namespace / lock-as-root refusals (D5, §3.4 as built); the explicit lock digest in locked mode and depth > 32 refused rather than clamped (D6, §3.3 as built); the `DepRole` → resource type mapping `record_lock` enforces (`child_playbook → playbook`, `wasm_plugin → wasm_module`, `mcp_server → mcp`, `agent_tool → tool | mcp | playbook | agent`, `bundle → bundle`, `dataset → dataset | artifact | model`, `credential → credential`, `tool_kind → tool`; ASCII case-insensitive; queries do not apply it) (§2.6 as built).
- PR 15 (no new persisted variant or field; it starts writing pointer entities, `sys.at_uri.*` rows and `Observed` `Produces`/`Consumes` edges with the envelope actor), sign-off items: **D1** no `sys.schema.digest` (c3 folds per path; the pointer content is the authority); **D2** the path/type mapping (`dataset → <ns>/datasets/…`, `artifact → <ns>/artifacts/…`, `model → <ns>/models/…`), the store-wide `file://` refusal (dev-namespace policy deferred to PR 20), the derived `entity_id`, no semver parameter; **D3** v2 `publish`/`import` of pointer types refused outright, so every v2 pointer revision is written by `register_pointer` (path mapping + URI index), while a v1 `register` of these types stays unchanged and is never a pointer revision (a pointer revision needs an actor-carrying `Registered` row, so neither a v1 nor an actor-less gated `register()` with a pointer `meta` counts); **D4** `sys.at_uri` never unset (append-only), the highest revision per `(path, uri)`, and no lifecycle filtering in `pointers_at_uri`; **D5** playbook-only lineage source, `execution_id` in the replay identity, the actor trust rule, one edge per call and one-hop reads (§2.7, §3.3, §3.4 as built).
- The two behavior-tightening fixes: immutability (PR 9) and single type per path (PR 10).
- Seeding production data.
- Any EHDB pin move.

## 4. Extraction, ingest and API surface (catalog-extract, catalog-ingest, catalog-api)

### 4.1 Automatic extraction (catalog-extract, EHDB-free)

`find_references` and `find_attributes` keep their shape, and "extraction never gates registration" stays. New arms and fixes:

| Source construct | Emits |
|---|---|
| `tool.kind: playbook` with `path` \| `catalog_id` \| `args.path` \| `args.catalog_id`, plus optional `version`, `digest`, `remote` | `DependsOn{role: ChildPlaybook, constraint: Revision/Digest/Any, templated}` (+ keep `Invokes` for compatibility) |
| `tool.kind: wasm` with `plugin: {path, version, entry}` | `DependsOn{role: WasmPlugin, constraint: Revision(version)}` → `wasm_module:<path>` |
| `tool.kind: mcp` with `server: mcp/<path>`; `kind: Mcp` docs with `spec.tools[].playbook` | `DependsOn{role: McpServer}`; `mcp → playbook` `Invokes` |
| `kind: agent` / `tool.kind: agent` `tools[]` with `playbook:` or `mcp:` | `DependsOn{role: AgentTool}` |
| `auth: <alias>` at any depth (mapping **and** sequence tools, nested `task_sequence`, `workbook[]`) | `uses_credential.<alias>` (fix) + `Requires → credential:<alias>` |
| `keychain[]` (`KeychainDef{name, credential, provider…}`) | `Requires → credential:<credential>`; never the map values |
| tool configs with locator-shaped strings (`gs://`, `s3://`, `db://`, `noetl://…/datasets/…`): `script.source`, `python.source`, `transfer.source/target`, `result.store` | `Consumes` / `Produces` with `Provenance::Extracted`, only when literal (not templated) |
| `apiVersion`, `workload` defaults, `metadata.expose`, `metadata.catalog.hot_reload` | `sys.contract.*`, `params` schema (inferred, flagged `inferred: true`) |
| `.noetl` `manifest.json` (`noetl-bundle/1`) | bundle facade, `playbooks[].digest` → `DependsOn{Digest}`, `children[]` → lock entries, `capabilities` |

Fixes:
- `collect_playbook_facts` must read sequence-form `tool:` and nested steps. Today it reads only a mapping-form `tool:` on top-level steps (`catalog-extract/src/lib.rs:407-460`).
- `extracted_at` must be micros.

### 4.2 Ingest sources

- `dir:` and `git:<repo>@<ref>` stay, with accounting: `scanned = registered + skipped`.
- **New `bundle:<file.noetl>`:** the bundle is verified with canonical ustar reading and ML-DSA-87 against a trust policy. Its contained playbooks are registered with `meta.manifest_digest`, and a lock is recorded.
- **New `server-export:`**, see §3.6.
- The **revision is allocated by the store** (publish semantics) for every source except `server-export:`, which uses the internal-scope `import` (ADR-2 exception, §3.6). `metadata.version` is read only as a semver candidate when it parses as full semver. A non-semver `metadata.version` is kept as the attribute `labels.metadata_version` and never becomes the revision.
- **Security:** `POST /api/catalog/ingest` currently reads arbitrary server-local paths (`dir:`) and git repos on the catalog host. In v2 the allowed roots are restricted by `CATALOG_INGEST_ROOTS`, with `refuse-all` as the default. This is a security change and needs owner approval (PR 21).

### 4.3 Endpoint table (catalog-server, additive v2; v1 routes unchanged)

| Method | Path | Purpose | Consumer | Auth scope |
|---|---|---|---|---|
| POST | `/api/catalog/v2/resolve` | `{ref, as_of?}` → `{pin: {type,path,revision,digest}, lifecycle, reason}` | server (execute, pinning), cli via server | read |
| POST | `/api/catalog/v2/resolve/batch` | many refs → pins (lock time) | server, cli | read |
| POST | `/api/catalog/v2/publish` | `{resource_type, path, content(b64), semver?, lifecycle?: draft\|published, expect_digest?}` → store-allocated revision + digest + `deduplicated` (a caller-supplied revision is refused) | cli (via server) | publish |
| POST | `/api/catalog/v2/import` | `{resource_type, path, revision, content(b64), semver?, lifecycle?, archived_at?, source}` → revision + digest + `deduplicated`. ADR-2 exception: accepted only for the next expected revision or an idempotent same-digest replay (§3.4); collision with a different digest or a gap is refused | server shadow dual-write, reconciliation, seeding | internal |
| POST | `/api/catalog/v2/publish/bundle` | raw `.noetl` bytes → bundle + playbooks + lock | cli via server | publish |
| GET | `/api/catalog/v2/versions/{*path}` | every revision with lifecycle, semver, digest, tags (full set + count) | gui, cli | read |
| GET | `/api/catalog/v2/blob/{digest}` | content by canonical digest (immutable cache headers); bytes are identical for every path sharing the digest, so a bare digest is never ambiguous here, unlike `resolve` (§2.2) | server, worker via server | read |
| PUT | `/api/catalog/v2/tags/{*path}` | `{tag, revision, expected?}` compare-and-swap tag move | cli, gui (admin) | publish |
| DELETE | `/api/catalog/v2/tags/{*path}?tag=` | remove tag | cli | publish |
| POST | `/api/catalog/v2/lifecycle` | `{path, revision, to, reason}` deprecate / yank / publish draft | cli, gui | admin (yank), publish (others) |
| GET | `/api/catalog/v2/deps/{*path}?rev=&depth=&mode=declared\|locked` | dependency tree | gui, cli, server | read |
| GET | `/api/catalog/v2/rdeps/{*path}?depth=&role=` | reverse deps / impact (transitive) | cli, gui, ops | read-sensitive |
| GET | `/api/catalog/v2/locks/{digest}` | lock document | server, cli | read |
| POST | `/api/catalog/v2/pointers` | register/version a dataset/artifact pointer | server (from result envelopes), cli | publish |
| GET | `/api/catalog/v2/pointers?uri=` | pointer metadata by locator | worker via server, gui | read |
| GET | `/api/catalog/v2/lineage/{*path}?direction=up\|down&depth=` | produced-by / consumed-by | gui, ops | read |
| POST | `/api/catalog/v2/lineage/observed` | batch of `{execution_id, playbook_pin, pointer, direction}` | server only | internal |
| GET | `/api/catalog/v2/search?type=&attr=&tag=&q=` | attribute and tag filters + path prefix (no query language, no SQL) | gui, cli | read |
| GET | `/api/catalog/v2/audit/{*path}` | event history view (§3.2 names) | gui, ops | read-sensitive |
| POST | `/api/catalog/v2/keys` / `/trust` | publisher keys (add, revoke) and per-namespace trust policy; persisted as `publisher_key` entities and a per-namespace `trust_policy` record (PR 20) | owner tooling | admin |
| GET | `/api/catalog/v2/keys` / `/trust?ns=` | list publisher keys with status; effective trust policy for a namespace | owner tooling, cli | read |

The rule "every read returns the full set with a count" is kept. `search` and graph endpoints add `complete: bool` and `truncated_at`, so a capped answer can never pass for a complete one.

### 4.4 gRPC and CLI sketch

**gRPC:** not proposed now. axum JSON is the only interface pattern in the repo, and a gRPC facade would add a second wire contract. If the server later needs streaming resolution, add `catalog.v2.Catalog/Resolve` as a thin tonic layer in `catalog-api` behind a feature flag. That requires owner approval.

**CLI:** noetlctl talks to the server, never to catalog-server directly (ADR-3). The catalog's own `catalog` binary remains an ops tool.

```text
noetl catalog publish app.noetl [--tag prod] [--draft]      # POST /api/catalog/publish/bundle (server facade, PR 22a) → v2/publish/bundle
noetl catalog resolve muno/planner@^1.2                     # prints pin + digest
noetl catalog deps muno/planner@prod [--locked] [--depth N]
noetl catalog rdeps credential:adiona_actor                 # rotation impact
noetl catalog tag muno/planner 7 prod --expect 6
noetl catalog yank muno/planner@1.4.0 --reason "CVE-…"
noetl catalog lineage adiona/datasets/items --down         # namespace first (ADR-5)
```

### 4.5 Integration and compatibility

- **Server (ADR-3):**
  - Keeps `POST /api/catalog/register|register/batch|list|resource|delete|restore`, `GET /api/catalog/{*}/ui_schema`, and the CAS, peer and remote routes **wire-identical**, including explicit nulls and `version: i16` ([design spec §8](catalog-model.md#8-compatibility-with-the-live-surface), AC10).
  - Adds **public facade proxy routes** (PR 22a), additive and authenticated by the server's existing user auth/RBAC: `POST /api/catalog/publish/bundle`, `POST /api/catalog/v2-proxy/{resolve,publish,lifecycle}`, `PUT|DELETE /api/catalog/v2-proxy/tags/{*path}` and `GET /api/catalog/v2-proxy/{versions,deps,rdeps,locks,lineage,search}/…`. Each is a pass-through to catalog-server that injects the internal token and `X-NoETL-Actor`, enforces the namespace check on the canonical path before forwarding, and never forwards `import`, `keys`/`trust` writes or `lineage/observed` (those are server-internal or owner tooling). The exact proxy prefix is fixed in PR 22a; it must not collide with existing v1 routes.
  - Adds an HTTP client in noetl/server, consumer-owned, using `catalog-model` DTOs pinned by git tag, behind `NOETL_CATALOG_SERVICE=off|shadow|authoritative`:
    - `shadow`: after a successful Postgres register, it calls the internal-scope `v2/import` (not `v2/publish`) with `revision = server version` (ADR-2 exception, §3.4). The call is idempotent by `(path, revision, canonical_digest)`, so retries and replays are no-ops; a same-revision call with a different digest is refused and counted as divergence, and a revision gap is refused and queued for reconciliation, which back-fills the missing revisions in order. A failed shadow write never fails the user's register: it is logged, counted, and queued for a reconciliation pass that re-publishes missing revisions from Postgres. A comparator publishes coverage and divergence ([design spec §14](catalog-model.md#14-plan) P4 rule: report coverage, not only divergence).
    - `authoritative` (P5): resolve and blob reads come from catalog-server, while Postgres stays the FK target for `noetl.event`/`noetl.keychain` until a later owner decision. If catalog-server is unavailable in this mode, the server fails the read explicitly rather than silently serving stale Postgres data; falling back is a flag flip, not an automatic behavior.
- **Worker:**
  - Keeps calling the server only (`POST /api/catalog/resource`, `GET /api/internal/plugins/{path}`).
  - Two changes: verify `sha256(bytes) == digest` on WASM module fetch, which closes the ETag-trust gap; and include `reference` envelopes (already produced by `build_call_done_result`) so the server can forward `lineage/observed`.
- **CLI:**
  - New `catalog publish|resolve|deps|rdeps|tag|yank|lineage` through the server proxy, plus local verification before upload.
  - Fix `catalog://x@2.0` silently dropping the version (noetl/cli `src/lib.rs:2639`): under the ADR-2 grammar a partial version such as `2.0` is rejected as ambiguous with a hint, and a full semver goes to the `Semver` selector.
- **GUI:** the read-only additions show digest, semver, tags, lifecycle, a deps tree and a lineage panel. It reads through the gateway `/noetl/*` → server → catalog-server.
- **Gateway:** no change. It already proxies `/noetl/{*path}` generically. catalog-server is **not** exposed through the gateway, because the shared `/api/catalog/*` prefix would collide with the server's routes (`/api/catalog/restore`, for example, exists in both).

## 5. Architecture overview

```mermaid
flowchart LR
    subgraph Clients
      CLI[noetlctl CLI]
      GUI[GUI]
      WK[Worker]
    end
    GW[Gateway /noetl/* proxy, admin RBAC]
    subgraph Server[noetl/server - public facade]
      SAPI["/api/catalog/* v1 wire-compatible"]
      SCAS[CAS + pinning + peers]
      PG[(Postgres noetl.catalog, plugin_module, event FKs)]
      SCLI[catalog HTTP client, NOETL_CATALOG_SERVICE flag]
    end
    subgraph CatalogRepo[noetl/catalog - catalog-server internal only]
      API[catalog-api /api/catalog/v1 + v2]
      ING[catalog-ingest dir, git, bundle, server-export]
      EXT[catalog-extract EHDB-free]
      MOD[catalog-model EHDB-free types, facades, resolver, CatalogRepository]
      STO[catalog-store the only EHDB crate]
    end
    subgraph EHDB[EHDB ehdb-l0 v0.15.1]
      C1[(c1 entities)]
      C2[(c2 relations)]
      C3[(c3 attributes)]
      C4[(c4 types)]
    end
    CLI --> GW
    GUI --> GW
    GW --> SAPI
    CLI -. direct mode .-> SAPI
    WK --> SAPI
    SAPI --> SCAS --> PG
    SAPI --> SCLI --> API
    API --> MOD
    API --> ING --> EXT --> MOD
    ING --> STO
    API --> STO
    STO --> MOD
    STO ==>|EHDB boundary| C1 & C2 & C3 & C4
```

### Crate boundaries

| Crate | Owns after this roadmap | Must not |
|---|---|---|
| `catalog-model` | Generic core (unchanged), `ids` (CatalogRef, Digest, canonical_digest), `typed` facades, `lifecycle`, `deps` (DependencySpec, resolver, cycle check, Lock), `pointer` (Locator, CredentialRef, credential refusal), `trust` types, `CatalogRepository` (+ new default-method extension trait `CatalogRepositoryV2`), v2 wire DTOs | Link EHDB, HTTP clients, or crypto backends beyond `sha2`. CI's `cargo tree` guard stays |
| `catalog-extract` | All extraction arms in §4.1, bundle manifest parsing | Link EHDB; gate registration |
| `catalog-store` | Datasets, folds, synthetic keys, publish/tag/lifecycle atomics, closure BFS, repair in `tick()` | Leak `EhdbError` (keep the `from_ehdb` prefix contract) |
| `catalog-ingest` | Sources, accounting, bundle signature verification (`ml-dsa` crate, same pin as the server, `=0.1.2`, not audited) | Read paths outside `CATALOG_INGEST_ROOTS` |
| `catalog-api` | v1 routes unchanged; v2 router; scopes | Paginate silently |

**Trait evolution.** `CatalogRepository` (`repository.rs:100`) is object-safe and implemented in this repo only by `CatalogStore`. New operations go into `trait CatalogRepositoryV2: CatalogRepository`, so v1 implementors are not broken. `catalog-api` holds `dyn CatalogRepositoryV2 + Send`.

**Backward compatibility and semver:**
- All v1 HTTP routes and response shapes stay. The v1 `POST /api/catalog/objects` keeps accepting a caller-chosen `version`, but after PR 9 it refuses a *different* body at an existing `(path, version)`. That is a behavior change on a write path, so it is released as `fix:` with an owner checkpoint. *As built (PR 9):* a same-body replay returns `200` with the original `op_seq`, and a different body returns `409` (`catalog-api` now maps the `already exists` prefix to 409, which was 500 before). **ASSUMPTION:** catalog-server has no production writers yet, because AC10 is open and no server code links it. So this does not break a real consumer.
- No `feat!:` is planned. Release N+1 (writer) is a `feat:` because it does not break the HTTP contract. **It is a one-way storage step**, and it is labelled as such in the release notes and gated on owner approval.
- Expected releases: about v1.1–v1.9 across Phases 1–4. semantic-release cuts one per `feat:`/`fix:` merge. ADR-4 sets the default cadence: phase work lands on a short-lived integration branch and merges once per release unit. The release units are Phase 1, **Phase 2a (reader, release N)**, **Phase 2b (writer, release N+1)**, Phase 3 and Phase 4, so about five catalog releases (v1.1–v1.5) when batching holds, with headroom up to about v1.9 for `fix:` releases between units. Phase batching **never** spans a schema reader/writer boundary (ADR-4). If the owner relaxes batching, each `feat:`/`fix:` merge cuts its own release, and the reader-before-writer order still holds. That cadence is a practice the owner may relax; build placement and the reader/writer split are not.

## 6. Security, multi-tenancy and governance

- **AuthN:** keep `NOETL_INTERNAL_API_TOKEN` (503 when unset, 403 when wrong). Add optional scoped tokens: `CATALOG_TOKEN_READ_SENSITIVE`, `CATALOG_TOKEN_PUBLISH`, `CATALOG_TOKEN_ADMIN`. Each defaults to the internal token so one-value deployments keep working.
- **AuthZ:**
  - catalog-server stays internal (ADR-3). The server enforces end-user RBAC through the existing gateway model (admin vs allowlisted user) and passes `X-NoETL-Actor` for audit only.
  - **Reads stay open, with three exceptions** that need `read-sensitive`: `by-attribute` for `uses_credential.*`, `rdeps` with role `Credential`, and `audit`. The current doc/code mismatch at `catalog-api/src/lib.rs:27-29` vs `handlers.rs:625` is to be fixed in PR 2 (documented) and PR 21 (enforced), both planned.
- **Secret references only:**
  1. Extraction records aliases only, as today.
  2. v2 `publish` runs a secret-material scan over content before append. It is a port of the server's `secret_material::scan` heuristics plus EHDB `SecretRef` refusals, and refuses with `invalid identifier: inline secret material at <location>`.
  3. `Locator` refuses inline credentials.
  4. `CredentialRef` admits only an alias or `provider://path#version` (ADR-1). These are non-secret references; the catalog never resolves them to values.
  5. The `credential` type remains `catalogued: false` for content. Only alias *edges* exist, and credential content is never registered.
  6. A guard test scans every stored record in the e2e fixtures for secret patterns.
- **Immutability:** published content can't be changed (PR 9, built: a `(path, version)` is immutable, including archived versions; see §3.4). Tags are the only mutable pointers, they are compare-and-swap, and their history is the c3 log. Yank never deletes. Hard delete doesn't exist.
- **Audit trail:** the EHDB append-only log *is* the audit trail. Every v2 op carries `actor` (from `X-NoETL-Actor`, defaulting to `token:<scope>`) and `at` (epoch micros), placed as defined in §2.1: inline in `Lifecycle`, in the op envelope for everything else. `GET v2/audit` renders the history.
- **Signing and trust:** bundles are verified with ML-DSA-87 (context `noetl-bundle/v1`) at ingest and publish. `publisher_key` entities hold public keys. A per-namespace `TrustPolicy` mirrors the CLI `Policy` and fails closed (`DenyAll`) when unreadable. Revocation is new: a revoked key blocks new publishes, and existing versions get `sys.sig_status = revoked` and are surfaced, not auto-yanked. That is an owner policy choice.
- **WASM:** the catalog records declared capabilities. Enforcement belongs to the worker. Today every module gets all four imports (noetl/worker `src/plugin.rs:483-508`), and closing that gap is flagged for a worker follow-up outside this roadmap.
- **Tenancy model (ADR-5):**
  - **Now:** the namespace is the first path segment (`muno/…`, `travel/…`), matching how the gateway already separates apps. Trust policy and token scopes can be per-namespace. The namespace is taken from the **canonical** `CatalogPath` (§2.2): paths are validated and normalized once at the API edge (no `..`, no empty or dot segments, no leading/trailing `/`, no percent-encoding, no control characters), and every authorization check uses the parsed namespace, never a raw string prefix. There is no rename/move op; a "renamed" resource is a new path, and tags, dependencies and locks that cross namespaces are checked against both namespaces' policies.
  - **Later:** for hard isolation, run **one store root per tenant** (`CATALOG_STORE_ROOT=/data/catalog/<tenant>`), i.e. one catalog-server per tenant or a router over store roots. This adds no schema and keeps AC3. EHDB `ehdb-l0` has no tenant dimension, and the `TenantId` in the reference lineage is not what the catalog links.
- **Governance:** schema, security and release changes require owner approval (§7). Every PR is validated by Claude Code review with no P1/P2 findings. The "two catalogs" rule is enforced by tests that reject pointer content containing rows and cap pointer content at 64 KiB (ADR-1).

## 7. Phased small-PR implementation roadmap

Repos: **cat** = noetl/catalog, **srv** = noetl/server, **wkr** = noetl/worker, **cli** = noetl/cli, **gui** = noetl/gui. Builds and tests follow the build-placement policy in noetl/ai-meta `agents/rules/build-placement.md`: linux/amd64 on the AMD box (MS-A2, own worktree), arm64 on the Mac Studio via `~/.cargo-queue`, or on Spark. The policy file itself names only the AMD box and the Mac Studio; Spark is added per the owner's later instruction. GitHub Actions running only lightweight checks becomes true **only after** the release-pipeline change (row R, a separate owner-approved PR) merges. Today the CI `image` job and the `release.yml` multi-arch image builds still run on GitHub.

**Release units.** Under ADR-4 each phase merges as one release, with one exception: Phase 2 is cut as two releases, because batching never spans a schema reader/writer boundary. **Phase 2a** (release N, reader: PRs 9–12, all v2 writes still off) ships and runs in every environment that shares a store root before **Phase 2b** (release N+1, writer: PRs 13–15) merges.

| PR # | Phase | Title | Crate scope | Key changes | Tests | Commit type | Touches schema/security/release/deploy? | OWNER-APPROVAL REQUIRED |
|---|---|---|---|---|---|---|---|---|
| 1 | 0 | Unified catalog design doc with accepted ADRs | cat: `design/` | Add `design/unified-catalog.md` (this document, including the accepted ADRs in §8) and link it from the README "Status" note and `docs/wiki/Home.md` | none (docs) | `docs:` (no release) | no | no |
| 2 | 0 | Characterization tests for known gaps | cat: store, extract, api tests | Tests named `gap_*`, not `#[ignore]`d, that **assert current behavior**: re-register overwrites `path@1`; cross-type path merge; sequence-form tool missing from `uses_tool`; `extracted_at` in seconds; `by-attribute` unauthenticated. Fix the `lib.rs:27-29` doc to match the code | new tests only | `test:` (no release) | no | no |
| 3 | 0 | ~~ADR record~~ (folded into PR 1) | cat: `design/adr/` | ADR-1 to ADR-5 are already recorded in §8 by PR 1. Optional follow-up: split them into `design/adr/*.md` files with no change of content | none | `docs:` (no release), optional | no | no |
| R | 0 | Release pipeline per ADR-4 | cat: `.github/workflows/` | Separate PR, outside this document: move image builds off GitHub runners to host-native builds and keep only the `rust` check + a lightweight smoke test. Contents are proposed by that PR, not by this document | CI dry-run on the PR | `ci:` (no release) | **release/deploy** | **yes**: explicit owner approval; must merge before PR 4 |
| 4 | 1 | `ids`: CatalogRef, Digest, canonical_digest | cat: model | Parser for the reference grammar (§2.2) including ambiguity rejection; `canonical_digest` with server test vectors copied as fixtures; no persistence | unit + server-vector parity; proptest round-trip; ambiguous-input corpus | `feat:` | release | **yes**: release-triggering |
| 5 | 1 | Lifecycle, VersionMeta, typed facades + resource-type declarations (in-memory) | cat: model | `Lifecycle`, `VersionMeta`, `typed::{PlaybookVersion, ToolDef, WasmModule, Bundle, PublisherKey, TrustPolicy}` with `to_parts/from_parts` (`PublisherKey`/`TrustPolicy` as in-memory types only: no verification, config loading or persistence); declare the ten new resource types (`tool`, `wasm_module`, `bundle`, `schema`, `lock`, `dataset`, `artifact`, `model`, `publisher_key`, `trust_policy`) in `noetl_types`; not yet persisted | facade ⇄ parts round-trip; every new type is in `noetl_resource_types()` | `feat:` | release | **yes**: release |
| 6 | 1 | Relation/provenance variants (reader-only) | cat: model, store | Add `RelationKind::{DependsOn(DependencySpec), Produces, Consumes}`, `Provenance::Resolved` and the optional `RelationOp.actor` envelope field (§2.1); deserializable (the earlier reader step of §3.5); the store refuses to **write** them unless `CATALOG_V2_WRITES=on` | serde round-trip; v1.0.1 fixture store reopens; "v1 reader rejects v2 edge" doc test | `feat:` | **schema** | **yes**: persisted format |
| 7 | 1 | Pointers and locators | cat: model | `DatasetPointer`, `Locator` (server scheme allowlist + `nats`, `iceberg` behind ASSUMPTION), `CredentialRef`, inline-credential refusal | negative corpus (userinfo, signed URLs, PEM) | `feat:` | **security** | **yes**: security + release |
| 8 | 1 | Resolver, cycle check, Lock | cat: model | Pure resolver over a candidate set with the deterministic rules of §2.2; DAG check; canonical `Lock` JSON | unit + proptest (acyclic closures, yanked never chosen by ranges) | `feat:` | release | **yes**: release |
| 9 | 2a | Enforce version immutability (**built**, see §3.1 and §3.4 notes) | cat: store | `register`: same `(path, version)` + same `content_sha256` is a no-op returning the original seq; a different hash returns `already exists:`; add the `c2` reverse-key guard | flip PR 2 `gap_overwrite` to the fixed assertion | `fix:` | **security/behavior** | **yes**: behavior tightening + release |
| 10 | 2a | One resource type per path (**built**, see §3.4) | cat: store | Refuse registering a path under any type other than the one recorded for it. The check runs against **every type ever registered for the path**, including archived and yanked versions, not only live ones, so cross-type reuse of a path is permanently refused | flip PR 2 `gap_cross_type`; reuse after archiving every version of the path is still refused | `fix:` | behavior | **yes**: release + behavior |
| 11 | 2a | `Entity.meta` + `Lifecycle` op (reader release) | cat: model, store | Optional `meta`; `EntityOpKind::Lifecycle{to, at, reason, actor}`; optional `EntityOp.actor` / `AttributeOp.actor` envelope fields (§2.1); folds apply lifecycle; archived revisions shown with a distinct `archived` flag; writes gated off | v1.0.1 fixture upcast; lifecycle transition table | `feat:` | **schema** | **yes**: persisted format (release N) |
| 12 | 2a | Publish + internal import: revision allocation + digest/semver indices | cat: store | `publish()` allocates the revision under the mutex, dedups by canonical digest, writes `\u{1}digest`/`\u{1}semver` rows; `import()` (ADR-2 exception) accepts only the next expected revision or a same-digest replay; `Restored` refused on yanked revisions; `tick()` repair; both write paths stay gated by `CATALOG_V2_WRITES=off` until PR 13 | crash-between-rows repair test; idempotent publish; semver uniqueness; import: next revision accepted, same-digest replay deduplicated, different-digest collision refused, gap refused | `feat:` | **schema** | **yes** |
| 13 | 2b | Tags with compare-and-swap (writer release; **built**, see §3.4 and §3.5 notes) | cat: store | `sys.tag.*` Ref attributes, compare-and-swap, history; reserved `sys.` namespace enforced on generic attribute writes. *As built:* `CATALOG_V2_WRITES` stays **off** by default; the default flip (`on`) is split out into a separate one-line activation PR taken after fleet confirmation that release N runs everywhere (store snapshot at the owner's discretion) | compare-and-swap conflict; full-set tag reverse lookup (set equality) | `feat:` | **schema, one-way** (the one-way step is the activation PR) | **yes**: the activation PR / release N+1 is the rollback boundary |
| 14 | 2b | Dependency graph queries + lock recording (**built**, see §2.6, §3.2–§3.5 notes) | cat: model (`graph` DTOs), store | Closure/reverse BFS with depth cap and `truncated`; `record_lock` (including `Lock.unresolvable`) at `<ns>/locks/<rest>`; `Resolved` edges | 1,600-node synthetic graph; cycle refusal; reverse impact set equality; templated deps listed in `unresolvable` | `feat:` | schema (*as built: no new persisted variant or field*) | **yes** |
| 15 | 2b | Pointers + lineage storage (**built**, see §2.7, §3.2–§3.5 notes) | cat: model (`lineage` DTOs), store | Pointer registration, `sys.at_uri.*`, `Produces`/`Consumes` Observed edges; 64 KiB content cap. *As built:* `register_pointer` (PR 12 publish rows + append-only `sys.at_uri.<hash>` pinned `Ref`), `pointers_at_uri`, `record_observed_lineage` and one-hop `produced_by`/`consumed_by`/`outputs_of`/`inputs_of`; `publish`/`import` of pointer types refused, only `register_pointer` writes them (D3); no `sys.schema.digest`; no new persisted variant or field; `CATALOG_V2_WRITES` stays off | URI reverse lookup (60 paths, normal-form variants); no-rows guard on every write path; cap boundary; lineage identity/replay/set equality; crash self-heal; gate; v1.0.1 fixture; closure/rdeps/locks unchanged | `feat:` | schema | **yes** |
| 16 | 3 | Extraction fixes | cat: extract, ingest, api | Sequence-form + nested tools in `uses_tool`/`uses_credential`; `extracted_at` micros; ingest stops using `metadata.version` as revision | flip remaining PR 2 gap tests; real-fixture corpus counts (denominator printed) | `fix:` | release | **yes**: release |
| 17 | 3 | Dependency extraction arms | cat: extract | `DependsOn` for child playbooks (`path`, `catalog_id`, `args.*`, `version`, `digest`), wasm `plugin:`, mcp `server:`, agent `tools[]`, keychain, literal locators | fixtures from server e2e + spec examples; templated → `templated:true` | `feat:` | release | **yes** |
| 18 | 3 | Bundle ingest with signature verification + trust config loading | cat: extract, ingest | `bundle:` source; canonical ustar read; ML-DSA-87 verify (`ml-dsa =0.1.2`); loads the PR 5 `TrustPolicy`/`PublisherKey` types from `CATALOG_TRUST_CONFIG` (missing or unreadable → `DenyAll`) and enforces them; adds no new trust types; bundles at `<ns>/bundles/<name>`; lock from manifest. Persisted trust administration follows in PR 20 (§2.8) | CLI-produced signed/unsigned/tampered fixtures; DenyAll fail-closed; missing trust config fails closed | `feat:` | **security** | **yes**: crypto dependency + trust semantics |
| 19 | 4 | v2 read API | cat: api | `resolve`, `resolve/batch`, `versions`, `blob`, `deps`, `locks`, `pointers?uri`, `lineage`, `search` (`complete` flag) | api_acceptance for each; v1 response snapshots unchanged | `feat:` | release | **yes** |
| 20 | 4 | v2 write API + trust administration | cat: api, store | `publish`, `publish/bundle`, internal-scope `import` (ADR-2 exception), `tags`, `lifecycle`, `pointers`, `lineage/observed`; secret-material scan on publish and import; `Idempotency-Key`; trust-key persistence (`publisher_key` entities, per-namespace `trust_policy` record, one-time seed from `CATALOG_TRUST_CONFIG`) and the `/keys`, `/trust` admin endpoints; `publish` into the reserved `system` namespace refused | 403/503 matrix; inline-secret refusal; compare-and-swap 409; import next/replay/collision/gap matrix; key add/revoke and trust-policy round-trip; revoked key blocks bundle publish; non-admin `/keys`/`/trust` write → 403; publish into `system/` refused | `feat:` | **security** | **yes** |
| 21 | 4 | Scoped tokens + sensitive reads + ingest roots + namespace authz | cat: api, ingest | `read-sensitive`/`publish`/`admin` scopes; guard `by-attribute uses_credential.*`, `rdeps`, `audit`; `CATALOG_INGEST_ROOTS` default refuse; per-namespace checks on canonical paths (ADR-5) | auth matrix; ingest path-escape tests; namespace-alias escape tests | `fix:` | **security** | **yes** |
| 22 | 5 | Server: shadow dual-write + comparator | srv | Consumer-owned client using `catalog-model` DTOs @ tag; `NOETL_CATALOG_SERVICE=off` default; shadow writes and seeding through `v2/import` with `revision = server version` (ADR-2 exception); reconciliation pass that back-fills gaps in order; explicit failure semantics (§4.5); coverage + divergence metrics (digest collisions and refused gaps count as divergence) | unit + e2e register→execute unchanged (AC10); shadow-failure, replay, collision and gap tests | `feat:` (srv) | release; deploy only on flip | **yes**: server release; enabling in kind/prod is a separate deploy approval |
| 22a | 5 | Server: public catalog facade proxy routes | srv | Authenticated pass-through routes to catalog-server (§4.5), including the new server route **`POST /api/catalog/publish/bundle`** and the v2 read/publish/tag/lifecycle proxies; injects the internal token and `X-NoETL-Actor`; namespace check on canonical paths; never proxies `import`, `keys`/`trust` writes or `lineage/observed`; v1 routes untouched. Prerequisite for PRs 24 and 25 | per-route auth tests (unauthenticated → 401, non-admin yank → 403, cross-namespace → 403); pass-through fidelity of status and body, including 409 and `complete`/`truncated`; v1 response snapshots unchanged; catalog-server unavailable → explicit 503 | `feat:` (srv) | **security**, release | **yes**: new public server routes + server release |
| 23 | 5 | Worker: verify WASM digest, forward references | wkr | sha256 of module bytes vs digest (refuse on mismatch); keep server-only calls | tampered-module test | `fix:` (wkr) | **security** | **yes** |
| 24 | 5 | CLI: catalog publish/resolve/deps/tag/yank + version-parse fix | cli | New subcommands via the server facade (requires PR 22a); `catalog://x@2.0` rejected as ambiguous, full semver → `Semver` selector | integration against a local server + catalog-server | `feat:` (cli) | release | **yes** |
| 25 | 5 | GUI: read-only catalog panels | gui | Digest, semver, tags, lifecycle, deps tree, lineage panel, read through the server facade (requires PR 22a) | component tests | `feat:` (gui) | release | **yes** |

PR 1 is low-risk: it is a docs-only change, can't cut a release, can't affect CI behavior, and is useful on its own as the shared reference that every later review checks against.

### Per-phase exit criteria

- **Phase 0:** this design with ADR-1 to ADR-5 is merged (PR 1). Every `gap_*` test is green on `main` and documents current behavior. The ADR-4 release-pipeline PR (row R) has been approved by the owner and merged, so no `feat:`/`fix:` merge runs a pipeline that conflicts with the build-placement policy.
- **Phase 1:** `catalog-model` contains every type in §2, including `PublisherKey` and `TrustPolicy` as in-memory types (PR 5; verification and config loading arrive in PR 18, persistence and admin in PR 20), and all ten new resource types are declared (PR 5). The `cargo tree` EHDB guard is green. Canonical-digest parity holds on 100% of server vectors. No v2 record is written (`CATALOG_V2_WRITES=off`); PR 6 ships read-side support only.
- **Phase 2a (reader, release N):** cut as its own release. The v1.0.1 fixture store reopens and folds identically. AC1–AC9 stay green, and the AC3 count is 4. Immutability, single-type, publish/import and repair tests pass with v2 writes still off. Release N has run in every environment sharing a store root before any Phase 2b PR merges.
- **Phase 2b (writer, release N+1):** cut as its own release, never batched with 2a. v2 writes default on — *as built (PR 13):* through the separate one-line activation PR that flips the default after fleet confirmation of release N (store snapshot at the owner's discretion), not in PR 13 itself; compare-and-swap, lock recording (including `unresolvable`) and pointer tests pass; rollback to release N is verified against a store written by N+1. *As built (PR 15, the last Phase 2b PR):* pointer, URI-index, no-rows-guard, cap and lineage tests pass (`tests/pointers_at_uri.rs`, `tests/lineage_observed.rs`, unit crash tests in `src/store/pointers.rs`); no PR 13–15 row is a new persisted shape (release N reads all of them); the default flip and the rollback-against-N+1 verification remain with the separate activation PR.
- **Phase 3:** a real-corpus ingest (`git:` server e2e fixtures + travel) reports `accounts_for_every_file: true`. The dependency edge count is printed with its denominator. Signed bundle fixtures behave as trusted / untrusted / tampered.
- **Phase 4:** v1 response snapshots are byte-identical. The v2 auth matrix, including namespace checks, is complete. No endpoint paginates silently.
- **Phase 5:** the server facade routes (PR 22a) pass their auth matrix before the CLI and GUI PRs merge. Comparator coverage is ≥ 99% of registrations over a window **sized to the registration period** (design spec §14 P5). There is no divergence that can't be explained, and the reconciliation backlog is empty. The e2e register→execute loop passes (AC10 closed). The `authoritative` flip needs a separate owner deploy approval.

### Risks and rollback

| Risk | Mitigation / rollback |
|---|---|
| A v2 record makes v1.0.x binaries unable to reopen the store | Reader-then-writer rollout (PRs 6/11 then 13). Before the default flip, rollback = redeploy the previous tag. After the flip (the one-line activation PR split out of PR 13, §3.5 as built), rollback goes only to ≥ release N. A store snapshot (copy of `CATALOG_STORE_ROOT`) is taken before the flip, at the owner's discretion |
| Canonical digest drift vs server | Shared vectors (PR 4). The comparator in PR 22 alerts on digest mismatch |
| Ambiguous references resolve differently in different clients | One grammar in `catalog-model` (ADR-2); ambiguous forms are rejected, not guessed; the CLI and server reuse the same DTOs |
| Single-writer throughput | Writes are rare (about 1,600 objects). Publish is O(path history). Batch endpoints hold the lock once |
| Closure queries grow | Depth cap + `truncated`; measured on a 1,600-node synthetic graph in PR 14 (*as built:* closures of ≈ 200 nodes in ≈ 250 ms, debug build, §3.3) |
| Scope creep into the business catalog | ADR-1: metadata-only pointers, 64 KiB pointer content cap, no-rows guard test |
| Credential references leak more than intended | ADR-1: aliases and `SecretRef`s only, never values; credential reverse reads are `read-sensitive` (PR 21) |
| Cross-tenant access through path aliases | ADR-5: canonical `CatalogPath`, authorization on the parsed namespace, no rename op (PR 21 tests) |
| Shadow dual-write diverges or drops writes | ADR-3: idempotent writes, reconciliation pass, explicit failure semantics; coverage metric gates P5 |
| Every `feat:`/`fix:` triggers a GitHub multi-arch image build (policy conflict) | ADR-4: the pipeline PR (row R) merges, with explicit owner approval, before PR 4. Until then no `feat:`/`fix:` PR merges. Nothing edits `release.yml` silently |
| `ml-dsa =0.1.2` is not audited | Same pin as server/CLI. Verification failures fail closed. Flagged in PR 18 |
| Server integration blocked on FK coupling (`noetl.event`, `noetl.keychain` → `noetl.catalog`) | Postgres stays the FK target. catalog-server holds identical `(path, revision)` and the `catalog_id` mapping in `meta.source` |

No branches are deleted as part of this roadmap. Any cleanup of merged feature or integration branches is a separate owner-approved action.

## 8. Accepted Architecture Decisions (ADR)

Each record was reviewed with a second opinion (Codex) before acceptance. Where the second opinion added a condition, the condition is part of the decision.

### ADR-1: Dataset and object pointers are catalogued as metadata only

- **Status:** Accepted (2026-12-11)
- **Context:** Results, datasets, models and artifacts are referenced across NoETL (ResultRef, `noetl-locator`, `noetl.registry`), but nothing records what a playbook produced or consumed. The README's "two catalogs" rule forbids business data in this store. The options were: keep pointers out entirely, catalogue pointer metadata only, or also catalogue schema bodies.
- **Decision:** Dataset and object pointers live in the internal catalog as **metadata only**: locators, version or snapshot IDs, schema fingerprints, credential references (aliases or `SecretRef`s) and lineage edges. No raw secrets, no rows and no column lists. Pointer content is capped at 64 KiB. §2.7 is the model; PRs 7 and 15 are planned to implement it.
- **Rationale:** A pointer is noetl's own object, in the same sense that a playbook reading `adiona.items` is. The rule "the internal catalog holds the playbook that reads the business data, never the data" still holds. Pointers unlock lineage and ResultRef cataloguing without importing business schemas.
- **Consequences:** New resource types `dataset`, `artifact`, `model`. A no-rows guard test and a content cap enforce the boundary. **Scope of the schema rule:** schema bodies of dataset/object pointers stay out (a pointer holds only a schema fingerprint); any later request to store them needs a new ADR. This does not cover contract schemas (playbook input/output and tool JSON Schema), which are noetl's own objects and are stored as `schema` entities as ordinary catalog content (§2.4), distinct from business-data schemas. `noetl.registry` is not migrated in this roadmap.
- **Second opinion (Codex):** Agree. Credential aliases must stay non-secret references with tightly scoped access. Reflected in §2.7 (references never resolved to values) and §6 (credential reverse queries are `read-sensitive`).

### ADR-2: Version identity is a u32 revision plus an optional semver label

- **Status:** Accepted (2026-12-11)
- **Context:** The server's integer `version`/`catalog_id`, the worker's `PluginKey{version: u32}` and `PlaybookConfig.version`, and the GUI's `v{version}` all assume integers. Bundles and `plugin://` need semver. Options were revision + semver label, semver only, or digest only.
- **Decision:** The `u32` revision is the storage key (persisted as `Entity.version`), allocated monotonically by the store. Each revision may carry one **immutable, unique per path, optional** semver label. This is compatible with the noetl/server integer `version` and `catalog_id`.
- **Exception (one, explicit): internal-scope `import`.** To keep `catalog_id`↔`(path, revision)` parity, server seeding (§3.6), the shadow dual-write and reconciliation (§4.5) write through a separate privileged operation, `POST /api/catalog/v2/import` (§4.3), that carries a caller-supplied revision. It is limited to the `internal` scope, is never proxied by the server facade, and is accepted only when the revision is the next expected one for the path (`max+1`) or is an idempotent replay with the same canonical digest. The same revision with a different digest is refused, and a gap is refused; the comparator reports both as divergence (PR 22). `v2/publish` never accepts a caller-supplied revision. Planned for PRs 12 (store) and 20 (API).
- **Rationale:** Serves integer consumers and semver consumers without a breaking change. Under semver-only, PR 9 would become `feat!:` and the v1 API would change, needing a major release.
- **Consequences:** The grammar and deterministic resolution rules in §2.2 are normative. A semver can't be re-pointed to another digest. `metadata.version` is used only as a semver candidate, never as the revision (PR 16).
- **Second opinion (Codex):** Agree. Define deterministic resolution and reject ambiguous revision/semver inputs. Reflected in §2.2 (selector classification, rejection of partial versions such as `2.0`, tags that look like other selectors refused) and planned for PRs 4, 8 and 24.

### ADR-3: catalog-server is a separate internal service; noetl/server is its client

- **Status:** Accepted (2026-12-11)
- **Context:** The server needs catalog capabilities (resolution, locks, lineage) without changing its public API. The options were a separate internal service, linking `catalog-store` in-process in the server on a shared volume (the direction [design spec §13](catalog-model.md#13-open-questions--flagged-not-blocking), item 4, considered), or making the catalog an EHDB library.
- **Decision:** catalog-server stays a **separate internal service**. noetl/server is the client and the public facade. There is **no in-process linking of `catalog-store`** into the server and **no EHDB-library catalog**. This keeps noetl/catalog standalone and EHDB isolated, as decided on 2026-12-05.
- **Rationale:** Keeps the EHDB boundary and the 5-crate structure. Avoids coupling server deploys to the catalog's `FORMAT_VERSION` and single-writer constraints. Fits the rule that the server API is the only data-access path.
- **Consequences:** No `catalog-client` crate; the server owns its HTTP client and reuses `catalog-model` DTOs. catalog-server is not exposed through the gateway. The server's public facade for CLI and GUI is a set of authenticated pass-through routes, including `POST /api/catalog/publish/bundle` (PR 22a, §4.5), which must merge before PRs 24 and 25. Rollout is `off` → `shadow` → `authoritative` (§4.5, PR 22), with each flip a separate deploy approval.
- **Second opinion (Codex):** Agree. Shadow dual-writes need idempotency, reconciliation and explicit failure semantics. Reflected in §4.5 (idempotent by `(path, revision, canonical_digest)`, a shadow failure never fails the user's register, reconciliation from Postgres, explicit errors in `authoritative` mode) and in the planned PR 22 tests.

### ADR-4: Release images are built on policy hosts; merges are batched per phase

- **Status:** Accepted (2026-12-11)
- **Context:** `release.yml` builds `linux/amd64` and `linux/arm64` images on GitHub runners, and the CI `image` job builds an image on every PR. The 2026-11-27 build-placement policy moves heavy builds to the AMD box and the Mac Studio. The options were: (a) keep the pipeline as is; (b) build release images on policy hosts and keep only lightweight checks on GitHub; (c) (b) plus phase-batched merges, so a phase produces one release.
- **Decision:** Direction is **option (c)**. amd64 images are built on the AMD box (MS-A2); arm64 images on the Mac Studio (through `~/.cargo-queue`) or on Spark. The policy file (noetl/ai-meta `agents/rules/build-placement.md`) names the AMD box and the Mac Studio; Spark is added per the owner's later instruction. GitHub keeps only the `rust` check plus a lightweight smoke test. Merges are batched per phase so a phase produces one release, **except that batching never spans a schema reader/writer boundary**: Phase 2 is cut as two releases, 2a (reader, release N: PRs 9–12) and 2b (writer, release N+1: PRs 13–15), and 2b merges only after 2a has run in every environment sharing a store root (§3.5, §7).
- **Rationale:** It is consistent with the build-placement policy and keeps the number of releases proportional to phases, not PRs.
- **Consequences:** **This ADR does not itself change `release.yml` or any other workflow.** Any edit to release workflows or deploys is a separate PR (row R in §7) that needs explicit owner approval, and it must land before any `feat:`/`fix:` PR (PR 4 onward) merges.
- **Second opinion (Codex), dissent recorded:** prefers option (b), because the build-placement policy fixes the build hosts but does not require phase-batched merges.
- **Resolution:** Build placement is accepted now and is binding. Phase batching is a release-cadence practice and may be relaxed by the owner without a new ADR. The reader/writer split is not part of that practice and can't be relaxed by batching.

### ADR-5: The namespace is the first path segment; per-tenant store roots later

- **Status:** Accepted (2026-12-11)
- **Context:** The catalog has no tenant dimension, and EHDB `ehdb-l0` has none either. The gateway already separates apps by path prefix. The options were: namespace = first path segment now and per-tenant store roots later; a tenant field on `Entity` now; or no tenancy.
- **Decision:** The namespace is the **first path segment** now. Hard isolation comes later through **per-tenant store roots**. **No tenant field is added to `Entity`.**
- **Rationale:** Adds no schema, keeps AC3, and matches how apps are already separated. Per-tenant store roots give hard isolation when it is needed, still without a schema change.
- **Consequences:** Trust policy and token scopes can be per namespace (§6). PR 11 does not grow a second persisted field. Type-specific paths keep the namespace first (`<ns>/tools/<kind>`, `<ns>/bundles/<name>`, `<ns>/locks/<rest>`, `<ns>/datasets/…`). Clarifying exception: builtin and seeded definitions live in the reserved, global, read-only `system` namespace, which every namespace can read and only internal seeding can write (§2.2).
- **Second opinion (Codex):** Agree as the interim model. Namespace parsing and authorization must be canonicalized so path aliases or renames can't cross tenant boundaries. Reflected in §2.2 (`CatalogPath` canonical form), §6 (authorization on the parsed namespace, no rename op) and the planned PR 21 tests.

## 9. Evidence appendix

This design was checked against the following sources. Repos are cited as `noetl/<repo>: <path>` at the commits below.

**Commits:**

| Repo | Commit |
| :-- | :-- |
| noetl/catalog | `f355b12` (v1.0.1 crate code) |
| noetl/server | `b2fec1b` |
| noetl/worker | `a12453e` |
| noetl/cli | `e81c6a6` |
| noetl/tools | `61eb1b0` |
| noetl/docs | `d8be1ec` |
| noetl/ehdb | `6b04669` (tag v0.17.1) |
| noetl/gateway | `2cf8384` |
| noetl/gui | `c07dd34` |
| noetl/ai-meta | `5afac25` |

**noetl/catalog@f355b12:**
- `README.md`, `Cargo.toml`, `.releaserc.json`, `.github/workflows/{ci,release}.yml`
- [`docs/wiki/Architecture.md`](../docs/wiki/Architecture.md), [`docs/wiki/Ingest-and-API.md`](../docs/wiki/Ingest-and-API.md), [`docs/wiki/Releasing.md`](../docs/wiki/Releasing.md)
- [`design/catalog-model.md`](catalog-model.md) (§2, §2.9, §2.10, §7–§14)
- `crates/catalog-model/src/{lib,entity,relation,attribute,resource_type,noetl_types,constraints,ops,repository}.rs`
- `crates/catalog-store/src/{store,lib,datasets}.rs`
- `crates/catalog-extract/src/lib.rs`
- `crates/catalog-ingest/src/lib.rs`
- `crates/catalog-api/src/{lib,handlers}.rs`
- the test suite: about 150 `#[test]` functions across 33 files, including `crates/catalog-extract/tests/playbook_facts.rs`, `crates/catalog-store/tests/ac3_dataset_count_is_fixed.rs` and `crates/catalog-store/tests/reopen_durability.rs`

**noetl/server@b2fec1b:** `src/main.rs:108-136`; `src/handlers/{catalog,catalog_cas,catalog_log,catalog_read,catalog_relation,catalog_snapshot,plugins,execute}.rs`; `src/services/{catalog,catalog_cas,catalog_peer,catalog_remote,catalog_sources,result_store,object_backend}.rs`; `src/db/queries/{catalog,registry,result_store}.rs`; `db/ddl/postgres/schema_ddl.sql`; `orchestrate-core/src/{playbook,catalog,parse,dsl}.rs`; `src/instances/identity.rs`; `src/system_plugins.rs`.

**noetl/worker@a12453e:** `src/executor/command.rs` (876-915, 1975, 2440-2660, 3424, 4291); `src/plugin.rs`; `src/scrub.rs`; `src/executor/{auth_alias,keychain_namespace,mcp}.rs`; `src/client/{control_plane,sealed}.rs`; `src/ehdb/systemstore.rs`; `Cargo.toml:289`.

**noetl/tools@61eb1b0:** `src/registry.rs`; `src/tools/{mod,playbook}.rs`; `src/redact.rs`; `noetl-locator/src/lib.rs`; `src/spool/item.rs`.

**noetl/cli@e81c6a6:** `src/lib.rs` (246, 1001-1105, 1311, 1448, 2215-2639, 2954, 3342, 6224-6458, 7099-7126); `src/bundle/{mod,compile,sign,caps,plugin}.rs`; `src/wasm_step.rs`; `src/playbook_runner.rs:3084-3092`; `docs/signed-bundles.md`.

**noetl/gui@c07dd34:** `src/services/{api,catalogVersions}.ts`; `src/components/Catalog.tsx`; `src/types/index.ts:44`; `src/main.tsx`.

**noetl/gateway@2cf8384:** `src/main.rs:486-491,674-676`; `src/proxy.rs`; `src/auth/{middleware,mod}.rs`; `src/authorization.rs`; `config/gateway_config.rs`.

**noetl/ehdb@6b04669:** `crates/ehdb-l0/src/{lib,dataset,engine,dedupe,catalog,registry,wasm,blob,secret_ref,format_version}.rs`; `ehdb-system/src/lib.rs`; `ehdb-transaction/src/lib.rs`; `ehdb-catalog`; `design/north-star-distributed-registry.md`; `docs/{SCOPE,catalog-upgrade,RELEASING}.md`.

**noetl/docs@d8be1ec:** `docs/reference/dsl/index.md`; `docs/reference/dsl/generated/index.md`; `docs/reference/tools/{index,agent}.md`; `docs/reference/playbook/steps/playbook.md`; `docs/reference/catalog-resources.md`; `docs/reference/{auth_and_keychain_reference,result_storage,tempref_storage,api_usage}.md`; `docs/architecture/{mcp_catalog_architecture,system_pool_and_wasm_plugins}.md`; `docs/gui/catalog-ux.md`.

**noetl/ai-meta@5afac25:** `docs/rfc/{distributed-playbook-catalog,ehdb-catalog-relation,interop-topology-and-ai-mcp-playbooks,interop-missing-tools-build-plan}.md`; `docs/decisions/2026-11-0{7,8}-*.md`; `STATUS.md`; `memory/current.md`; `agents/rules/{build-placement,data-access-boundary,execution-model,self-sufficiency}.md`.

**NoETL DSL/agentic specs (provided to the design review):** `noetl_dsl_reference_dynamic_tool_set_spec.md` (§8, §9), `noetl_agentic_dsl_schema_and_migration_spec.md`, `noetl_agentic_dsl_execution_spec.md`, `noetl_state_assignment_spec.md`, `noetl_dynamic_execution_spec.docx.md`. References in this document to the "dynamic tool-set spec", "schema spec", "execution spec" and "dynamic execution spec" point to these files.

**Not verified or not found:**
- The **2026-12-05 decision** not to turn noetl/catalog into an EHDB library has no record in noetl/ai-meta `docs/decisions/` at `5afac25` (the latest entry is 2026-11-08). ADR-3 records it here.
- The exact `canonical_digest` normalization rules in noetl/server `orchestrate-core/src/catalog.rs:73` were not re-derived (ASSUMPTION; PR 4 pins them with vectors).
- `plugin://` exists only in the CLI (bundles), not in the server or worker. No lockfile or dependency manifest exists anywhere. There is no tool manifest or plugin manifest format, and no WIT/component-model ABI.
- No `TempRef` type exists in code (docs only).
- `noetl.result_ref` DDL exists, but no Rust queries against it were found.
- noetl/tools `Cargo.toml` says 4.0.1, while the worker pins `noetl-tools =6.1.3`, so the tools commit above may lag what the worker runs.
- No ehdb v0.15.1→v0.17.1 changelog was available.
- The noetl/ai-meta `repos/catalog` submodule was not populated at `5afac25`.
- No server export endpoint for catalog seeding exists (§3.6 ASSUMPTION).
- An `iceberg` locator scheme is not in the server allowlist (ASSUMPTION; new).
- That catalog-server has no production writers (the basis for the PR 9 compatibility claim) is inferred from AC10 being open and from no server code referencing it.
