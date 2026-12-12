//! Lifecycle transitions, VersionMeta serde and PublisherId (design/unified-catalog.md
//! §2.3, §2.8; roadmap PR 5).

use catalog_model::ids::{CatalogRef, Digest};
use catalog_model::lifecycle::{
    is_valid_media_type, Lifecycle, LifecycleError, VersionMeta, ALLOWED_TRANSITIONS,
    LIFECYCLE_STATES, MEDIA_TYPE_PLAYBOOK, NOETL_MEDIA_TYPES,
};
use catalog_model::typed::PublisherId;
use proptest::prelude::*;
use sha2::{Digest as _, Sha256};

fn representatives() -> Vec<Lifecycle> {
    vec![
        Lifecycle::Draft,
        Lifecycle::Published,
        Lifecycle::Deprecated { replacement: None },
        Lifecycle::Deprecated {
            replacement: Some(CatalogRef::parse("a/b@1.2.3").unwrap()),
        },
        Lifecycle::Yanked {
            reason: "CVE-2026-1".into(),
        },
    ]
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// The full table over the four base states, with both payload shapes of
/// `Deprecated`. Written out by hand, not derived from `ALLOWED_TRANSITIONS`, so the
/// constant itself is checked against the design.
#[test]
fn transition_table() {
    use Lifecycle as L;
    let expected = |from: &str, to: &str| -> bool {
        matches!(
            (from, to),
            ("draft", "published")
                | ("published", "deprecated")
                | ("published", "yanked")
                | ("deprecated", "yanked")
                | ("deprecated", "published")
        )
    };
    let reps = representatives();
    let mut checked = 0;
    for from in &reps {
        for to in &reps {
            let want = expected(from.state(), to.state());
            assert_eq!(from.can_transition_to(to), want, "{from} -> {to}");
            match from.clone().transition(to.clone()) {
                Ok(got) => {
                    assert!(want, "{from} -> {to} must be refused");
                    assert_eq!(&got, to);
                }
                Err(e) => {
                    assert!(!want, "{from} -> {to} must be allowed: {e}");
                    assert!(matches!(e, LifecycleError::IllegalTransition { .. }));
                }
            }
            checked += 1;
        }
    }
    assert_eq!(checked, 25);
    // All 16 base pairs agree with the constant.
    for f in LIFECYCLE_STATES {
        for t in LIFECYCLE_STATES {
            assert_eq!(
                ALLOWED_TRANSITIONS.contains(&(f, t)),
                expected(f, t),
                "{f}->{t}"
            );
        }
    }
    assert_eq!(ALLOWED_TRANSITIONS.len(), 5);
    let y = L::yanked("x").unwrap();
    let e = y.transition(L::Published).unwrap_err().to_string();
    assert!(e.contains("terminal"), "{e}");
    let e = L::Draft.transition(L::Draft).unwrap_err().to_string();
    assert!(e.contains("self-transition"), "{e}");
}

#[test]
fn a_yank_needs_a_reason() {
    assert_eq!(Lifecycle::yanked(""), Err(LifecycleError::EmptyYankReason));
    assert_eq!(
        Lifecycle::Published.transition(Lifecycle::Yanked {
            reason: "\t".into()
        }),
        Err(LifecycleError::EmptyYankReason)
    );
    let r = serde_json::from_str::<Lifecycle>(r#"{"state":"yanked","reason":""}"#);
    assert!(r.is_err(), "an empty reason does not deserialize");
}

#[test]
fn lifecycle_wire_form_is_stable() {
    let cases = [
        (Lifecycle::Draft, r#"{"state":"draft"}"#),
        (Lifecycle::Published, r#"{"state":"published"}"#),
        (
            Lifecycle::Deprecated { replacement: None },
            r#"{"state":"deprecated"}"#,
        ),
        (
            Lifecycle::Deprecated {
                replacement: Some(CatalogRef::parse("a/b@2").unwrap()),
            },
            r#"{"state":"deprecated","replacement":{"path":"a/b","selector":"2"}}"#,
        ),
        (
            Lifecycle::Yanked {
                reason: "bad".into(),
            },
            r#"{"state":"yanked","reason":"bad"}"#,
        ),
    ];
    for (l, json) in cases {
        assert_eq!(serde_json::to_string(&l).unwrap(), json);
        assert_eq!(serde_json::from_str::<Lifecycle>(json).unwrap(), l);
    }
    for bad in [
        r#"{"state":"archived"}"#,
        r#"{"state":"Published"}"#,
        r#"{"state":"yanked","reason":"r","extra":1}"#,
        r#"{"state":"deprecated","replacement":null,"extra":1}"#,
        r#"{}"#,
    ] {
        assert!(serde_json::from_str::<Lifecycle>(bad).is_err(), "{bad}");
    }
}

fn lifecycle() -> impl Strategy<Value = Lifecycle> {
    prop_oneof![
        Just(Lifecycle::Draft),
        Just(Lifecycle::Published),
        Just(Lifecycle::Deprecated { replacement: None }),
        "[a-z]{1,8}".prop_map(|r| Lifecycle::Yanked { reason: r }),
    ]
}

proptest! {
    /// A random walk only ever takes allowed edges, and once yanked stays yanked.
    #[test]
    fn random_walks_take_only_allowed_edges(steps in prop::collection::vec(lifecycle(), 1..40)) {
        let mut cur = Lifecycle::Draft;
        let mut yanked = false;
        for next in steps {
            let from = cur.state();
            match cur.clone().transition(next.clone()) {
                Ok(n) => {
                    prop_assert!(ALLOWED_TRANSITIONS.contains(&(from, n.state())));
                    prop_assert!(!yanked, "left Yanked");
                    cur = n;
                }
                Err(_) => prop_assert!(!ALLOWED_TRANSITIONS.contains(&(from, next.state()))),
            }
            yanked |= cur.is_terminal();
            prop_assert_eq!(yanked, cur.is_terminal());
        }
    }

    #[test]
    fn lifecycle_serde_round_trips(l in lifecycle()) {
        let back: Lifecycle = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        prop_assert_eq!(back, l);
    }
}

// ---------------------------------------------------------------------------
// VersionMeta
// ---------------------------------------------------------------------------

fn full_meta() -> VersionMeta {
    VersionMeta {
        semver: Some(semver::Version::parse("1.4.2-rc.1+b7").unwrap()),
        canonical_digest: Digest::sha256(b"c"),
        manifest_digest: Some(Digest::sha256(b"m")),
        media_type: MEDIA_TYPE_PLAYBOOK.into(),
        api_version: Some("noetl.io/v2".into()),
        publisher: Some(PublisherId::from_public_key(b"pk")),
        lock: Some(Digest::sha256(b"l")),
        ttl_until: Some(1_760_000_000_000_000),
        source: Some("synth:42".into()),
    }
}

#[test]
fn version_meta_round_trips_and_omits_none() {
    let full = full_meta();
    let json = serde_json::to_string(&full).unwrap();
    assert_eq!(serde_json::from_str::<VersionMeta>(&json).unwrap(), full);
    assert!(json.contains(r#""semver":"1.4.2-rc.1+b7""#), "{json}");

    let min = VersionMeta::new(Digest::sha256(b"c"), MEDIA_TYPE_PLAYBOOK);
    let json = serde_json::to_string(&min).unwrap();
    assert_eq!(
        json,
        format!(
            r#"{{"canonical_digest":"{}","media_type":"{MEDIA_TYPE_PLAYBOOK}"}}"#,
            Digest::sha256(b"c")
        ),
        "every None field is omitted"
    );
    assert_eq!(serde_json::from_str::<VersionMeta>(&json).unwrap(), min);
}

#[test]
fn version_meta_refuses_unknown_fields_and_invalid_values() {
    let mut v = serde_json::to_value(full_meta()).unwrap();
    v["future_field"] = serde_json::json!(1);
    assert!(
        serde_json::from_value::<VersionMeta>(v).is_err(),
        "deny_unknown_fields"
    );

    type Mutation = fn(&mut VersionMeta);
    let bad: Vec<(&str, Mutation)> = vec![
        ("media_type", |m| m.media_type = "".into()),
        ("media_type", |m| {
            m.media_type = "text/plain; charset=utf-8".into()
        }),
        ("media_type", |m| m.media_type = "Application/Json".into()),
        ("api_version", |m| m.api_version = Some("".into())),
        ("ttl_until", |m| m.ttl_until = Some(-1)),
        ("source", |m| m.source = Some("svn:x".into())),
        ("source", |m| m.source = Some("git:".into())),
    ];
    for (field, f) in bad {
        let mut m = full_meta();
        f(&mut m);
        assert!(
            matches!(m.validate(), Err(LifecycleError::InvalidMeta { field: got, .. }) if got == field),
            "{field}"
        );
        let json = serde_json::to_string(&m).unwrap();
        assert!(
            serde_json::from_str::<VersionMeta>(&json).is_err(),
            "{field}: deserialize validates"
        );
    }
    for s in ["api", "git:r@s:p", "bundle:abc", "synth:1"] {
        let mut m = full_meta();
        m.source = Some(s.into());
        m.validate().unwrap();
    }
    for t in NOETL_MEDIA_TYPES {
        assert!(t.starts_with("application/vnd.noetl.") && is_valid_media_type(t));
    }
    let mut v = serde_json::to_value(full_meta()).unwrap();
    v["publisher"] = serde_json::json!("np-NOTHEX");
    assert!(serde_json::from_value::<VersionMeta>(v).is_err());
}

// ---------------------------------------------------------------------------
// PublisherId
// ---------------------------------------------------------------------------

#[test]
fn publisher_id_vector_matches_independent_sha256() {
    let pk: Vec<u8> = (0u8..=255).collect();
    let full = hex::encode(Sha256::digest(&pk));
    let id = PublisherId::from_public_key(&pk);
    assert_eq!(id.as_str(), format!("np-{}", &full[..32]));
    assert_eq!(id.as_str().len(), 35, "noetl/cli is_publisher_id: len 35");
    // sha256("") is e3b0c442…; pinned so the derivation cannot drift.
    assert_eq!(
        PublisherId::from_public_key(b"").as_str(),
        "np-e3b0c44298fc1c149afbf4c8996fb924"
    );
    let json = serde_json::to_string(&id).unwrap();
    assert_eq!(json, format!("\"{id}\""));
    assert_eq!(serde_json::from_str::<PublisherId>(&json).unwrap(), id);
    assert_eq!(id.as_str().parse::<PublisherId>().unwrap(), id);
}

#[test]
fn publisher_id_rejects() {
    for bad in [
        "",
        "np-",
        "np-E3B0C44298FC1C149AFBF4C8996FB924",
        "np-e3b0c44298fc1c149afbf4c8996fb92",
        "np-e3b0c44298fc1c149afbf4c8996fb9245",
        "nq-e3b0c44298fc1c149afbf4c8996fb924",
        "e3b0c44298fc1c149afbf4c8996fb924",
        "np-e3b0c44298fc1c149afbf4c8996fb92g",
        " np-e3b0c44298fc1c149afbf4c8996fb924",
    ] {
        assert!(PublisherId::parse(bad).is_err(), "{bad:?}");
        assert!(serde_json::from_value::<PublisherId>(serde_json::json!(bad)).is_err());
    }
}
