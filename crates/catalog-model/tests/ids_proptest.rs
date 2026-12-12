//! Property tests for `catalog_model::ids`: every valid value renders to text that
//! parses back to the same value, and a selector's class never changes across that
//! round trip (design/unified-catalog.md §2.2, ADR-2).
//!
//! The arbitrary-string properties matter as much as the generated-value ones:
//! whatever the parser accepts — including non-canonical spellings like `@007`
//! or `catalog://a/b@latest` — must render to a canonical form that is a fixed
//! point, or two strings that mean the same reference could store differently.

use catalog_model::ids::{
    is_valid_tag_name, parse_ref, CatalogPath, CatalogRef, Digest, Revision, SourceRef,
    VersionSelector,
};
use proptest::prelude::*;

fn namespace() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_-][a-zA-Z0-9_.-]{0,11}"
}

fn segment() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_.:é日 -]{1,12}".prop_filter("not a dot segment, no edge whitespace", |s| {
        s != "." && s != ".." && !s.starts_with(' ') && !s.ends_with(' ')
    })
}

fn catalog_path() -> impl Strategy<Value = CatalogPath> {
    (namespace(), prop::collection::vec(segment(), 1..5)).prop_filter_map(
        "valid canonical path",
        |(ns, rest)| {
            let s = format!("{ns}/{}", rest.join("/"));
            CatalogPath::parse(&s).ok()
        },
    )
}

fn digest() -> impl Strategy<Value = Digest> {
    "[0-9a-f]{64}".prop_map(|h| Digest::parse(&format!("sha256:{h}")).unwrap())
}

fn semver_version() -> impl Strategy<Value = semver::Version> {
    (
        0u64..1000,
        0u64..1000,
        0u64..1000,
        prop::option::of("[a-z][a-z0-9]{0,4}(\\.[0-9]{1,3})?"),
        prop::option::of("[a-z0-9]{1,5}"),
    )
        .prop_filter_map("valid semver", |(ma, mi, pa, pre, build)| {
            let mut s = format!("{ma}.{mi}.{pa}");
            if let Some(p) = pre {
                s.push('-');
                s.push_str(&p);
            }
            if let Some(b) = build {
                s.push('+');
                s.push_str(&b);
            }
            semver::Version::parse(&s).ok()
        })
}

fn comparator() -> impl Strategy<Value = String> {
    (
        prop::sample::select(vec!["^", "~", "=", "<", "<=", ">", ">="]),
        0u64..50,
        prop::option::of((0u64..50, prop::option::of(0u64..50))),
    )
        .prop_map(|(op, ma, rest)| match rest {
            None => format!("{op}{ma}"),
            Some((mi, None)) => format!("{op}{ma}.{mi}"),
            Some((mi, Some(pa))) => format!("{op}{ma}.{mi}.{pa}"),
        })
}

fn range() -> impl Strategy<Value = semver::VersionReq> {
    prop_oneof![
        Just("*".to_string()),
        prop::collection::vec(comparator(), 1..3).prop_map(|cs| cs.join(", ")),
    ]
    .prop_filter_map(
        "a range the grammar accepts",
        |s| match VersionSelector::parse(&s) {
            Ok(VersionSelector::Range(r)) => Some(r),
            _ => None,
        },
    )
}

fn tag() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9._-]{0,15}".prop_filter("a creatable tag", |s| is_valid_tag_name(s))
}

fn selector() -> impl Strategy<Value = VersionSelector> {
    prop_oneof![
        Just(VersionSelector::Latest),
        (1u32..=u32::MAX).prop_map(|n| VersionSelector::Revision(Revision(n))),
        semver_version().prop_map(VersionSelector::Semver),
        range().prop_map(VersionSelector::Range),
        tag().prop_map(VersionSelector::Tag),
        digest().prop_map(VersionSelector::Digest),
    ]
}

fn catalog_ref() -> impl Strategy<Value = CatalogRef> {
    prop_oneof![
        3 => (catalog_path(), selector(), prop::option::of(digest())).prop_map(
            |(p, sel, expect)| {
                // A digest selector with a different expectation is not well-formed.
                let expect = match (&sel, expect) {
                    (VersionSelector::Digest(d), Some(_)) => Some(d.clone()),
                    (_, e) => e,
                };
                CatalogRef { expect, ..CatalogRef::new(p, sel) }
            }
        ),
        1 => (digest(), any::<bool>()).prop_map(|(d, with_expect)| CatalogRef {
            expect: with_expect.then(|| d.clone()),
            ..CatalogRef::bare_digest(d)
        }),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn path_round_trips(p in catalog_path()) {
        let back = CatalogPath::parse(&format!("{p}")).unwrap();
        prop_assert_eq!(&back, &p);
        prop_assert_eq!(format!("{}/{}", p.namespace(), p.rest()), p.as_str());
        let json = serde_json::to_string(&p).unwrap();
        prop_assert_eq!(serde_json::from_str::<CatalogPath>(&json).unwrap(), p);
    }

    #[test]
    fn digest_round_trips(d in digest()) {
        prop_assert_eq!(Digest::parse(&d.to_string()).unwrap(), d);
    }

    #[test]
    fn revision_round_trips(n in 1u32..=u32::MAX) {
        prop_assert_eq!(Revision::parse(&n.to_string()).unwrap(), Revision(n));
        // Leading zeros name the same revision.
        prop_assert_eq!(Revision::parse(&format!("00{n}")).unwrap(), Revision(n));
    }

    #[test]
    fn selector_round_trips_and_keeps_its_class(sel in selector()) {
        let back = VersionSelector::parse(&sel.to_string()).unwrap();
        prop_assert_eq!(back.kind(), sel.kind());
        prop_assert_eq!(&back, &sel);
        let json = serde_json::to_string(&sel).unwrap();
        prop_assert_eq!(serde_json::from_str::<VersionSelector>(&json).unwrap(), sel);
    }

    #[test]
    fn ref_round_trips(r in catalog_ref()) {
        let text = r.to_string();
        let back = CatalogRef::parse(&text).unwrap();
        prop_assert_eq!(&back, &r, "text {:?}", text);
        // The optional scheme and surrounding whitespace change nothing.
        prop_assert_eq!(&CatalogRef::parse(&format!("  catalog://{text}\n")).unwrap(), &r);
        let json = serde_json::to_string(&r).unwrap();
        prop_assert_eq!(serde_json::from_str::<CatalogRef>(&json).unwrap(), r);
    }

    /// Tags valid at creation can never be read back as another selector.
    #[test]
    fn a_valid_tag_is_always_a_tag(t in tag()) {
        prop_assert_eq!(VersionSelector::parse(&t).unwrap(), VersionSelector::Tag(t));
    }

    /// Whatever the parser accepts, its rendering is a canonical fixed point.
    #[test]
    fn accepted_arbitrary_refs_render_canonically(s in "\\PC{0,40}") {
        if let Ok(r) = CatalogRef::parse(&s) {
            let canon = r.to_string();
            prop_assert_eq!(&CatalogRef::parse(&canon).unwrap(), &r);
            prop_assert_eq!(CatalogRef::parse(&canon).unwrap().to_string(), canon);
        }
        // parse_ref never panics, and a source round-trips too.
        if let Ok(p) = parse_ref(&s) {
            prop_assert_eq!(parse_ref(&p.to_string()).unwrap(), p);
        }
    }

    /// Same, focused on the selector grammar where the ambiguity lives.
    #[test]
    fn accepted_arbitrary_selectors_are_stable(s in "[0-9a-zA-Z.^~=<>*+, _:-]{0,16}") {
        if let Ok(sel) = VersionSelector::parse(&s) {
            let back = VersionSelector::parse(&sel.to_string()).unwrap();
            prop_assert_eq!(back.kind(), sel.kind());
            prop_assert_eq!(back, sel);
        }
    }

    #[test]
    fn source_refs_round_trip(
        scheme in prop::sample::select(vec!["gs", "s3", "https", "db", "noetl"]),
        loc in "[a-z0-9][a-z0-9.-]{0,10}(/[a-zA-Z0-9._-]{1,10}){0,3}",
        expect in prop::option::of(digest()),
    ) {
        let mut text = format!("{scheme}://{loc}");
        if let Some(d) = &expect {
            text.push('#');
            text.push_str(&d.to_string());
        }
        let s = SourceRef::parse(&text).unwrap();
        prop_assert_eq!(s.to_string(), text);
        prop_assert_eq!(s.expect(), expect.as_ref());
    }
}
