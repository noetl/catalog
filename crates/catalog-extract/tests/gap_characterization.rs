//! **Characterization tests for known gaps** (`design/unified-catalog.md` §7, roadmap
//! row 2).
//!
//! ⚠ These tests assert **current behavior, which is wrong**. They are deliberately not
//! `#[ignore]`d: each one pins today's answer so that the PR that fixes the gap has to
//! flip it on purpose, in the same diff. When one of these fails, read the comment on it
//! before "fixing" the test.

use catalog_extract::{find_attributes, find_references};

/// A playbook whose only step carries its tools in **sequence form** (`tool:` then a
/// list of tool items), as 20 of the 166 tool-bearing fixtures do.
const SEQUENCE_FORM: &str = r#"
apiVersion: noetl.io/v2
kind: Playbook
metadata:
  name: gap_sequence_form
  path: gap/sequence_form
workflow:
  - step: start
    tool:
      - name: load
        kind: postgres
        auth: gap_db_actor
        command: SELECT 1;
      - name: notify
        kind: http
        url: https://example.invalid/hook
      - name: child
        kind: playbook
        path: gap/child
"#;

fn attribute_names(src: &str) -> Vec<String> {
    let mut v: Vec<String> = find_attributes(src, 1)
        .expect("parse")
        .into_iter()
        .map(|a| a.name)
        .collect();
    v.sort();
    v
}

/// **Gap: sequence-form tools are missing from `uses_tool` / `uses_credential`.**
/// `collect_playbook_facts` reads only a mapping-form `tool:` on each top-level step, so
/// a step whose `tool:` is a list yields **no** `uses_tool.*` and **no**
/// `uses_credential.*` facts at all, even though reference extraction
/// (`find_references`) does walk the same sequence.
///
/// FLIPPED BY PR 16 ("Extraction fixes"): expected afterwards are `uses_tool.http`,
/// `uses_tool.playbook`, `uses_tool.postgres` and `uses_credential.gap_db_actor`.
#[test]
fn gap_sequence_form_tool_is_missing_from_uses_tool_facts() {
    let got = attribute_names(SEQUENCE_FORM);
    assert!(
        got.is_empty(),
        "CURRENT BEHAVIOR: a sequence-form tool yields no attributes at all; got {got:?}"
    );

    // Positive control: the reference walker does read the sequence form, so the
    // document parses and the tool list is visible to the crate. The gap is in the
    // facts collector only.
    let refs = find_references(SEQUENCE_FORM).expect("parse");
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["gap/child"]);

    // And the same tools in mapping form do produce facts, so the empty result above is
    // about the shape, not the tool kinds.
    let mapping_form = r#"
kind: Playbook
metadata:
  path: gap/mapping_form
workflow:
  - step: start
    tool:
      kind: postgres
      auth: gap_db_actor
"#;
    assert_eq!(
        attribute_names(mapping_form),
        vec![
            "uses_credential.gap_db_actor".to_string(),
            "uses_tool.postgres".to_string()
        ]
    );
}
