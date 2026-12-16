//! **Dependency extraction arms** (roadmap PR 17, design/unified-catalog.md §4.1).
//!
//! [`find_dependencies`] is pure and report-only. These tests pin, over the fixtures in
//! `tests/dep_fixtures/` (verbatim noetl/docs examples, each with a provenance header,
//! plus files labelled SYNTHETIC) and the six PR 16 fixtures in `tests/fixtures/`:
//!
//! * every arm (child playbook, catalog id, wasm, mcp, agent, tool credential,
//!   keychain, literal locators) and every constraint class of the §2.2 grammar;
//! * `{{` in every reference position → `templated: true`, `Any`, the text as written,
//!   and PR 8's `templated ⇔ DepTarget::Template` invariant;
//! * remote peers kept verbatim, ambiguous inputs skipped and counted, `catalog_id`
//!   counted and never mapped, duplicates collapsed, conflicts dropped;
//! * depth truncation, determinism, the counts identity, and that no secret value
//!   ever reaches the output;
//! * the persisted format: every emitted `DependencySpec` has the pinned wire form,
//!   round-trips, and decodes with a frozen v1.7.0 copy of the types;
//! * that [`find_references`] (what registration persists) never returns a v2 kind;
//! * the corpus: files parsed N/N and per-role counts with their denominators;
//! * review round 1, as inline SYNTHETIC playbooks outside the corpus: one path as
//!   two target types, top-level vs `args` targets and selectors, literal parts
//!   checked before templating, peer inline + field selectors, non-string
//!   references, agent `mcp` names and `.yaml` refs, rejected credential aliases;
//! * review round 2, inline too: the literal parts inside a templated reference text,
//!   `catalog://` references, the file rule on the path portion only, and credential
//!   aliases judged on their untrimmed text;
//! * review round 3, inline too: references read and recorded trimmed (peers,
//!   templates, the `mcp/` prefilter), templated paths whose fixed fragments can
//!   never be canonical, keychain fields in document order, and duplicate JSON keys
//!   refused by the frozen decoder;
//! * review round 4, inline too: remote peers for playbook targets only, the `mcp`
//!   namespace for templated MCP references, `://` inside template braces, trimmed
//!   top-level vs `args` targets;
//! * review round 5, inline too: templated schemes always ambiguous, fixed-fragment
//!   validation of templated `noetl://` peers, a literal peer's `#sha256:` fragment
//!   plus a selector field, and an untrimmed literal selector field;
//! * review round 9, inline too: the emission gate (credential material in any
//!   recorded path or location, a query `?` / `&`, a nested URI) in every arm;
//! * review round 10, inline too: the gate on locators (text and location), on raw
//!   step / tool names, on exact-name credential keys inside formatted locations and
//!   next to template braces, and a literal catalog path with a harmless `?` / `&`.
//!
//! New fixtures live in `tests/dep_fixtures/`, not `tests/fixtures/`: the PR 16 corpus
//! tests pin that directory at exactly six files.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use catalog_extract::{
    find_attributes, find_dependencies, find_references, playbook_tool_facts, relations_from,
    DependencyCounts, DependencyExtraction, FoundDependency, MAX_WALK_DEPTH,
};
use catalog_model::{Constraint, DepRole, DepTarget, Digest, EntityRef, LocatorScheme};

/// 64 lowercase hex characters, the digest the synthetic fixtures use.
const D64: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn digest() -> Constraint {
    Constraint::Digest(Digest::parse(&format!("sha256:{D64}")).expect("digest"))
}

fn semver(req: &str) -> Constraint {
    Constraint::Semver(req.parse().expect("a valid range"))
}

fn dep_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/dep_fixtures")
}

fn pr16_fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn yaml_files(dir: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("{}: {e}", dir.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    v.sort();
    v
}

/// Every fixture of both directories, `(file name, source)`.
fn all_fixtures() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for dir in [pr16_fixtures(), dep_fixtures()] {
        for p in yaml_files(&dir) {
            let name = p
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            out.push((name, std::fs::read_to_string(&p).expect("read")));
        }
    }
    out
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(dep_fixtures().join(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// Extract, and check the counts identity on the way.
fn extract(name: &str) -> DependencyExtraction {
    let x = find_dependencies(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
    assert!(
        x.counts.accounts_for_every_candidate(),
        "{name}: the counts identity must hold: {:?}",
        x.counts
    );
    assert!(!x.truncated, "{name}");
    x
}

fn paths(x: &DependencyExtraction) -> Vec<&str> {
    x.dependencies.iter().map(|d| d.path.as_str()).collect()
}

fn find<'a>(x: &'a DependencyExtraction, path: &str) -> &'a FoundDependency {
    x.dependencies
        .iter()
        .find(|d| d.path == path)
        .unwrap_or_else(|| panic!("no dependency on {path:?} in {:?}", paths(x)))
}

/// Every invariant of one emitted dependency that holds whatever the arm.
fn assert_well_formed(d: &FoundDependency) {
    assert_eq!(d.spec.via, d.location, "{d:?}");
    assert!(
        !d.spec.optional,
        "no upstream shape declares optionality: {d:?}"
    );
    if d.spec.templated {
        assert_eq!(d.spec.constraint, Constraint::Any, "{d:?}");
        assert!(d.path.contains("{{"), "{d:?}");
    }
    let expected_type = match d.spec.role {
        DepRole::ChildPlaybook => "playbook",
        DepRole::WasmPlugin => "wasm_module",
        DepRole::McpServer => "mcp",
        DepRole::Credential => "credential",
        DepRole::AgentTool => {
            assert!(
                d.target_type == "playbook" || d.target_type == "mcp",
                "{d:?}"
            );
            d.target_type.as_str()
        }
        other => panic!("PR 17 emits no {other:?} dependency: {d:?}"),
    };
    assert_eq!(d.target_type, expected_type, "{d:?}");
    // PR 8: `templated ⇔ DepTarget::Template`; a credential alias is not a path.
    match (d.spec.role, d.declared_dep()) {
        (DepRole::Credential, None) => assert!(!d.spec.templated),
        (DepRole::Credential, Some(_)) => panic!("a credential alias is not a catalog path"),
        (_, None) => panic!("not representable as a DeclaredDep: {d:?}"),
        (_, Some(dd)) => match &dd.target {
            DepTarget::Template(t) => {
                assert!(d.spec.templated, "{d:?}");
                assert_eq!(t, &d.path);
            }
            DepTarget::RemotePeer(r) => {
                assert!(!d.spec.templated);
                assert_eq!(r.scheme(), "noetl");
            }
            DepTarget::Path(p) => {
                assert!(!d.spec.templated);
                assert_eq!(p.as_str(), d.path);
            }
        },
    }
}

// ------------------------------------------------------------------- child playbook

/// Every §2.2 selector class, on its own path, in document order.
#[test]
fn every_constraint_class_maps_through_the_section_2_2_grammar() {
    let x = extract("synthetic_child_constraints.yaml");
    let want: Vec<(&str, Constraint, &str)> = vec![
        ("lib/bare", Constraint::Any, "workflow step \"bare\", path"),
        (
            "lib/latest",
            Constraint::Any,
            "workflow step \"latest\", path",
        ),
        (
            "lib/rev_int",
            Constraint::Revision(3),
            "workflow step \"revision_int\", path",
        ),
        (
            "lib/rev_text",
            Constraint::Revision(7),
            "workflow step \"revision_text\", path",
        ),
        (
            "lib/semver",
            semver("=1.4.2"),
            "workflow step \"exact_semver\", path",
        ),
        ("lib/range", semver("^1.4"), "workflow step \"range\", path"),
        (
            "lib/tag",
            Constraint::Tag("prod".into()),
            "workflow step \"tag\", path",
        ),
        (
            "lib/digest",
            digest(),
            "workflow step \"digest_field\", path",
        ),
        (
            "lib/digest_v",
            digest(),
            "workflow step \"digest_as_version\", path",
        ),
        (
            "lib/inline",
            Constraint::Revision(5),
            "workflow step \"inline\", path",
        ),
        (
            "noetl://ni-peer/lib/remote@2",
            Constraint::Any,
            "workflow step \"remote\", path",
        ),
        (
            "peer/ni-peer/lib/imported",
            Constraint::Any,
            "workflow step \"peer_import\", path",
        ),
        (
            "lib/from_args",
            Constraint::Any,
            "workflow step \"args_path\", args.path",
        ),
        (
            "lib/seq",
            Constraint::Revision(2),
            "workflow step \"sequence_form\", tool \"t1\", path",
        ),
    ];
    let got: Vec<(&str, Constraint, &str)> = x
        .dependencies
        .iter()
        .map(|d| {
            (
                d.path.as_str(),
                d.spec.constraint.clone(),
                d.location.as_str(),
            )
        })
        .collect();
    assert_eq!(got, want, "document order, one per class");
    for d in &x.dependencies {
        assert_eq!(d.spec.role, DepRole::ChildPlaybook);
        assert_eq!(d.target_type, "playbook");
        assert!(!d.spec.templated);
        assert_well_formed(d);
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 14,
            emitted: 14,
            ..Default::default()
        }
    );
    // An exact semver is stored as the range `=v`.
    assert_eq!(
        serde_json::to_string(&find(&x, "lib/semver").spec.constraint).unwrap(),
        r#"{"semver":"=1.4.2"}"#
    );
}

/// A `noetl://` reference is a remote peer, kept verbatim. The playbook tool's
/// `remote:` key is the server's call mode (`delegate`), never a reference.
#[test]
fn a_remote_peer_is_kept_verbatim() {
    let x = extract("synthetic_child_constraints.yaml");
    let d = find(&x, "noetl://ni-peer/lib/remote@2");
    match d.declared_dep().expect("representable").target {
        DepTarget::RemotePeer(r) => assert_eq!(r.to_string(), "noetl://ni-peer/lib/remote@2"),
        other => panic!("a noetl:// reference is a RemotePeer, got {other:?}"),
    }
    assert!(
        !paths(&x).contains(&"delegate"),
        "`remote:` is a mode: {:?}",
        paths(&x)
    );
}

/// The verbatim upstream example: `kind: playbook` + `path`, templated `input` ignored.
#[test]
fn the_documented_child_playbook_step_is_one_dependency() {
    let x = extract("docs_playbook_step.yaml");
    assert_eq!(paths(&x), ["catalog/path/to/child"]);
    let d = &x.dependencies[0];
    assert_eq!(d.location, "workflow step \"run_child\", path");
    assert_eq!(d.spec.constraint, Constraint::Any);
    assert_eq!(d.spec.role, DepRole::ChildPlaybook);
    assert_well_formed(d);
}

/// The documented before/after pair (`playbooks` → `playbook`) names one child twice:
/// one dependency, one collapsed. The `Invokes` edges are unchanged: both still found.
#[test]
fn the_retired_plural_and_its_replacement_collapse_to_one_dependency() {
    let src = fixture("docs_playbooks_retired.yaml");
    let x = extract("docs_playbooks_retired.yaml");
    assert_eq!(paths(&x), ["catalog/path/to/child"]);
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 2,
            emitted: 1,
            duplicates_collapsed: 1,
            ..Default::default()
        }
    );
    assert_eq!(
        find_references(&src).expect("parse").len(),
        2,
        "find_references is unchanged by PR 17"
    );
}

// ------------------------------------------------------------------------ templated

/// `{{` in each position: path, version, digest, `args.path`, `server`. A templated
/// `catalog_id` is still only counted as unmapped.
#[test]
fn templated_in_every_position_is_recorded_as_written() {
    let x = extract("synthetic_templated.yaml");
    let want = [
        (
            "{{ ctx.selected_playbook }}",
            "workflow step \"tpl_path\", path",
            DepRole::ChildPlaybook,
        ),
        (
            "lib/child@{{ workload.v }}",
            "workflow step \"tpl_version\", path",
            DepRole::ChildPlaybook,
        ),
        (
            "lib/child@{{ workload.d }}",
            "workflow step \"tpl_digest\", path",
            DepRole::ChildPlaybook,
        ),
        (
            "{{ workload.child }}",
            "workflow step \"tpl_args_path\", args.path",
            DepRole::ChildPlaybook,
        ),
        (
            "{{ workload.mcp_server }}",
            "workflow step \"tpl_server\", server",
            DepRole::McpServer,
        ),
    ];
    let got: Vec<(&str, &str, DepRole)> = x
        .dependencies
        .iter()
        .map(|d| (d.path.as_str(), d.location.as_str(), d.spec.role))
        .collect();
    assert_eq!(got, want);
    for d in &x.dependencies {
        assert!(d.spec.templated, "{d:?}");
        assert_eq!(d.spec.constraint, Constraint::Any);
        assert!(matches!(
            d.declared_dep().expect("templated is representable").target,
            DepTarget::Template(_)
        ));
        assert_well_formed(d);
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 8,
            emitted: 5,
            templated: 5,
            catalog_id_unmapped: 3,
            ..Default::default()
        }
    );
}

/// A `catalog_id` (literal or templated, top-level or under `args`) has no catalog path
/// EHDB-free: counted, never emitted, never invented.
#[test]
fn a_catalog_id_is_counted_and_never_mapped() {
    let x = extract("synthetic_templated.yaml");
    assert_eq!(x.counts.catalog_id_unmapped, 3);
    for d in &x.dependencies {
        assert!(
            !d.path.contains("625474366091821164") && !d.path.contains("catalog_id"),
            "{d:?}"
        );
        assert!(!d.location.contains("catalog_id"), "{d:?}");
    }
}

// ------------------------------------------------------------------------ ambiguous

/// Partial, float, `v`-prefixed and zero versions; an invalid digest; two selectors;
/// `path` + `catalog_id`; a non-canonical or non-catalog path; a non-string path; a
/// bad MCP selector: all skipped and counted. A tool with no reference field and a
/// logical MCP server name are not candidates at all.
#[test]
fn ambiguous_inputs_are_skipped_and_counted_never_guessed() {
    let x = extract("synthetic_ambiguous.yaml");
    assert!(x.dependencies.is_empty(), "{:?}", paths(&x));
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 12,
            ambiguous: 12,
            ..Default::default()
        }
    );
}

// ----------------------------------------------------------------------- wasm, mcp

#[test]
fn a_wasm_plugin_is_a_wasm_module_dependency() {
    let x = extract("synthetic_wasm_plugin.yaml");
    let got: Vec<(&str, Constraint, &str, bool)> = x
        .dependencies
        .iter()
        .map(|d| {
            (
                d.path.as_str(),
                d.spec.constraint.clone(),
                d.location.as_str(),
                d.spec.templated,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "system/materialiser",
                Constraint::Revision(3),
                "workflow step \"materialise\", plugin entry \"run\"",
                false
            ),
            (
                "system/scorer",
                semver("^1.2"),
                "workflow step \"semver_plugin\", plugin",
                false
            ),
            (
                "{{ workload.plugin }}@2",
                Constraint::Any,
                "workflow step \"templated_plugin\", plugin",
                true
            ),
        ]
    );
    for d in &x.dependencies {
        assert_eq!(d.spec.role, DepRole::WasmPlugin);
        assert_eq!(d.target_type, "wasm_module");
        assert_well_formed(d);
    }
    // `module:` alone is a local file (not a candidate); `module` + `plugin` is ambiguous.
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 4,
            emitted: 3,
            templated: 1,
            ambiguous: 1,
            ..Default::default()
        }
    );
}

#[test]
fn an_mcp_server_path_is_an_mcp_dependency_and_a_logical_name_is_not() {
    let x = extract("docs_mcp_ollama.yaml");
    assert_eq!(paths(&x), ["mcp/ollama"]);
    let d = &x.dependencies[0];
    assert_eq!(d.location, "workflow step \"cheap_first_pass\", server");
    assert_eq!(d.spec.role, DepRole::McpServer);
    assert_eq!(d.spec.constraint, Constraint::Any);
    assert_well_formed(d);

    // `server: kubernetes` is a logical name (reporting / env lookup), not a path.
    let logical = extract("docs_mcp_logical_server.yaml");
    assert_eq!(logical, DependencyExtraction::default());
}

// -------------------------------------------------------------------------- agent

/// An agent's `tools[]` items are read inside the agent tool; they are not walker
/// positions, so the PR 16 facts still see exactly one tool. The upstream file binding
/// `playbook: gmail/list_unread.yaml` is a file path, not a catalog path: ambiguous
/// (an owner item), never emitted.
#[test]
fn agent_tools_are_agent_tool_dependencies() {
    let src = fixture("synthetic_agent_tools.yaml");
    let x = extract("synthetic_agent_tools.yaml");
    let got: Vec<(&str, &str, Constraint, &str)> = x
        .dependencies
        .iter()
        .map(|d| {
            (
                d.path.as_str(),
                d.target_type.as_str(),
                d.spec.constraint.clone(),
                d.location.as_str(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "mcp/kubernetes",
                "mcp",
                Constraint::Revision(2),
                "workflow step \"assistant\", tools[1].mcp"
            ),
            (
                "{{ ctx.selected_playbook }}",
                "playbook",
                Constraint::Any,
                "workflow step \"assistant\", tools[2].playbook"
            ),
        ]
    );
    for d in &x.dependencies {
        assert_eq!(d.spec.role, DepRole::AgentTool);
        assert_well_formed(d);
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 4,
            emitted: 2,
            templated: 1,
            ambiguous: 2,
            ..Default::default()
        }
    );
    let facts = playbook_tool_facts(&src).expect("parse");
    assert_eq!(facts.positions, 1, "tools[] items are not tool positions");
    assert!(find_references(&src).expect("parse").is_empty());
}

// -------------------------------------------------------------------- credentials

#[test]
fn a_keychain_credential_is_a_credential_dependency() {
    let x = extract("docs_keychain_credential.yaml");
    assert_eq!(paths(&x), ["pg_k8s"]);
    let d = &x.dependencies[0];
    assert_eq!(d.location, "keychain[0].credential");
    assert_eq!(d.target_type, "credential");
    assert_eq!(d.spec.role, DepRole::Credential);
    assert_eq!(d.spec.constraint, Constraint::Any);
    assert!(d.declared_dep().is_none(), "an alias is not a catalog path");
    assert_well_formed(d);

    // Provider-backed entries name no credential; a templated `auth` is skipped (the
    // PR 16 `credential_alias` rule) and counted.
    assert_eq!(
        extract("docs_keychain_provider.yaml"),
        DependencyExtraction::default()
    );
    let section = extract("docs_keychain_section.yaml");
    assert!(section.dependencies.is_empty());
    assert_eq!(
        section.counts,
        DependencyCounts {
            candidates: 2,
            credential_templated: 2,
            ..Default::default()
        }
    );
}

/// `keychain[].credential`, `keychain[].auth` and a tool's own scalar `auth` give
/// aliases; the tool's alias repeats `keychain[0]` and collapses into it. A mapping
/// `credential`/`auth` is never read; a templated one is counted.
#[test]
fn keychain_and_tool_auth_name_aliases_only() {
    let x = extract("synthetic_keychain_no_leak.yaml");
    let got: Vec<(&str, &str)> = x
        .dependencies
        .iter()
        .map(|d| (d.path.as_str(), d.location.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("pg_prod_rw", "keychain[0].credential"),
            ("gcp_reader_sa", "keychain[1].auth")
        ]
    );
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 4,
            emitted: 2,
            credential_templated: 1,
            duplicates_collapsed: 1,
            ..Default::default()
        }
    );
    // The PR 16 facts are unchanged: the keychain adds no `uses_credential.*` fact.
    let names: Vec<String> = find_attributes(&fixture("synthetic_keychain_no_leak.yaml"), 1)
        .expect("parse")
        .into_iter()
        .map(|a| a.name)
        .filter(|n| n.starts_with("uses_credential."))
        .collect();
    assert_eq!(names, ["uses_credential.pg_prod_rw"]);
}

/// ⚠ Nothing but an alias, a path or a literal locator ever reaches the output: no
/// keychain `map` value, inline `auth`/`credential` mapping, or refused locator text.
#[test]
fn no_secret_value_reaches_the_output() {
    let forbidden = [
        "SECRET-VALUE-NEVER-COPIED",
        "hunter2",
        "projects/999",
        "projects/123/secrets",
        "openai_secret_path",
        "amadeus_secret_path",
        "amadeus_key_path",
        "client_secret",
        "Bearer",
    ];
    let mut checked = 0;
    for (name, src) in all_fixtures() {
        let x = find_dependencies(&src).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut rendered = format!("{x:?}");
        for d in &x.dependencies {
            rendered.push_str(&serde_json::to_string(&d.spec).expect("serialize"));
        }
        for bad in forbidden {
            assert!(
                !rendered.contains(bad),
                "{name}: {bad:?} reached the output: {rendered}"
            );
        }
        checked += 1;
    }
    assert_eq!(checked, 22);
}

// ----------------------------------------------------------------------- locators

/// Literal locators are reported, never turned into dependencies; templated ones and
/// literals the `Locator` parser refuses (including one with inline credentials) are
/// counted.
#[test]
fn literal_locators_are_report_only() {
    let x = extract("synthetic_locators.yaml");
    assert!(x.dependencies.is_empty());
    let got: Vec<(&str, &str, LocatorScheme)> = x
        .locators
        .iter()
        .map(|l| (l.location.as_str(), l.text.as_str(), l.scheme))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "workflow step \"copy\", source",
                "s3://raw-bucket/orders/2026-12-01.parquet",
                LocatorScheme::S3
            ),
            (
                "workflow step \"copy\", target",
                "db://warehouse_rw/public.orders",
                LocatorScheme::Db
            ),
            (
                "workflow step \"py\", script.source",
                "gs://code-bucket/run.py",
                LocatorScheme::Gs
            ),
            (
                "workflow step \"py\", source",
                "noetl://acme/sales/datasets/orders@3",
                LocatorScheme::Noetl
            ),
            (
                "workflow step \"stored\", result.store",
                "nats://results/exec-1",
                LocatorScheme::Nats
            ),
        ]
    );
    assert_eq!(
        x.counts,
        DependencyCounts {
            locator_candidates: 9,
            locators: 5,
            locators_templated: 1,
            locators_unparsed: 3,
            ..Default::default()
        }
    );

    let doc = extract("docs_python_script_uri.yaml");
    assert!(doc.dependencies.is_empty());
    assert_eq!(doc.locators.len(), 1);
    assert_eq!(doc.locators[0].text, "gs://my-bucket/scripts/analyze.py");
    assert_eq!(
        doc.locators[0].location,
        "workflow step \"run_external\", script.uri"
    );
    assert_eq!(doc.locators[0].scheme, LocatorScheme::Gs);
}

// ------------------------------------------------------------- dedup and conflicts

/// Identical declarations collapse to the first; disagreeing ones (constraint, role,
/// target type — `edge_key`, `crates/catalog-model/src/ops.rs:373`, sees none of
/// them) are all dropped. Grouping is by path alone.
#[test]
fn duplicates_collapse_and_conflicts_are_dropped_entirely() {
    let x = extract("synthetic_dedup_conflicts.yaml");
    assert_eq!(paths(&x), ["lib/shared"]);
    let d = &x.dependencies[0];
    assert_eq!(
        d.location, "workflow step \"first\", path",
        "the first one wins"
    );
    assert_eq!(d.spec.constraint, Constraint::Revision(2));
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 8,
            emitted: 1,
            duplicates_collapsed: 1,
            conflicting_dropped: 6,
            ..Default::default()
        }
    );
}

// ------------------------------------------------------- review round 1 (inline)

/// A SYNTHETIC playbook written inline: `body` holds its root keys (`keychain:`,
/// `workflow:`) after a fixed `kind` / `metadata` header. The counts identity and
/// every emitted dependency's invariants are checked on the way. These cases stay out
/// of `tests/dep_fixtures/`, so the corpus totals below are unaffected by them.
fn inline(body: &str) -> DependencyExtraction {
    let src = format!("kind: Playbook\nmetadata:\n  path: synthetic/inline\n{body}");
    let x = find_dependencies(&src).unwrap_or_else(|e| panic!("{e}\n{src}"));
    assert!(
        x.counts.accounts_for_every_candidate(),
        "the counts identity must hold: {:?}\n{src}",
        x.counts
    );
    for d in &x.dependencies {
        assert_well_formed(d);
    }
    x
}

/// Grouping is by path alone, because `RelationOp::edge_key`
/// (`crates/catalog-model/src/ops.rs:373`) is `(to_entity.path, to_entity.version,
/// kind)` and never reads `to_entity.resource_type`. Two declarations that differ
/// **only** in target type (same path, role, constraint) therefore conflict, and
/// both are dropped.
#[test]
fn the_same_path_as_two_target_types_is_a_conflict() {
    let x = inline(
        "workflow:\n\
         \x20 - step: agent\n\
         \x20   tool:\n\
         \x20     kind: agent\n\
         \x20     tools:\n\
         \x20       - playbook: mcp/twin\n\
         \x20       - mcp: mcp/twin\n\
         \x20 - step: as_wasm\n\
         \x20   tool: { kind: wasm, plugin: { path: lib/x, version: 1 } }\n\
         \x20 - step: as_playbook\n\
         \x20   tool: { kind: playbook, path: lib/x, version: 1 }\n",
    );
    assert!(x.dependencies.is_empty(), "{:?}", paths(&x));
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 4,
            conflicting_dropped: 4,
            ..Default::default()
        }
    );
}

/// A top-level target and an `args` target: different → one ambiguous candidate
/// (never one picked); the same field with an equal value → one reference.
#[test]
fn a_top_level_and_an_args_target_must_agree() {
    let differ = inline(
        "workflow:\n\
         \x20 - step: two_paths\n\
         \x20   tool: { kind: playbook, path: lib/a, args: { path: lib/b } }\n\
         \x20 - step: path_and_args_id\n\
         \x20   tool: { kind: playbook, path: lib/a, args: { catalog_id: 7 } }\n\
         \x20 - step: two_ids\n\
         \x20   tool: { kind: playbook, catalog_id: 7, args: { catalog_id: 8 } }\n",
    );
    assert!(differ.dependencies.is_empty(), "{:?}", paths(&differ));
    assert_eq!(
        differ.counts,
        DependencyCounts {
            candidates: 3,
            ambiguous: 3,
            ..Default::default()
        }
    );

    let same = inline(
        "workflow:\n\
         \x20 - step: same_path\n\
         \x20   tool: { kind: playbook, path: lib/same, version: 2, args: { path: lib/same } }\n\
         \x20 - step: same_id\n\
         \x20   tool: { kind: playbook, catalog_id: 7, args: { catalog_id: 7 } }\n",
    );
    assert_eq!(paths(&same), ["lib/same"]);
    let d = &same.dependencies[0];
    assert_eq!(d.location, "workflow step \"same_path\", path");
    assert_eq!(d.spec.constraint, Constraint::Revision(2));
    assert_eq!(
        same.counts,
        DependencyCounts {
            candidates: 2,
            emitted: 1,
            catalog_id_unmapped: 1,
            ..Default::default()
        }
    );
}

/// The literal parts of a reference are validated before templating is considered,
/// including the literal parts **inside** a templated reference text (review round 2):
/// split at the last `@` outside `{{ … }}`, a literal selector part must pass the §2.2
/// grammar and a literal path part must be a catalog target. An `@` inside the braces
/// is template text, not a selector; but with a `version` / `digest` field **any** `@`
/// (even `{{ a@b }}`) is ambiguous, never guessed.
#[test]
fn a_templated_part_never_excuses_an_invalid_literal_part() {
    let x = inline(&format!(
        "workflow:\n\
         \x20 - step: inline_and_templated_field\n\
         \x20   tool: {{ kind: playbook, path: \"lib/g@3\", version: \"{{{{ v }}}}\" }}\n\
         \x20 - step: templated_path_partial_version\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ x }}}}\", version: \"2.0\" }}\n\
         \x20 - step: templated_path_bad_digest\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ x }}}}\", digest: \"sha256:ab\" }}\n\
         \x20 - step: locator_path_templated_version\n\
         \x20   tool: {{ kind: playbook, path: \"gs://b/x\", version: \"{{{{ v }}}}\" }}\n\
         \x20 - step: templated_locator\n\
         \x20   tool: {{ kind: playbook, path: \"gs://{{{{ b }}}}/x\" }}\n\
         \x20 - step: templated_inline_and_field\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ x }}}}@3\", version: 4 }}\n\
         \x20 - step: templated_wasm_bad_version\n\
         \x20   tool: {{ kind: wasm, plugin: {{ path: \"{{{{ p }}}}\", version: v1 }} }}\n\
         \x20 - step: control\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ x }}}}\", version: \"^1.2\" }}\n\
         \x20 - step: control_digest\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ y }}}}\", digest: \"sha256:{D64}\" }}\n\
         \x20 - step: templated_path_partial_inline_selector\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ x }}}}@2.0\" }}\n\
         \x20 - step: bad_literal_path_templated_selector\n\
         \x20   tool: {{ kind: playbook, path: \"Bad Path@{{{{ v }}}}\" }}\n\
         \x20 - step: templated_path_naming_a_file\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ dir }}}}/x.yaml@{{{{ v }}}}\" }}\n\
         \x20 - step: two_bare_ats\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ x }}}}@3@{{{{ v }}}}\" }}\n\
         \x20 - step: control_literal_path_templated_selector\n\
         \x20   tool: {{ kind: playbook, path: \"lib/z@{{{{ v }}}}\" }}\n\
         \x20 - step: at_inside_braces_with_version\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ a@b }}}}\", version: 3 }}\n\
         \x20 - step: at_inside_braces_with_digest\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ a@b }}}}\", digest: \"sha256:{D64}\" }}\n\
         \x20 - step: control_at_inside_braces\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ a@b }}}}\" }}\n\
         \x20 - step: control_templated_path_valid_selector\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ x }}}}@1.2.3\" }}\n"
    ));
    let control_digest = format!("{{{{ y }}}}@sha256:{D64}");
    assert_eq!(
        paths(&x),
        [
            "{{ x }}@^1.2",
            control_digest.as_str(),
            "lib/z@{{ v }}",
            "{{ a@b }}",
            "{{ x }}@1.2.3",
        ],
        "only the controls"
    );
    assert!(x.dependencies.iter().all(|d| d.spec.templated));
    assert_eq!(
        x.counts,
        DependencyCounts {
            // 18 steps: 5 controls emitted, the other 13 ambiguous.
            candidates: 18,
            emitted: 5,
            templated: 5,
            ambiguous: 13,
            ..Default::default()
        }
    );
}

/// `catalog://` is §2.2 reference syntax (`ref = [ "catalog://" ] ( path [ "@"
/// selector ] | digest ) [ "#" digest ]`, `catalog-model/src/ids.rs:11`; the prefix is
/// "parsed and dropped", ids.rs:81). A literal `catalog://<path>` is that catalog
/// path; a templated `catalog://{{ … }}` is templated, recorded without the prefix; a
/// `catalog://` wrapping another URI, or with an invalid literal part, is ambiguous;
/// `server: catalog://mcp/…` follows the `mcp/` rule.
#[test]
fn a_catalog_scheme_reference_names_the_catalog_path_it_denotes() {
    let x = inline(
        "workflow:\n\
         \x20 - step: lit\n\
         \x20   tool: { kind: playbook, path: \"catalog://lib/cat@3\" }\n\
         \x20 - step: tpl\n\
         \x20   tool: { kind: playbook, path: \"catalog://{{ ctx.path }}\" }\n\
         \x20 - step: tpl_selector\n\
         \x20   tool: { kind: playbook, path: \"catalog://lib/t@{{ v }}\" }\n\
         \x20 - step: lit_tpl_field\n\
         \x20   tool: { kind: playbook, path: \"catalog://lib/u\", version: \"{{ v }}\" }\n\
         \x20 - step: server\n\
         \x20   tool: { kind: mcp, server: \"catalog://mcp/srv\" }\n\
         \x20 - step: logical_server\n\
         \x20   tool: { kind: mcp, server: \"catalog://kubernetes\" }\n\
         \x20 - step: wraps_a_uri\n\
         \x20   tool: { kind: playbook, path: \"catalog://gs://b/x\" }\n\
         \x20 - step: tpl_wraps_a_uri\n\
         \x20   tool: { kind: playbook, path: \"catalog://gs://{{ b }}/x\" }\n\
         \x20 - step: tpl_bad_selector\n\
         \x20   tool: { kind: playbook, path: \"catalog://{{ x }}@2.0\" }\n",
    );
    let got: Vec<(&str, Constraint, bool, &str)> = x
        .dependencies
        .iter()
        .map(|d| {
            (
                d.path.as_str(),
                d.spec.constraint.clone(),
                d.spec.templated,
                d.target_type.as_str(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("lib/cat", Constraint::Revision(3), false, "playbook"),
            ("{{ ctx.path }}", Constraint::Any, true, "playbook"),
            ("lib/t@{{ v }}", Constraint::Any, true, "playbook"),
            ("lib/u@{{ v }}", Constraint::Any, true, "playbook"),
            ("mcp/srv", Constraint::Any, false, "mcp"),
        ]
    );
    assert!(matches!(
        x.dependencies[0]
            .declared_dep()
            .expect("representable")
            .target,
        DepTarget::Path(_)
    ));
    // `catalog://kubernetes` looks like a URI but is not `mcp/…`: a candidate and
    // ambiguous, never silently dropped (review round 6).
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 9,
            emitted: 5,
            templated: 3,
            ambiguous: 4,
            ..Default::default()
        }
    );
}

/// The `.yaml` / `.yml` file rule reads the **path portion** only: `prod.yaml` after
/// `@` is a §2.2 tag, so `lib/child@prod.yaml` is a dependency constrained to the tag
/// `prod.yaml` (review round 2). A suffix on the path portion is still a file.
#[test]
fn the_file_rule_reads_the_path_portion_not_the_selector() {
    let x = inline(
        "workflow:\n\
         \x20 - step: tag\n\
         \x20   tool: { kind: playbook, path: \"lib/child@prod.yaml\" }\n\
         \x20 - step: peer_tag\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/child@prod.yml\" }\n\
         \x20 - step: templated_tag\n\
         \x20   tool: { kind: playbook, path: \"{{ x }}@prod.yaml\" }\n\
         \x20 - step: agent\n\
         \x20   tool:\n\
         \x20     kind: agent\n\
         \x20     tools:\n\
         \x20       - playbook: \"lib/agent_child@stable.yaml\"\n\
         \x20 - step: file_with_tag\n\
         \x20   tool: { kind: playbook, path: \"lib/file.yaml@prod\" }\n\
         \x20 - step: peer_file_with_tag\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/file.yml@prod\" }\n",
    );
    let got: Vec<(&str, Constraint)> = x
        .dependencies
        .iter()
        .map(|d| (d.path.as_str(), d.spec.constraint.clone()))
        .collect();
    assert_eq!(
        got,
        vec![
            ("lib/child", Constraint::Tag("prod.yaml".into())),
            ("noetl://peer/lib/child@prod.yml", Constraint::Any),
            ("{{ x }}@prod.yaml", Constraint::Any),
            ("lib/agent_child", Constraint::Tag("stable.yaml".into())),
        ]
    );
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 6,
            emitted: 4,
            templated: 1,
            ambiguous: 2,
            ..Default::default()
        }
    );
}

/// A `noetl://` peer with an inline `@selector` and a `version` / `digest` field has
/// two selectors: ambiguous. Without the inline one, the field is the constraint.
#[test]
fn a_remote_peer_with_an_inline_and_a_field_selector_is_ambiguous() {
    let x = inline(&format!(
        "workflow:\n\
         \x20 - step: peer_inline_and_version\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://peer/lib/a@2\", version: 3 }}\n\
         \x20 - step: peer_inline_and_digest\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://peer/lib/a@2\", digest: \"sha256:{D64}\" }}\n\
         \x20 - step: peer_field_only\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://peer/lib/b\", version: 3 }}\n"
    ));
    assert_eq!(paths(&x), ["noetl://peer/lib/b"]);
    let d = &x.dependencies[0];
    assert_eq!(d.spec.constraint, Constraint::Revision(3));
    assert!(matches!(
        d.declared_dep().expect("representable").target,
        DepTarget::RemotePeer(_)
    ));
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 3,
            emitted: 1,
            ambiguous: 2,
            ..Default::default()
        }
    );
}

/// A present reference field that is not a string is a candidate, and ambiguous, in
/// every arm. A mapping `auth` / `credential` is an inline credential: never read.
#[test]
fn a_present_non_string_reference_is_counted_ambiguous_in_every_arm() {
    let x = inline(
        "keychain:\n\
         \x20 - name: k1\n\
         \x20   credential: 12\n\
         \x20 - name: k2\n\
         \x20   auth: [a, b]\n\
         \x20 - name: k3\n\
         \x20   credential: { password: SECRET-VALUE-NEVER-COPIED }\n\
         workflow:\n\
         \x20 - step: server_number\n\
         \x20   tool: { kind: mcp, server: 42 }\n\
         \x20 - step: server_list\n\
         \x20   tool: { kind: mcp, server: [mcp/a] }\n\
         \x20 - step: server_map\n\
         \x20   tool: { kind: mcp, server: { path: mcp/a } }\n\
         \x20 - step: agent\n\
         \x20   tool:\n\
         \x20     kind: agent\n\
         \x20     tools:\n\
         \x20       - mcp: 7\n\
         \x20       - playbook: [lib/a]\n\
         \x20 - step: child\n\
         \x20   tool: { kind: playbook, path: 5 }\n\
         \x20 - step: plugin_path\n\
         \x20   tool: { kind: wasm, plugin: { path: 9, version: 1 } }\n\
         \x20 - step: auth_number\n\
         \x20   tool: { kind: postgres, auth: 5 }\n\
         \x20 - step: auth_map\n\
         \x20   tool: { kind: http, auth: { token: SECRET-VALUE-NEVER-COPIED } }\n",
    );
    assert!(x.dependencies.is_empty(), "{:?}", paths(&x));
    assert!(!format!("{x:?}").contains("SECRET-VALUE-NEVER-COPIED"));
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 10,
            ambiguous: 10,
            ..Default::default()
        }
    );
}

/// `tools[].mcp` follows the `server:` rule: `mcp/…` or templated is a candidate, a
/// logical name is not (as `server: kubernetes`), a path-looking literal that is not
/// `mcp/…` is a candidate and ambiguous. A playbook reference naming a file
/// (`.yaml` / `.yml`) is ambiguous in the child and agent arms (an owner item).
#[test]
fn agent_mcp_follows_the_server_rule_and_playbook_files_are_ambiguous() {
    let x = inline(
        "workflow:\n\
         \x20 - step: agent\n\
         \x20   tool:\n\
         \x20     kind: agent\n\
         \x20     tools:\n\
         \x20       - mcp: kubernetes\n\
         \x20       - mcp: team/x\n\
         \x20       - mcp: mcp/ok\n\
         \x20       - playbook: gmail/list_unread.yaml\n\
         \x20       - playbook: lib/other.YML\n\
         \x20 - step: logical_server\n\
         \x20   tool: { kind: mcp, server: kubernetes }\n\
         \x20 - step: child_file\n\
         \x20   tool: { kind: playbook, path: lib/child.yaml }\n\
         \x20 - step: child_file_selector\n\
         \x20   tool: { kind: playbook, path: \"lib/child.yml@2\" }\n\
         \x20 - step: peer_file\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/child.yaml\" }\n",
    );
    assert_eq!(paths(&x), ["mcp/ok"]);
    assert_eq!(
        x.dependencies[0].location,
        "workflow step \"agent\", tools[2].mcp"
    );
    // `mcp: team/x` looks like a path but is not `mcp/…`: a candidate and ambiguous.
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 7,
            emitted: 1,
            ambiguous: 6,
            ..Default::default()
        }
    );
}

/// `args.version` / `args.digest` are read when `args` names the child, with the
/// top-level rule: one place → that selector; both, equal → one; both, different →
/// ambiguous. When only the top level names the child, `args` is workload.
#[test]
fn args_selectors_follow_the_top_level_rule() {
    let x = inline(&format!(
        "workflow:\n\
         \x20 - step: args_version\n\
         \x20   tool: {{ kind: playbook, args: {{ path: lib/a, version: 3 }} }}\n\
         \x20 - step: both_agree\n\
         \x20   tool: {{ kind: playbook, version: 3, args: {{ path: lib/b, version: \"3\" }} }}\n\
         \x20 - step: args_digest\n\
         \x20   tool: {{ kind: playbook, args: {{ path: lib/c, digest: \"sha256:{D64}\" }} }}\n\
         \x20 - step: both_differ\n\
         \x20   tool: {{ kind: playbook, version: 2, args: {{ path: lib/d, version: 3 }} }}\n\
         \x20 - step: digests_differ\n\
         \x20   tool: {{ kind: playbook, digest: \"sha256:{D64}\", args: {{ path: lib/e, digest: \"sha256:ab\" }} }}\n\
         \x20 - step: args_two_selectors\n\
         \x20   tool: {{ kind: playbook, args: {{ path: lib/f, version: 1, digest: \"sha256:{D64}\" }} }}\n\
         \x20 - step: version_and_args_digest\n\
         \x20   tool: {{ kind: playbook, version: 1, args: {{ path: lib/g, digest: \"sha256:{D64}\" }} }}\n\
         \x20 - step: workload_only\n\
         \x20   tool: {{ kind: playbook, path: lib/h, args: {{ version: 9 }} }}\n"
    ));
    let got: Vec<(&str, Constraint, &str)> = x
        .dependencies
        .iter()
        .map(|d| {
            (
                d.path.as_str(),
                d.spec.constraint.clone(),
                d.location.as_str(),
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "lib/a",
                Constraint::Revision(3),
                "workflow step \"args_version\", args.path"
            ),
            (
                "lib/b",
                Constraint::Revision(3),
                "workflow step \"both_agree\", args.path"
            ),
            (
                "lib/c",
                digest(),
                "workflow step \"args_digest\", args.path"
            ),
            (
                "lib/h",
                Constraint::Any,
                "workflow step \"workload_only\", path"
            ),
        ]
    );
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 8,
            emitted: 4,
            ambiguous: 4,
            ..Default::default()
        }
    );
}

/// A credential alias whose **original** scalar contains `://`, `:` or whitespace
/// (leading, trailing, a tab, a newline) looks like a connection string or a pasted
/// secret: never emitted (never trimmed into a plain name), counted in
/// `credential_rejected`, and its text never reaches the output. Same rule for a
/// tool's `auth` and for `keychain[]`; a blank alias names nothing and is not a
/// candidate.
#[test]
fn a_credential_alias_that_is_not_a_plain_name_is_rejected() {
    let x = inline(
        "keychain:\n\
         \x20 - name: dsn\n\
         \x20   credential: \"postgres://u:SECRET-VALUE-NEVER-COPIED@db/x\"\n\
         \x20 - name: pair\n\
         \x20   auth: \"svc:SECRET-VALUE-NEVER-COPIED\"\n\
         \x20 - name: pasted\n\
         \x20   credential: \"Bearer SECRET-VALUE-NEVER-COPIED\"\n\
         \x20 - name: ok\n\
         \x20   credential: pg_ok\n\
         \x20 - name: padded\n\
         \x20   credential: \" hunter2 \"\n\
         \x20 - name: tabbed\n\
         \x20   auth: \"hunter2\\tx\"\n\
         \x20 - name: newline\n\
         \x20   credential: \"hunter2\\n\"\n\
         workflow:\n\
         \x20 - step: tool_dsn\n\
         \x20   tool: { kind: postgres, auth: \"mysql://root:SECRET-VALUE-NEVER-COPIED@h\" }\n\
         \x20 - step: tool_padded\n\
         \x20   tool: { kind: postgres, auth: \"  pg_ok  \" }\n\
         \x20 - step: tool_leading_space\n\
         \x20   tool: { kind: postgres, auth: \" hunter2\" }\n\
         \x20 - step: tool_trailing_tab\n\
         \x20   tool: { kind: postgres, auth: \"hunter2\\t\" }\n\
         \x20 - step: tool_leading_newline\n\
         \x20   tool: { kind: postgres, auth: \"\\nhunter2\" }\n\
         \x20 - step: tool_plain\n\
         \x20   tool: { kind: postgres, auth: pg_ok }\n\
         \x20 - step: tool_blank\n\
         \x20   tool: { kind: postgres, auth: \"   \" }\n",
    );
    let got: Vec<(&str, &str)> = x
        .dependencies
        .iter()
        .map(|d| (d.path.as_str(), d.location.as_str()))
        .collect();
    assert_eq!(got, [("pg_ok", "keychain[3].credential")]);
    let mut rendered = format!("{x:?}");
    for d in &x.dependencies {
        rendered.push_str(&serde_json::to_string(&d.spec).expect("serialize"));
    }
    for bad in [
        "SECRET-VALUE",
        "postgres://",
        "mysql://",
        "Bearer",
        "hunter2",
    ] {
        assert!(!rendered.contains(bad), "{bad:?} reached the output");
    }
    // keychain: 7 candidates (1 emitted, 6 rejected); tools: 6 candidates (`tool_plain`
    // collapses into `keychain[3]`, 5 rejected); `tool_blank` is not a candidate.
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 13,
            emitted: 1,
            credential_rejected: 11,
            duplicates_collapsed: 1,
            ..Default::default()
        }
    );
    assert_eq!(x.counts.skipped(), 12);
}

/// A literal alias with no `://`, `:` or whitespace that `CredentialRef::alias`
/// still refuses as inline secret material — a JWT, a `token=…` pair, a PEM marker —
/// is `credential_rejected` too, in a tool's `auth` and in `keychain[]`, and its text
/// never reaches the output (review round 6).
#[test]
fn a_secret_shaped_credential_alias_is_rejected_and_never_copied() {
    const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz";
    let x = inline(&format!(
        "keychain:\n\
         \x20 - name: jwt\n\
         \x20   credential: \"{JWT}\"\n\
         \x20 - name: kv\n\
         \x20   auth: \"token=abc\"\n\
         \x20 - name: pem\n\
         \x20   credential: \"-----BEGIN-----PEMBODY\"\n\
         \x20 - name: ok\n\
         \x20   credential: pg_ok\n\
         workflow:\n\
         \x20 - step: tool_jwt\n\
         \x20   tool: {{ kind: postgres, auth: \"{JWT}\" }}\n\
         \x20 - step: tool_kv\n\
         \x20   tool: {{ kind: postgres, auth: \"token=abc\" }}\n\
         \x20 - step: tool_pem\n\
         \x20   tool: {{ kind: postgres, auth: \"-----BEGIN-----PEMBODY\" }}\n\
         \x20 - step: tool_plain\n\
         \x20   tool: {{ kind: postgres, auth: pg_tool }}\n"
    ));
    let got: Vec<(&str, &str)> = x
        .dependencies
        .iter()
        .map(|d| (d.path.as_str(), d.location.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("pg_ok", "keychain[3].credential"),
            ("pg_tool", "workflow step \"tool_plain\", auth"),
        ]
    );
    let mut rendered = format!("{x:?}");
    for d in &x.dependencies {
        rendered.push_str(&serde_json::to_string(&d.spec).expect("serialize"));
    }
    for bad in [
        "eyJhbGci",
        "c2lnbmF0dXJl",
        "token=abc",
        "-----BEGIN",
        "PEMBODY",
    ] {
        assert!(!rendered.contains(bad), "{bad:?} reached the output");
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 8,
            emitted: 2,
            credential_rejected: 6,
            ..Default::default()
        }
    );
}

/// A literal MCP `server:` / `tools[].mcp` that is not `mcp/…`, not a `noetl://`
/// peer and not templated: a bare logical name is not a candidate, but one that
/// looks like a URI or a path (`://`, a leading `/`, any `/`) is a candidate and
/// ambiguous, never silently dropped (review round 6).
#[test]
fn a_uri_or_path_looking_mcp_literal_is_ambiguous_and_a_logical_name_is_not() {
    let x = inline(
        "workflow:\n\
         \x20 - step: logical\n\
         \x20   tool: { kind: mcp, server: ollama }\n\
         \x20 - step: uri\n\
         \x20   tool: { kind: mcp, server: \"https://mcp.example/srv\" }\n\
         \x20 - step: abs_path\n\
         \x20   tool: { kind: mcp, server: /srv/mcp }\n\
         \x20 - step: rel_path\n\
         \x20   tool: { kind: mcp, server: team/kubernetes }\n\
         \x20 - step: catalog_logical\n\
         \x20   tool: { kind: mcp, server: \"catalog://kubernetes\" }\n\
         \x20 - step: ok\n\
         \x20   tool: { kind: mcp, server: mcp/ok }\n\
         \x20 - step: agent\n\
         \x20   tool:\n\
         \x20     kind: agent\n\
         \x20     tools:\n\
         \x20       - mcp: kubernetes\n\
         \x20       - mcp: \"http://h/mcp\"\n\
         \x20       - mcp: /abs\n\
         \x20       - mcp: team/x\n",
    );
    assert_eq!(paths(&x), ["mcp/ok"]);
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 8,
            emitted: 1,
            ambiguous: 7,
            ..Default::default()
        }
    );
}

/// A scheme-shaped MCP literal with no `/` (`mcp:foo`, `urn:x`) looks like a
/// reference too: a candidate and ambiguous, never dropped as a logical name
/// (review round 7).
#[test]
fn a_colon_in_an_mcp_literal_is_ambiguous() {
    let x = inline(
        "workflow:\n\
         \x20 - step: scheme\n\
         \x20   tool: { kind: mcp, server: \"mcp:foo\" }\n\
         \x20 - step: urn\n\
         \x20   tool: { kind: mcp, server: \"urn:x\" }\n\
         \x20 - step: logical\n\
         \x20   tool: { kind: mcp, server: kubernetes }\n\
         \x20 - step: agent\n\
         \x20   tool: { kind: agent, tools: [ { mcp: \"mcp:bar\" }, { mcp: ollama } ] }\n",
    );
    assert!(x.dependencies.is_empty());
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 3,
            ambiguous: 3,
            ..Default::default()
        }
    );
}

/// A `noetl://` peer whose authority holds userinfo (`@` or `:`), literal or
/// templated, as a child playbook path or an agent `tools[].playbook`, is ambiguous
/// and never emitted: no part of the credential reaches the output. An `@` in the
/// authority is userinfo, never an inline selector (review round 7).
#[test]
fn a_peer_with_userinfo_is_ambiguous_and_never_copied() {
    let x = inline(
        "workflow:\n\
         \x20 - step: literal_userpass\n\
         \x20   tool: { kind: playbook, path: \"noetl://admin:hunter2@peer/lib/child\" }\n\
         \x20 - step: literal_user\n\
         \x20   tool: { kind: playbook, path: \"noetl://hunter2@peer/lib/child\" }\n\
         \x20 - step: literal_port\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer:hunter2/lib/child\" }\n\
         \x20 - step: selector_no_path\n\
         \x20   tool: { kind: playbook, path: \"noetl://hunter2@3\" }\n\
         \x20 - step: encoded\n\
         \x20   tool: { kind: playbook, path: \"noetl://admin%3Ahunter2%40peer/lib/child\" }\n\
         \x20 - step: credential_key\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/token=hunter2\" }\n\
         \x20 - step: templated_userpass\n\
         \x20   tool: { kind: playbook, path: \"noetl://admin:hunter2@{{ peer }}/lib/child\" }\n\
         \x20 - step: templated_path\n\
         \x20   tool: { kind: playbook, path: \"noetl://admin:hunter2@peer/lib/{{ x }}\" }\n\
         \x20 - step: templated_in_braces\n\
         \x20   tool: { kind: playbook, path: \"noetl://{{ 'admin:hunter2@peer' }}/lib/a\" }\n\
         \x20 - step: field\n\
         \x20   tool: { kind: playbook, path: \"noetl://admin:hunter2@peer/lib/child\", version: \"{{ v }}\" }\n\
         \x20 - step: agent\n\
         \x20   tool:\n\
         \x20     kind: agent\n\
         \x20     tools:\n\
         \x20       - playbook: \"noetl://admin:hunter2@peer/lib/a\"\n\
         \x20       - playbook: \"noetl://admin:hunter2@{{ peer }}/lib/b\"\n\
         \x20       - playbook: \"noetl://peer/lib/ok\"\n\
         \x20 - step: ok\n\
         \x20   tool: { kind: playbook, path: \"noetl://{{ peer }}/lib/ok\" }\n",
    );
    assert_eq!(
        paths(&x),
        ["noetl://peer/lib/ok", "noetl://{{ peer }}/lib/ok"]
    );
    let mut rendered = format!("{x:?}");
    for d in &x.dependencies {
        rendered.push_str(&serde_json::to_string(&d.spec).expect("serialize"));
    }
    for bad in ["hunter2", "admin"] {
        assert!(!rendered.contains(bad), "{bad:?} reached the output");
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 14,
            emitted: 2,
            templated: 1,
            ambiguous: 12,
            ..Default::default()
        }
    );
}

/// The emission gate (review round 9): in every arm, literal and templated, a
/// dependency whose recorded path or location carries credential material (a
/// credential `key=value`, a query `?` / `&` outside a literal catalog path, a nested
/// URI after the leading scheme, percent-encoded or not) is never emitted: ambiguous, or
/// `credential_rejected` for a credential. Ordinary templated paths pass.
#[test]
fn the_emission_gate_refuses_credential_material_in_every_arm() {
    let x = inline(
        "workflow:\n\
         \x20 - step: literal_key\n\
         \x20   tool: { kind: playbook, path: \"lib/token=hunter2\" }\n\
         \x20 - step: templated_query\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}?token=hunter2\" }\n\
         \x20 - step: templated_version\n\
         \x20   tool: { kind: playbook, path: lib/a, version: \"{{ v }}&sig=hunter2\" }\n\
         \x20 - step: nested_literal\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/https://admin:hunter2@host/x\" }\n\
         \x20 - step: nested_templated\n\
         \x20   tool: { kind: playbook, path: \"noetl://{{ p }}/lib/https://admin:hunter2@host/x\" }\n\
         \x20 - step: nested_encoded\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/https%3A%2F%2Fadmin%3Ahunter2%40host/x\" }\n\
         \x20 - step: peer_query\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/a?hunter2\" }\n\
         \x20 - step: peer_amp\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/a&hunter2\" }\n\
         \x20 - step: wasm_path\n\
         \x20   tool: { kind: wasm, plugin: { path: \"plugins/{{ x }}?token=hunter2\", version: 1 } }\n\
         \x20 - step: wasm_version\n\
         \x20   tool: { kind: wasm, plugin: { path: plugins/a, version: \"{{ v }}&sig=hunter2\" } }\n\
         \x20 - step: mcp_query\n\
         \x20   tool: { kind: mcp, server: \"mcp/{{ x }}?token=hunter2\" }\n\
         \x20 - step: mcp_version\n\
         \x20   tool: { kind: mcp, server: \"mcp/a@{{ v }}&sig=hunter2\" }\n\
         \x20 - step: agent\n\
         \x20   tool:\n\
         \x20     kind: agent\n\
         \x20     tools:\n\
         \x20       - playbook: \"noetl://peer/lib/https://admin:hunter2@host/x\"\n\
         \x20       - mcp: \"mcp/{{ x }}&sig=hunter2\"\n\
         \x20       - playbook: \"noetl://peer/lib/agent_ok\"\n\
         \x20 - step: token=hunter2\n\
         \x20   tool: { kind: playbook, path: lib/ok_location }\n\
         \x20 - step: secret=hunter2\n\
         \x20   tool: { kind: http, auth: pg_main }\n\
         \x20 - step: ok_template\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}\" }\n\
         \x20 - step: ok_template_namespace\n\
         \x20   tool: { kind: playbook, path: \"{{ a }}/b\" }\n\
         \x20 - step: ok_peer\n\
         \x20   tool: { kind: playbook, path: \"noetl://{{ peer }}/lib/ok\" }\n\
         \x20 - step: ok_credential\n\
         \x20   tool: { kind: http, auth: pg_ok }\n",
    );
    assert_eq!(
        paths(&x),
        [
            "noetl://peer/lib/agent_ok",
            "lib/{{ x }}",
            "{{ a }}/b",
            "noetl://{{ peer }}/lib/ok",
            "pg_ok",
        ]
    );
    let mut rendered = format!("{x:?}");
    for d in &x.dependencies {
        rendered.push_str(&serde_json::to_string(&d.spec).expect("serialize"));
    }
    for bad in [
        "hunter2",
        "admin",
        "sig=",
        "token=",
        "ok_location",
        "pg_main",
    ] {
        assert!(!rendered.contains(bad), "{bad:?} reached the output");
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 21,
            emitted: 5,
            templated: 3,
            ambiguous: 15,
            credential_rejected: 1,
            ..Default::default()
        }
    );
}

/// The emission gate covers locators (review round 10): a locator that
/// `Locator::parse` accepted is still not reported when its location or its raw step /
/// tool name carries a credential key (`token=…`, and exact-name keys such as
/// `api_key=…` and `pwd=…` that the formatted, quoted location hides), when its text
/// holds a nested URI (plain or percent-encoded), or when its text names an exact-name
/// key (`x_api_key=…`). Refused locators are counted in `locators_unparsed`, so the
/// locator identity holds; a harmless `https://` query is kept.
#[test]
fn the_emission_gate_refuses_credential_material_in_locators() {
    let x = inline(
        "workflow:\n\
         \x20 - step: token=hunter2\n\
         \x20   tool: { kind: python, script: { uri: \"gs://bucket-a/x.py\" } }\n\
         \x20 - step: api_key=hunter2\n\
         \x20   tool: { kind: python, script: { uri: \"gs://bucket-a/y.py\" } }\n\
         \x20 - step: named_tool\n\
         \x20   tool: { name: \"pwd=hunter2\", kind: python, script: { uri: \"gs://bucket-a/z.py\" } }\n\
         \x20 - step: nested\n\
         \x20   tool: { kind: transfer, source: \"https://data.example.com/x?next=https://admin:hunter2@host/x\" }\n\
         \x20 - step: nested_encoded\n\
         \x20   tool: { kind: transfer, source: \"https://data.example.com/x?next=https%3A%2F%2Fadmin%3Ahunter2%40host%2Fx\" }\n\
         \x20 - step: exact_key\n\
         \x20   tool: { kind: transfer, source: \"gs://bucket-a/dir/x_api_key=hunter2/f.csv\" }\n\
         \x20 - step: ok\n\
         \x20   tool: { kind: transfer, source: \"gs://bucket-a/ok.csv\", target: \"https://data.example.com/x?view=full\" }\n",
    );
    let texts: Vec<&str> = x.locators.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert_eq!(texts[0], "gs://bucket-a/ok.csv");
    assert_eq!(texts[1], "https://data.example.com/x?view=full");
    let rendered = format!("{x:?}");
    for bad in ["hunter2", "admin", "token=", "api_key", "pwd=", "%3A"] {
        assert!(!rendered.contains(bad), "{bad:?} reached the output");
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            locator_candidates: 8,
            locators: 2,
            locators_unparsed: 6,
            ..Default::default()
        }
    );
}

/// Exact-name credential keys (`api_key`, `sig`, `pwd`, `bearer`) are caught where a
/// whole-text check misses them (review round 10): in a step or tool name, which the
/// location quotes (`workflow step "api_key=hunter2"` reads as the key
/// `workflow step "api_key`), and right after a template's `}}`
/// (`lib/{{ x }}_api_key=…` reads as the key `{{ x }}_api_key`). The braces are
/// separators, so a non-credential key next to them (`lib/{{ x }}_view=full`) passes.
#[test]
fn the_emission_gate_catches_exact_name_keys_in_names_and_next_to_templates() {
    let x = inline(
        "workflow:\n\
         \x20 - step: api_key=hunter2\n\
         \x20   tool: { kind: playbook, path: lib/a1 }\n\
         \x20 - step: s\n\
         \x20   tool: { name: \"sig=hunter2\", kind: playbook, path: lib/a2 }\n\
         \x20 - step: pwd=hunter2\n\
         \x20   tool: { kind: http, auth: pg_named }\n\
         \x20 - step: templated_api_key\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}_api_key=hunter2\" }\n\
         \x20 - step: templated_pwd\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}pwd=hunter2\" }\n\
         \x20 - step: templated_bearer\n\
         \x20   tool: { kind: wasm, plugin: { path: \"plugins/{{ x }}-bearer=hunter2\", version: 1 } }\n\
         \x20 - step: ok\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}_view=full\" }\n",
    );
    assert_eq!(paths(&x), ["lib/{{ x }}_view=full"]);
    let rendered = format!("{x:?}");
    for bad in [
        "hunter2", "api_key", "sig=", "pwd", "bearer", "pg_named", "lib/a1", "lib/a2",
    ] {
        assert!(!rendered.contains(bad), "{bad:?} reached the output");
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 7,
            emitted: 1,
            templated: 1,
            ambiguous: 5,
            credential_rejected: 1,
            ..Default::default()
        }
    );
}

/// `?` and `&` are refused only where they could hide something (review round 10):
/// a **literal** valid catalog path may carry them (`lib/report?view=full`,
/// `plugins/a&b`), while a credential-shaped query (`?token=`, an exact-name
/// `?x_api_key=`, the query-only `?key=`), a nested URI, a templated path and a peer
/// with `?` / `&` are ambiguous.
#[test]
fn query_characters_pass_only_in_a_literal_catalog_path_without_credential_keys() {
    let x = inline(
        "workflow:\n\
         \x20 - step: query_ok\n\
         \x20   tool: { kind: playbook, path: \"lib/report?view=full\" }\n\
         \x20 - step: amp_ok\n\
         \x20   tool: { kind: wasm, plugin: { path: \"plugins/a&b\", version: 1 } }\n\
         \x20 - step: query_token\n\
         \x20   tool: { kind: playbook, path: \"lib/report?token=hunter2\" }\n\
         \x20 - step: query_api_key\n\
         \x20   tool: { kind: playbook, path: \"lib/report?x_api_key=hunter2\" }\n\
         \x20 - step: query_key\n\
         \x20   tool: { kind: playbook, path: \"lib/report?key=hunter2\" }\n\
         \x20 - step: query_nested\n\
         \x20   tool: { kind: playbook, path: \"lib/report?next=https://admin:hunter2@host/x\" }\n\
         \x20 - step: templated_query\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}?view=full\" }\n\
         \x20 - step: peer_query\n\
         \x20   tool: { kind: playbook, path: \"noetl://peer/lib/a?view=full\" }\n",
    );
    assert_eq!(paths(&x), ["lib/report?view=full", "plugins/a&b"]);
    let rendered = format!("{x:?}");
    for bad in ["hunter2", "admin", "{{ x }}?", "noetl://peer"] {
        assert!(!rendered.contains(bad), "{bad:?} reached the output");
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 8,
            emitted: 2,
            ambiguous: 6,
            ..Default::default()
        }
    );
}

/// A WASM `plugin.entry` is copied into the location (and so `spec.via`) only when
/// it is a plain identifier (ASCII `[A-Za-z0-9_.-]`, at most 64 bytes); any other
/// entry is omitted from it, and the dependency itself is unchanged (review round 7).
#[test]
fn a_wasm_entry_that_is_not_a_plain_identifier_is_omitted_from_the_location() {
    let long = "e".repeat(65);
    let x = inline(&format!(
        "workflow:\n\
         \x20 - step: plain\n\
         \x20   tool: {{ kind: wasm, plugin: {{ path: plugins/a, version: 1, entry: run_v1.main-2 }} }}\n\
         \x20 - step: control\n\
         \x20   tool: {{ kind: wasm, plugin: {{ path: plugins/b, version: 1, entry: \"run\\u0007x\" }} }}\n\
         \x20 - step: secret\n\
         \x20   tool: {{ kind: wasm, plugin: {{ path: plugins/c, version: 1, entry: \"token=hunter2\" }} }}\n\
         \x20 - step: long\n\
         \x20   tool: {{ kind: wasm, plugin: {{ path: plugins/d, version: 1, entry: {long} }} }}\n\
         \x20 - step: max\n\
         \x20   tool: {{ kind: wasm, plugin: {{ path: plugins/e, version: 1, entry: {max} }} }}\n",
        max = "m".repeat(64),
    ));
    let got: Vec<(&str, &str)> = x
        .dependencies
        .iter()
        .map(|d| (d.path.as_str(), d.location.as_str()))
        .collect();
    let max_loc = format!("workflow step \"max\", plugin entry \"{}\"", "m".repeat(64));
    assert_eq!(
        got,
        [
            (
                "plugins/a",
                "workflow step \"plain\", plugin entry \"run_v1.main-2\""
            ),
            ("plugins/b", "workflow step \"control\", plugin"),
            ("plugins/c", "workflow step \"secret\", plugin"),
            ("plugins/d", "workflow step \"long\", plugin"),
            ("plugins/e", max_loc.as_str()),
        ]
    );
    let mut rendered = format!("{x:?}");
    for d in &x.dependencies {
        rendered.push_str(&serde_json::to_string(&d.spec).expect("serialize"));
    }
    for bad in ["hunter2", "\u{7}", long.as_str()] {
        assert!(!rendered.contains(bad), "{bad:?} reached the output");
    }
}

// ----------------------------------------------------------- depth, determinism

/// A chain of nested mappings beneath `workflow`, each with a child playbook named by
/// its depth (`lib/d0` on the `workflow` value itself).
fn chain(levels: usize) -> String {
    let mut out = String::from("kind: Playbook\nmetadata:\n  path: deps/deep\nworkflow:\n");
    for d in 0..levels {
        let pad = "  ".repeat(d + 1);
        out.push_str(&format!(
            "{pad}tool: {{ kind: playbook, path: lib/d{d} }}\n{pad}n:\n"
        ));
    }
    let pad = "  ".repeat(levels + 1);
    out.push_str(&format!("{pad}leaf: true\n"));
    out
}

/// The shared walker's cap applies: a deeper branch is truncated and reported, never
/// an error.
#[test]
fn a_branch_deeper_than_the_cap_is_truncated_without_failing() {
    let x = find_dependencies(&chain(MAX_WALK_DEPTH + 6)).expect("a deep document parses");
    assert!(x.truncated);
    assert!(x.counts.accounts_for_every_candidate());
    assert_eq!(x.dependencies.len(), MAX_WALK_DEPTH + 1, "lib/d0..=lib/d64");
    let p = paths(&x);
    assert!(p.contains(&"lib/d0"));
    assert!(p.contains(&format!("lib/d{MAX_WALK_DEPTH}").as_str()));
    assert!(!p.contains(&format!("lib/d{}", MAX_WALK_DEPTH + 1).as_str()));

    let shallow = find_dependencies(&chain(MAX_WALK_DEPTH)).expect("parse");
    assert!(!shallow.truncated);
    assert_eq!(shallow.dependencies.len(), MAX_WALK_DEPTH);
}

#[test]
fn extraction_is_deterministic() {
    for (name, src) in all_fixtures() {
        let a = find_dependencies(&src).expect("parse");
        let b = find_dependencies(&src).expect("parse");
        assert_eq!(a, b, "{name}");
    }
}

#[test]
fn an_unparseable_document_is_an_error_and_a_subscription_is_not_read() {
    assert!(find_dependencies("workflow: [\n  - broken: {{{\n").is_err());
    for (name, src) in all_fixtures() {
        if name.ends_with(".subscription.yaml") {
            assert_eq!(
                find_dependencies(&src).expect("parse"),
                DependencyExtraction::default(),
                "{name}: subscription references stay Invokes/Requires"
            );
        }
    }
}

// ------------------------------------------------- what registration persists (v1)

/// ⚠ Guard for the deferred persistence decision: `find_references` — the only
/// extraction registration persists — never returns a v2 relation kind, so register
/// and ingest stay v1-only whatever `CATALOG_V2_WRITES` says.
#[test]
fn find_references_never_returns_a_v2_kind() {
    let parent = EntityRef::pinned("playbook", "a/parent", 1);
    let mut refs = 0;
    for (name, src) in all_fixtures() {
        let found = find_references(&src).unwrap_or_else(|e| panic!("{name}: {e}"));
        for f in &found {
            assert!(!f.relation.is_v2(), "{name}: {f:?}");
        }
        for r in relations_from(&parent, &found, 1_765_000_000_000_000) {
            assert!(!r.is_v2(), "{name}: {r:?}");
        }
        refs += found.len();
    }
    println!("find_references over 22 fixtures: {refs} references, 0 v2 kinds");
    assert!(refs > 0, "the corpus has references to check");
}

// ------------------------------------------------------------------ review round 3

/// A reference is read and recorded **trimmed** (§2.2: `parse_ref` trims): a padded
/// `noetl://` peer is still a `RemotePeer`, a padded template is the same target as
/// the unpadded one (one dedup key), and a padded templated field is trimmed too.
#[test]
fn whitespace_around_a_reference_is_not_part_of_it() {
    let x = inline(
        "workflow:\n\
         \x20 - step: peer\n\
         \x20   tool: { kind: playbook, path: \" noetl://p/a \" }\n\
         \x20 - step: tpl_padded\n\
         \x20   tool: { kind: playbook, path: \" {{ x }} \" }\n\
         \x20 - step: tpl\n\
         \x20   tool: { kind: playbook, path: \"{{ x }}\" }\n\
         \x20 - step: tpl_field\n\
         \x20   tool: { kind: playbook, path: \" lib/w \", version: \" {{ v }} \" }\n",
    );
    assert_eq!(paths(&x), ["noetl://p/a", "{{ x }}", "lib/w@{{ v }}"]);
    let peer = find(&x, "noetl://p/a").declared_dep().expect("a peer");
    assert!(matches!(peer.target, DepTarget::RemotePeer(_)), "{peer:?}");
    let tpl = find(&x, "{{ x }}");
    assert_eq!(tpl.location, "workflow step \"tpl_padded\", path");
    assert!(matches!(
        tpl.declared_dep().expect("a template").target,
        DepTarget::Template(_)
    ));
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 4,
            emitted: 3,
            templated: 2,
            duplicates_collapsed: 1,
            ..Default::default()
        }
    );
}

/// The `mcp/` prefilter reads the trimmed text, for `server:` and for an agent's
/// `tools[].mcp`: `" mcp/foo "` is `mcp/foo`, and a padded logical name is still not
/// a candidate.
#[test]
fn a_padded_mcp_reference_is_still_an_mcp_path() {
    let x = inline(
        "workflow:\n\
         \x20 - step: padded_server\n\
         \x20   tool: { kind: mcp, server: \" mcp/foo \" }\n\
         \x20 - step: padded_logical\n\
         \x20   tool: { kind: mcp, server: \" kubernetes \" }\n\
         \x20 - step: agent\n\
         \x20   tool: { kind: agent, tools: [ { mcp: \" mcp/bar \" }, { mcp: \" kubernetes \" } ] }\n",
    );
    assert_eq!(paths(&x), ["mcp/foo", "mcp/bar"]);
    assert_eq!(find(&x, "mcp/foo").target_type, "mcp");
    assert_eq!(find(&x, "mcp/foo").spec.role, DepRole::McpServer);
    assert_eq!(find(&x, "mcp/bar").spec.role, DepRole::AgentTool);
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 2,
            emitted: 2,
            ..Default::default()
        }
    );
}

/// A templated catalog path is checked on the fragments no rendering can change
/// (`CatalogPath` rules): a fixed namespace with a space, an empty / `.` / `..` /
/// whitespace-edged fixed segment, whitespace against a template at a segment edge,
/// a reserved character, a templated namespace whose fixed prefix is not ASCII
/// `[A-Za-z0-9_.-]`, an `mcp` target whose fixed namespace is not `mcp`. What a
/// rendering could still make canonical is emitted.
#[test]
fn a_templated_path_with_an_unavoidably_invalid_fixed_fragment_is_ambiguous() {
    let x = inline(
        "workflow:\n\
         \x20 - step: fixed_namespace_with_a_space\n\
         \x20   tool: { kind: playbook, path: \"Bad Path/{{ x }}\" }\n\
         \x20 - step: empty_segment\n\
         \x20   tool: { kind: playbook, path: \"lib//{{ x }}\" }\n\
         \x20 - step: leading_slash\n\
         \x20   tool: { kind: playbook, path: \"/lib/{{ x }}\" }\n\
         \x20 - step: trailing_slash\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}/\" }\n\
         \x20 - step: dot_dot_segment\n\
         \x20   tool: { kind: playbook, path: \"lib/../{{ x }}\" }\n\
         \x20 - step: fixed_segment_ends_with_space\n\
         \x20   tool: { kind: playbook, path: \"lib/a /{{ x }}\" }\n\
         \x20 - step: space_before_template_at_segment_start\n\
         \x20   tool: { kind: playbook, path: \"lib/ {{ x }}\" }\n\
         \x20 - step: reserved_percent\n\
         \x20   tool: { kind: playbook, path: \"lib/50%/{{ x }}\" }\n\
         \x20 - step: templated_namespace_bad_prefix\n\
         \x20   tool: { kind: playbook, path: \"my ns{{ x }}/a\" }\n\
         \x20 - step: mcp_namespace_not_mcp\n\
         \x20   tool: { kind: mcp, server: \"kube/{{ x }}\" }\n\
         \x20 - step: control_templated_namespace\n\
         \x20   tool: { kind: playbook, path: \"{{ a }}/b\" }\n\
         \x20 - step: control_fixed_namespace\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}\" }\n\
         \x20 - step: control_inner_space\n\
         \x20   tool: { kind: playbook, path: \"lib/sub dir/{{ y }}\" }\n\
         \x20 - step: control_two_templates\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ a }}-{{ b }}/c\" }\n\
         \x20 - step: control_mcp\n\
         \x20   tool: { kind: mcp, server: \"mcp/{{ s }}\" }\n",
    );
    assert_eq!(
        paths(&x),
        [
            "{{ a }}/b",
            "lib/{{ x }}",
            "lib/sub dir/{{ y }}",
            "lib/{{ a }}-{{ b }}/c",
            "mcp/{{ s }}",
        ],
        "only the controls"
    );
    assert_eq!(
        x.counts,
        DependencyCounts {
            // 15 steps: 5 controls emitted, the other 10 ambiguous.
            candidates: 15,
            emitted: 5,
            templated: 5,
            ambiguous: 10,
            ..Default::default()
        }
    );
}

/// A keychain entry's `credential` and `auth` are read in the entry's document
/// order: with `auth` first and the same alias in both, the kept location is `auth`.
#[test]
fn keychain_fields_are_read_in_document_order() {
    let x = inline(
        "keychain:\n\
         \x20 - name: k0\n\
         \x20   auth: shared\n\
         \x20   credential: shared\n\
         \x20 - name: k1\n\
         \x20   credential: c1\n\
         \x20   auth: a1\n",
    );
    assert_eq!(paths(&x), ["shared", "c1", "a1"]);
    assert_eq!(find(&x, "shared").location, "keychain[0].auth");
    assert_eq!(find(&x, "c1").location, "keychain[1].credential");
    assert_eq!(find(&x, "a1").location, "keychain[1].auth");
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 4,
            emitted: 3,
            duplicates_collapsed: 1,
            ..Default::default()
        }
    );
}

// ------------------------------------------------------------------ review round 4

/// A `noetl://` remote peer is meaningful for a `playbook` target only (a child
/// playbook, an agent `tools[].playbook`). For a WASM plugin, an MCP `server:` and an
/// agent `tools[].mcp`, a peer reference (literal or templated) and a templated
/// scheme that may render one are candidates and ambiguous.
#[test]
fn a_remote_peer_is_only_a_playbook_target() {
    let x = inline(
        "workflow:\n\
         \x20 - step: wasm_peer\n\
         \x20   tool: { kind: wasm, plugin: { path: \"noetl://p/plugins/x\", version: 1 } }\n\
         \x20 - step: wasm_templated_scheme\n\
         \x20   tool: { kind: wasm, plugin: { path: \"{{ s }}://p/plugins/x\" } }\n\
         \x20 - step: mcp_peer\n\
         \x20   tool: { kind: mcp, server: \"noetl://p/mcp/x\" }\n\
         \x20 - step: mcp_peer_templated\n\
         \x20   tool: { kind: mcp, server: \"noetl://{{ x }}\" }\n\
         \x20 - step: agent\n\
         \x20   tool: { kind: agent, tools: [ { mcp: \"noetl://p/mcp/y\" }, { playbook: \"noetl://p/lib/a\" }, { playbook: \"noetl://{{ x }}/lib/b\" } ] }\n\
         \x20 - step: control_child\n\
         \x20   tool: { kind: playbook, path: \"noetl://p/lib/c\" }\n",
    );
    assert_eq!(
        paths(&x),
        [
            "noetl://p/lib/a",
            "noetl://{{ x }}/lib/b",
            "noetl://p/lib/c"
        ],
        "only the playbook targets"
    );
    for p in ["noetl://p/lib/a", "noetl://p/lib/c"] {
        let d = find(&x, p);
        assert_eq!(d.target_type, "playbook");
        assert!(matches!(
            d.declared_dep().expect("a peer").target,
            DepTarget::RemotePeer(_)
        ));
    }
    assert_eq!(find(&x, "noetl://p/lib/a").spec.role, DepRole::AgentTool);
    assert!(find(&x, "noetl://{{ x }}/lib/b").spec.templated);
    assert_eq!(
        x.counts,
        DependencyCounts {
            // wasm 2, mcp 2, agent 3, child 1.
            candidates: 8,
            emitted: 3,
            templated: 1,
            ambiguous: 5,
            ..Default::default()
        }
    );
}

/// A templated MCP reference (`server:` and an agent's `tools[].mcp`) must be able to
/// render the `mcp/<path>` namespace: a templated first segment whose fixed prefix is
/// not a prefix of `mcp`, a fixed first segment other than `mcp`, a URI scheme
/// (literal or templated) are ambiguous. `mcp/{{ x }}` and what a rendering could
/// still make `mcp/…` are emitted.
#[test]
fn a_templated_mcp_reference_must_be_able_to_render_the_mcp_namespace() {
    let x = inline(
        "workflow:\n\
         \x20 - step: bad_head\n\
         \x20   tool: { kind: mcp, server: \"bad{{ x }}/srv\" }\n\
         \x20 - step: logical_name_prefix\n\
         \x20   tool: { kind: mcp, server: \"kubernetes-{{ env }}\" }\n\
         \x20 - step: literal_scheme\n\
         \x20   tool: { kind: mcp, server: \"gs://{{ b }}/x\" }\n\
         \x20 - step: templated_scheme\n\
         \x20   tool: { kind: mcp, server: \"{{ s }}://mcp/x\" }\n\
         \x20 - step: agent_bad_head\n\
         \x20   tool: { kind: agent, tools: [ { mcp: \"bad{{ x }}/srv\" }, { mcp: \"mcp/{{ z }}\" } ] }\n\
         \x20 - step: control_mcp\n\
         \x20   tool: { kind: mcp, server: \"mcp/{{ x }}\" }\n\
         \x20 - step: control_partial_head\n\
         \x20   tool: { kind: mcp, server: \"m{{ x }}/srv\" }\n\
         \x20 - step: control_templated_namespace\n\
         \x20   tool: { kind: mcp, server: \"{{ ns }}/srv\" }\n\
         \x20 - step: control_catalog_prefix\n\
         \x20   tool: { kind: mcp, server: \"catalog://mcp/{{ y }}\" }\n",
    );
    assert_eq!(
        paths(&x),
        [
            "mcp/{{ z }}",
            "mcp/{{ x }}",
            "m{{ x }}/srv",
            "{{ ns }}/srv",
            "mcp/{{ y }}",
        ],
        "only the controls"
    );
    assert_eq!(find(&x, "mcp/{{ z }}").spec.role, DepRole::AgentTool);
    assert_eq!(find(&x, "mcp/{{ x }}").spec.role, DepRole::McpServer);
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 10,
            emitted: 5,
            templated: 5,
            ambiguous: 5,
            ..Default::default()
        }
    );
}

/// A `://` inside `{{ … }}` is template text, not a scheme separator: the path's
/// fixed fragments are still checked. A literal `/` before a bare `://` is ambiguous.
/// Since review round 9 the emission gate refuses **any** `://` after a leading
/// scheme, inside braces too (a nested URI may carry userinfo), so
/// `lib/{{ x | default('a://b') }}` is ambiguous as well; `lib/{{ x | default('b') }}`
/// is the control.
#[test]
fn a_scheme_separator_inside_template_braces_is_not_a_scheme() {
    let x = inline(
        "workflow:\n\
         \x20 - step: bad_namespace\n\
         \x20   tool: { kind: playbook, path: \"Bad Path/{{ x | default('a://b') }}\" }\n\
         \x20 - step: mcp_bad_namespace\n\
         \x20   tool: { kind: mcp, server: \"kube/{{ x | default('a://b') }}\" }\n\
         \x20 - step: slash_before_scheme\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x }}://y\" }\n\
         \x20 - step: nested_uri_in_braces\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x | default('a://b') }}\" }\n\
         \x20 - step: control\n\
         \x20   tool: { kind: playbook, path: \"lib/{{ x | default('b') }}\" }\n",
    );
    assert_eq!(paths(&x), ["lib/{{ x | default('b') }}"]);
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 5,
            emitted: 1,
            templated: 1,
            ambiguous: 4,
            ..Default::default()
        }
    );
}

/// The top-level and `args` child targets are compared **trimmed** when both are
/// strings, as a reference is read: `" lib/a"` and `"lib/a"` are one reference (at
/// the top-level field); different targets are still one ambiguous candidate.
#[test]
fn top_level_and_args_targets_are_compared_trimmed() {
    let x = inline(
        "workflow:\n\
         \x20 - step: same\n\
         \x20   tool: { kind: playbook, path: \" lib/a\", args: { path: \"lib/a \" } }\n\
         \x20 - step: different\n\
         \x20   tool: { kind: playbook, path: \"lib/b\", args: { path: \"lib/c\" } }\n",
    );
    assert_eq!(paths(&x), ["lib/a"]);
    assert_eq!(find(&x, "lib/a").location, "workflow step \"same\", path");
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 2,
            emitted: 1,
            ambiguous: 1,
            ..Default::default()
        }
    );
}

// ------------------------------------------------------------------ review round 5

/// A templated scheme is ambiguous even for a playbook target: it may render a peer,
/// a source locator or any other scheme (`{{ s }}://p/a`, with or without a selector,
/// and `gs{{ x }}://p/a`). A peer must start with the literal `noetl://`, hold no
/// whitespace, and (when templated) have fixed fragments that can form a well-formed
/// `noetl://` source: no fixed empty authority, and a literal `#` fragment must be a
/// literal `sha256:` digest. A peer's inline `@` selector is still the peer's.
#[test]
fn a_templated_scheme_is_ambiguous_and_a_templated_peer_must_be_well_formed() {
    let x = inline(&format!(
        "workflow:\n\
         \x20 - step: templated_scheme\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ s }}}}://p/a\" }}\n\
         \x20 - step: templated_scheme_selector\n\
         \x20   tool: {{ kind: playbook, path: \"{{{{ s }}}}://p/a@2.0\" }}\n\
         \x20 - step: partly_templated_scheme\n\
         \x20   tool: {{ kind: playbook, path: \"gs{{{{ x }}}}://p/a\" }}\n\
         \x20 - step: agent_templated_scheme\n\
         \x20   tool: {{ kind: agent, tools: [ {{ playbook: \"{{{{ s }}}}://p/lib/t\" }} ] }}\n\
         \x20 - step: empty_authority\n\
         \x20   tool: {{ kind: playbook, path: \"noetl:///{{{{ x }}}}\" }}\n\
         \x20 - step: fragment_with_template\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://#sha256:{D64}{{{{ x }}}}\" }}\n\
         \x20 - step: templated_fragment\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://{{{{ peer }}}}/a#{{{{ d }}}}\" }}\n\
         \x20 - step: bad_fragment\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p/{{{{ x }}}}#sha256:zz\" }}\n\
         \x20 - step: templated_space\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p a/{{{{ x }}}}\" }}\n\
         \x20 - step: literal_space\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p a/lib/x\" }}\n\
         \x20 - step: control_templated_authority\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://{{{{ peer }}}}/lib/a\" }}\n\
         \x20 - step: control_peer_selector\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p/{{{{ x }}}}@2.0\" }}\n\
         \x20 - step: control_fragment\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p/{{{{ x }}}}#sha256:{D64}\" }}\n\
         \x20 - step: control_trimmed\n\
         \x20   tool: {{ kind: playbook, path: \" noetl://{{{{ peer }}}}/lib/b \" }}\n"
    ));
    let fragment = format!("noetl://p/{{{{ x }}}}#sha256:{D64}");
    assert_eq!(
        paths(&x),
        [
            "noetl://{{ peer }}/lib/a",
            "noetl://p/{{ x }}@2.0",
            fragment.as_str(),
            "noetl://{{ peer }}/lib/b",
        ],
        "only the controls"
    );
    for d in &x.dependencies {
        assert!(d.spec.templated, "{d:?}");
        assert_eq!(d.target_type, "playbook");
    }
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 14,
            emitted: 4,
            templated: 4,
            ambiguous: 10,
            ..Default::default()
        }
    );
}

/// A literal peer with a `#sha256:` expectation fragment plus a `version` / `digest`
/// field (literal or templated) is ambiguous: two integrity expectations that may
/// disagree, as for a catalog reference with a `#` fragment. Alone, it is a peer kept
/// verbatim. A literal selector field is not trimmed: a padded one is ambiguous.
#[test]
fn a_literal_peer_fragment_plus_a_selector_field_is_ambiguous() {
    let x = inline(&format!(
        "workflow:\n\
         \x20 - step: fragment_and_version\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p/lib/a#sha256:{D64}\", version: \"2\" }}\n\
         \x20 - step: fragment_and_digest\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p/lib/b#sha256:{D64}\", digest: \"sha256:{D64}\" }}\n\
         \x20 - step: fragment_and_templated_version\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p/lib/c#sha256:{D64}\", version: \"{{{{ v }}}}\" }}\n\
         \x20 - step: padded_version\n\
         \x20   tool: {{ kind: playbook, path: \"lib/e\", version: \" 3\" }}\n\
         \x20 - step: control\n\
         \x20   tool: {{ kind: playbook, path: \"noetl://p/lib/d#sha256:{D64}\" }}\n"
    ));
    let control = format!("noetl://p/lib/d#sha256:{D64}");
    assert_eq!(paths(&x), [control.as_str()]);
    let d = find(&x, &control);
    assert_eq!(d.spec.constraint, Constraint::Any);
    assert!(!d.spec.templated);
    assert!(matches!(
        d.declared_dep().expect("a peer").target,
        DepTarget::RemotePeer(_)
    ));
    assert_eq!(
        x.counts,
        DependencyCounts {
            candidates: 5,
            emitted: 1,
            ambiguous: 4,
            ..Default::default()
        }
    );
}

// ------------------------------------------------------------ the persisted format

/// A frozen decoder for the v1.7.0 wire shape of `DependencySpec`, `Constraint` and
/// `DepRole` (`git show v1.7.0:crates/catalog-model/src/deps/mod.rs`, tag commit
/// 02a1917), written over `serde_json::Value` by hand so the guard needs no serde
/// derive and no extra dev-dependency, and so it cannot drift with catalog-model's
/// types:
///
/// * the spec is an object with exactly `constraint`, `role`, `optional`,
///   `templated`, `via` (a missing or extra key is an error: v1.7.0's
///   `deny_unknown_fields`); `optional` / `templated` are booleans, `via` a string,
///   `role` one of the eight v1.7.0 snake_case names;
/// * `constraint` is the string `"any"` or an object with exactly one of
///   `revision` (an integer fitting `u32`), `semver`, `tag` (strings) or `digest`
///   (a string `catalog_model::Digest::parse` accepts, in its pinned text form).
///
/// The semver range grammar itself is owned by catalog-model (it is `semver`'s
/// `VersionReq`): a `semver` string is accepted when the current reader decodes it
/// **and** re-encodes it to the same text, so a range the current reader would
/// normalise (and v1.7.0 might read differently) is refused.
///
/// Duplicate keys, which a `serde_json::Value` collapses, are refused by additionally
/// requiring the current derived reader to accept the bytes ([`frozen_v1_7_0::decode`]);
/// that can only make the guard stricter, never more lenient.
///
/// [`frozen_v1_7_0::encode`] writes the fields back in v1.7.0's declaration order.
mod frozen_v1_7_0 {
    use serde_json::{Map, Value};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct DependencySpec {
        pub constraint: Constraint,
        pub role: &'static str,
        pub optional: bool,
        pub templated: bool,
        pub via: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Constraint {
        Any,
        Revision(u32),
        Semver(String),
        Tag(String),
        Digest(String),
    }

    const ROLES: [&str; 8] = [
        "child_playbook",
        "wasm_plugin",
        "mcp_server",
        "agent_tool",
        "bundle",
        "dataset",
        "credential",
        "tool_kind",
    ];
    const FIELDS: [&str; 5] = ["constraint", "role", "optional", "templated", "via"];

    fn field<'a>(o: &'a Map<String, Value>, k: &str) -> Result<&'a Value, String> {
        o.get(k).ok_or_else(|| format!("missing field `{k}`"))
    }

    fn string(v: &Value, what: &str) -> Result<String, String> {
        v.as_str()
            .map(str::to_string)
            .ok_or_else(|| format!("`{what}`: expected a string, got {v}"))
    }

    fn boolean(v: &Value, what: &str) -> Result<bool, String> {
        v.as_bool()
            .ok_or_else(|| format!("`{what}`: expected a boolean, got {v}"))
    }

    fn constraint(v: &Value) -> Result<Constraint, String> {
        if v.as_str() == Some("any") {
            return Ok(Constraint::Any);
        }
        let o = v
            .as_object()
            .filter(|o| o.len() == 1)
            .ok_or_else(|| format!("constraint: expected \"any\" or a one-key object, got {v}"))?;
        let (k, inner) = o.iter().next().expect("one key");
        match k.as_str() {
            "revision" => inner
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .map(Constraint::Revision)
                .ok_or_else(|| format!("revision: expected a u32, got {inner}")),
            "semver" => {
                let s = string(inner, "semver")?;
                let current: catalog_model::Constraint =
                    serde_json::from_value(v.clone()).map_err(|e| format!("semver {s:?}: {e}"))?;
                match serde_json::to_value(&current) {
                    Ok(back) if back == *v => Ok(Constraint::Semver(s)),
                    _ => Err(format!("semver {s:?}: not in its canonical text form")),
                }
            }
            "tag" => string(inner, "tag").map(Constraint::Tag),
            "digest" => {
                let s = string(inner, "digest")?;
                match catalog_model::Digest::parse(&s) {
                    Ok(d) if d.to_string() == s => Ok(Constraint::Digest(s)),
                    _ => Err(format!("digest {s:?}: not a pinned digest text")),
                }
            }
            other => Err(format!("constraint: unknown variant `{other}`")),
        }
    }

    /// Decode one spec from its JSON text.
    ///
    /// **Duplicate keys.** `serde_json::Value` keeps the last of two equal keys, so
    /// the `Value` pass below cannot see them; v1.7.0's derived `Deserialize` refused
    /// them (a derived struct visitor fails with "duplicate field" on a second
    /// occurrence, and an externally tagged enum read from an object takes exactly one
    /// entry, so a second constraint key is an error). The bytes must therefore also
    /// decode with the **current** `catalog_model::DependencySpec`, which has the same
    /// plain derives (no `flatten`, `deny_unknown_fields`) and so refuses duplicate
    /// top-level and constraint keys the same way. It is an extra requirement on top
    /// of the frozen checks, never a substitute for them.
    pub fn decode(json: &str) -> Result<DependencySpec, String> {
        serde_json::from_str::<catalog_model::DependencySpec>(json)
            .map_err(|e| format!("the derived reader refuses it: {e}"))?;
        let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
        let o = v.as_object().ok_or("expected an object")?;
        if let Some(k) = o.keys().find(|k| !FIELDS.contains(&k.as_str())) {
            return Err(format!("unknown field `{k}`"));
        }
        let role = string(field(o, "role")?, "role")?;
        let role = *ROLES
            .iter()
            .find(|r| **r == role)
            .ok_or_else(|| format!("role: unknown variant `{role}`"))?;
        Ok(DependencySpec {
            constraint: constraint(field(o, "constraint")?)?,
            role,
            optional: boolean(field(o, "optional")?, "optional")?,
            templated: boolean(field(o, "templated")?, "templated")?,
            via: string(field(o, "via")?, "via")?,
        })
    }

    /// Encode in v1.7.0's field order (what its derived `Serialize` wrote).
    pub fn encode(s: &DependencySpec) -> String {
        let q = |t: &str| serde_json::to_string(t).expect("a string");
        let constraint = match &s.constraint {
            Constraint::Any => q("any"),
            Constraint::Revision(n) => format!(r#"{{"revision":{n}}}"#),
            Constraint::Semver(t) => format!(r#"{{"semver":{}}}"#, q(t)),
            Constraint::Tag(t) => format!(r#"{{"tag":{}}}"#, q(t)),
            Constraint::Digest(t) => format!(r#"{{"digest":{}}}"#, q(t)),
        };
        format!(
            r#"{{"constraint":{constraint},"role":{},"optional":{},"templated":{},"via":{}}}"#,
            q(s.role),
            s.optional,
            s.templated,
            q(&s.via)
        )
    }
}

/// The frozen v1.7.0 decoder is strict: it refuses what v1.7.0's derived
/// `Deserialize` (with `deny_unknown_fields`) refused, so the round-trip guard below
/// cannot pass by being lenient.
#[test]
fn the_frozen_v1_7_0_decoder_is_strict() {
    let ok = r#"{"constraint":{"revision":3},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#;
    let spec = frozen_v1_7_0::decode(ok).expect("the control decodes");
    assert_eq!(frozen_v1_7_0::encode(&spec), ok);
    for (why, bad) in [
        (
            "an extra field",
            r#"{"constraint":"any","role":"child_playbook","optional":false,"templated":false,"via":"v","extra":1}"#,
        ),
        (
            "a missing field",
            r#"{"constraint":"any","role":"child_playbook","optional":false,"templated":false}"#,
        ),
        (
            "an unknown role",
            r#"{"constraint":"any","role":"plugin","optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "an unknown constraint key",
            r#"{"constraint":{"range":"^1"},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "a negative revision",
            r#"{"constraint":{"revision":-1},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "a revision past u32",
            r#"{"constraint":{"revision":4294967296},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "two constraint keys",
            r#"{"constraint":{"revision":1,"tag":"t"},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "a non-boolean optional",
            r#"{"constraint":"any","role":"child_playbook","optional":"no","templated":false,"via":"v"}"#,
        ),
        (
            "a bad digest",
            r#"{"constraint":{"digest":"sha256:AB"},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "an invalid semver range",
            r#"{"constraint":{"semver":"not a range"},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
        // Duplicate keys: `serde_json::Value` would silently keep the last one.
        (
            "a duplicate top-level key with different values",
            r#"{"constraint":"any","role":"child_playbook","optional":false,"templated":false,"via":"v","via":"w"}"#,
        ),
        (
            "a duplicate top-level key with equal values",
            r#"{"constraint":"any","role":"child_playbook","optional":false,"optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "a duplicate constraint field of different shapes",
            r#"{"constraint":"any","constraint":{"revision":3},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "a duplicate key inside the constraint",
            r#"{"constraint":{"revision":1,"revision":2},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
        (
            "a duplicate key inside the constraint with equal values",
            r#"{"constraint":{"tag":"t","tag":"t"},"role":"child_playbook","optional":false,"templated":false,"via":"v"}"#,
        ),
    ] {
        assert!(
            serde_json::from_str::<serde_json::Value>(bad).is_ok(),
            "{why}: well-formed JSON, so only the decoder's own rules refuse it"
        );
        assert!(
            frozen_v1_7_0::decode(bad).is_err(),
            "the frozen decoder must refuse {why}: {bad}"
        );
    }
}

/// No new persisted type, field or variant: every emitted `DependencySpec` has the
/// pinned five-field wire form, round-trips, and decodes (and re-encodes to the same
/// bytes) with the frozen v1.7.0 decoder, which refuses unknown fields.
#[test]
fn every_emitted_spec_has_the_pinned_wire_form_and_round_trips() {
    let x = extract("synthetic_child_constraints.yaml");
    assert_eq!(
        serde_json::to_string(&find(&x, "lib/rev_int").spec).unwrap(),
        r#"{"constraint":{"revision":3},"role":"child_playbook","optional":false,"templated":false,"via":"workflow step \"revision_int\", path"}"#
    );

    let mut specs = 0;
    for (name, src) in all_fixtures() {
        for d in find_dependencies(&src).expect("parse").dependencies {
            assert_well_formed(&d);
            let bytes = serde_json::to_string(&d.spec).expect("serialize");
            let v: serde_json::Value = serde_json::from_str(&bytes).expect("json");
            let mut keys: Vec<&str> = v
                .as_object()
                .expect("an object")
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort_unstable();
            assert_eq!(
                keys,
                ["constraint", "optional", "role", "templated", "via"],
                "{name}: exactly the five pinned fields: {bytes}"
            );
            let back: catalog_model::DependencySpec =
                serde_json::from_str(&bytes).expect("current reader");
            assert_eq!(back, d.spec, "{name}: round trip");
            let old = frozen_v1_7_0::decode(&bytes)
                .unwrap_or_else(|e| panic!("{name}: v1.7.0 must read {bytes}: {e}"));
            assert_eq!(
                frozen_v1_7_0::encode(&old),
                bytes,
                "{name}: v1.7.0 re-encodes the same bytes"
            );
            specs += 1;
        }
    }
    println!("{specs} emitted specs decoded by the frozen v1.7.0 decoder");
    assert_eq!(specs, 33);
}

// ------------------------------------------------------------------------ corpus

/// **The corpus, with its denominators printed** (Phase 3 exit criterion: "the
/// dependency edge count is printed with its denominator"). Exact, so any change in
/// what an arm reads is a visible diff.
#[test]
fn the_corpus_counts_are_exact() {
    let mut files = yaml_files(&pr16_fixtures());
    files.extend(yaml_files(&dep_fixtures()));
    let total = files.len();
    let mut parsed = 0;
    let mut sum = DependencyCounts::default();
    let mut by_role: BTreeMap<String, usize> = BTreeMap::new();
    let mut templated_by_role: BTreeMap<String, usize> = BTreeMap::new();
    let mut truncated = 0;
    for p in &files {
        let src = std::fs::read_to_string(p).expect("read");
        let x = find_dependencies(&src)
            .unwrap_or_else(|e| panic!("{} failed to parse: {e}", p.display()));
        parsed += 1;
        assert!(x.counts.accounts_for_every_candidate(), "{}", p.display());
        truncated += usize::from(x.truncated);
        for d in &x.dependencies {
            *by_role.entry(format!("{:?}", d.spec.role)).or_default() += 1;
            if d.spec.templated {
                *templated_by_role
                    .entry(format!("{:?}", d.spec.role))
                    .or_default() += 1;
            }
        }
        let c = x.counts;
        println!(
            "  {}: candidates={} emitted={} (templated {}) ambiguous={} catalog_id_unmapped={} \
             credential_templated={} credential_rejected={} collapsed={} conflicting={} | \
             locators {}/{}",
            p.file_name().unwrap_or_default().to_string_lossy(),
            c.candidates,
            c.emitted,
            c.templated,
            c.ambiguous,
            c.catalog_id_unmapped,
            c.credential_templated,
            c.credential_rejected,
            c.duplicates_collapsed,
            c.conflicting_dropped,
            c.locators,
            c.locator_candidates,
        );
        sum.accumulate(&c);
    }
    println!(
        "corpus: files parsed {parsed}/{total} | truncated {truncated} | dependency \
         candidates {} -> emitted {} + ambiguous {} + catalog_id_unmapped {} + \
         credential_templated {} + credential_rejected {} + duplicates_collapsed {} + \
         conflicting_dropped {} | templated {} of {} emitted | locators {} of {} \
         candidates (templated {}, unparsed {})",
        sum.candidates,
        sum.emitted,
        sum.ambiguous,
        sum.catalog_id_unmapped,
        sum.credential_templated,
        sum.credential_rejected,
        sum.duplicates_collapsed,
        sum.conflicting_dropped,
        sum.templated,
        sum.emitted,
        sum.locators,
        sum.locator_candidates,
        sum.locators_templated,
        sum.locators_unparsed,
    );
    for (role, n) in &by_role {
        println!(
            "  role {role}: {n} of {} emitted ({} templated), of {} candidates",
            sum.emitted,
            templated_by_role.get(role).copied().unwrap_or(0),
            sum.candidates
        );
    }

    assert_eq!(
        (parsed, total),
        (22, 22),
        "6 PR 16 fixtures + 16 PR 17 fixtures"
    );
    assert_eq!(truncated, 0);
    assert!(sum.accounts_for_every_candidate());
    assert_eq!(
        sum,
        DependencyCounts {
            candidates: 67,
            emitted: 33,
            templated: 7,
            ambiguous: 15,
            catalog_id_unmapped: 3,
            credential_templated: 7,
            credential_rejected: 0,
            duplicates_collapsed: 3,
            conflicting_dropped: 6,
            locator_candidates: 10,
            locators: 6,
            locators_templated: 1,
            locators_unparsed: 3,
        }
    );
    let want: BTreeMap<String, usize> = [
        ("AgentTool", 2),
        ("ChildPlaybook", 23),
        ("Credential", 3),
        ("McpServer", 2),
        ("WasmPlugin", 3),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(by_role, want);
    let want_templated: BTreeMap<String, usize> = [
        ("AgentTool", 1),
        ("ChildPlaybook", 4),
        ("McpServer", 1),
        ("WasmPlugin", 1),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    assert_eq!(templated_by_role, want_templated);
}
