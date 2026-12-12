# Frozen v1.0.1 store fixture

This is the "frozen v1.0.1 store fixture" that design/unified-catalog.md §3.5 requires. Every later release must reopen it and fold it exactly as v1.0.1 did. `tests/v1_0_1_fixture_reopen.rs` checks that. **Do not regenerate or edit these files.** If a change makes the reopen test fail, the change broke compatibility with v1.0.1 stores; the fixture is not out of date.

| file | what it is |
| :-- | :-- |
| `v1_0_1_store/` | An EHDB store root written by the v1.0.1 `CatalogStore`: 38 files, 61,164 bytes of data (168 KB on disk with block rounding). It contains sealed parts, a merged part, manifests, substrate objects and an unsealed `.active` tail in each of the four datasets `c1`–`c4`. |
| `v1_0_1_expected_fold.json` | Every fold v1.0.1 returned for that store **after reopening it**: `versions`, `latest`, `attributes`, `attributes_all_langs`, `attributes_in("de")`, `languages_of`, `relations_from` and `relations_to` per path, plus `resources_of_type`, `resources_with_attribute`, `resource_types` and `resource_type`. |
| `v1_0_1_relation_ops.jsonl` | The exact v1.0.1 wire bytes of 24 c2 `RelationOp` records, one per line. They cover every v1 kind (including two `References` foreign-key payloads) with each of the provenances `Declared`, `Extracted` and `Observed`, plus one retraction and two reverse-edge rows (`live` true and false). `tests/v1_wire_compat.rs` uses it. |
| `v1_0_1_store_generator.rs.txt` | The generator, kept verbatim. It is **not compiled** in this workspace. |

## What the store contains

- **Types:** `playbook`, `credential`, `mcp`, `table`, and `memory` (which specializes `playbook`). `mcp` is declared twice, and the later declaration wins.
- **Entities:**
  - `fixtures/parent` has v1 and v2.
  - `fixtures/multi` has v1 (archived) and v2.
  - `fixtures/gone` has its only version archived.
  - `fixtures/restored` was archived and then restored.
  - `fixtures/sourced` was registered from YAML source through v1.0.1's extractor.
  - There is also a credential, an mcp, three `table` rows and a `memory` note.
- **Attributes:**
  - every `AttributeValue` type (`Text`, `Integer`, `Measure`, `Flag`, `Timestamp`, `Ref`, `Json`);
  - an overwritten value;
  - a set-then-unset attribute;
  - localized `category_name` with a neutral value plus `en`, `DE` (stored as `de`) and `fr`, where `fr` is later unset with `unset_localized_attribute`.
- **Relations:**
  - every v1 kind (`invokes`, `derives_from`, `supersedes`, `requires`, `annotates`, `references`);
  - every v1 provenance;
  - pinned and unpinned targets, and a target that was never registered;
  - a foreign key re-asserted with corrected metadata, which stays one edge;
  - a retracted edge.

The fixture also records two v1.0.1 behaviours as they are:

- `versions()` omits a version whose most recent op is `Archived` or `Restored`. So `fixtures/restored` has `latest` but no `versions`.
- The sourced playbook's `http` auth credential produced no edge.

These are pinned as-is. They are not endorsed.

## How it was produced

The generator ran once, on 2026-12-11, against tag **`v1.0.1`** (commit `756f3c6bf2887494a1fc66a6bea6d67a39f56e74`) with rustc/cargo 1.99.0 on the Mac Studio (aarch64-apple-darwin, through `~/.cargo-queue`):

```sh
git worktree add --detach /tmp/catalog-v101 v1.0.1
cp crates/catalog-store/tests/fixtures/v1_0_1_store_generator.rs.txt \
   /tmp/catalog-v101/crates/catalog-store/tests/gen_v1_0_1_fixture.rs
mkdir /tmp/v101-out
cd /tmp/catalog-v101
V101_FIXTURE_OUT=/tmp/v101-out CARGO_TARGET_DIR=/tmp/catalog-v101-target \
  cargo test -p catalog-store --test gen_v1_0_1_fixture
# then, from this repo:
cp -R /tmp/v101-out/store                 crates/catalog-store/tests/fixtures/v1_0_1_store
cp    /tmp/v101-out/expected_fold.json    crates/catalog-store/tests/fixtures/v1_0_1_expected_fold.json
cp    /tmp/v101-out/v1_relation_ops.jsonl crates/catalog-store/tests/fixtures/v1_0_1_relation_ops.jsonl
git worktree remove /tmp/catalog-v101
```

The generator writes with `seal_max_records = 8`, so that sealed and merged parts exist alongside the active tail. It then reopens the store with the production default before taking the snapshot. EHDB part files carry no wall-clock data that the folds depend on. Regenerating would give an equivalent store, but not necessarily a byte-identical one.

The tests always copy `v1_0_1_store/` into a temporary directory before opening it, because opening a store may write to it. `the_committed_fixture_is_not_mutated_by_the_tests` checks the file count.
