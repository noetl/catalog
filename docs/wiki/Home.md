# noetl/catalog

A generalized, event-sourced catalog of **NoETL's own internal resources** — playbooks first — persisted through [EHDB](https://github.com/noetl/ehdb).

**The catalog is a model and an API. It is not a datastore.** A write is an event appended to an EHDB dataset; every read is a fold over that log. There is no second database.

| | |
| :-- | :-- |
| **Current release** | [v1.0.1](https://github.com/noetl/catalog/releases/tag/v1.0.1) at [`756f3c6`](https://github.com/noetl/catalog/commit/756f3c6bf2887494a1fc66a6bea6d67a39f56e74), 2026-12-05. The first release was [v1.0.0](https://github.com/noetl/catalog/releases/tag/v1.0.0) at [`e070257`](https://github.com/noetl/catalog/commit/e070257570c57a14629ffe51abb25fb2bfb8baed), the same day; the crate code is identical between them |
| **Design spec** | [`design/catalog-model.md`](https://github.com/noetl/catalog/blob/main/design/catalog-model.md) — read it before adding a resource type |
| **Unified catalog** | [`design/unified-catalog.md`](https://github.com/noetl/catalog/blob/main/design/unified-catalog.md) — accepted design, roadmap and ADRs (2026-12-11) |
| **Storage** | `ehdb-l0` + `ehdb-core`, git tag [`v0.15.1`](https://github.com/noetl/ehdb/releases/tag/v0.15.1). Same pin as `noetl/server` and `noetl/worker`. Nothing else. |
| **Toolchain** | 1.99.0, pinned in `rust-toolchain.toml` (`workspace.package.rust-version` is the same) |
| **Image** | `ghcr.io/noetl/catalog` — multi-arch manifest (`linux/amd64` + `linux/arm64`), built natively on the policy hosts with `scripts/local-build.sh`, not on GitHub (see [[Releasing]]) |
| **CI** | required check `rust` (fmt, source hygiene, catalog-model has no EHDB deps, tests, `clippy -D warnings`) plus a lightweight `smoke` job (native `catalog-server` + `ci/smoke.sh`, no Docker) |
| **Tracking** | [noetl/ai-meta#427](https://github.com/noetl/ai-meta/issues/427) · [Umbrella page](https://github.com/noetl/ai-meta/wiki/Umbrella-Catalog-Model) |

These pages are current as of **v1.0.1**. Older drafts on the `docs/wiki-home-seed` and `docs/stage-wiki-current` branches (not in this directory) still say things that are no longer true — notably an EHDB pin of `v0.4.5`, a layout of only `catalog-model`, and "P2 not yet written". Prefer these pages and the tree at the latest `v*` tag.

## Pages

* [[Architecture]] — five crates, the model, four datasets, `CatalogRepository`, EHDB constraints
* [[Using-catalog-as-a-library]] — git dependencies, the cycle rule, a compiled example
* [[Ingest-and-API]] — `/api/catalog/*`, `catalog-server`, and the `catalog` CLI
* [[Releasing]] — semantic-release, the Cargo.toml floor, and the multi-arch image

## Two catalogs — this repo is the internal one

These are different concerns with different storage. Conflating them is the architectural mistake this page exists to prevent.

| | **Internal catalog** — *this repo* | **Business catalog** — *not this repo* |
| :-- | :-- | :-- |
| **What it holds** | noetl's own objects: `playbook`, `credential`, `mcp`, `agent`, `memory`, `subscription` | domain data: hotels, flights, trips, items, categories, orders, their translations |
| **Storage** | **EHDB only.** No external datastore | **anything** — external Postgres, a third-party API, an object store |
| **Interface** | `/api/catalog/*` over the EHDB-backed store | a **playbook step**, under that playbook's policy block |
| **Schema** | one polymorphic identity; a new object type is **rows, not schema** | whatever the domain needs |

> **The internal catalog holds the playbook that reads the business data. It never holds the business data.**

Business-catalog data must not be pushed into this store — not as a resource type, not as attributes, not as relations. There is no SQL surface of any kind.

## Development

```bash
cargo fmt --all --check
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
```

Every CI step can fail the job; none is suffixed `|| true`.
