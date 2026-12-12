//! Property tests for the `DependsOn` payload (design/unified-catalog.md §2.6):
//! every `DependencySpec` round-trips through its persisted JSON form, inside a
//! `Relation`, and re-encodes to the same bytes.

use catalog_model::{
    Constraint, DepRole, DependencySpec, Digest, EntityRef, Provenance, Relation, RelationKind,
};
use proptest::prelude::*;

fn constraint() -> impl Strategy<Value = Constraint> {
    prop_oneof![
        Just(Constraint::Any),
        any::<u32>().prop_map(Constraint::Revision),
        (0u64..50, 0u64..50, 0u64..50, 0usize..6).prop_map(|(a, b, c, op)| {
            let text = match op {
                0 => format!("^{a}.{b}"),
                1 => format!("~{a}.{b}.{c}"),
                2 => format!("={a}.{b}.{c}"),
                3 => format!(">={a}.{b}, <{}", a + 1),
                4 => "*".to_string(),
                _ => format!("{a}.{b}.{c}"),
            };
            Constraint::Semver(text.parse().expect("generated range parses"))
        }),
        "[a-z][a-z0-9._-]{0,20}".prop_map(Constraint::Tag),
        any::<Vec<u8>>().prop_map(|b| Constraint::Digest(Digest::sha256(&b))),
    ]
}

fn role() -> impl Strategy<Value = DepRole> {
    proptest::sample::select(DepRole::ALL.to_vec())
}

fn spec() -> impl Strategy<Value = DependencySpec> {
    (
        constraint(),
        role(),
        any::<bool>(),
        any::<bool>(),
        any::<String>(),
    )
        .prop_map(
            |(constraint, role, optional, templated, via)| DependencySpec {
                constraint,
                role,
                optional,
                templated,
                via,
            },
        )
}

proptest! {
    #[test]
    fn a_dependency_spec_round_trips_and_reencodes_identically(s in spec()) {
        let bytes = serde_json::to_string(&s).unwrap();
        let back: DependencySpec = serde_json::from_str(&bytes).unwrap();
        prop_assert_eq!(&back, &s);
        prop_assert_eq!(serde_json::to_string(&back).unwrap(), bytes);
    }

    #[test]
    fn a_constraint_round_trips(c in constraint()) {
        let bytes = serde_json::to_string(&c).unwrap();
        let back: Constraint = serde_json::from_str(&bytes).unwrap();
        prop_assert_eq!(back, c);
    }

    #[test]
    fn a_depends_on_relation_round_trips(s in spec(), at in any::<i64>(), lock in any::<Vec<u8>>()) {
        let r = Relation::new(
            EntityRef::pinned("playbook", "a/b", 1),
            EntityRef::latest("playbook", "a/c"),
            RelationKind::DependsOn(s),
            Provenance::Resolved { at, lock: Digest::sha256(&lock) },
        );
        let bytes = serde_json::to_string(&r).unwrap();
        let back: Relation = serde_json::from_str(&bytes).unwrap();
        prop_assert!(back.is_v2());
        prop_assert_eq!(back, r);
    }
}
