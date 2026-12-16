//! **`CATALOG_TRUST_CONFIG` fails closed** (roadmap PR 18).
//!
//! Unset, empty, missing, unreadable, oversize, non-UTF-8, unparseable, carrying an
//! unknown key anywhere (including a CLI private key's `seed`), inconsistent (a key
//! id that is not its key's, a wrong-length key, a duplicate key or namespace, a
//! non-canonical trusted list) — each makes the whole config unavailable, and then
//! even a perfectly signed bundle from the right publisher is refused. A namespace
//! with no policy is `DenyAll`. Nothing here mutates the process environment: the
//! env lookup is tested through `TrustConfig::from_env_value`.

mod common;

use catalog_ingest::bundle::{self, BundleError, TrustConfig, TrustUnavailable};
use common::*;
use serde_json::json;

/// The config's unavailability, and that a trusted signed bundle is then refused
/// with exactly that reason.
fn assert_unavailable(t: &TrustConfig, want: TrustUnavailable, what: &str) {
    assert_eq!(t.unavailable_reason(), Some(want), "{what}: {t:?}");
    assert_eq!(t.mode_for(NS), None, "{what}");
    let key = Key::test();
    let err = bundle::verify_bundle(&Fixture::demo().signed(&key), NS, t).expect_err(what);
    assert_eq!(err, BundleError::TrustUnavailable(want), "{what}");
    let unsigned = bundle::verify_bundle(&Fixture::demo().unsigned(), NS, t).expect_err(what);
    assert_eq!(unsigned, BundleError::TrustUnavailable(want), "{what}");
}

fn from_bytes(bytes: &[u8]) -> TrustConfig {
    TrustConfig::from_json_bytes(bytes)
}

/// A valid config for the test key: `demo` trusts it.
fn valid() -> serde_json::Value {
    let key = Key::test();
    json!({
        "publisher_keys": [key_entry(NS, &key, active())],
        "trust_policies": [policy(NS, trusted_mode(&[&key.id]))],
    })
}

#[test]
fn a_valid_config_loads_and_admits_its_publisher() {
    let t = from_bytes(&serde_json::to_vec(&valid()).unwrap());
    assert_eq!(t.unavailable_reason(), None);
    assert_eq!(t.counts(), Some((1, 1)));
    let key = Key::test();
    let v = bundle::verify_bundle(&Fixture::demo().signed(&key), NS, &t).expect("admitted");
    assert_eq!(v.signer().map(|s| s.publisher.to_string()), Some(key.id));
}

#[test]
fn the_environment_value_is_read_once_and_unset_or_empty_is_deny_all() {
    assert_unavailable(
        &TrustConfig::from_env_value(None),
        TrustUnavailable::Unset,
        "unset",
    );
    assert_unavailable(
        &TrustConfig::from_env_value(Some("".into())),
        TrustUnavailable::Unset,
        "empty",
    );
    let dir = tempfile::tempdir().expect("td");
    let path = dir.path().join("trust.json");
    std::fs::write(&path, serde_json::to_vec(&valid()).unwrap()).expect("write");
    let t = TrustConfig::from_env_value(Some(path.clone().into_os_string()));
    assert_eq!(t.unavailable_reason(), None);
    // Loaded once: removing the file afterwards changes nothing for this run.
    std::fs::remove_file(&path).expect("rm");
    let key = Key::test();
    bundle::verify_bundle(&Fixture::demo().signed(&key), NS, &t).expect("still admitted");
}

#[test]
fn file_level_failures_are_deny_all() {
    let dir = tempfile::tempdir().expect("td");
    assert_unavailable(
        &TrustConfig::load(&dir.path().join("missing.json")),
        TrustUnavailable::Missing,
        "missing",
    );
    assert_unavailable(
        &TrustConfig::load(dir.path()),
        TrustUnavailable::Unreadable,
        "a directory",
    );

    let big = dir.path().join("big.json");
    let f = std::fs::File::create(&big).expect("create");
    f.set_len(bundle::MAX_TRUST_CONFIG_BYTES + 1)
        .expect("sparse");
    assert_unavailable(
        &TrustConfig::load(&big),
        TrustUnavailable::TooLarge,
        "oversize",
    );
    let at_cap = vec![b' '; bundle::MAX_TRUST_CONFIG_BYTES as usize + 1];
    assert_unavailable(
        &from_bytes(&at_cap),
        TrustUnavailable::TooLarge,
        "oversize bytes",
    );

    let latin1 = dir.path().join("latin1.json");
    std::fs::write(
        &latin1,
        b"{\"publisher_keys\":[],\"trust_policies\":[],\"x\":\"\xe9\"}",
    )
    .expect("write");
    assert_unavailable(
        &TrustConfig::load(&latin1),
        TrustUnavailable::NotUtf8,
        "non-UTF-8",
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked.json");
        std::fs::write(&locked, serde_json::to_vec(&valid()).unwrap()).expect("write");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        // Root reads anything; only assert where the permission actually bites.
        if std::fs::read(&locked).is_err() {
            assert_unavailable(
                &TrustConfig::load(&locked),
                TrustUnavailable::Unreadable,
                "unreadable",
            );
        }
    }
}

#[test]
fn grammar_failures_are_deny_all() {
    let key = Key::test();
    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        ("not JSON", b"{".to_vec()),
        ("a JSON array", b"[]".to_vec()),
        ("empty object", b"{}".to_vec()),
        (
            "missing trust_policies",
            serde_json::to_vec(&json!({"publisher_keys": []})).unwrap(),
        ),
        (
            "a CLI private key file",
            serde_json::to_vec(&json!({
                "kind": "noetl-publisher-key",
                "alg": "ML-DSA-87",
                "id": key.id,
                "public_key": b64(&key.public_key),
                "seed": b64(&TEST_SEED),
            }))
            .unwrap(),
        ),
    ];
    let mut extra_top = valid();
    extra_top["seed"] = json!(b64(&TEST_SEED));
    cases.push(("a top-level seed", serde_json::to_vec(&extra_top).unwrap()));

    let mut extra_key = valid();
    extra_key["publisher_keys"][0]["seed"] = json!(b64(&TEST_SEED));
    cases.push((
        "a seed in a key entry",
        serde_json::to_vec(&extra_key).unwrap(),
    ));

    let mut extra_status = valid();
    extra_status["publisher_keys"][0]["status"]["note"] = json!("x");
    cases.push((
        "an extra status field",
        serde_json::to_vec(&extra_status).unwrap(),
    ));

    let mut extra_mode = valid();
    extra_mode["trust_policies"][0]["mode"] = json!({"mode": "open", "publishers": []});
    cases.push((
        "publishers under open",
        serde_json::to_vec(&extra_mode).unwrap(),
    ));

    let mut extra_policy = valid();
    extra_policy["trust_policies"][0]["default"] = json!(true);
    cases.push((
        "an extra policy field",
        serde_json::to_vec(&extra_policy).unwrap(),
    ));

    let mut bad_mode = valid();
    bad_mode["trust_policies"][0]["mode"] = json!({"mode": "allow_all"});
    cases.push(("an unknown mode", serde_json::to_vec(&bad_mode).unwrap()));

    let mut bad_id = valid();
    bad_id["publisher_keys"][0]["id"] = json!("np-NOTHEX");
    cases.push(("a malformed id", serde_json::to_vec(&bad_id).unwrap()));

    let dup_field = format!(
        "{{\"publisher_keys\":[],\"trust_policies\":[{{\"namespace\":\"{NS}\",\
         \"namespace\":\"other\",\"revision\":1,\"mode\":{{\"mode\":\"open\"}}}}]}}"
    );
    cases.push(("a duplicate field", dup_field.into_bytes()));

    for (what, bytes) in cases {
        assert_unavailable(&from_bytes(&bytes), TrustUnavailable::Invalid, what);
    }
}

#[test]
fn inconsistent_configs_are_deny_all() {
    let key = Key::test();
    let other = Key::other();
    let mut cases: Vec<(&str, serde_json::Value)> = Vec::new();

    // The id (and path) of another key over this key's bytes.
    let mut swapped = key_entry(NS, &other, active());
    swapped["public_key_b64"] = json!(b64(&key.public_key));
    cases.push((
        "id is not the key's",
        json!({"publisher_keys": [swapped], "trust_policies": []}),
    ));

    // A self-consistent id over a key that is not ML-DSA-87 sized.
    let short = &key.public_key[..32];
    let short_id = catalog_model::PublisherId::from_public_key(short).to_string();
    cases.push((
        "wrong-length ML-DSA-87 key",
        json!({"publisher_keys": [{
            "path": format!("{NS}/keys/{short_id}"), "revision": 1, "id": short_id,
            "alg": "ML-DSA-87", "public_key_b64": b64(short), "status": {"status": "active"},
        }], "trust_policies": []}),
    ));

    let mut wrong_path = key_entry(NS, &key, active());
    wrong_path["path"] = json!(format!("{NS}/keys/{}", other.id));
    cases.push((
        "path does not end with the id",
        json!({"publisher_keys": [wrong_path], "trust_policies": []}),
    ));

    let mut not_b64 = key_entry(NS, &key, active());
    not_b64["public_key_b64"] = json!("@@@@");
    cases.push((
        "key is not base64",
        json!({"publisher_keys": [not_b64], "trust_policies": []}),
    ));

    let mut no_reason = key_entry(NS, &key, revoked());
    no_reason["status"]["reason"] = json!(" ");
    cases.push((
        "revocation without a reason",
        json!({"publisher_keys": [no_reason], "trust_policies": []}),
    ));

    cases.push((
        "duplicate key",
        json!({"publisher_keys": [key_entry(NS, &key, active()), key_entry(NS, &key, revoked())],
               "trust_policies": []}),
    ));
    cases.push((
        "duplicate namespace",
        json!({"publisher_keys": [],
               "trust_policies": [policy(NS, open_mode()), policy(NS, deny_all_mode())]}),
    ));
    let mut ids = [key.id.as_str(), other.id.as_str()];
    ids.sort();
    cases.push((
        "unsorted trusted list",
        json!({"publisher_keys": [],
               "trust_policies": [policy(NS, json!({"mode": "trusted",
                                                    "publishers": [ids[1], ids[0]]}))]}),
    ));
    cases.push((
        "invalid namespace",
        json!({"publisher_keys": [], "trust_policies": [policy("a/b", open_mode())]}),
    ));

    for (what, v) in cases {
        assert_unavailable(
            &from_bytes(&serde_json::to_vec(&v).unwrap()),
            TrustUnavailable::Inconsistent,
            what,
        );
    }
}

#[test]
fn a_namespace_without_a_policy_is_deny_all() {
    let key = Key::test();
    let t = trust(
        vec![key_entry(NS, &key, active())],
        vec![policy("elsewhere", trusted_mode(&[&key.id]))],
    );
    assert_eq!(t.mode_for(NS), None);
    let err = bundle::verify_bundle(&Fixture::demo().signed(&key), NS, &t).expect_err("no policy");
    assert_eq!(err, BundleError::PolicyDenied);
}

#[test]
fn unavailability_renders_no_path_or_content() {
    let dir = tempfile::tempdir().expect("td");
    let secret_dir = dir.path().join("secret-dir-name");
    std::fs::create_dir(&secret_dir).expect("mkdir");
    let path = secret_dir.join("trust.json");
    std::fs::write(&path, b"{\"publisher_keys\": \"SECRET-CONTENT\"}").expect("write");
    let t = TrustConfig::load(&path);
    assert_eq!(t.unavailable_reason(), Some(TrustUnavailable::Invalid));
    let err = bundle::verify_bundle(&Fixture::demo().unsigned(), NS, &t).expect_err("refused");
    for rendered in [err.to_string(), format!("{err:?}"), format!("{t:?}")] {
        for f in ["secret-dir-name", "SECRET-CONTENT", "line", "expected"] {
            assert!(!rendered.contains(f), "{rendered:?} contains {f:?}");
        }
    }
}
