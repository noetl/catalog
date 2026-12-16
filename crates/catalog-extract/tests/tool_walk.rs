//! **One tool walker for references and facts** (roadmap PR 16, design §4.1 "Fixes").
//!
//! Until PR 16 `uses_tool.*` / `uses_credential.*` were read from a mapping-form `tool:`
//! on each **top-level** step only, while `find_references` walked the whole tree in both
//! shapes. Both now go through one iterative, depth-capped walker, so a tool position is
//! the same thing for both: the value of a `tool:` key in any mapping beneath
//! `workflow:` — a mapping is one tool, a sequence contributes each mapping item.
//!
//! What stays out (later PRs): an agent's `tools[]` and nested `auth` beneath a tool
//! (PR 17), and any mapping that merely carries a `kind` without being a `tool:` value.

use catalog_extract::{
    find_attributes, find_references, playbook_tool_facts, ToolFacts, Via, MAX_WALK_DEPTH,
};

fn names(src: &str) -> Vec<String> {
    let mut v: Vec<String> = find_attributes(src, 1)
        .expect("parse")
        .into_iter()
        .map(|a| a.name)
        .collect();
    v.sort();
    v
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// A tool inside a nested step (an iterator's `task:` steps) is a fact of the playbook.
#[test]
fn a_tool_in_a_nested_step_is_a_fact() {
    let src = r#"
kind: Playbook
metadata:
  path: walk/nested
workflow:
  - step: outer
    tool:
      kind: iterator
      task:
        - step: inner
          tool:
            kind: postgres
            auth: nested_alias
"#;
    assert_eq!(
        names(src),
        s(&[
            "uses_credential.nested_alias",
            "uses_tool.iterator",
            "uses_tool.postgres"
        ])
    );
}

/// `case`/`when`/`then`/`else` branches and `loop` bodies are walked too, in both
/// shapes, and the facts stay a sorted, deduplicated set.
#[test]
fn case_then_else_and_loop_bodies_are_walked() {
    let src = r#"
kind: Playbook
metadata:
  path: walk/case
workflow:
  - step: route
    case:
      - when: "{{ x }}"
        then:
          - step: a
            tool:
              kind: http
              auth: http_alias
        else:
          - step: b
            tool:
              - name: b1
                kind: duckdb
              - name: b2
                kind: HTTP
  - step: each
    loop:
      in: "{{ items }}"
      body:
        tool:
          kind: python
  - step: par
    parallel:
      task_sequence:
        - tool: { kind: postgres, auth: pg_alias }
"#;
    assert_eq!(
        names(src),
        s(&[
            "uses_credential.http_alias",
            "uses_credential.pg_alias",
            "uses_tool.duckdb",
            "uses_tool.http",
            "uses_tool.postgres",
            "uses_tool.python",
        ])
    );
    let facts = playbook_tool_facts(src).expect("parse");
    assert_eq!(facts.positions, 5, "{facts:?}");
    assert!(!facts.truncated);
}

/// The sequence form carries credentials too, item by item (synthetic: the in-repo
/// fixtures' `auth:` values are all templated, so they cannot show it).
#[test]
fn a_sequence_form_credential_is_a_fact_and_templated_or_inline_ones_are_not() {
    let src = r#"
kind: Playbook
metadata:
  path: walk/seq_cred
workflow:
  - step: start
    tool:
      - name: load
        kind: postgres
        auth: "  seq_alias  "
      - name: templated
        kind: postgres
        auth: "{{ pg_auth }}"
      - name: inline
        kind: http
        auth:
          type: bearer
          token: never-catalogued
      - name: blank
        kind: http
        auth: "   "
      - not-a-mapping
"#;
    let got = names(src);
    assert_eq!(
        got,
        s(&[
            "uses_credential.seq_alias",
            "uses_tool.http",
            "uses_tool.postgres"
        ])
    );
    assert!(
        !got.iter().any(|n| n.contains("never-catalogued")),
        "an inline credential mapping is never extracted: {got:?}"
    );
    let facts = playbook_tool_facts(src).expect("parse");
    assert_eq!(
        facts.positions, 4,
        "a non-mapping sequence item is not a tool position: {facts:?}"
    );
}

/// Only a `tool:` value is a tool. A mapping that merely carries `kind`, an agent's
/// `tools[]` (PR 17) and an `auth` nested beneath a tool (PR 17) are not read.
#[test]
fn only_tool_values_are_tools_and_nested_auth_and_agent_tools_are_not_read() {
    let src = r#"
kind: Playbook
metadata:
  path: walk/negatives
workflow:
  - step: a
    args:
      kind: postgres
      auth: not_a_tool_alias
    tool:
      kind: agent
      tools:
        - kind: mcp
          auth: agent_tool_alias
      headers:
        auth: header_alias
      connection:
        auth:
          alias: nested_alias
"#;
    assert_eq!(names(src), s(&["uses_tool.agent"]));
}

/// The facts are a `kind: Playbook` fact only, exactly as before PR 16.
#[test]
fn document_kind_handling_is_unchanged() {
    let body = "workflow:\n  - step: a\n    tool:\n      - name: t\n        kind: postgres\n";
    assert_eq!(
        names(&format!("kind: Playbook\n{body}")),
        s(&["uses_tool.postgres"])
    );
    assert_eq!(
        names(&format!("kind: playbook\n{body}")),
        s(&["uses_tool.postgres"])
    );
    assert!(names(&format!("kind: Subscription\n{body}")).is_empty());
    assert!(
        names(body).is_empty(),
        "no kind: references default to playbook, facts never did"
    );
}

/// A chain of nested mappings beneath `workflow`, each carrying a tool whose kind
/// names its depth (`k0` on the `workflow` value itself).
fn chain(levels: usize) -> String {
    let mut out = String::from("kind: Playbook\nmetadata:\n  path: walk/deep\nworkflow:\n");
    for d in 0..levels {
        let pad = "  ".repeat(d + 1);
        out.push_str(&format!(
            "{pad}tool: {{ kind: k{d}, auth: a{d} }}\n{pad}n:\n"
        ));
    }
    let pad = "  ".repeat(levels + 1);
    out.push_str(&format!("{pad}leaf: true\n"));
    out
}

/// ⚠ The depth cap truncates a branch, never fails the extraction: containers down to
/// [`MAX_WALK_DEPTH`] are read, nothing beneath them is.
#[test]
fn a_branch_deeper_than_the_cap_is_truncated_without_failing() {
    assert_eq!(MAX_WALK_DEPTH, 64);
    let levels = MAX_WALK_DEPTH + 6;
    let src = chain(levels);
    let facts: ToolFacts = playbook_tool_facts(&src).expect("a deep document still parses");
    println!(
        "deep chain: {levels} levels, {} tool positions visited, truncated={}",
        facts.positions, facts.truncated
    );
    assert!(facts.truncated);
    assert_eq!(facts.positions, MAX_WALK_DEPTH + 1, "k0..=k64");
    assert!(facts.tools.contains("k0"));
    assert!(facts.tools.contains(&format!("k{MAX_WALK_DEPTH}")));
    assert!(!facts.tools.contains(&format!("k{}", MAX_WALK_DEPTH + 1)));
    assert!(facts.credentials.contains(&format!("a{MAX_WALK_DEPTH}")));

    let attrs = find_attributes(&src, 1).expect("extraction never fails on depth");
    assert_eq!(attrs.len(), 2 * (MAX_WALK_DEPTH + 1));
    find_references(&src).expect("references never fail on depth");

    // Within the cap nothing is truncated.
    let shallow = playbook_tool_facts(&chain(MAX_WALK_DEPTH)).expect("parse");
    assert!(!shallow.truncated, "{shallow:?}");
    assert_eq!(shallow.positions, MAX_WALK_DEPTH);
}

/// The reference walk keeps its step/tool text and document order (it now runs on the
/// shared walker).
#[test]
fn references_keep_their_via_text_and_document_order() {
    let src = r#"
workflow:
  - step: first
    tool:
      - name: t1
        kind: playbook
        path: c/one
      - name: t2
        kind: iterator
        task:
          - step: inner
            tool:
              kind: playbook
              path: c/two
  - step: second
    case:
      - then:
          - tool:
              kind: Playbooks
              path: c/three
    tool:
      kind: playbook
      path: c/four
"#;
    let got = find_references(src).expect("parse");
    let seen: Vec<(String, &str)> = got
        .iter()
        .map(|r| (r.via.location(), r.path.as_str()))
        .collect();
    assert_eq!(
        seen,
        vec![
            ("workflow step \"first\", tool \"t1\"".to_string(), "c/one"),
            ("workflow step \"inner\"".to_string(), "c/two"),
            ("workflow step \"second\"".to_string(), "c/four"),
            ("workflow step \"second\"".to_string(), "c/three"),
        ]
    );
    assert_eq!(
        got[0].via,
        Via::PlaybookTool {
            step: "first".into(),
            tool: Some("t1".into())
        }
    );
}

/// **The in-repo corpus, with its denominators printed** (roadmap PR 16 tests column).
///
/// Every fixture in `tests/fixtures` is walked. The counts are exact, so a change in
/// what the walker sees is a visible diff rather than a drifting floor.
#[test]
fn the_in_repo_corpus_counts_are_exact() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .expect("fixtures dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml"))
        .collect();
    files.sort();
    let total = files.len();
    let (mut parsed, mut positions, mut credentials) = (0usize, 0usize, 0usize);
    let mut tools: std::collections::BTreeSet<String> = Default::default();
    let mut per_file_tool_facts = 0usize;
    let mut tool_attrs = 0usize;
    for p in &files {
        let src = std::fs::read_to_string(p).expect("read");
        let facts = playbook_tool_facts(&src)
            .unwrap_or_else(|e| panic!("{} failed to parse: {e}", p.display()));
        parsed += 1;
        assert!(!facts.truncated, "{}", p.display());
        positions += facts.positions;
        credentials += facts.credentials.len();
        per_file_tool_facts += facts.tools.len();
        tools.extend(facts.tools.iter().cloned());
        tool_attrs += find_attributes(&src, 1)
            .expect("parse")
            .iter()
            .filter(|a| a.name.starts_with("uses_tool."))
            .count();
        println!(
            "  {}: positions={} uses_tool={:?} uses_credential={:?}",
            p.file_name().unwrap_or_default().to_string_lossy(),
            facts.positions,
            facts.tools,
            facts.credentials
        );
    }
    println!(
        "corpus: files parsed {parsed}/{total} | tool positions visited {positions} | \
         distinct uses_tool facts {} ({tools:?}) | per-file uses_tool facts \
         {per_file_tool_facts} (recorded as attributes: {tool_attrs}) | uses_credential \
         facts {credentials}",
        tools.len()
    );
    assert_eq!((parsed, total), (6, 6));
    assert_eq!(positions, 22, "6 + 11 + 5 across the three playbooks");
    assert_eq!(
        tools,
        ["duckdb", "http", "playbook", "postgres", "python"]
            .into_iter()
            .map(String::from)
            .collect()
    );
    assert_eq!(
        per_file_tool_facts, 9,
        "3 + 5 + 1 across the three playbooks"
    );
    assert_eq!(tool_attrs, per_file_tool_facts);
    assert_eq!(
        credentials, 0,
        "every in-repo auth is templated ('{{{{ pg_auth }}}}'), so the corpus has no \
         credential fact; the synthetic case above covers one"
    );
}
