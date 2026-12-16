//! **Characterization tests for known gaps** (`design/unified-catalog.md` §7, roadmap
//! row 2), now holding the flipped extract gap.
//!
//! ⚠ The `gap_*` tests assert **current behavior, which is wrong**. They are
//! deliberately not `#[ignore]`d: each one pins today's answer so that the PR that fixes
//! the gap has to flip it on purpose, in the same diff.
//!
//! No extract gaps remain in this file. Flipped so far: the sequence-form gap
//! (`gap_sequence_form_tool_is_missing_from_uses_tool_facts`), now
//! `sequence_form_tools_are_in_uses_tool_and_uses_credential_facts` (PR 16). The nested
//! and depth-cap cases live in `tool_walk.rs`. The remaining `gap_*` test lives in
//! `catalog-api`.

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

/// **Fixed (PR 16): sequence-form tools are in `uses_tool` / `uses_credential`.**
///
/// Was `gap_sequence_form_tool_is_missing_from_uses_tool_facts`: `collect_playbook_facts`
/// read only a mapping-form `tool:` on each top-level step, so this step yielded no
/// facts at all although `find_references` walked the same sequence. Both now share one
/// walker.
#[test]
fn sequence_form_tools_are_in_uses_tool_and_uses_credential_facts() {
    let got = attribute_names(SEQUENCE_FORM);
    assert_eq!(
        got,
        vec![
            "uses_credential.gap_db_actor".to_string(),
            "uses_tool.http".to_string(),
            "uses_tool.playbook".to_string(),
            "uses_tool.postgres".to_string(),
        ],
        "every sequence-form tool item contributes its kind and its scalar alias"
    );

    // The reference walker reads the same sequence (and still finds exactly the one
    // child).
    let refs = find_references(SEQUENCE_FORM).expect("parse");
    let paths: Vec<&str> = refs.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, vec!["gap/child"]);

    // And the mapping form is unchanged.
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
