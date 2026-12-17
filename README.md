# noetl/catalog

A generalized, event-sourced catalog of **NoETL's internal resources** —
playbooks first — persisted through [EHDB](https://github.com/noetl/ehdb).

> **Status: design phase.** The design specification is at
> [`design/catalog-model.md`](design/catalog-model.md). The crates here are
> scaffolding plus a real CI gate; the model is landed incrementally behind
> flags, with the spec as the reference.
>
> See also: unified catalog design, roadmap and accepted ADRs: [`design/unified-catalog.md`](design/unified-catalog.md).

## What this is

A **generic catalog for noetl's own INTERNAL object types**, stored in EHDB and reachable
**only through its API**.

⚠⚠ **This is the internal catalog.** "Catalog" also names a *different* thing in NoETL — the
**business catalog**, holding domain data, part of playbooks, backed by external databases
and APIs. That one is not EHDB-bound and is not this repo. See "Two catalogs" below.

* **Generic** — nothing in the store knows what a "playbook" is. An object is
  `(resource_type, path, version)`; attributes and relations reference that identity.
  Adding an object type writes **rows, never schema**, and needs **no code change**.
* **noetl's own objects** — the scope is noetl's known types (six discovered + ten v2): the six noetl itself declares,
  discovered from `noetl.resource` rather than invented (`playbook`, `credential`, `mcp`,
  `agent`, `memory`, `subscription`; see `design/catalog-model.md` §2.10), plus the ten v2
  types of `design/unified-catalog.md` §7.
* **API-only** — `/api/catalog/*` is the entire interface.

## Two catalogs — and `noetl/catalog` is the internal one

⚠⚠ **These are different concerns with different storage, and conflating them is the one
architectural mistake this page exists to prevent.**

| | **Internal catalog** — *this repo* | **Business catalog** — *not this repo* |
| :-- | :-- | :-- |
| **What it holds** | noetl's own objects: `playbook`, `credential`, `mcp`, `agent`, `memory`, `subscription` | domain data: hotels, flights, trips, items, categories, orders, their translations |
| **Storage** | **EHDB only.** No external datastore, ever | **anything** — external Postgres, a third-party API, an object store |
| **Interface** | `/api/catalog/*` over the EHDB-backed store | a **playbook step**, under that playbook's policy block |
| **Who owns it** | the platform | the domain / the application |
| **Schema** | one polymorphic identity; a new object type is **rows, not schema** | whatever the domain needs — a real relational schema is normal here |

### The line, stated once

> **The internal catalog holds the playbook that reads the business data. It never holds the
> business data.**

Concretely, from `noetl/travel`:

* `adiona/playbooks/catalog_list.yaml` is a **playbook** — an internal object. The internal
  catalog registers it, and records `uses_tool.postgres` and
  `uses_credential.adiona_actor` about it.
* What that playbook *reads* — `adiona.items`, `adiona.item_content`,
  `adiona.item_category` in **external Postgres**, via `kind: postgres` with
  `auth: adiona_actor` — is the **business catalog**. None of it enters EHDB.

**Business-catalog data must not be pushed into this repo's store.** Not as a resource type,
not as attributes, not as relations. The internal catalog's generality is over **noetl
object types**, never over arbitrary business schemas.

### The existing business-catalog mechanism, as it already works

Nothing needs designing here — it exists, and it is playbooks:

| domain surface | how a playbook reaches it |
| :-- | :-- |
| the adiona relational catalog | **53** `adiona/playbooks/*.yaml`, `kind: postgres`, `auth: adiona_actor`, against the external `adiona.*` schema |
| flights | `mcp/duffel` (3 playbooks) |
| hotels | `mcp/hotelbeds` (2 playbooks) |
| places | `mcp/google-places` (3 playbooks) |
| documents | `mcp/firestore` (3 playbooks) |

This is the shape `execution-model.md` already mandates: *any data touch happens inside a
playbook step under that playbook's policy block*, with the credential referenced by
keychain alias. The business catalog **is** that pattern; it is not a component to build.

### Why adiona was only ever "inspiration" here

Because adiona **is** a business catalog. Its relational/EAV model belongs to the business
side, and it already lives there — in external Postgres, read per step. What the internal
catalog took from it is *structural*: one polymorphic identity instead of a table per entity
type, the EAV collapse, a self-referencing taxonomy, a typed value union. Its **tables** were
never the target, which is why there is no DDL parser and why the acceptance proof is
set-equality over noetl's own objects.

⚠ **Localization is the clearest case.** It was added here citing adiona's 24
`_translate` / `_content` tables — and those are business-catalog tables.
`adiona.item_content` carries `lang_code` in external Postgres, read by a playbook step.
The `lang` dimension in this store therefore has **no demonstrated internal consumer**: it
is inert (`lang` defaults to `None`; the neutral read excludes translations) and is not
built on further.

## What this is *not*

**It is not a datastore.** EHDB is the database. The catalog is the model and API layer
over it.

**It has no SQL surface of any kind.** No DDL parser, no SQL query interface, no
SQL-shaped access layer, and no query language standing in for one. This is enforced
mechanically: `ac1_the_crate_runs_no_sql_and_links_no_database_driver` asserts that no
manifest links a database driver and no non-test source contains a SQL literal, and it
prints the population it scanned.

**It is not an Adiona port.** See below.

## The API

```
GET  /api/catalog/health
POST /api/catalog/types                  declare an object type       (auth)
GET  /api/catalog/types                  known noetl types + declared-here
GET  /api/catalog/types/{name}
POST /api/catalog/objects                register an object           (auth)
GET  /api/catalog/objects?type=X         query by type
GET  /api/catalog/objects/{*path}        latest + every version
POST /api/catalog/attributes             set an attribute             (auth)
GET  /api/catalog/attributes/{*path}
GET  /api/catalog/by-attribute?name=N[&ns=NS]   query by attribute (reverse)
POST /api/catalog/relations              assert an edge               (auth)
GET  /api/catalog/relations/{*path}      query by relation
GET  /api/catalog/relations-to/{*path}   query by reverse relation
POST /api/catalog/tick                   EHDB lifecycle               (auth)
GET  /metrics
```

Writes and the lifecycle tick require the internal bearer token, mirroring
`noetl/server`'s `/api/internal/*` guard: **503** when the token is unconfigured (a
privileged surface gets no permissive default) and **403** on a missing, malformed or
mismatched header. Reads are open — the catalog's inventory is the platform's own object
list, and it is the *mutation* that is privileged — **except** a sensitive
`by-attribute` lookup (`uses_credential*`, `sys.*`, names holding `credential`,
`secret` or a credential key), which needs `CATALOG_TOKEN_READ_SENSITIVE` (roadmap
PR 21; 503 while unset, and the internal token is not accepted). Unless the
read-sensitive scope's `CATALOG_TOKEN_NAMESPACES` entry is `["*"]`, that lookup must
also pass `ns=<granted namespace>` (exact, canonical; PR 21b), else the same v1 403. An
`ns=` on any `by-attribute` lookup keeps only the paths in that namespace (`ns` twice is
400, even on a non-sensitive lookup); without it a non-sensitive lookup is unchanged.
("PR 21b" is the catalog-side follow-up to PR 21, not roadmap row 22.)

**Scoped tokens (roadmap PR 21).** One policy table maps every route to the tokens it
accepts, checked before any body is read; a route missing from it is refused.
`CATALOG_TOKEN_READ_SENSITIVE` (sensitive reads only), `CATALOG_TOKEN_PUBLISH` (v2
publish, tags, pointers, non-yank lifecycle) and `CATALOG_TOKEN_ADMIN` (the yank only)
are **unset by default and never fall back** to the internal token, which gains nothing
new. `CATALOG_TOKEN_NAMESPACES` (JSON) limits each scoped token to its namespaces (none
without an entry; the v1 sensitive lookup above checks its `ns=`). The v2 impact
graph `GET /api/catalog/v2/rdeps/{*path}?rev=&depth=&role=` and the path history
`GET /api/catalog/v2/audit/{*path}` (PR 21b) take the read-sensitive token **only**
(not the internal token, not opened by `CATALOG_V2_READS_OPEN`), within its namespaces.
`POST /api/catalog/ingest` reads only under `CATALOG_INGEST_ROOTS` (unset: 503),
never follows a symlink, never reads a hard link, and refuses a git repository whose
metadata points elsewhere (alternates, symlinks, hard links or special files anywhere
in `.git`, includes, partial clones; clone a local repository with `--no-hardlinks`).
Files and blobs over 4 MiB are refused (400). See
[docs/wiki/Ingest-and-API.md](docs/wiki/Ingest-and-API.md#scoped-tokens-roadmap-pr-21).

The **v2 read API** (roadmap PR 19) adds `/api/catalog/v2/{resolve, resolve/batch,
versions, blob, deps, locks, pointers, lineage, search}`. It is read-only and leaves the
v1 routes unchanged. Unlike the v1 reads, **every v2 route requires the internal token**
by default (`CATALOG_V2_READS_OPEN=on` opens the plain reads, PR 21), checked by a
router layer before any body is read.
Blobs are served only for `playbook`, `lock` and `bundle` content whose recomputed
digest matches (a lock holding credential-shaped text is a 404), `search` needs a `type`,
`attr` or `tag` filter (`q` only narrows), and
errors are typed JSON that never echo the request. See
[docs/wiki/Ingest-and-API.md](docs/wiki/Ingest-and-API.md#v2-read-api-roadmap-pr-19).

The **v2 write API** (roadmap PR 20a) adds `POST /api/catalog/v2/{publish, import,
lifecycle, pointers, lineage/observed}` and `PUT`/`DELETE /api/catalog/v2/tags/{*path}`
(bundles, keys and trust are PR 20b). Every write needs the internal token (or, since
PR 21, the publish token where the table allows it), is **503**
while `CATALOG_V2_WRITES` is off, refuses the `system` namespace, managed types and
inline secret material, and accepts an optional `Idempotency-Key` (in memory, lost on
restart, at most 4096 keys; a concurrent request with an in-flight key is 409, and a new
key while all 4096 are in flight is 503 `idempotency_cache_full`). A **yank** is the one admin
action: it needs `CATALOG_TOKEN_ADMIN`, which is unset by default (a yank is then 503)
and never falls back to the internal token. **Deliberately, an unconfigured deployment
refuses everything:** while `NOETL_INTERNAL_API_TOKEN` is unset, every v2 route answers
503, an admin yank with a configured `CATALOG_TOKEN_ADMIN` included. See
[docs/wiki/Ingest-and-API.md](docs/wiki/Ingest-and-API.md#v2-write-api-roadmap-pr-20a).

A registered `(path, version)` is **immutable**. Replaying `POST /api/catalog/objects` with
the same content is an idempotent success that returns the original `op_seq`. The same
`(path, version)` with different content is refused with **409** `already exists:`.
Register a new version instead. Bulk ingest does not fail on such a file: it is reported
as a `version conflict` skip in the run's accounting and the other files are catalogued.
A same-content replay with a different `entity_id` is a silent no-op (the recorded one
stays).

A path has **one resource type** for its whole history. Registering an existing path
under another type is refused with **409** `already exists: resource type conflict: …`,
even after every version was archived; bulk ingest reports such a file as a
`type conflict` skip.

⚠ **Every read returns the full set with its count, never a page.** A paginated default
is how a partial answer passes for a complete one. The folds behind these endpoints
returned `1 of 49`, `0 of 48`, `1 of 53` and `1 of 40` before they were keyed correctly —
answers that looked successful. The `0 of 48` reported *"nobody uses this credential"*
while 48 objects did.

## Using catalog as a library

The service's interface is `/api/catalog/*`; the crates are also usable directly — to
share the model's types, or to embed a store. Pick the narrowest one:

| crate | what it is | depends on EHDB? |
| :-- | :-- | :-- |
| `catalog-model` | the types: `Entity`, `ResourceType`, `Attribute`, `Relation`, noetl's known types (six discovered + ten v2) | **no** |
| `catalog-extract` | reads a playbook source for the references and facts it declares | **no** |
| `catalog-store` | `CatalogStore`: the four EHDB datasets, folds and reverse indexes | yes |
| `catalog-ingest` | walks a directory or git ref and registers what it finds | yes (via store) |
| `catalog-api` | the `/api/catalog/*` router and `catalog-server` binary | yes (via store) |

Nothing is published to crates.io; depend on the repo by git, pinned to a tag or rev:

```toml
[dependencies]
catalog-model = { git = "https://github.com/noetl/catalog", tag = "vX.Y.Z" }  # or rev = "<sha>"
```

⚠ **A crate that EHDB itself might depend on must depend only on `catalog-model`.**
`catalog-store` depends on EHDB, so pulling it (or anything above it) in from there
would be a dependency cycle. CI enforces that `catalog-model`'s
normal dependency tree contains no `ehdb` crate.

Opening a store and registering an object (this exact code, wrapped in a `main` returning
`Result`, is a doctest in `crates/catalog-store/src/lib.rs`, so it compiles and runs
against the current API):

```rust
use catalog_model::{Entity, ResourceType};
use catalog_store::{CatalogStore, StoreConfig};

// Any directory you own; a fresh temp dir here (needs the `tempfile` crate).
let dir = tempfile::tempdir()?;
let root = dir.path().join("catalog-data");

// Four EHDB datasets (c1..c4) are created under this directory.
let mut store = CatalogStore::open(&StoreConfig::new(&root))?;

// A type is data, not schema: (name, executable, catalogued).
store.declare_type(ResourceType::new("playbook", true, true))?;

store.register(Entity {
    resource_type: "playbook".into(),
    path: "examples/hello".into(),
    version: 1,
    entity_id: 1,
    content: None,
    content_sha256: "0".repeat(64),
    archived_at: None,
    meta: None,
})?;

assert_eq!(store.resources_of_type("playbook")?, vec!["examples/hello"]);
assert_eq!(store.latest("examples/hello")?.map(|e| e.version), Some(1));
```

## Four datasets, and that number does not move

`c1` entities · `c2` relations · `c3` attributes · `c4` types. **AC3 asserts the
`Dataset` impl count is exactly four**, and it is the invariant the whole design rests on:
adding an object type must not add storage shape.

Three *reverse* indexes exist and none of them added a dataset. Each lives **inside** an
existing dataset as a second row kind, keyed by a control-character sentinel, which works
because `ehdb-l0` matches the index key by exact string equality:

| dataset | forward key | synthetic key | answers |
| :-- | :-- | :-- | :-- |
| `c1` | `path` | `\u{1}type/<kind>` | every object of type X |
| `c2` | `from_path` | `\u{1}to/<path>` | **what references X** |
| `c3` | `path` | `\u{1}attr/<name>` | which objects carry attribute N |

The sentinel is a control character because a synthetic key must be impossible to collide
with a real `metadata.path`; a forward write whose path intrudes is **refused**.

## Reference, not template

The relational and EAV patterns are informed by the
[adiona data model](https://github.com/adiona/adiona-datamodel/tree/master/mysqldb) —
**inspiration only**. Its schema is **not** mapped in, its tables are not catalog entities,
and the acceptance proof is not an adiona slice.

What was taken: the one-polymorphic-identity fix for adiona's "a new table per entity
type" flaw, the EAV collapse, the self-referencing taxonomy (`supertype`), and the typed
value union its stored procedures reveal.

### Consciously dropped

| dropped | why |
| :-- | :-- |
| a SQL **DDL parser** (`catalog-schema`) | out of scope — the catalog has no SQL surface, and parsing a foreign schema is not what a catalog of noetl's own objects needs |
| the **adiona round-trip** acceptance proof | the generality that matters is over noetl's own object types; acceptance is set-equality over those |
| **localization as a worked feature** | it was driven by adiona's 24 `_translate` tables. The `lang` dimension exists and is **inert for noetl objects** (defaults to `None`; the neutral read excludes translations), and is not built on further. No concrete noetl need was found — flagged, not built |

## Layout

```
crates/catalog-model/    the object/attribute/relation model, and noetl's known types (six discovered + ten v2)
crates/catalog-store/    the four EHDB datasets, the folds, the three reverse indexes
crates/catalog-extract/  reads a document for the references and facts it declares
crates/catalog-ingest/   walks a source (a dir, or a git ref) and registers what it finds
crates/catalog-api/      /api/catalog/* — the only interface
design/catalog-model.md  the design spec
```

## Development

```bash
cargo fmt --all --check
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
```

The toolchain is pinned to **1.99.0** in `rust-toolchain.toml`, matching every
other NoETL Rust repo.

### The CI gate is real

Every CI step can fail the build. None is suffixed `|| true` — five NoETL repos
carried exactly that suppression on clippy, which gates nothing
([ai-meta#374](https://github.com/noetl/ai-meta/issues/374)), and `ai-meta`
itself ran with no CI at all. Each gate in this repo was proven to **fail on a
planted defect** before being relied on; the proofs are recorded in the design
directory.

## License

Apache-2.0. See [LICENSE](LICENSE).
