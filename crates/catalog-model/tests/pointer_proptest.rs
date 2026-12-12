//! Property tests for `Locator` and `refuse_inline_credentials`
//! (design/unified-catalog.md §2.7):
//!
//! * every generated valid locator parses, `parse(display(x)) == x`, and
//!   `display` is idempotent;
//! * case/port/percent-hex respellings normalize to the same locator and hash;
//! * any generated locator carrying a forbidden marker (userinfo, a credential
//!   query key in any case or percent-encoding, a signed-URL marker, PEM, a
//!   traversal segment, a hostile character) is refused, and the error never
//!   contains the planted secret;
//! * arbitrary strings never panic the parser, and whatever parses is a fixpoint.

use catalog_model::pointer::{
    refuse_inline_credentials, DatasetPointer, Locator, CREDENTIAL_KEYS,
    QUERY_ONLY_CREDENTIAL_KEYS, SIGNED_URL_MARKERS,
};
use proptest::prelude::*;

const SECRET: &str = "Zq9SecretMaterialXy7";

fn seg() -> impl Strategy<Value = String> {
    // Object-key segments: no '.'/'..', no credential-looking key=value.
    "[a-z0-9][a-z0-9_-]{0,11}(\\.[a-z0-9]{1,4})?"
}

fn key() -> impl Strategy<Value = String> {
    (prop::collection::vec(seg(), 1..4), any::<bool>()).prop_map(|(v, trailing)| {
        let mut k = v.join("/");
        if trailing {
            k.push('/');
        }
        k
    })
}

fn bucket() -> impl Strategy<Value = String> {
    "[a-z0-9][a-z0-9-]{1,20}[a-z0-9]".prop_filter("no google, no xn--, no --", |b| {
        !b.contains("google")
            && !b.starts_with("goog")
            && !b.starts_with("xn--")
            && !b.contains("--")
            && !b.starts_with("sthree-")
    })
}

fn public_host() -> impl Strategy<Value = String> {
    ("[a-z][a-z0-9]{0,10}", "(com|org|net|io|de|dev)")
        .prop_map(|(a, tld)| format!("{a}.data-{tld}.{tld}"))
}

fn ident() -> impl Strategy<Value = String> {
    "[a-z_][a-z0-9_]{0,15}"
}

/// A valid locator in canonical form.
fn canonical_locator() -> impl Strategy<Value = String> {
    prop_oneof![
        (bucket(), key()).prop_map(|(b, k)| format!("s3://{b}/{k}")),
        (bucket(), key()).prop_map(|(b, k)| format!("gs://{b}/{k}")),
        (bucket(), key()).prop_map(|(b, k)| format!("az://{b}/{k}")),
        (bucket(), key()).prop_map(|(b, k)| format!("r2://{b}/{k}")),
        (bucket(), key()).prop_map(|(b, k)| format!("nats://{b}/{k}")),
        (
            any::<bool>(),
            "[a-z][a-z0-9-]{0,8}[a-z0-9]",
            1024u16..65535,
            bucket(),
            key()
        )
            .prop_map(|(tls, h, port, b, k)| format!(
                "minio+{}://{h}:{port}/{b}/{k}",
                if tls { "https" } else { "http" }
            )),
        (
            public_host(),
            prop::option::of(1u16..65535),
            key(),
            prop::option::of("[a-z]{1,6}=[a-z0-9]{0,6}")
        )
            .prop_filter("default port is dropped", |(_, p, _, _)| *p != Some(443))
            .prop_map(|(h, p, k, q)| {
                let port = p.map(|p| format!(":{p}")).unwrap_or_default();
                let q = q.map(|q| format!("?{q}")).unwrap_or_default();
                format!("https://{h}{port}/{k}{q}")
            })
            .prop_filter("no credential query key", |s| refuse_inline_credentials(s)
                .is_ok()),
        ("[a-z][a-z0-9_]{0,10}", ident(), ident())
            .prop_map(|(a, s, t)| format!("db://{a}/{s}.{t}")),
        (1i64..i64::MAX).prop_map(|n| format!("ehdb://catalog/{n}")),
        ("d[0-9]", key()).prop_map(|(ns, k)| format!("ehdb://{ns}/{k}")),
        key().prop_map(|k| format!("file:///{k}")),
        (
            "[a-z][a-z0-9_]{0,8}",
            prop::collection::vec("[a-z][a-z0-9_]{0,8}", 1..3),
            "[a-z][a-z0-9_]{0,8}"
        )
            .prop_map(|(c, ns, t)| format!("iceberg://{c}/{}/{t}", ns.join("."))),
        (
            "[a-z][a-z0-9_-]{0,8}",
            "[a-z][a-z0-9_-]{0,8}",
            prop::sample::select(vec!["datasets", "results", "models"]),
            prop::collection::vec(seg(), 1..4),
            prop::option::of("[a-z0-9][a-z0-9.+-]{0,8}"),
        )
            .prop_map(|(t, p, kind, path, v)| {
                let v = v.map(|v| format!("@{v}")).unwrap_or_default();
                format!("noetl://{t}/{p}/{kind}/{}{v}", path.join("/"))
            }),
    ]
}

/// Respell `s` without changing its meaning: uppercase scheme (and https/minio
/// host), add an explicit default port.
fn respell(s: &str, mask: u8) -> String {
    let (scheme, rest) = s.split_once("://").unwrap();
    let scheme_out = if mask & 1 == 1 {
        scheme.to_ascii_uppercase()
    } else {
        scheme.to_string()
    };
    let mut rest = rest.to_string();
    if scheme == "https" || scheme.starts_with("minio+") {
        let end = rest.find(['/', '?']).unwrap_or(rest.len());
        let (auth, tail) = rest.split_at(end);
        let mut auth = auth.to_string();
        if mask & 2 == 2 {
            auth = auth.to_ascii_uppercase();
        }
        if mask & 4 == 4 && !auth.contains(':') {
            auth.push_str(match scheme {
                "minio+http" => ":80",
                _ => ":443",
            });
        }
        rest = format!("{auth}{tail}");
    }
    format!("{scheme_out}://{rest}")
}

/// A credential-bearing key, respelled: random ASCII case, optionally with one
/// character percent-encoded.
fn spelled_key() -> impl Strategy<Value = String> {
    let keys: Vec<&'static str> = CREDENTIAL_KEYS
        .iter()
        .chain(QUERY_ONLY_CREDENTIAL_KEYS)
        .chain(
            [
                "X-Amz-Signature",
                "X-Amz-Credential",
                "X-Goog-Signature",
                "X-Amz-Date",
            ]
            .iter(),
        )
        .copied()
        .collect();
    (
        prop::sample::select(keys),
        any::<u64>(),
        any::<bool>(),
        any::<prop::sample::Index>(),
    )
        .prop_map(|(k, case, encode, idx)| {
            let mut out = String::new();
            let enc_at = idx.index(k.len());
            for (i, c) in k.chars().enumerate() {
                let c = if case >> (i % 64) & 1 == 1 {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                };
                if encode && i == enc_at {
                    out.push_str(&format!("%{:02X}", c as u8));
                } else {
                    out.push(c);
                }
            }
            out
        })
}

/// Mutate a valid locator so it carries a forbidden marker.
fn poisoned() -> impl Strategy<Value = String> {
    let inject = prop_oneof![
        // userinfo, plain and encoded
        Just(0u8),
        Just(1u8),
        // signed-URL / PEM marker in the path
        Just(2u8),
        Just(3u8),
        // traversal
        Just(4u8),
        Just(5u8),
        // hostile characters
        Just(6u8),
        // credential key=value as a path segment
        Just(7u8),
    ];
    (
        canonical_locator(),
        inject,
        prop::sample::select(SIGNED_URL_MARKERS.to_vec()),
        prop::sample::select(vec![
            " ", "\t", "\n", "\0", "\\", "\u{200B}", "\u{202E}", "\u{e9}", "#", "\"", "%2E%2E",
            "%2F", "%00",
        ]),
        prop::sample::select(CREDENTIAL_KEYS.to_vec()),
    )
        .prop_map(|(loc, how, marker, ch, ckey)| {
            // Inject into the path, never into an https query value (where `/../`
            // is not traversal).
            let loc = loc.split('?').next().unwrap().to_string();
            let (scheme, rest) = loc.split_once("://").unwrap();
            match how {
                0 => format!("{scheme}://admin:{SECRET}@{rest}"),
                1 => format!("{scheme}://admin%3A{SECRET}%40{rest}"),
                2 => format!("{loc}/{marker}-{SECRET}"),
                3 => format!("{scheme}://{rest}/-----BEGIN-PRIVATE-KEY-----{SECRET}"),
                4 => format!("{scheme}://{rest}/../{SECRET}"),
                5 => format!("{scheme}://{rest}/./{SECRET}"),
                6 => format!("{scheme}://{rest}/{SECRET}{ch}x"),
                _ => format!("{scheme}://{rest}/{ckey}={SECRET}"),
            }
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn valid_locators_round_trip(s in canonical_locator()) {
        let l = Locator::parse(&s).map_err(|e| TestCaseError::fail(format!("{s}: {e}")))?;
        prop_assert_eq!(l.as_str(), s.as_str(), "the generator emits canonical forms");
        let again = Locator::parse(&l.to_string()).unwrap();
        prop_assert_eq!(&again, &l);
        prop_assert_eq!(again.to_string(), l.to_string());
        let json = serde_json::to_string(&l).unwrap();
        prop_assert_eq!(serde_json::from_str::<Locator>(&json).unwrap(), l.clone());
        let p = DatasetPointer::new(l);
        let c = p.to_canonical_json().unwrap();
        prop_assert_eq!(DatasetPointer::from_canonical_json(&c).unwrap(), p);
    }

    #[test]
    fn respellings_normalize_to_one_locator(s in canonical_locator(), mask in 0u8..8) {
        let canonical = Locator::parse(&s).unwrap();
        let r = respell(&s, mask);
        let l = Locator::parse(&r).map_err(|e| TestCaseError::fail(format!("{r}: {e}")))?;
        prop_assert_eq!(l.uri_hash(), canonical.uri_hash());
        prop_assert_eq!(l, canonical);
    }

    #[test]
    fn poisoned_locators_are_refused_without_echo(s in poisoned()) {
        let e = Locator::parse(&s);
        prop_assert!(e.is_err(), "accepted {s:?}");
        let msg = e.unwrap_err().to_string();
        prop_assert!(!msg.contains(SECRET), "error echoes the secret: {msg}");
        prop_assert!(!msg.contains("admin"), "error echoes userinfo: {msg}");
    }

    #[test]
    fn credential_query_keys_are_refused_in_any_spelling(
        host in public_host(),
        k in spelled_key(),
        before in prop::option::of("[a-z]{1,5}=[a-z0-9]{1,5}"),
    ) {
        let q = match before { Some(b) => format!("{b}&{k}={SECRET}"), None => format!("{k}={SECRET}") };
        let s = format!("https://{host}/obj?{q}");
        prop_assert!(refuse_inline_credentials(&s).is_err(), "{s}");
        let e = Locator::parse(&s);
        prop_assert!(e.is_err(), "accepted {s}");
        let msg = e.unwrap_err().to_string();
        prop_assert!(msg.contains("inline secret material"), "{msg}");
        prop_assert!(!msg.contains(SECRET), "{msg}");
    }

    #[test]
    fn arbitrary_input_never_panics_and_parses_to_a_fixpoint(s in "\\PC{0,64}|[a-z0-9+]{1,12}://[ -~]{0,64}") {
        if let Ok(l) = Locator::parse(&s) {
            let again = Locator::parse(l.as_str()).unwrap();
            prop_assert_eq!(&again, &l);
            prop_assert!(refuse_inline_credentials(l.as_str()).is_ok());
        }
    }
}
