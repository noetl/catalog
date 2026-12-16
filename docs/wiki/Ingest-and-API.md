# Ingest and API

`/api/catalog/*` is the catalog API. The server also serves `GET /metrics` as a separate observability endpoint outside that prefix. The `catalog-server` binary serves it over an EHDB-backed `CatalogStore`. The `catalog` CLI talks to a store directory directly (no HTTP).

## catalog-server

Defaults, from [`crates/catalog-api/src/main.rs`](https://github.com/noetl/catalog/blob/v1.0.1/crates/catalog-api/src/main.rs):

| env | default |
| :-- | :-- |
| `CATALOG_STORE_ROOT` | `./catalog-store` |
| `CATALOG_BIND` | `127.0.0.1:8091` |
| `NOETL_INTERNAL_API_TOKEN` | unset |
| `CATALOG_V2_WRITES` | unset (off) |

`CATALOG_V2_WRITES` is read once, when the store opens. Only the exact value `on` (surrounding whitespace ignored) enables v2 writes. Any other value, including `ON`, `true` and `1`, leaves them off. While it is off, the store refuses to write any v2 record but still reads every one:
- the c2 relation records (`depends_on`, `produces`, `consumes`, `Provenance::Resolved`), since PR 6;
- since PR 11 (release N, the reader release), a registration whose entity carries `meta`, a c1 lifecycle op (`CatalogStore::transition_lifecycle`; no HTTP route yet), and an op-envelope `actor` on a c1, c2 or c3 record;
- since PR 12, `CatalogStore::publish` / `import` and the `\u{1}digest` / `\u{1}semver` index rows (no HTTP route yet). `POST /api/catalog/tick` still runs the repair pass with the gate off, but writes nothing; its JSON response fields are unchanged (`repaired` / `repair_pending` are on the Rust `Ticked` only). One behaviour change: a repair error (failed c1 read or append) now makes `/tick` answer with that error, although seal/merge/reclaim already ran; the next tick retries the repair.

The refusal is `invalid identifier: v2 write refused: …` (400), and nothing is appended. The v1 routes never produce these records, and their responses are unchanged: `meta` is omitted when absent, and a lifecycle op does not change `versions`/`latest`. Turning it on is a one-way storage step: v1.0.x binaries can't read those records (design/unified-catalog.md §3.5). No release turns it on by default yet.

If the token env is unset or blank, every **write** (and `POST /api/catalog/tick`, `POST /api/catalog/ingest`) returns **503** — a privileged surface gets no permissive default. A missing, malformed, or mismatched `Authorization: Bearer …` header is **403**. Reads are open. The token is named identically to `noetl/server`'s internal guard so a deployment can set one value.

Writes are serialized behind a mutex: EHDB is a single writer (`shard_count = 1`), and two concurrent `append_writer_assigned` calls would interleave `global_sequence`.

⚠ **Collection queries are unpaginated: they return the full set, never a page.** A paginated default is how a partial answer passes for a complete one. Specific collection responses also carry a `count` field: list objects, attributes, by-attribute, relations, and relations-to. Not every read has one. Health, `GET /api/catalog/types`, `GET /api/catalog/objects/{*path}`, and constraints return no `count`. The folds behind these endpoints previously returned `1 of 49`, `0 of 48`, `1 of 53` and `1 of 40` — answers that looked successful.

## Routes as of v1.0.1

```
GET    /api/catalog/health
POST   /api/catalog/types                  declare an object type       (auth)
GET    /api/catalog/types                  known noetl types + declared-here
GET    /api/catalog/types/{name}
POST   /api/catalog/objects                register an object           (auth)
GET    /api/catalog/objects                all objects, or ?type=X
GET    /api/catalog/objects/{*path}        latest + registered versions (see note †)
DELETE /api/catalog/objects/{*path}?version=N   soft-delete one version (auth)
POST   /api/catalog/restore                undo an archive `{path, version}` (auth)
POST   /api/catalog/attributes             set an attribute             (auth)
GET    /api/catalog/attributes/{*path}     optional ?lang=
DELETE /api/catalog/attributes/{*path}?name=N[&lang=L]   unset          (auth)
GET    /api/catalog/by-attribute?name=N    reverse attribute lookup
POST   /api/catalog/relations              assert an edge               (auth)
DELETE /api/catalog/relations              retract; same body as POST   (auth)
GET    /api/catalog/relations/{*path}      outgoing edges
GET    /api/catalog/relations-to/{*path}   who references this object
POST   /api/catalog/ingest                 walk a source                (auth)
GET    /api/catalog/constraints            published allowed values
POST   /api/catalog/tick                   EHDB lifecycle               (auth)
GET    /metrics
```

† The `versions` array comes from `CatalogStore::versions()`. It keeps only the latest operation for each version, and it includes a version only when that operation is `Registered`. A version whose latest operation is `Archived` or `Restored` does not appear in `versions`. After an archive and a restore, `latest` can still return that entity even though `versions` omits it. Archived versions stay in the event log. Do not assume `versions` lists every live version.

Notes that are easy to get wrong:

* Restore is **`POST /api/catalog/restore`**, not `/objects/{*path}/restore`. A catch-all segment cannot have a suffix; axum refuses the pair. The body is `{path, version}`. Archive is soft: it appends an archive op; history stays in the log.
* `GET /api/catalog/objects` may omit `type`, in which case it walks every declared type, returns `type: "*"`, and deduplicates paths.
* `POST /api/catalog/objects` accepts optional `content` and `extract: true`. Extraction records relations and attributes the way ingest does; extraction never gates registration.
* **A `(path, version)` is immutable (roadmap PR 9).** `POST /api/catalog/objects` still accepts a caller-chosen `version`. If you replay the same content (same `content_sha256`), you get a success with the **original** `op_seq`, and nothing is appended. With `extract: true` the replay reports `relations: 0, attributes: 0`, because the counts are what that call appended; the first call's edges and attributes are unchanged. Different content at an existing `(path, version)` is **409** `already exists: "<path>" version <n> …`. That includes archived versions, because archiving never frees a version. The error never echoes content. Ingest does not use this caller-chosen version: see the PR 16 bullet below. ⚠ A same-content replay with a different `entity_id` is a **silent** no-op: you get the original `op_seq`, and the recorded `entity_id` stays.
* **A path has one resource type (roadmap PR 10).** `POST /api/catalog/objects` for an existing path under a different `resource_type` (compared after trim + lowercase) is **409** `already exists: resource type conflict: path "<path>" is recorded as resource type(s) ["<t>"]; refusing to register it as "<requested>" …`, with or without `extract`, even for a same-content replay of a recorded version and even after every version was archived. The error never echoes content and nothing is written. A new version under the same type is still 200. In ingest, such a file is **skipped** with reason `type conflict: <path> is recorded as resource type <t> and cannot be registered as <requested> (file <origin>) …` and the run continues; the skip is counted as `catalog_ingest_skipped_total{reason="type_conflict"}`. A skipped file (type conflict) declares no type and is not reported in `new_types`: ingest declares a type only after a successful registration, and (since PR 16) only when the store's recorded declaration is absent or differs. A path registered under two types before PR 10 still reads as before but accepts no new registration.
* A relation whose `from_path` or `to_path` begins with the reverse-edge sentinel `\u{1}to/` is refused with **400** `invalid identifier:` on both `POST` and `DELETE /api/catalog/relations`.
* For noetl's known types (six discovered + ten v2), `POST /api/catalog/types` uses the seeded `executable` / `catalogued` flags rather than the request body, so the catalog cannot contradict the platform about whether a `credential` is executable. `known_noetl_type` is reported, never enforced.
* **Since roadmap PR 5** the ten v2 types (`tool`, `dataset`, `model`, `schema`, `lock`, `artifact`, `bundle`, `wasm_module`, `publisher_key`, `trust_policy`) get the curated flags `executable: false`, `catalogued: true`:
  * `POST /api/catalog/types` ignores a caller's `executable` / `catalogued` for them.
  * Ingest declares them with those flags (no longer the default `executable: true`) and no longer reports them in `new_types`. The type fold is latest-op-wins, so re-ingesting into a store that already declared one of them `executable: true` flips it to `false`.
* `POST /api/catalog/ingest` takes `{ "source": "dir:<path>" | "git:<repo>@<ref>", "subpath": "..." }`. The git form reads the **ref**, not the working tree. The response includes `scanned`, `registered`, `unchanged`, `skipped`, and `accounts_for_every_file`.
* **Ingest revisions are allocated by the store (roadmap PR 16).** Ingest (CLI and `POST /api/catalog/ingest`) registers each document through `register_next_from_source`: a file whose content equals its path's latest revision is a no-op that appends nothing (counted in `registered` **and** in the new `unchanged` field, so `scanned == registered + skipped` still holds); a changed file is the path's next revision (`max + 1`, skipping orphan archive slots), whatever its `metadata.version` says. Reverting a file to an older content (A → B → A) creates a new revision. Two files in one source declaring the same `metadata.path` and `kind` are not both registered: the first in scan order is, and every later one is a `duplicate path` skip (`catalog_ingest_skipped_total{reason="duplicate_path"}`), on every run; otherwise latest-only dedup would make them alternate as new revisions forever. A resource type is declared in `c4` only when the store's recorded declaration is absent or differs, so re-running ingest over an unchanged source appends **nothing** to c1–c4. Before PR 16 a changed file with an unchanged `metadata.version` was a `version conflict` skip; that skip reason and its `catalog_ingest_skipped_total{reason="version_conflict"}` series are gone (a dashboard on that series now has no data). `unchanged` is an **additive** JSON field; every earlier field keeps its name and meaning. `metadata.version` is only a semver candidate (ADR-2): a non-semver string or number (`"1.0"`, `2`, `v3`) of at most 128 bytes (`MAX_METADATA_VERSION_BYTES`; a longer value is not recorded, not truncated) is recorded as the `Text` attribute `labels.metadata_version`, as written (an explicit `metadata.labels.metadata_version` wins); a full semver (`1.2.3`) is not recorded as an attribute (binding it needs v2 `meta`, PR 20/21). The label tracks the latest revision: when a changed file's `metadata.version` becomes a full semver or is removed, the previous `labels.metadata_version` is unset; `"1.0"` → `"2.0"` updates it. Stores that already used `metadata.version` as the revision keep their revisions.
* **Extraction facts and timestamps (roadmap PR 16).** `uses_tool.<kind>` / `uses_credential.<alias>` now come from every tool position beneath `workflow:` (sequence-form `tool:` lists, nested steps, `case`/`then`/`else`, loop bodies, `task_sequence`, …), the same walker as the `Invokes` edges, depth-capped at 64 (deeper branches are truncated, never an error). So `GET /api/catalog/by-attribute` can list more paths than before, including for `uses_credential.*`, which is still unauthenticated until PR 21. Content registered before PR 16 keeps the facts it was registered with. `Provenance::Extracted { at }` is epoch **microseconds** from the register route, the ingest route and the CLI (a clock before the epoch is a 500 / CLI error, never 0); rows written earlier keep their seconds values (mixed units in history, not rewritten).
* `GET /api/catalog/constraints` is unauthenticated. Constraints are enforced on explicit `POST /api/catalog/attributes` writes, not on values extracted during registration (recording a rejected value is how anyone finds it).
* `GET /api/catalog/by-attribute` is unauthenticated, like the other reads. The handler comment notes that the *question* ("which objects use this credential") can be sensitive even though each answer is a path.

## CLI (`catalog`)

From [`crates/catalog-ingest/src/main.rs`](https://github.com/noetl/catalog/blob/v1.0.1/crates/catalog-ingest/src/main.rs):

```text
catalog ingest --store <dir> --source <dir|git:REPO@REF> [--subpath P] [--tick]
catalog tick   --store <dir> [--every SECS] [--max-ticks N]
catalog stats  --store <dir>
catalog list   --store <dir> [--type NAME]
catalog show   --store <dir> --path <catalog/path>
catalog who-uses --store <dir> --attr <attribute.name>
catalog who-calls --store <dir> --path <catalog/path>
catalog metrics  [--store <dir>]
```

`--source git:REPO@REF` reads the REF, not the working tree. `tick --every` requires `--max-ticks` (a loop must declare a hard bound).

⚠ The counters (`catalog_tick_total{outcome}`, `catalog_ingest_total{outcome}`, `catalog_ingest_skipped_total{reason}`) are per-process. A standalone `catalog metrics` shows them as zero *by construction*, because the CLI exits immediately. Their closed label sets are pinned at 0 unconditionally so a scrape is not missing series until something increments them. `catalog_build_info{version}` is not a counter: it is a gauge set to `1` at init, so it reads `1` even in a fresh CLI process.

`who-uses` and `who-calls` print the count as the headline: an empty reverse answer and an un-ingested store look identical.
