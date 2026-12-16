# Using catalog as a library

The service's interface is `/api/catalog/*`; the crates are also usable directly — to share the model's types, or to embed a store. Pick the narrowest crate (see [[Architecture]]).

Nothing is published to crates.io. Depend on the repo by git, pinned to a tag or rev. As of the current release:

```toml
[dependencies]
catalog-model = { git = "https://github.com/noetl/catalog", tag = "v1.0.1" }  # or rev = "<sha>"
```

⚠ **A crate that EHDB itself might depend on must depend only on `catalog-model`.** `catalog-store` depends on EHDB, so pulling it (or `catalog-ingest` / `catalog-api`) in from there would be a dependency cycle. CI enforces that `catalog-model`'s normal dependency tree contains no `ehdb` crate.

Opening a store and registering an object — this exact example is a doctest in [`crates/catalog-store/src/lib.rs`](https://github.com/noetl/catalog/blob/v1.0.1/crates/catalog-store/src/lib.rs), so it compiles and runs against the current API:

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

`CatalogStore` implements `CatalogRepository`. Prefer that trait (and `CatalogError` / `CatalogResult`) in application code so the caller does not have to name the EHDB-backed type.

Roadmap PR 16 added a **required** trait method, `register_next_from_source(entity, source, extracted_at, informational) -> RegisteredRevision` (the store allocates the revision; ingest's write path). `CatalogStore` is the only implementor in this workspace; an out-of-tree implementor of `CatalogRepository` must add it, including its stale-label rule: when a new revision's attributes carry no `catalog_model::METADATA_VERSION_ATTRIBUTE` (`labels.metadata_version`) while the path has one, unset it. Pass `extracted_at` in epoch **microseconds** (`catalog_ingest::now_micros()`), as every in-tree producer now does.
