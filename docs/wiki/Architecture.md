# Architecture and crates

As of [v1.0.1](https://github.com/noetl/catalog/releases/tag/v1.0.1) (code layout unchanged since v1.0.0) the workspace is five crates. `catalog-store` is the only crate with a *direct* EHDB dependency — the only one that names EHDB types; `catalog-ingest` and `catalog-api` reach EHDB only transitively through it.

| crate | what it is | depends on EHDB? |
| :-- | :-- | :-- |
| `catalog-model` | types (`Entity`, `ResourceType`, `Attribute`, `Relation`), noetl's known types (six discovered + ten v2), `CatalogRepository` + `CatalogError` | **no** — CI runs `cargo tree -p catalog-model -e normal` and fails if an `ehdb*` crate appears |
| `catalog-extract` | reads a playbook or subscription source for the references and facts it declares | **no** |
| `catalog-store` | `CatalogStore`: four EHDB datasets, folds, reverse indexes | yes (`ehdb-l0` + `ehdb-core` at tag `v0.15.1`) |
| `catalog-ingest` | walks a directory or git ref and registers what it finds (lib + `catalog` CLI) | yes (via store) |
| `catalog-api` | `/api/catalog/*` router and the `catalog-server` binary | yes (via store) |

```
crates/catalog-model/
crates/catalog-extract/
crates/catalog-store/
crates/catalog-ingest/
crates/catalog-api/
design/catalog-model.md
```

⚠ **A crate that EHDB itself might depend on must depend only on `catalog-model`.** Pulling in `catalog-store`, `catalog-ingest`, or `catalog-api` from EHDB would be a dependency cycle. EHDB already has two unrelated "catalog" names (`ehdb-catalog` and the D7 registry in `ehdb-l0`); this repo is a third, separate thing.

`catalog-api` and `catalog-ingest` are written against the [`CatalogRepository`](https://github.com/noetl/catalog/blob/v1.0.1/crates/catalog-model/src/repository.rs) trait in `catalog-model`. `CatalogStore` is the EHDB-backed implementation. `CatalogError` lives in the same crate so a consumer can name failures without linking EHDB. Its `Display` prefixes (`invalid identifier:`, `invalid state:`, `already exists:`, `not found:`, `storage error:`) are its `Display` contract. Only some of them affect HTTP status. `catalog-api`'s `store_err` returns 409 when the message starts with `already exists` (since roadmap PR 9). It returns 400 when the message starts with `invalid identifier` or contains `is not one of`, `must be a flag`, `must not be empty`, `unknown relation kind`, or `not a known`. Everything else returns 500, including `invalid state:`, `not found:`, and `storage error:`.

## The model

```
ResourceType  ──<  Entity  >──  Attribute
                     │
                     └──<  Relation  >──  Entity
```

| type | what it is |
| :-- | :-- |
| `ResourceType` | the type registry. `executable`, `catalogued`, optional `attribute_schema`, optional `supertype`. `ResourceType::new` lowercases the name |
| `Entity` / `EntityRef` | a catalogued resource at one version; identity is `(resource_type, path, version)`. `version` is `u32`. `content` is `Option` while `content_sha256` is not — `None` means *not fetched*, never *empty* |
| `Attribute` / `AttributeValue` | typed metadata — `Text` `Integer` `Measure` `Flag` `Timestamp` `Ref` `Json`. `Json` is not queryable |
| `Relation` | a directed edge with a `RelationKind` and a `Provenance` (`Declared` / `Extracted` / `Observed`). Only `Observed` is evidence of execution |

**v2 relation variants (reader-only).** From the release after v1.2.0 (roadmap PR 6), `catalog-model` can also *read* `RelationKind::DependsOn(DependencySpec)` (payload in `catalog_model::deps`), `RelationKind::Produces` / `Consumes`, `Provenance::Resolved { at, lock }` (not evidence of execution) and an optional `actor` field on the c2 `RelationOp` envelope. `CatalogStore` refuses to **write** any of them unless `CATALOG_V2_WRITES=on` (see [Ingest and API](Ingest-and-API.md)), with `invalid identifier: v2 write refused: …` (HTTP 400). Reads accept them at all times. v1 records are unchanged on the wire. A v1.0.x binary **cannot** read a v2 record, so the flag must not be turned on until every binary sharing the store root is a v2 reader ([design §3.5](../../design/unified-catalog.md)). Retracting an edge is not gated, because a `Retracted` row names the kind as a plain string that v1 can read. The v1 relation routes accept only the six v1 kinds.

**`Entity.meta` and the lifecycle op (reader release, roadmap PR 11).** `catalog-model` can also *read* the remaining v2 record shapes:
- `Entity.meta: Option<VersionMeta>` — omitted when `None`, so every v1 entity is byte-identical on the wire;
- the c1 op `EntityOpKind::Lifecycle { to, at, reason, actor }`, wire form `{"op":"lifecycle","to":{"state":…},"at":…,"reason":…,"actor":…}`, where `reason` is omitted when `None`, `to` refuses an empty yank reason, and `actor` is inline (the envelope stays absent);
- an optional `actor` on the c1 `EntityOp` and c3 `AttributeOp` envelopes, mirroring `RelationOp.actor`.

`EntityOp::is_v2` / `AttributeOp::is_v2` / `Entity::is_v2` say which records a v1.0.x binary rejects. The store's c1 and c3 gates use them in the same way as the c2 gate (see the store section below).

`catalog_model::RevisionView` is the pure, **read-time** v2 view of one revision, never persisted:
- the entity;
- its lifecycle: the latest lifecycle op wins, and no op means `Published` (the upcast);
- a distinct `archived` / `archived_at` flag, never shown as `Yanked`;
- the canonical digest with its `digest_status`: `meta` (from `meta`), `computed` (from the body by `canonical_digest`), or `legacy-raw-only` (no body, or a body that is not one YAML document).

The typed facades still carry `meta`/`lifecycle` next to the entity in `Parts`. Moving them in on publish is PR 12.

**Pointers and locators.** From roadmap PR 7, `catalog_model::pointer` defines the following, pure and in-memory (the store registers pointers, indexes them by URI and records observed lineage since PR 15, see below):
- `DatasetPointer`, the metadata-only content of a `dataset`/`artifact`/`model` entity. It refuses unknown fields and is capped at 64 KiB of canonical JSON (ADR-1). Plain serde deserialization runs the same validation, so it cannot be bypassed.
- `Locator`, a checked and normalized URI. Its schemes are the server's source schemes minus plaintext `http`, plus `r2`, `iceberg` and `nats`. `r2` and `iceberg` are labelled ASSUMPTION (§9) but not gated.
- `CredentialRef`: an alias, or a `provider://path#version` `SecretRef`.
- `refuse_inline_credentials`, which refuses userinfo, signed-URL and credential query keys (including `…token`/`…secret`/`…password` suffixes), PEM markers and JWTs. Vendor token prefixes and bare base64 key bodies are left to the PR 20 publish-time scan. `WasmModule.location` also passes this check; replacing its type with `Locator` is an open item awaiting owner sign-off.

The catalog never dereferences a locator, and its errors never echo the refused input. See [design §2.7](../../design/unified-catalog.md).

**Resolution and locks (model only).** From roadmap PR 8, `catalog_model::deps` also holds a pure resolver and the `Lock` document, pure and in-memory (the store records locks and `Provenance::Resolved` edges since PR 14, see below):
- `resolve` / `Resolver` select a root `CatalogRef` and its `DependsOn` closure from a `CandidateSource` by the fixed §2.2 rules (ranges and `latest` never pick draft or yanked revisions; nothing picks an archived one; `expect` never falls back; a bare digest matching more than one path is ambiguous). The output does not depend on input order.
- A `DependsOn` cycle is refused with the cycle path; `Invokes` cycles are reported, not refused. Templated, optional-missing and `noetl://` peer dependencies go to `Lock.unresolvable`; a required one that fails refuses the resolution.
- A lock pins **one revision per path**. Two declarations that select different revisions of one path are a `Conflict` error (ASSUMPTION, see design §2.6's PR 8 note). Closures are capped at 4096 paths and a 32-edge chain.
- `Lock` content is canonical JSON (`noetl-lock/1`), its digest is the sha256 of those bytes, entries are in a canonical topological order with the root last, and deserialization enforces every invariant. It lives at `<ns>/locks/<root path without its ns>`; `typed::LockVersion` is its facade.

An unpinned `EntityRef` stays unpinned; defaulting a version would fabricate a claim the source never made.

### noetl's known types (six discovered + ten v2)

Discovered from `noetl.resource`, plus `subscription` (first-class in the server, **not** seeded in `noetl.resource`):

| type | `executable` | `catalogued` |
| :-- | :-- | :-- |
| `playbook` | true | true |
| `credential` | false | true |
| `mcp` | false | true |
| `agent` | true | true |
| `memory` | false | true |
| `subscription` | true | true |

The ten v2 types (`tool`, `dataset`, `model`, `schema`, `lock`, `artifact`, `bundle`, `wasm_module`, `publisher_key`, `trust_policy`; `design/unified-catalog.md` §7) are seeded `executable: false`, `catalogued: true`.

This list is a convenience seed, **not a gate**. Ingest reports a type it has never seen; it does not refuse it. A resource type is not a tool kind: `agent` and `mcp` are valid resource types and rejected tool kinds.

Adding a type is data: append a `ResourceType` record (`c4`). If its references live somewhere new in the document, add an arm to `catalog_extract::find_references`. `find_references` has one special arm, `subscription`; every other kind — including an unknown one, or a document with no `kind` — takes the default playbook arm, which walks a `workflow:` block if one is present. An unknown kind is still registerable, never an error: it yields no references unless the document contains a `workflow:` block, in which case that block is scanned the way a playbook's would be.

`spec.auth` on a subscription names a **credential**. The catalog records the `Requires` edge even when the secret itself lives in `noetl.credential`, because "this subscription needs alias X" is a real dependency.

## Four datasets — that number does not move

`c1` entities · `c2` relations · `c3` attributes · `c4` types. **AC3 asserts the `Dataset` impl count is exactly four.** Adding an object type must not add storage shape. `tests/adding_a_resource_type_costs_no_schema.rs` exercises a type the crate has never heard of and asserts the count does not change.

Three reverse indexes and one type registry live *inside* the existing datasets as a second row kind, keyed by a control-character sentinel. `ehdb-l0` matches `index_key` by exact string equality, so the key spaces are disjoint:

| dataset | forward key | synthetic key | answers |
| :-- | :-- | :-- | :-- |
| `c1` | `path` | `\u{1}type/<kind>`; since PR 12 `\u{1}digest/<sha256hex>` and `\u{1}semver/<path>\u{1f}<semver>` | every object of type X; which `(path, revision)`s hold a canonical digest; which revision of a path carries a semver |
| `c2` | `from_path` | `\u{1}to/<path>` | **what references X** |
| `c3` | `path` | `\u{1}attr/<name>` | which objects carry attribute N |
| `c4` | type `name` | `\u{1}alltypes` (`TYPE_REGISTRY_KEY`, one shared key) | every declared resource type |

A forward write whose path intrudes on a synthetic key is **refused**:
- entity registration calls `assert_forward_path_is_not_a_synthetic_key`;
- attribute writes call `assert_forward_path_is_not_a_reverse_key`;
- since roadmap PR 9, `assert_relation` and `retract_relation` call `assert_relation_endpoints_are_not_reverse_keys`. It refuses a `from_path` **or** `to_path` that begins with `\u{1}to/`, with `invalid identifier:` (HTTP 400), before any row is appended. `to_path` is checked because the reverse row is keyed `\u{1}to/<to_path>`, so a sentinel target would create a nested synthetic key. An extracted edge that fails this check is dropped (not counted) by `register_from_source`, because extraction never gates a registration.

Each reverse row carries a `live` flag (a tombstone); without it an unset/archive would leave the resource in the reverse answer forever. `partition()` is derived from `index_key()`, never from the path. Synthetic rows are excluded from a forward fold's *input*, not its output — otherwise a reverse attribute row would shadow a real attribute, or a type row with `version: 0` would invent a phantom version.

### Version immutability (roadmap PR 9)

`register` / `register_from_source` treat a `(path, version)` as immutable once written. The rule is checked before any append, and it is atomic only under the single writer:
- **Same `content_sha256`:** an idempotent no-op. Nothing is appended to any dataset, and the original forward `op_seq` is returned.
- **Different hash:** `already exists:` naming the path and version.
- **Ingest:** a different hash is not a run failure. `catalog-ingest` records it as a `SkipReason::VersionConflict` (`path@version` + file, never content) and continues, so the accounting still balances.
- **Not healed by a replay:** a registration that crashed after its forward row (type-index row or extraction rows missing) stays half-written under a same-hash replay. Archive + restore re-append the type-index row. The PR 12 `tick()` repair pass covers v2 publish/import rows only; repairing a half-written **v1** registration is still deferred (design §3.4).

"Existing" is the latest `Registered` op for that version, folded per version, never `.last()` and never `versions()`, which drops archived and restored versions. **Archived versions count**: archiving never frees a version, and a same-hash replay does not restore it. ASSUMPTION (spec-literal): hash equality alone is the identity, so a same-hash replay with a different `entity_id` (or with the content projected away) is a **silent** no-op and the recorded entity wins. A same-hash replay under a different `resource_type` is refused by the PR 10 rule below, which runs first. No persisted format changed.

### One resource type per path (roadmap PR 10)

`register` / `register_from_source` refuse a path under any `resource_type` other than the one recorded for it, **before** the immutability check, appending nothing to any dataset:
- **Recorded** means the types on every `Registered` op ever written for the path: all versions, archived or restored, and every historical op of a version. Not `versions()`/`latest()` and not the `\u{1}type/<kind>` rows, so archiving every version never frees a path, and no lifecycle state can.
- **Canonical form:** lowercase (`str::to_lowercase`, the normalisation `type_key` uses), not trimmed. `Playbook` and `playbook` are one type.
- **Error:** `already exists: resource type conflict: path "<path>" is recorded as resource type(s) ["<t>"]; refusing to register it as "<requested>" …` (HTTP 409), built and parsed by `catalog_model::TypeConflict`; still `CatalogError::AlreadyExists`, so no variant was added. Never carries content.
- **Ingest:** a `SkipReason::TypeConflict` (path, requested type, recorded types, file) and the run continues.
- **Legacy stores:** nothing is rewritten and reads are unchanged. ASSUMPTION (spec-literal "every type ever registered"): a pre-PR-10 path already recorded under two types is frozen for new registrations of any type; archive and restore of its versions still work.

### The c1/c3 v2 gate and lifecycle folds (roadmap PR 11)

- **One append point per dataset.** Every c1 row (forward, type-index, archive, restore, lifecycle) goes through `append_entity`. Every c3 row (`Set`/`Unset`/reverse) goes through `append_attribute`. Every c2 row goes through `append_relation` (PR 6). Each append point refuses a v2 record unless `CATALOG_V2_WRITES=on`, with `invalid identifier: v2 write refused: <what> …` (HTTP 400). `<what>` is one of: a lifecycle op, `` `Entity.meta` on a registration ``, an op envelope `` `actor` ``, a digest/semver index row, a publish, an import, a tag move or a tag removal (PR 13).
- **Meta registrations are refused up front.** `register` / `register_from_source` refuse a meta-carrying entity before the PR 10 and PR 9 checks and before any row is appended. So with the gate off, nothing is written even when the call would have been a same-hash no-op.
- **With the gate on**, `meta` is checked with `VersionMeta::validate`; an invalid one is `invalid identifier:`. A raw `register` still writes no `\u{1}digest`/`\u{1}semver` rows, allocates no revision and does not check the digest against the body (that is `publish`/`import`, PR 12); since PR 12 it does refuse a semver already bound to another version of the path. ASSUMPTION: the PR 9 identity stays `content_sha256`, so a same-hash replay whose `meta` differs is a no-op and the recorded entity wins.
- **`transition_lifecycle(path, version, to, reason, actor, at)`** checks, in this order:
  1. the gate;
  2. the inputs: actor non-empty after trimming, at most 256 bytes, no control characters, stored trimmed; reason non-blank and at most 1024 bytes when given; `at` not negative; `to` valid;
  3. that some `Registered` op exists for `(path, version)`, archived or not — otherwise `not found:`;
  4. that the move is legal by `Lifecycle::transition` from the folded state, which is `Published` when there is no op — otherwise `invalid state:` (500 in `catalog-api` today; no route yet; PR 20 maps it to 409).

  `at` is caller-supplied, as for `archive`. ASSUMPTION: an archived revision may change lifecycle, and archive/restore never touch it. Since PR 12, `restore` refuses a revision whose latest lifecycle op is `Yanked` (`invalid state: restore refused: …`, nothing appended; 500 through the v1 restore route today, PR 20 maps it to 409).
- **v1 folds ignore lifecycle ops.** `versions()` drops them from its fold input; otherwise a lifecycle op would become a version's latest op and hide the entity. `latest()`, the PR 9/PR 10 checks, `refresh_type_index` and `resources_of_type` handle the variant explicitly and never treat it as a registration or archive. ASSUMPTION: v1 reads, including the HTTP routes, are unchanged by lifecycle in this release, so a yanked revision still appears in them. Lifecycle-aware selection is PR 19's resolve. A yank never frees a `(path, version)` or a path's type.
- **`revisions(path)` / `revision(path, version)`** return `RevisionView`s, archived revisions included, sorted by version. They are folded per version (never `.last()` over the path) and read v2 records whatever the gate says.

### Publish, import and the revision indices (roadmap PR 12)

Inherent `CatalogStore` methods (no HTTP route until PR 20), both refused with `invalid identifier: v2 write refused: a publish|an import …` while `CATALOG_V2_WRITES` is off, with nothing appended:

- **`publish(PublishRequest) -> Published { revision, op_seq, deduplicated, canonical_digest }`.** Checks, before any row: canonical `CatalogPath`, canonical (lowercase, trimmed) resource type, actor (lifecycle-op rules), `VersionMeta::validate`, a canonical digest of the content (content that is not one YAML/JSON document cannot be published) equal to `meta.canonical_digest`; then the PR 10 type rule; then **dedup per path** from the forward `Registered` rows (a revision's digest is computed from its body, never trusted from `meta` when the body is present; only resolvable revisions count — published/deprecated/draft, not archived, legacy v1 included; a **yanked** or **legacy-archived** revision is skipped, so identical content gets a new revision; a hit returns the highest eligible revision with `deduplicated: true`); then **semver uniqueness per path** over every revision, yanked/archived included (build metadata ignored). Same content with a different or newly added semver is `already exists:` (a label is never added later or re-pointed). Otherwise `revision = max(every Registered version) + 1`, **skipping** any revision that already carries an orphan archive/restore op. A semver must be selectable: `<path>@<semver>` must parse back as a `CatalogRef` at that exact `Semver` within the 2048-byte reference limit, else `invalid identifier:` (nothing written). Content held by a legacy v1 revision dedups onto it permanently, leaving it without index rows. `meta.source` may be `server:<catalog_id>` (a canonical positive decimal `i64`: no sign, no leading zero, not 0) on publish too (ASSUMPTION; who may claim it is PR 20's authorization).
- **Orphan archives (PR 12 review).** `archive()` / `restore()` stay permissive, as in v1: archiving a never-registered version appends an orphan `Archived{v}` (the v1 `DELETE` route answers 200; unchanged). So that no revision is ever born archived, `publish` skips such a revision (it stays a hole) and `import` refuses it (`invalid state: import refused: …`, 500 today, 409 in PR 20), appending nothing.
- **`import(PublishRequest, revision)`** (internal-scope ADR-2 exception, for seeding and the shadow write): accepts only `max + 1` or a same-content replay of an existing revision. Different content at the revision is `already exists:` (409); an earlier revision already holding the content does not block `max + 1` (§3.4, §7 row 12, ADR-2), and `paths_with_digest` then reports the highest revision per path; a gap (`> max + 1`, message names the expected revision and notes when it is taken by an orphan archive/restore op) and a hole below `max` are `invalid state:` (500 today, 409 in PR 20); revision 0 is `invalid identifier:`. **ASSUMPTION:** import creates only live revisions (`archived_at: None`); an archived server row is seeded as `import` then `archive(path, revision, at)` by the caller (PR 20/22), a crash between them is healed by the caller's idempotent replay (`deduplicated: true`), and a replayed import never un-archives.
- **Rows, forward first:** the `Registered` entity with `meta` and the envelope `actor`, the type-index row, the `\u{1}digest/<hex>` row and (with a semver) the `\u{1}semver/<path>\u{1f}<semver>` row. The index rows reuse the c1 synthetic-index shape (`TypeIndex { index, path, live: true }`) with the **revision** in `EntityOp.version` and the envelope `actor`; no new persisted variant. They never reach a path-keyed fold. No initial lifecycle op is written: a published revision starts `Published` (`Draft` is deferred).
- **Reads:** `paths_with_digest(digest)` (global index, folded per path; the highest **indexed** revision, with lifecycle/archive not applied, so it may be yanked or archived; PR 19's resolve must apply both) and `revision_by_semver(path, semver)`.
- **`PublishRequest.entity_id`** is persisted as given; the store allocates revisions, never ids. `PublishRequest::new` defaults it to 0, so callers set it with `with_entity_id`.
- **`tick()` repair:** after seal/merge/reclaim, re-derives missing digest/semver rows (and a type-index row when the path's folded type-index state is absent or disagrees with its current state, computed like archive/restore, so a stale tombstone is superseded) from v2 forward rows (`Registered` + `meta` + envelope actor), found by scanning every shard of the c1 log with `read_partition_after_limited` in bounded batches (only type + `meta` are kept, never bodies; covered with `shard_count = 8`). Repair rows carry the actor `system:repair`. Idempotent; v1 rows are never touched. The first tick after open scans the whole c1 log; later ticks scan from an in-memory watermark. With the gate off nothing is written and the count is reported as `Ticked::repair_pending` (not alerted on yet; callers must surface it). `Ticked::repaired` counts appended rows (not in the tick metrics). A repair error makes `tick()` return `Err` after seal/merge/reclaim already ran; the next tick retries.

### Tags with compare-and-swap (roadmap PR 13)

Inherent `CatalogStore` methods (no HTTP route until PR 20, no CLI until PR 24). `CATALOG_V2_WRITES` **stays off by default**; the default flip is a separate one-line activation PR ([design §3.5](../../design/unified-catalog.md)).

- **Persisted shape: no new variant or field.** A tag is the existing c3 `Set` of `sys.tag.<tag>` = `Ref(pinned(<resource type>, path, revision))` (`lang: None`, the target revision's `entity_id`) plus the existing reverse row (`\u{1}attr/sys.tag.<tag>`, `live: true`); removal is `Unset` plus a reverse tombstone. Every row carries the envelope `actor`, so release N (v1.7.0) reads them and v1.0.x does not.
- **`move_tag(path, tag, revision, expected, actor) -> TagChange`** is compare-and-swap: `expected: None` means "the tag must be absent" (create-only), `Some(r)` "it must point at `r`"; a mismatch is `invalid state: tag compare-and-swap conflict: expected <x>, found <y>` (500 via `store_err` today, PR 20 maps it to 409) and appends nothing. An unconditional move is `tags_of` then `move_tag`, retried on conflict. Check order, nothing appended before step 8: gate (`invalid identifier: v2 write refused: a tag move …`), canonical path, actor (lifecycle-op rules), tag name (`validate_tag_name`), revision ≠ 0 and `<path>@<tag>` parsing back as that tag, `(path, revision)` registered (`not found:`), target not archived and not yanked (`invalid state:`; draft/published/deprecated are fine), CAS, then the forward row and the reverse row. Moving to the revision the tag already names is a no-op (`changed: false`).
- **`remove_tag(path, tag, expected, actor)`**: same CAS; an absent tag with `expected: None` is an idempotent success with nothing appended.
- **Self-heal.** A crash between the forward and reverse rows leaves the reverse row stale or missing. A real move or removal on that `(tag, path)` fixes it by appending its own fresh reverse row; a no-op move or an idempotent removal of an absent tag appends only the corrective reverse row (`reverse_repaired: true`), even when the tagged revision was archived or yanked later; a second call appends nothing. Only actor-carrying reverse rows count, so a forged actor-less reverse row is never touched. `tick()` does not repair tags.
- **Reads (no gate):** `tags_of(path)` (tag → revision), `paths_with_tag(tag) -> TaggedPaths { tag, count, complete: true, items }` (the full set, sorted) and `tag_history(path, tag)` (`{op_seq, from, to, actor}` in `op_seq` order; no `at` is stored — ASSUMPTION). Only rows carrying the envelope actor, `lang: None`, a valid tag name and (for a `Set`) a pinned `Ref` to the same path count; an actor-less `sys.tag.*` row (forgeable by a generic write in an older binary) is ignored. `paths_with_tag` confirms every candidate against `tags_of`, and its candidates include an in-memory index of the c3 log (scanned once after open, then incrementally), so a missing or stale reverse row never gives a wrong answer.
- **ASSUMPTIONS (owner sign-off):** a later archive or yank of a tagged revision neither removes nor moves the tag (a tag on a yanked revision still resolves in the PR 8 resolver, one on an archived revision does not); tags never cross paths.
- **Reserved `sys.` namespace (§2.1), a v1 tightening (owner sign-off):** `set_attribute`, `unset_attribute`, `unset_localized_attribute` and the v1 `POST`/`DELETE /api/catalog/attributes` routes refuse any name starting with `sys.` with `invalid identifier:` (400) whatever the gate, appending nothing. Extraction drops a `sys.*` name instead of writing it. v1 reads (`attributes`, `by-attribute`) still show `sys.tag.*` rows unchanged.

### Dependency graph queries and lock recording (roadmap PR 14)

Inherent `CatalogStore` methods (no HTTP route until PR 19/20, no CLI). DTOs (not persisted) are in `catalog_model::graph`. See [design §2.6, §3.3, §3.4](../../design/unified-catalog.md).

- **Persisted shape: no new variant or field.** A lock is the PR 12 publish rows of a `lock` entity at `<ns>/locks/<root rest>` (`meta.media_type = application/vnd.noetl.lock+json`, `meta.canonical_digest` = lock digest = `content_sha256`, `entity_id` derived from the digest), plus per (lock entry, `required_by` path) a c2 `Asserted(DependsOn(<declared spec>), Resolved { at, lock })` row and its `ReverseEdge` row, all with the envelope actor. No `sys.lock.*` attributes, no `meta.lock`.
- **`record_lock(root, resolved_at, actor, limits) -> LockRecorded`**: refused first with `invalid identifier: v2 write refused: a lock record …` while `CATALOG_V2_WRITES` is off; then actor / `resolved_at`, root checks (no `system` namespace, no `lock` root), the PR 8 resolver over the store (each declaration by its effective constraint: `{"revision":n}` for a declaration pinned to `n`, as the declared closure and `rdeps` select it; that is `LockEntry.constraint`, while the `Resolved` edge keeps the original spec; two live pins of one path conflict), lock build and digest check, and the role check (every resolved declaration's `DepRole` must accept the pin's resource type, `DepRole::accepts_resource_type`: `child_playbook → playbook`, `wasm_plugin → wasm_module`, `mcp_server → mcp`, `agent_tool → tool | mcp | playbook | agent`, `bundle → bundle`, `dataset → dataset | artifact | model`, `credential → credential`, `tool_kind → tool`; else `invalid state: lock refused: dependency role … does not accept resource type …`; the queries do not apply it); nothing is appended before the lock entity, then each edge forward then reverse. Same content dedups (`deduplicated`) onto the existing live (not yanked, not archived) revision, per PR 12 publish semantics (after the lock revision is yanked or archived, the same content is a new lock revision whose `Resolved` edges append nothing new; owner sign-off); a replay completes missing edges and heals stale reverse rows (`edges_appended`, `reverse_repaired`), deciding presence by each edge's exact identity (pins, spec, `resolved_at`, lock digest), so any replay of an already-recorded lock appends nothing (unless a declaration's `via`/`role` changed under the same constraint: then one more edge with the new spec, idempotent after); a new `resolved_at` is a new lock revision. A cycle or a failing required dependency is `invalid state: lock refused: …`; templated (a blank template as `<empty>`, never refusing, optional or not), optional-missing and `noetl://` (peer URI verbatim) dependencies are returned in `unresolvable`. A bare-digest root whose digest index reports an invalid path is refused (`invalid state:`), never resolved past it. Replay presence reuses the trusted identities from the resolve snapshot (no second forward c2 read).
- **`closure(path, revision, GraphMode::{Declared, Locked { lock_digest }}, depth) -> DependencyClosure`** and **`rdeps(path, revision?, depth) -> ReverseDependencies`** (no gate): depth default 32, more refused (`invalid identifier:`); 4,096-node cap → `truncated` (at the depth limit only an edge to a **new** node truncates: an edge to a node already in the answer is listed and its cycle reported, and a leaf never truncates); cycles reported, never refused; unresolvable targets are leaves, their `target` rendered as the lock's `UnresolvedDep.constraint` (peer URI verbatim, blank → `<empty>`) in both modes. Declared mode selects each target now with the §2.2 rules (a target pinned by `to_entity.version` as `{"revision":n}`, as `rdeps` counts it); locked mode returns the graph of the lock document with that digest (only revisions whose recorded digest matches are parsed). Owner sign-off: public `publish` still accepts the `lock` type anywhere, so PR 20 should refuse public `lock` publishes.
- **`rdeps_with_root_role(path, revision?, depth?, root_role?)`** (PR 21b, the catalog-side follow-up to PR 21 — not roadmap row 22; read-only): `rdeps` with an optional `DepRole` filter applied to the edges **into the target only** (an `invokes` edge has no role); the walk then follows every upstream edge, inside the same depth limit and node cap. **`path_history(path) -> PathHistory`** (PR 21b, read-only): the forward c1/c2/c3 ops recorded under one path (three exact indexed reads; `TypeIndex` and reverse/index rows dropped), each sorted by `op_seq` — the read behind the v2 `audit` route. Neither adds a persisted row.
- **The per-revision fold.** `edge_key()` has no source revision, so the graph reads fold each source path's c2 rows per `(from revision, target, kind, resolved?)` privately; the v1 `relations_from` fold is unchanged. A `Resolved` edge counts only with the envelope actor; an `Observed` `depends_on` row is evidence, not a declaration, and is ignored. In `rdeps` with a revision, a pinned edge counts only for its pinned revision. `rdeps` confirms every candidate (reverse rows ∪ an in-memory index of forward rows, refreshed once per call) against that fold, so a crash between an edge's forward and reverse rows never changes the answer, and counts only dependents whose source `(path, revision)` is registered (a forged row from an unregistered revision adds no node).

### Pointers, the URI index and observed lineage (roadmap PR 15)

Inherent `CatalogStore` methods (no HTTP route until PR 19/20, no CLI). DTOs and pure helpers (not persisted) are in `catalog_model::lineage`. See [design §2.7, §3.2–§3.5](../../design/unified-catalog.md).

- **Persisted shape: no new variant or field.** A pointer is the PR 12 publish rows of a `dataset`/`artifact`/`model` entity (content = `DatasetPointer::to_canonical_json`, `meta.media_type = application/vnd.noetl.pointer+json`), plus a c3 `Set(sys.at_uri.<uri_hash> = Ref(pinned(type, path, revision)))` and its reverse row. A lineage edge is a c2 `Asserted(Produces | Consumes, Observed { execution_id })` playbook revision → pointer revision, plus its `ReverseEdge`. Every row carries the envelope actor. No `sys.schema.digest` (owner sign-off). `tests/v1_reader_rejects_v2_records.rs` reads every PR 12–15 production row with frozen, verbatim v1.7.0 (release N) copies of the persisted types (`tests/frozen_v1_7_0/mod.rs`), not the current ones.
- **`register_pointer(resource_type, path, &DatasetPointer, actor) -> PointerRegistered`**: refused first while `CATALOG_V2_WRITES` is off (`invalid identifier: v2 write refused: a pointer registration …`); then the actor, the type/path mapping (`<ns>/datasets/…`, `<ns>/artifacts/…`, `<ns>/models/…`; not `system`), the PR 7 pointer rules, no `file://`, the 64 KiB cap on the exact content bytes (`… pointer content is N bytes; the cap is 65536 …`), then publish and the URI rows (forward, then reverse). Nothing is appended before the publish. A replay deduplicates and heals a missing URI row (self-heal); its reverse-row check reads the incremental in-memory c3 scan, never every reverse row of the URI.
- **`sys.at_uri` is append-only**: per `(path, URI)` it names the highest revision registered there; a URI change keeps the old row; a dedup onto an older revision never moves it back.
- **`pointers_at_uri(uri)` / `pointers_at_locator(&Locator)`** (no gate): the full set sorted by path, every spelling of one normal form answering alike, every trusted row's revision confirmed (pointer type, pointer media type, content decodes, hash matches) before the highest confirmed revision per path is taken, so a higher stale or forged row never masks a valid lower one. Yanked/archived revisions are listed with their state, not filtered.
- **No-rows guard on every write path (D3).** v2 `publish()` / `import()` of a pointer type are refused outright (`… pointer revisions are written only through register_pointer`), right after the gate and before the content is parsed, appending nothing; so every v2 pointer revision is written by `register_pointer`, with the path mapping and its URI row, and `pointers_at_uri` is the full set. A v1 `register` of these types is unchanged (owner sign-off), but its revisions are never **pointer revisions**: a pointer revision needs its exact `Registered` row to carry the envelope actor (plus the pointer media type and content decoding as a pointer), so neither a v1 registration nor an actor-less gated `register()` with a pointer `meta` is one — never listed by URI, refused as lineage targets, and a `register_pointer` that would dedup onto one is refused with nothing appended.
- **`record_observed_lineage(execution_id, (playbook, rev), (pointer, rev), Produces | Consumes, actor) -> LineageRecorded`**: gate first; `execution_id > 0`; both ends registered; source a `playbook`, target a pointer revision (actor-carrying `Registered` row, pointer type, pointer media type, content decoding as a pointer). The replay identity includes the source revision and the execution id; a replay appends nothing but a missing reverse row. Only actor-carrying rows count.
- **`produced_by` / `consumed_by(pointer, revision?)`, `outputs_of` / `inputs_of(playbook, revision)`** (no gate, one hop): full sorted sets with execution ids, answered from an in-memory, watermarked lineage index (trusted identities with retractions applied, target → sources, reverse-row state) kept next to the `rdeps` scan: the first call after open scans c2 once, later calls (and `record_observed_lineage`'s replay/self-heal checks) read only the ops after the watermark. Lineage never enters `closure`, `rdeps` or locks; the graph folds drop lineage rows before cloning them. **Cost:** the lineage index keeps every live lineage identity in memory (one entry per recorded edge, rebuilt after open), and the c2 read of a playbook path (graph reads, v1 `relations_from`) still returns its lineage rows, so both grow with recorded executions (follow-up: a per-path graph index, PR 19).

### The fold trap (this is already written; do not regress it)

EHDB has no `Projection` / `Fold` trait. The in-tree idiom is latest-op-wins via `.last()` on `read_index_after`. That is correct only when the index key uniquely identifies the thing being folded.

Every one of this crate's four datasets has at least one key where it is **wrong**: many versions, attribute names, edges, or declared types coexist under one key. Even in `c4`, where the per-name lookup can be latest-only, `declare_type` also writes a row under the shared `TYPE_REGISTRY_KEY` (`\u{1}alltypes`), and `resource_types()` must fold those rows by `declared.name` — a `.last()` there would return a single declared type. On any multi-record key `.last()` keeps exactly one and *returns a plausible-looking row*. The store folds by accumulating into a map in `op_seq` order (`catalog_store::fold_latest_by`). Assertions against these indexes are set equality, never a count — a count of 49 can still be the wrong 49.

## EHDB operational requirements

| requirement | why it is not optional |
| :-- | :-- |
| set `seal_max_age` **and** run a timer driving `seal_aged_parts()` (`CatalogRepository::tick`) | The default `None` leaves the durability window unbounded in time. Setting the field without a timer is inert. The catalog is often idle, which is the worst case |
| `FlushPolicy::EveryAppend` | Catalog writes are rare and matter individually |
| leave `manifest_retain` at its default of 32 | `0` means unbounded |
| pin the same ehdb tag as any process sharing `local_root` | `FORMAT_VERSION` is written, matched, or refused. The on-disk `FORMAT_VERSION` is 1 at both the previous pin `v0.4.5` and `v0.15.1`, so stores written under `v0.4.5` reopen unchanged |
| single writer, `shard_count = 1` | `L0Engine` takes `&mut self` and has no built-in mutual exclusion. `catalog-api` serializes writes behind a mutex for this reason |

Both `ehdb-l0` and `ehdb-core` pins **must move together** — `ehdb-l0` depends on `ehdb-core`, so mismatched tags put two `ehdb-core` packages (and two incompatible `EhdbError` types) in one graph. Do not pin `ehdb-reference` (older parallel lineage; its election/fencing is non-authoritative).

## Acceptance criteria

Nine of the ten criteria in the design spec are cited to real tests in `crates/catalog-store/tests/spec_acceptance_traceability.rs`. **AC10 is still open:** `catalog-api` now serves `/api/catalog/*` (the "no consumer on any serving path" half is closed), but "the existing `/api/catalog` wire shapes are unchanged" and "the e2e register→execute loop passes" are claims about `noetl/server`, and nothing in `noetl/server` links `catalog-store`.
