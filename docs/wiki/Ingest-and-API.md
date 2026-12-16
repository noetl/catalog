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
- since PR 13, `CatalogStore::move_tag` / `remove_tag` (compare-and-swap tags as `sys.tag.<tag>` c3 rows; no HTTP route yet). Their reads (`tags_of`, `paths_with_tag`, `tag_history`) work with the gate off.
- since PR 12, `CatalogStore::publish` / `import` and the `\u{1}digest` / `\u{1}semver` index rows (no HTTP route yet). `POST /api/catalog/tick` still runs the repair pass with the gate off, but writes nothing; its JSON response fields are unchanged (`repaired` / `repair_pending` are on the Rust `Ticked` only). One behaviour change: a repair error (failed c1 read or append) now makes `/tick` answer with that error, although seal/merge/reclaim already ran; the next tick retries the repair.
- since PR 15, `CatalogStore::register_pointer` (a `dataset`/`artifact`/`model` pointer entity plus `sys.at_uri.<hash>` c3 rows) and `record_observed_lineage` (`produces`/`consumes` edges with `Provenance::Observed`); no HTTP route yet. Their reads (`pointers_at_uri`, `produced_by`, `consumed_by`, `outputs_of`, `inputs_of`) work with the gate off. A v2 `publish`/`import` of a pointer type is refused (pointer revisions are written only through `register_pointer`).

The refusal is `invalid identifier: v2 write refused: …` (400), and nothing is appended. The v1 routes never produce these records, and their responses are unchanged: `meta` is omitted when absent, and a lifecycle op does not change `versions`/`latest`. Turning it on is a one-way storage step: v1.0.x binaries can't read those records (design/unified-catalog.md §3.5). No release turns it on by default yet: PR 13 keeps the default off, and the flip is a separate one-line activation PR taken only after release N (v1.7.0) runs in every environment sharing the store root.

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
* **A `(path, version)` is immutable (roadmap PR 9).** `POST /api/catalog/objects` still accepts a caller-chosen `version`. If you replay the same content (same `content_sha256`), you get a success with the **original** `op_seq`, and nothing is appended. With `extract: true` the replay reports `relations: 0, attributes: 0`, because the counts are what that call appended; the first call's edges and attributes are unchanged. Different content at an existing `(path, version)` is **409** `already exists: "<path>" version <n> …`. That includes archived versions, because archiving never frees a version. The error never echoes content. Re-running ingest over unchanged files is idempotent. If a file changed but its `metadata.version` did not, that file is **skipped** with reason `version conflict: <path>@<version> … (file <origin>)` and the run continues with the remaining files; `POST /api/catalog/ingest` returns its normal 200 accounting with that skip listed, and `accounts_for_every_file` stays true. Bump `metadata.version` to register the change. The skip is counted as `catalog_ingest_skipped_total{reason="version_conflict"}`. ⚠ A same-content replay with a different `entity_id` is a **silent** no-op: you get the original `op_seq`, and the recorded `entity_id` stays.
* **A path has one resource type (roadmap PR 10).** `POST /api/catalog/objects` for an existing path under a different `resource_type` (compared after trim + lowercase) is **409** `already exists: resource type conflict: path "<path>" is recorded as resource type(s) ["<t>"]; refusing to register it as "<requested>" …`, with or without `extract`, even for a same-content replay of a recorded version and even after every version was archived. The error never echoes content and nothing is written. A new version under the same type is still 200. In ingest, such a file is **skipped** with reason `type conflict: <path> is recorded as resource type <t> and cannot be registered as <requested> (file <origin>) …` and the run continues; the skip is counted as `catalog_ingest_skipped_total{reason="type_conflict"}`. A skipped file (type or version conflict) declares no type and is not reported in `new_types`: ingest declares a type only after a successful registration. A path registered under two types before PR 10 still reads as before but accepts no new registration.
* A relation whose `from_path` or `to_path` begins with the reverse-edge sentinel `\u{1}to/` is refused with **400** `invalid identifier:` on both `POST` and `DELETE /api/catalog/relations`.
* For noetl's known types (six discovered + ten v2), `POST /api/catalog/types` uses the seeded `executable` / `catalogued` flags rather than the request body, so the catalog cannot contradict the platform about whether a `credential` is executable. `known_noetl_type` is reported, never enforced.
* **Since roadmap PR 5** the ten v2 types (`tool`, `dataset`, `model`, `schema`, `lock`, `artifact`, `bundle`, `wasm_module`, `publisher_key`, `trust_policy`) get the curated flags `executable: false`, `catalogued: true`:
  * `POST /api/catalog/types` ignores a caller's `executable` / `catalogued` for them.
  * Ingest declares them with those flags (no longer the default `executable: true`) and no longer reports them in `new_types`. The type fold is latest-op-wins, so re-ingesting into a store that already declared one of them `executable: true` flips it to `false`.
* `POST /api/catalog/ingest` takes `{ "source": "dir:<path>" | "git:<repo>@<ref>", "subpath": "..." }`. The git form reads the **ref**, not the working tree. The response includes `scanned`, `registered`, `skipped`, and `accounts_for_every_file`.
* **The reserved `sys.` namespace (roadmap PR 13, design §2.1).** `POST /api/catalog/attributes` and `DELETE /api/catalog/attributes/{*path}?name=…` refuse any attribute name starting with `sys.` with **400** (`invalid identifier: attribute "sys.…" is in the reserved `sys.` namespace …`), whatever `CATALOG_V2_WRITES` says, and store nothing. Those names are written only by typed store operations: tags (`sys.tag.<tag>`) by the tag operations (PR 13) and the URI index (`sys.at_uri.<hash>`) by `register_pointer` (PR 15). This tightens v1 behaviour (previously any name was accepted). The reads are unchanged: `GET /api/catalog/attributes/{*path}` and `GET /api/catalog/by-attribute?name=sys.tag.<tag>` still show tag rows.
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
