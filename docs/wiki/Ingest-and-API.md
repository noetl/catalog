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
| `CATALOG_TOKEN_READ_SENSITIVE` | unset (PR 21; no fallback) |
| `CATALOG_TOKEN_PUBLISH` | unset (PR 21; no fallback) |
| `CATALOG_TOKEN_ADMIN` | unset (PR 20a; no fallback) |
| `CATALOG_TOKEN_NAMESPACES` | unset: no scoped token touches any namespace (PR 21) |
| `CATALOG_V2_READS_OPEN` | unset (off); strictly `on`/`off` (PR 21) |
| `CATALOG_INGEST_ROOTS` | unset: every API ingest is 503 (PR 21) |

An invalid `CATALOG_V2_READS_OPEN`, `CATALOG_TOKEN_NAMESPACES` or `CATALOG_INGEST_ROOTS` stops the server at startup with a message naming the variable (and, for roots, the entry number), never the value.

`CATALOG_V2_WRITES` is read once, when the store opens. Only the exact value `on` (surrounding whitespace ignored) enables v2 writes. Any other value, including `ON`, `true` and `1`, leaves them off. While it is off, the store refuses to write any v2 record but still reads every one:
- the c2 relation records (`depends_on`, `produces`, `consumes`, `Provenance::Resolved`), since PR 6;
- since PR 11 (release N, the reader release), a registration whose entity carries `meta`, a c1 lifecycle op (`CatalogStore::transition_lifecycle`; no HTTP route yet), and an op-envelope `actor` on a c1, c2 or c3 record;
- since PR 13, `CatalogStore::move_tag` / `remove_tag` (compare-and-swap tags as `sys.tag.<tag>` c3 rows; no HTTP route yet). Their reads (`tags_of`, `paths_with_tag`, `tag_history`) work with the gate off.
- since PR 12, `CatalogStore::publish` / `import` and the `\u{1}digest` / `\u{1}semver` index rows (no HTTP route yet). `POST /api/catalog/tick` still runs the repair pass with the gate off, but writes nothing; its JSON response fields are unchanged (`repaired` / `repair_pending` are on the Rust `Ticked` only). One behaviour change: a repair error (failed c1 read or append) now makes `/tick` answer with that error, although seal/merge/reclaim already ran; the next tick retries the repair.
- since PR 15, `CatalogStore::register_pointer` (a `dataset`/`artifact`/`model` pointer entity plus `sys.at_uri.<hash>` c3 rows) and `record_observed_lineage` (`produces`/`consumes` edges with `Provenance::Observed`); no HTTP route yet. Their reads (`pointers_at_uri`, `produced_by`, `consumed_by`, `outputs_of`, `inputs_of`) work with the gate off. A v2 `publish`/`import` of a pointer type is refused (pointer revisions are written only through `register_pointer`).

The refusal is `invalid identifier: v2 write refused: …` (400), and nothing is appended. The v1 routes never produce these records, and their responses are unchanged: `meta` is omitted when absent, and a lifecycle op does not change `versions`/`latest`. Turning it on is a one-way storage step: v1.0.x binaries can't read those records (design/unified-catalog.md §3.5). No release turns it on by default yet: PR 13 keeps the default off, and the flip is a separate one-line activation PR taken only after release N (v1.7.0) runs in every environment sharing the store root.

If the token env is unset or blank, every **write** (and `POST /api/catalog/tick`, `POST /api/catalog/ingest`) returns **503** — a privileged surface gets no permissive default. A missing, malformed, or mismatched `Authorization: Bearer …` header is **403**. v1 reads are open, except a sensitive `by-attribute` lookup (PR 21, below). Every `/api/catalog/v2` read and write requires a token (PR 19 / PR 20a / PR 21, see below). The token is named identically to `noetl/server`'s internal guard so a deployment can set one value. The full per-route rules are in [Scoped tokens (roadmap PR 21)](#scoped-tokens-roadmap-pr-21).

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
GET    /api/catalog/by-attribute?name=N[&ns=NS]   reverse attribute lookup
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
* `POST /api/catalog/ingest` takes `{ "source": "dir:<path>" | "git:<repo>@<ref>", "subpath": "..." }`. The git form reads the **ref**, not the working tree. The response includes `scanned`, `registered`, `skipped`, and `accounts_for_every_file`. **Since PR 21 it reads only under `CATALOG_INGEST_ROOTS`** (unset: 503) and never follows a symlink; see [Ingest roots](#ingest-roots-pr-21).
* **The reserved `sys.` namespace (roadmap PR 13, design §2.1).** `POST /api/catalog/attributes` and `DELETE /api/catalog/attributes/{*path}?name=…` refuse any attribute name starting with `sys.` with **400** (`invalid identifier: attribute "sys.…" is in the reserved `sys.` namespace …`), whatever `CATALOG_V2_WRITES` says, and store nothing. Those names are written only by typed store operations: tags (`sys.tag.<tag>`) by the tag operations (PR 13) and the URI index (`sys.at_uri.<hash>`) by `register_pointer` (PR 15). This tightens v1 behaviour (previously any name was accepted). The reads are unchanged: `GET /api/catalog/attributes/{*path}` and `GET /api/catalog/by-attribute?name=sys.tag.<tag>` still show tag rows.
* `GET /api/catalog/constraints` is unauthenticated. Constraints are enforced on explicit `POST /api/catalog/attributes` writes, not on values extracted during registration (recording a rejected value is how anyone finds it).
* `GET /api/catalog/by-attribute` is unauthenticated, like the other reads, **except for a sensitive name (PR 21)**: `uses_credential` / `uses_credential.*`, `sys.*`, or any `.`-component containing `credential` or `secret` or naming a credential key (`password`, `token`, `api_key`, …), compared trimmed and lowercased. Such a lookup needs `CATALOG_TOKEN_READ_SENSITIVE`: 503 while it is unset, 403 for any other header (the internal token included). The *question* ("which objects use this credential") is the sensitive part, even though each answer is a path. Unless the read-sensitive scope's namespace grant is `["*"]`, the lookup must also pass `ns=<granted namespace>` (PR 21b); an `ns=` on any lookup keeps only the paths in that namespace.

## v2 read API (roadmap PR 19)

Additive routes under `/api/catalog/v2`. They are **reads only**: no v2 route writes, appends or ticks, and the v1 routes above are unchanged byte for byte. They work with `CATALOG_V2_WRITES` off or on.

⚠ **Every v2 route requires the internal token**, unlike the v1 reads. It returns 503 when `NOETL_INTERNAL_API_TOKEN` is unset and 403 when the bearer is missing or wrong. A middleware layer on the v2 routes checks the token before any path, query or body extraction, so an unauthenticated request is refused without its body being read. An unknown path (v1 or v2) is still a plain empty 404. On a v2 path, a method the route does not serve is 403/503 without a valid token and an empty 405 with one. An unauthenticated answer never carries an `Allow` header and is the same for every method (served or not, `HEAD` and `OPTIONS` included), so it reveals nothing about routing; with a valid token the 405 is axum's own, `Allow` included. (axum adds `Allow` after every layer of the router a path is on has run, so the app is served as the fallback of an outer router with no routes, and that outer router's layer removes `Allow` from the v2 auth refusals only, after the app has answered. Every other response, v1's 405 with `Allow` included, is passed through unchanged.) `HEAD` on a `GET` route is checked like `GET`. PR 21 keeps the internal token as the default and adds the opt-in `CATALOG_V2_READS_OPEN=on` (see [Scoped tokens](#scoped-tokens-roadmap-pr-21)). After the token check, a percent-escape in a v2 request path that decodes to an ASCII character (`%73`, `%2F`, `%40`, `%25`, …), is malformed, or is not valid UTF-8 is 400 `percent_encoded_path`. Send the ASCII characters of the canonical path or digest unescaped. Escapes of non-ASCII UTF-8 (`ns/caf%C3%A9` for `ns/café`) are accepted. Query strings are unaffected.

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
* **search** needs at least one of `type`, `attr` or `tag`. `q` (a path prefix) only narrows them: `q` alone is 400 `prefix_needs_filter`, because the store cannot list every path (a path can be published under a type declared nowhere), so a prefix-only answer could not be complete. The `type` and `attr` sets do not trust their secondary index alone (a crash can leave a path without its index row): each is the index plus a scan of the whole forward log (c1 for `type`, c3 for `attr`), and the forward rows decide, so `complete` is exact. `type` matches the type of a path's latest live revision, with archive state folded exactly as `versions` shows it (a registration's own `archived_at` counts, and a later registration resets an earlier archive). `tag` was already complete. Cost: a `type` or `attr` search scans that log on every request. Each item's `resource_type` is the lowercase type of the path's highest unarchived revision (`null` if it has none). search has no pagination. Past 500 matches it returns the first 500 by path with `complete:false, truncated_at:500`. A sensitive `attr=` (the same names as the v1 `by-attribute` rule) was 400 under PR 19; **since PR 21 it needs the read-sensitive token** (see below).
* Not built yet: `as_of`, multi-hop lineage and pagination (`rdeps` and `audit` are PR 21b, below). The v2 writes are below (PR 20a). The full list of deviations from the design table is in design/unified-catalog.md §4.3 "PR 19 as built".

## v2 write API (roadmap PR 20a)

Every v2 write except bundles. Bundles, publisher keys and trust policies (`publish/bundle`, `/keys`, `/trust`, the `CATALOG_TRUST_CONFIG` seed) are **PR 20b** and are not routed yet (empty 404). Every write appends through the existing store operations: there is no new persisted format.

```
POST   /api/catalog/v2/publish            {resource_type, path, content_b64, semver?, lifecycle?, expect_digest?, media_type?}
                                          → 201 {path, revision, digest, deduplicated:false} | 200 deduplicated:true
POST   /api/catalog/v2/import             {resource_type, path, revision, content_b64, semver?, source:"server:<id>"}   internal token only; playbook/tool only
PUT    /api/catalog/v2/tags/{*path}       {tag, revision, expected}   expected required: null = create-only → {previous, current, changed}
DELETE /api/catalog/v2/tags/{*path}?tag=T&expected=none|N
POST   /api/catalog/v2/lifecycle          {path, revision, to: published|deprecated|yanked, reason?}   yanked: ADMIN token
POST   /api/catalog/v2/pointers           {resource_type: dataset|artifact|model, path, pointer} → {path, revision, digest, deduplicated, uri_hash}
POST   /api/catalog/v2/lineage/observed   {items: [{execution_id, playbook:{path,revision}, pointer:{path,revision}, kind}]} (1..=100)
```

**Auth as of PR 20a** (superseded by the PR 21 table below for publish, tags, pointers and lifecycle): every v2 write needed `NOETL_INTERNAL_API_TOKEN`, except a yank, which needs `CATALOG_TOKEN_ADMIN` only.

`CATALOG_TOKEN_ADMIN` is **unset by default** and never falls back to the internal token. While it is not usable — unset, blank, equal to the internal token, or equal to another scoped token — a yank answers **503 `admin_unconfigured`**. The admin token is refused (403) everywhere else, including every other lifecycle transition and `/import`.

**Deliberate: an unconfigured deployment refuses everything.** While `NOETL_INTERNAL_API_TOKEN` is unset, **every** v2 route (read or write) answers **503 `unconfigured`** whatever the bearer, **including an admin yank sent with a correctly configured `CATALOG_TOKEN_ADMIN`**. The admin token is an extra requirement on top of a configured deployment, never a way around an unconfigured one. This is settled behaviour (owner decision), pinned by `an_unset_internal_token_refuses_every_write_with_503`.

* **Gate.** With `CATALOG_V2_WRITES` off, every write is **503 `v2_writes_disabled`**, answered after auth and before the body is read. Nothing is written.
* **Order of checks:** auth (before any body, query or path parsing; no `Allow` on a refusal), the gate, `percent_encoded_path`, `Idempotency-Key`, the body (1 MiB, unknown fields 400), the route's validation, `X-NoETL-Actor`, the secret scan, then the store.
* **Refusals:** a path in the reserved `system` namespace is 400 `system_namespace` on every route. `lock`, `dataset`, `artifact`, `model`, `credential`, `publisher_key`, `trust_policy` and `bundle` are 400 `type_not_publishable` on publish/import (pointers go through `/pointers`; the rest have their own writers). An initial `draft` is 400. A caller-supplied `revision` on publish is 400. Import refuses **any presence** of `archived_at` (an explicit `null` included) and any `lifecycle` but the string `published` (`null` included). Import's `source` must be `server:<positive id>`; the store checks the whole value too.
* **Import is playbook/tool only (PR 20a limitation).** The import body has no `media_type`, and only `playbook` and `tool` have a default media type, so importing any other resource type is 400 `missing_media_type`. An optional `media_type` on import is a PR 20b candidate.
* **Secret scan:** publish/import content, the publish `media_type`, the publish/import `semver`, a lifecycle `reason`, the `X-NoETL-Actor` header and a string `execution_id` are refused with 400 `inline_secret` if they hold a PEM block, a signed URL, userinfo in a URL, a JWT, a known token prefix (`ghp_`, `github_pat_`, `glpat-`, `xoxb-`, `AKIA`/`ASIA`, `sk_live_`, …), a credential-named key (`password`, `token`, `api_key`, `client_secret`, …) holding a literal (or a list/map with a literal anywhere beneath it), or a bare base64 run of 256+ characters (a whole scalar or any whitespace-separated piece of one). Content is scanned twice: every key and scalar of the parsed YAML/JSON document, **and always the raw text** (whole, per line, per token), because the raw text is what is stored and YAML comments are dropped by the parser. The raw pass also refuses a line that assigns a literal to a credential-named key, commented out or not (`# password: hunter2`, `db_password = abc`); `# password: {{ keychain.x }}` is fine. A token prefix after a `-` counts too (`1.0.0-AKIA…`). This fails closed: the raw pass can refuse content whose parsed values are each harmless. Templates (`{{ … }}`, `${ … }`) and secret references (`vault://…`) are fine. The match is never echoed or logged. The actor header's shape (length, control characters, `system:`) is checked before the scan, so an over-long actor is 400 `invalid_actor`.
* **Conflicts are 409:** `digest_mismatch` (`expect_digest`), `revision_collision`, `import_gap` (with a numeric `expected_revision`), `import_hole`, `tag_conflict` (CAS), `invalid_target` (a tag onto an archived/yanked revision), `illegal_transition`, `type_conflict`.
* **Lineage batches** are validated all-or-nothing: if any item is refused, nothing is appended and the error carries that item's `index`. A replay reports `changed: false`.
* **`Idempotency-Key`** (optional header, 1–128 of `[A-Za-z0-9._:-]`). An entry is keyed by the auth class, the method, the matched route, the **decoded** path parameters, the **decoded** query parameters sorted by name, and the key, so a reordered or percent-encoded spelling of one request is the same entry. The entry is **reserved before the request runs**: another request with the same entry key while the first is still running is **409 `idempotency_key_in_flight`** and is not run. When the first answers 2xx, the same request (same body and actor too) replays that answer exactly; a different body or actor under the same key is 422 `idempotency_key_reused`. An error answer, a client abort or a crash in the handler frees the key (errors are never stored). The map is in memory: up to 4096 keys, 24 h, **lost on restart**. When it is full, the oldest completed key is dropped; a key whose request is still running never is, so if all 4096 are running a new keyed request is **503 `idempotency_cache_full`** (not run; retry later or without a key). Failed requests leave nothing behind, so the map and its bookkeeping stay within the 4096 bound. Retrying without a key is still safe: publish dedups, import replays, tag moves are compare-and-swap.
* **Body read errors:** 413 `body_too_large` only for a body over 1 MiB; any other failure to read the body is 400.
* **`GET /api/catalog/v2/lineage/observed` is 405 now** (sign-off note: a PR 19 read change). The POST write route owns that path, so a GET there is the empty 405 with `Allow: POST` (403 without a token). Under PR 19 it was read as the lineage of a path named `observed`. That is a single segment, so it was never a canonical `<namespace>/<name>` catalog path. Every other lineage read is unchanged.
* `X-NoETL-Actor` (optional) is recorded as the audit actor; default `token:<scope>` (`token:internal`, `token:publish`, `token:admin`). It may not start with `system:`.

## Scoped tokens (roadmap PR 21)

**Auth status today.** One table (`catalog-api/src/policy.rs`, `POLICY`) lists every route with the scopes it accepts, checked before any body, query or path is read. A route missing from the table is refused. There is **no implication between scopes**: the internal token keeps exactly what it had and gains nothing.

| Surface | Accepted |
|---|---|
| `health`, `metrics`, `constraints`, every other v1 `GET` | no token |
| v1 `by-attribute` with a sensitive name | `CATALOG_TOKEN_READ_SENSITIVE` only; unless its `CATALOG_TOKEN_NAMESPACES` entry is `["*"]`, with `ns=<granted namespace>` (PR 21b) |
| v1 writes, `tick`, `ingest` | `NOETL_INTERNAL_API_TOKEN` (503 unset, 403 missing/wrong; unchanged) |
| the 9 v2 reads | `NOETL_INTERNAL_API_TOKEN`; no token when `CATALOG_V2_READS_OPEN=on` |
| v2 `search` with a sensitive `attr=` | `CATALOG_TOKEN_READ_SENSITIVE` only (never opened by `CATALOG_V2_READS_OPEN`) |
| v2 `publish`, `PUT`/`DELETE tags`, `POST pointers`, `lifecycle` (not a yank) | internal **or** `CATALOG_TOKEN_PUBLISH` |
| v2 `lifecycle` with `to: yanked` | `CATALOG_TOKEN_ADMIN` only |
| v2 `import`, `lineage/observed` | internal only |
| v2 `rdeps`, `audit` (PR 21b) | `CATALOG_TOKEN_READ_SENSITIVE` only (not the internal token, never opened by `CATALOG_V2_READS_OPEN`) |

* **The scoped tokens default unset and never fall back** to the internal token. A scoped token that is blank, equal to the internal token, or equal to another scoped token is treated as unset (a warning names the variable, never the value).
* **Statuses.** Internal token unset: every v2 route is 503 `unconfigured` (settled). A v2 route whose accepted tokens are all unset: 503 `scope_unconfigured`. Otherwise a refusal is the uniform 403 `forbidden`. No refusal carries `Allow`. v1 answers keep their plain-text bytes.
* **Namespaces (`CATALOG_TOKEN_NAMESPACES`).** JSON, e.g. `{"publish": ["muno", "travel"], "admin": ["*"], "read-sensitive": ["muno"]}`. Keys are only `read-sensitive`, `publish`, `admin`; values are arrays of canonical namespaces or exactly `["*"]`; `system` (any case), duplicates, unknown keys and non-canonical namespaces fail startup. **A scoped token with no entry touches no namespace.** The internal token is unrestricted. The check uses the namespace of the parsed canonical path, never a string prefix, so `MUNO/x`, `muno/../x`, `muno /x` and look-alike spellings never pass as `muno`. Outside its namespaces a scoped write is **403 `namespace_forbidden`** with nothing written. A sensitive `search` by the read-sensitive token must give `q=<granted namespace>[/…]` unless it holds `"*"`; that `q` is checked exactly as sent (decoded, never trimmed or normalised) and the search filters on that same string, so a non-canonical spelling (`muno/x/`, ` muno`, `muno `, `muno//x`, `./muno`, `MUNO`) is **403 `namespace_forbidden`** before any store access.
* **v1 writes are refused before their body is read:** the internal-token check runs in the v1 router layer, with the same v1 plain-text answer as before, so an unauthenticated write with a malformed or oversized body gets the 403/503, not a body error. A method a path does not serve is the empty 405 with `Allow` (v2: only with the internal token), answered without reaching any handler.
* **Not yet (deferred):** cross-namespace dependency/lock checks, per-tenant store roots, the v1 `system`-namespace refusal; the v1 `relations-to` and `attributes` reads are still open. (PR 21b added the v1 `ns=` check below.)
* Non-UTF-8 values of `CATALOG_V2_READS_OPEN`, `CATALOG_TOKEN_NAMESPACES` or a scoped token fail startup (they are never read as unset).

### Sensitive reads: `rdeps`, `audit`, v1 `ns=` (PR 21b)

```
GET /api/catalog/v2/rdeps/{*path}[?rev=N][&depth=1..32][&role=R]   reverse dependencies / impact
GET /api/catalog/v2/audit/{*path}                                  the path's recorded history as events
GET /api/catalog/by-attribute?name=N&ns=NS                         v1; ns narrows (required for a sensitive name without "*")
```

* **Auth.** `rdeps` (the whole route, any role) and `audit` take `CATALOG_TOKEN_READ_SENSITIVE` only. Internal token unset: 503 `unconfigured`; read-sensitive token unset: 503 `scope_unconfigured`; otherwise 403. A method these paths do not serve is 403 (the empty 405 with `Allow` only for the internal token), so while the read-sensitive token is unset an unauthenticated `GET` is 503 but a `POST` is 403.
* **Namespaces.** The target's namespace must be granted to the read-sensitive scope before the store is read (403 `namespace_forbidden`). `rdeps` also refuses the whole answer with the same 403 if any returned node is outside the grant (this reveals that such a dependent exists); a `"*"` grant skips that check.
* **rdeps.** `rev` ≥ 1, optional. `depth` defaults to 32; 0, a non-number or more than 32 is 400 (never clamped). `role` is one lowercase role (`child_playbook`, `wasm_plugin`, `mcp_server`, `agent_tool`, `bundle`, `dataset`, `credential`, `tool_kind`); blank, repeated or unknown is 400 `invalid_role`. The role filters only the edges into the target; the walk then follows every upstream edge. Any other parameter is 400. An unknown target is 404. Tag constraints that look credential-bearing are `<redacted>`.
* **audit.** No parameters (any is 400). A path with no recorded op is 404. Answer `{path, count, complete, truncated_at, items}`, at most 500 items (no pagination). Items are `{event, stream, op_seq, revision, digest, resource_type, actor, at, details}`, ordered c1 (entities), c2 (relations), c3 (attributes), then `op_seq`; there is no single timeline across the three. `at` is set only where the store records a time (archive, lifecycle, extracted edges), else `null`. Attribute values, content, locators and URIs are never shown; credential-shaped actors, reasons, targets and names are `<redacted>`. Resolved lock edges, observed lineage and `sys.at_uri` rows are left out. Event names: design/unified-catalog.md §3.2.
* **v1 `ns=`.** Compared exactly with the canonical namespace (no trimming or case folding). Without `ns`, a non-sensitive lookup is unchanged. **v1 change:** `ns` twice is now 400 on every `by-attribute` lookup, a non-sensitive one included (it used to be ignored).

("PR 21b" is the catalog-side follow-up to PR 21; it is not roadmap row 22, the server shadow dual-write.)

### Ingest roots (PR 21)

`CATALOG_INGEST_ROOTS` is a `:`-separated list of absolute, existing, **not world-writable** directories (unix only). Unset, `POST /api/catalog/ingest` is **503** `ingest not configured: CATALOG_INGEST_ROOTS is unset`. Order of checks: the internal token, the source syntax (400), then the roots: a source or subpath outside every root (compared component by component, so `/r/in` does not admit `/r/ingest`), with `..`, `.` or an absolute or Windows-style subpath, that does not exist, or that passes through a symlink below any configured root, is **403** `ingest source is outside the allowed ingest roots` (the path is never echoed). The walk never follows a symlink: each one is listed in `skipped` with reason `symlink: not followed` (the accounting still balances; the metric does not count it). Only regular `*.yaml`/`*.yml` files are opened, each once and checked against its `lstat`; a tree that changes under the walk — or a listed file that vanishes or cannot be read — is **409** and nothing is ingested (so is a directory that vanishes during the walk; non-UTF-8 content, or a file or git blob larger than 4 MiB: 400). A file with more than one hard link is never read: it is listed in `skipped` with reason `hard link refused`. `git:` sources must be a repository under a root with a real `.git` directory whose metadata stays inside it (everything below `.git` — refs, objects, packs, `packed-refs`, `HEAD`, `config`, `info`, `worktrees` — is checked in a bounded walk and each must be a directory or a regular file with one link — no symlink, hard link, FIFO, socket or device; no alternates, `commondir` or `gitdir`; no config mentioning `include`, `partialclone` or `promisor`; a `.git` deeper than 32 levels or with more than 100,000 entries is refused too; else **403**). ⚠ A repository cloned with hard links — `git clone --local`, git's default for a local path — is therefore refused: clone it with `--no-hardlinks`. The ref may not start with `-` or contain `:`, `..` or whitespace (400); git runs with `GIT_CEILING_DIRECTORIES`, no system or global config, no lazy fetch, `protocol.allow=never`, no hooks, no fsmonitor, no pager. A listed blob that cannot be read fails the request, and a blob (or a tree entry name) that is not UTF-8 is 400 (as for a `dir:` file); nothing is ingested in either case. **Changes from before PR 21:** a missing `dir:` source was 200 with `scanned=0` and a missing `git:` repository 400 (both 403 now); a trailing-slash subpath (`objs/`) is now 403; a `git:` subpath matches whole components (it was a string prefix). ⚠ A process running as the same user that rewrites the tree during a walk can still race these checks (including creating a hard link after the check); roots should be directories only trusted writers can change. The `catalog ingest` CLI is unchanged.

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
