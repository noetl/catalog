//! Roadmap PR 5: the ten v2 resource types are declared in `noetl_types`, next to
//! the six discovered ones, which are unchanged.

use std::collections::BTreeSet;

use catalog_model::noetl_types::V2_TYPE_NAMES;
use catalog_model::{is_known_noetl_type, noetl_resource_types, noetl_type_description};

#[test]
fn every_new_type_is_declared_and_known() {
    let types = noetl_resource_types();
    let names: BTreeSet<&str> = types.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names.len(), types.len(), "no duplicates");
    let want: BTreeSet<&str> = [
        "tool",
        "wasm_module",
        "bundle",
        "schema",
        "lock",
        "dataset",
        "artifact",
        "model",
        "publisher_key",
        "trust_policy",
    ]
    .into();
    assert_eq!(V2_TYPE_NAMES.iter().copied().collect::<BTreeSet<_>>(), want);
    for n in &want {
        assert!(names.contains(n), "{n} in noetl_resource_types()");
        assert!(is_known_noetl_type(n), "{n} known");
        assert!(
            is_known_noetl_type(&n.to_uppercase()),
            "{n} case-insensitive"
        );
        assert!(noetl_type_description(n).is_some());
        let t = types.iter().find(|t| t.name == *n).unwrap();
        assert!(t.catalogued, "{n} catalogued");
        assert!(!t.executable, "{n} is not executable");
    }
}

#[test]
fn the_six_discovered_types_are_unchanged() {
    let types = noetl_resource_types();
    let flags = |n: &str| {
        let t = types.iter().find(|t| t.name == n).expect(n);
        (t.executable, t.catalogued)
    };
    assert_eq!(flags("playbook"), (true, true));
    assert_eq!(flags("credential"), (false, true));
    assert_eq!(flags("mcp"), (false, true));
    assert_eq!(flags("agent"), (true, true));
    assert_eq!(flags("memory"), (false, true));
    assert_eq!(flags("subscription"), (true, true));
    assert_eq!(types.len(), 16);
    let first: Vec<&str> = types.iter().take(6).map(|t| t.name.as_str()).collect();
    assert_eq!(
        first,
        [
            "playbook",
            "credential",
            "mcp",
            "agent",
            "memory",
            "subscription"
        ],
        "the discovered six keep their order"
    );
}

#[test]
fn every_facade_resource_type_is_declared() {
    use catalog_model::typed::resource_types::*;
    for rt in [
        PLAYBOOK,
        TOOL,
        WASM_MODULE,
        BUNDLE,
        PUBLISHER_KEY,
        TRUST_POLICY,
    ] {
        assert!(is_known_noetl_type(rt), "{rt}");
    }
}
