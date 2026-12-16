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

Roadmap PR 17 added `catalog_extract::find_dependencies(source)`, a **report-only** reader of what a playbook depends on.
- It reads child playbooks, wasm plugins, `mcp/` servers, agent `tools[]` and credential aliases (tool `auth`, `keychain[]`), plus literal locators.
- It returns `DependencyExtraction { dependencies, locators, counts, truncated }`. Each dependency carries a `catalog_model::DependencySpec`.
- `counts.accounts_for_every_candidate()` checks that every skipped declaration is counted: ambiguous, `catalog_id`, templated credential, rejected credential, collapsed duplicate or dropped conflict.
- It never guesses. These are counted `ambiguous`, not emitted:
  - a top-level target and an `args` target that differ (compared trimmed when both are strings), or a `version` and an `args.version` that differ;
  - an invalid literal part next to a templated one, including inside a templated reference text (`{{ x }}@2.0`, `Bad Path@{{ v }}`), and a templated path whose fixed fragments can never form a canonical catalog path (`Bad Path/{{ x }}`, `lib//{{ x }}`, `Bad Path/{{ x | default('a://b') }}`, since a `://` inside `{{ … }}` is not a scheme; `{{ a }}/b` and `lib/{{ x }}` are fine);
  - a templated MCP reference that can never render `mcp/<path>` (`bad{{ x }}/srv`, `kubernetes-{{ env }}`, a URI scheme);
  - a `noetl://` peer anywhere but a playbook target (child playbook or agent `tools[].playbook`): a wasm plugin, MCP `server:` or agent `tools[].mcp` peer, literal or templated;
  - a templated scheme (`{{ s }}://p/a`, `gs{{ x }}://p/a`), in any arm: it may render a peer, a locator or any other scheme;
  - a `noetl://` peer with whitespace, control or format characters, or a templated one whose fixed fragments can never form a well-formed source (`noetl:///{{ x }}`, a literal `#` fragment that is not a literal `sha256:` digest);
  - a `noetl://…@sel` or `noetl://…#sha256:…` peer with a `version`/`digest` field;
  - a present non-string reference field;
  - a playbook reference whose path portion names a `.yaml`/`.yml` file (`lib/child@prod.yaml` is the tag `prod.yaml`, not a file).
- `catalog://<path>` (§2.2 syntax) is the catalog path it names, with the prefix dropped, literal or templated.
- An agent's `tools[].mcp` follows the `server: mcp/<path>` rule. A bare logical name (`kubernetes`) is not a candidate; any other literal that looks like a URI or a path (it contains `/` or `:`) is counted `ambiguous`.
- A `noetl://` peer (literal or templated) whose authority holds `@` or `:` (userinfo such as `noetl://admin:pw@peer/lib/a`), or that `refuse_inline_credentials` refuses, is counted `ambiguous` and never emitted.
- One emission gate covers every arm, literal and templated. No dependency is emitted when its recorded path, its location (`spec.via`) or a raw step / tool name is credential-shaped (`refuse_inline_credentials` refuses it, or a `key=` in it names a credential key, read with quotes, spaces and `{{` / `}}` as separators, so `step: api_key=…` and `lib/{{ x }}_api_key=…` are caught), when the location or a name holds `://`, when the path (percent-decoded too) holds a nested URI (a `://` after the leading scheme, inside `{{ … }}` too), or when the path holds `?` or `&` and is not a literal valid `CatalogPath`. It is counted `ambiguous`, or `credential_rejected` for a credential. `lib/{{ x }}`, `{{ a }}/b` and `lib/report?view=full` still pass.
- Locators go through the same gate: a parsed locator whose text is credential-shaped or holds a nested URI, or whose location or step / tool name fails the gate, is not reported and is counted in `locators_unparsed`. A harmless `https://` query is kept.
- A WASM `plugin.entry` appears in the location only if it is a plain identifier (ASCII `[A-Za-z0-9_.-]`, at most 64 bytes).
- References are read and recorded trimmed: `" noetl://p/a"` is the peer `noetl://p/a`, `" {{ x }}"` and `"{{ x }}"` are one target, `server: " mcp/foo "` is `mcp/foo`. Credential aliases are never trimmed (below). Literal `version`/`digest` fields are not trimmed either: a padded one (`version: " 3"`) is ambiguous.
- A keychain entry's `credential` and `auth` are read in document order.
- Declarations are grouped by target path alone, because the edge key (`RelationOp::edge_key`) has no target type. One path declared as two types is a conflict, and both are dropped.
- Nothing is persisted. Registration, ingest and `find_references` are unchanged, and no `depends_on` row is written with `CATALOG_V2_WRITES` off or on.
- Keychain `map` values and provider data are never read. A credential alias whose untrimmed text contains `://`, `:` or whitespace (leading or trailing included), or that `CredentialRef::alias` refuses (a JWT, `token=…`, a PEM marker, a quote or control character, over 256 bytes), is never emitted and is counted in `counts.credential_rejected`.
