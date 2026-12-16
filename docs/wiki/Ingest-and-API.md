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

If the token env is unset or blank, every **write** (and `POST /api/catalog/tick`, `POST /api/catalog/ingest`) returns **503** — a privileged surface gets no permissive default. A missing, malformed, or mismatched `Authorization: Bearer …` header is **403**. v1 reads are open. Every `/api/catalog/v2` read requires the token, with the same 503/403 (PR 19, see below). The token is named identically to `noetl/server`'s internal guard so a deployment can set one value.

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

## v2 read API (roadmap PR 19)

Additive routes under `/api/catalog/v2`. They are **reads only**: no v2 route writes, appends or ticks, and the v1 routes above are unchanged byte for byte. They work with `CATALOG_V2_WRITES` off or on.

⚠ **Every v2 route requires the internal token**, unlike the v1 reads. It returns 503 when `NOETL_INTERNAL_API_TOKEN` is unset and 403 when the bearer is missing or wrong. A middleware layer on the v2 routes checks the token before any path, query or body extraction, so an unauthenticated request is refused without its body being read. An unknown path (v1 or v2) is still a plain empty 404. On a v2 path, a method the route does not serve is 403/503 without a valid token and an empty 405 with one. An unauthenticated answer never carries an `Allow` header and is the same for every method (served or not, `HEAD` and `OPTIONS` included), so it reveals nothing about routing; with a valid token the 405 is axum's own, `Allow` included. (axum adds `Allow` after every layer of the router a path is on has run, so the app is served as the fallback of an outer router with no routes, and that outer router's layer removes `Allow` from the v2 auth refusals only, after the app has answered. Every other response, v1's 405 with `Allow` included, is passed through unchanged.) `HEAD` on a `GET` route is checked like `GET`. This holds until scoped tokens arrive (PR 21). After the token check, a percent-escape in a v2 request path that decodes to an ASCII character (`%73`, `%2F`, `%40`, `%25`, …), is malformed, or is not valid UTF-8 is 400 `percent_encoded_path`. Send the ASCII characters of the canonical path or digest unescaped. Escapes of non-ASCII UTF-8 (`ns/caf%C3%A9` for `ns/café`) are accepted. Query strings are unaffected.

```
POST /api/catalog/v2/resolve          {"ref": "ns/app@^1.2"} → {pin:{resource_type,path,revision,digest}, lifecycle, reason}
POST /api/catalog/v2/resolve/batch    {"refs": [...]} (1..=100) → {count, complete:true, items}  all-or-nothing
GET  /api/catalog/v2/versions/{*path} every revision's metadata + tags (never content)
GET  /api/catalog/v2/blob/{digest}    raw bytes: playbook, lock, bundle only; ETag + private immutable cache
GET  /api/catalog/v2/deps/{*path}?rev=N[&depth=≤32][&mode=declared|locked&lock_digest=D]
GET  /api/catalog/v2/locks/{digest}   the lock document, canonical JSON (404 if it holds credential-shaped text)
GET  /api/catalog/v2/pointers?uri=U   pointer metadata at a locator (the URI is never echoed)
GET  /api/catalog/v2/lineage/{*path}?direction=up|down[&rev=N]   one hop
GET  /api/catalog/v2/search?type=&attr=&tag=&q=   AND of ≥1 of type/attr/tag (q only narrows), ≤500 results
```

* **Errors** are typed JSON, `{"error":{"code":"…","message":"…"}}`. A batch error adds `index`. Statuses are 400/403/404/409/413/500/503. Messages are fixed text: a reference, URI, path or store message is never echoed. Request bodies are capped at 1 MiB (413). Unknown body fields and unknown query parameters are 400, and so is `as_of`, which is not supported.
* **resolve** follows the PR 8 rules. `latest` and ranges never select draft or yanked revisions, and archived revisions are never selected. An exact revision, semver, tag or digest can select a yanked revision, and `lifecycle` says so. A bare digest that matches several paths is 409 `ambiguous_digest`. A failed `#digest` expectation is 409 `digest_mismatch`. A path with no selectable revision is 404 `no_match`.
* **blob** never serves credential, pointer, publisher-key, trust-policy or unknown-type content. Such a digest, or one shared with such a type, gets the same 404 as an unknown digest. Two servable types under one digest is 409 `ambiguous_digest`. One canonical digest with different raw bytes (formatting or comments differ) is 409 `raw_bodies_differ`. Content over 4 MiB is 413. The recorded digest is never trusted: every candidate body's canonical digest and raw sha256 are recomputed, and any mismatch is 409 `integrity_mismatch` with no body.
* **deps** requires `rev`. A `depth` over 32 is 400 (never clamped). The answer is the store's `DependencyClosure`, including `truncated` and `complete`. Stored free text in it (an unresolved leaf's `target`, `location`, `detail`, or a tag constraint) that looks credential-bearing (userinfo, signed URL, `token=`, PEM, JWT, including percent-encoded forms) is replaced with `<redacted>`. The leaf itself is kept, so the counts stay exact.
* **locks** and the **blob** of a lock serve digest-addressed bytes, which are never altered. A lock records `unresolvable[].constraint` and `.location` as written, so if any string in the lock looks credential-bearing (the same test as the `deps` redaction), both routes answer the same 404 as an unknown digest instead of serving it. A clean lock is served byte for byte.
* **lifecycle** in `resolve`, `resolve/batch`, `versions` and `pointers`: a yanked revision's `reason` is free text, so a reason that looks credential-bearing (the same test as the `deps` redaction) is shown as `<redacted>`. The `yanked` state is kept, and the stored reason is not changed.
* **lineage** is one hop. A `depth` other than 1 is 400. On a pointer, `up` = produced by and `down` = consumed by. On a playbook revision (`rev` required), `up` = inputs and `down` = outputs. A path of any other type gets the same 404 as a missing path.
* **Digest lookups** (`blob`, a bare-digest `resolve`) see every live revision. The candidates are the digest index plus a read-time scan of the whole forward log, so a legacy or raw-registered revision with no index row is found. Its digest is the recorded one, or is computed from the body; a revision with neither is skipped. All blob checks run on that full set: an unindexed credential sharing the digest still makes it 404, and unindexed raw bytes that differ are still 409. Cost: each such request scans the whole forward log (O(live revisions)); a `resolve/batch` scans it once for all its bare digests. Nothing is cached or written, and the routes need the v2 read token.
* **search** needs at least one of `type`, `attr` or `tag`. `q` (a path prefix) only narrows them: `q` alone is 400 `prefix_needs_filter`, because the store cannot list every path (a path can be published under a type declared nowhere), so a prefix-only answer could not be complete. The `type` and `attr` sets do not trust their secondary index alone (a crash can leave a path without its index row): each is the index plus a scan of the whole forward log (c1 for `type`, c3 for `attr`), and the forward rows decide, so `complete` is exact. `type` matches the type of a path's latest live revision, with archive state folded exactly as `versions` shows it (a registration's own `archived_at` counts, and a later registration resets an earlier archive). `tag` was already complete. Cost: a `type` or `attr` search scans that log on every request. Each item's `resource_type` is the lowercase type of the path's highest unarchived revision (`null` if it has none). search has no pagination. Past 500 matches it returns the first 500 by path with `complete:false, truncated_at:500`. `attr=uses_credential*`, any name containing `credential` or `secret`, and `sys.*` are 400.
* Not built yet: `rdeps`, `audit`, `as_of`, multi-hop lineage, pagination and the v2 writes (PR 20). The full list of deviations from the design table is in design/unified-catalog.md §4.3 "PR 19 as built".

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
