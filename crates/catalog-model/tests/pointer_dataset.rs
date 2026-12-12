//! `SecretRef`, `CredentialRef` and `DatasetPointer` (design/unified-catalog.md
//! §2.7, ADR-1, §6 items 3/4): EHDB `SecretRef` parity, inline-secret refusal,
//! stable serde, `validate`, the 64 KiB cap and the no-rows guard.

use catalog_model::ids::Digest;
use catalog_model::pointer::{
    check_content_size, CredentialAlias, CredentialRef, DatasetPointer, Freshness, Locator,
    PointerScope, SchemaFingerprint, SchemaFormat, SecretRef, MAX_POINTER_CONTENT_BYTES,
    MAX_SECRET_REF_BYTES,
};
use serde_json::json;

const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0In0.c2lnbmF0dXJlMTIz";
const SECRET: &str = "SuperSecretValue123";

// ---------------------------------------------------------------------------
// SecretRef
// ---------------------------------------------------------------------------

#[test]
fn secret_ref_accepts_the_ehdb_grammar() {
    for (s, provider, path, version) in [
        (
            "gsm://projects/p/secrets/s#3",
            "gsm",
            "projects/p/secrets/s",
            Some("3"),
        ),
        ("keychain://adiona_actor", "keychain", "adiona_actor", None),
        (
            "vault://secret/data/pg#latest",
            "vault",
            "secret/data/pg",
            Some("latest"),
        ),
        ("aws-sm://prod/db", "aws-sm", "prod/db", None),
    ] {
        let r = SecretRef::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"));
        assert_eq!(
            (r.provider(), r.path(), r.version()),
            (provider, path, version)
        );
        assert_eq!(r.to_string(), s, "display round-trips");
        assert_eq!(SecretRef::parse(&r.to_string()).unwrap(), r);
    }
}

#[test]
fn secret_ref_refusals_mirror_ehdb_and_never_echo() {
    for (s, rule) in [
        ("", "empty"),
        ("adiona_actor", "explicit provider"),
        ("-----BEGIN RSA PRIVATE KEY-----", "marker"),
        ("vault://PRIVATE KEY", "marker"),
        ("vault://x\"password\"", "marker"),
        ("vault://x'password'", "marker"),
        (JWT, "JWT"),
        ("GSM://p/s", "provider"),
        ("g_sm://p/s", "provider"),
        ("://p/s", "provider"),
        ("gsm://", "path"),
        ("gsm://#3", "path"),
        ("vault://u:pw@host/x", "userinfo"),
        ("vault://secret/a:b@c", "userinfo"),
        ("vault://secret/x?token=abc", "credential-bearing"),
        ("vault://secret/x?v=1", "query"),
        ("vault://secret/../x", "segment"),
        ("vault://secret//x", "segment"),
        ("vault://secret/x#", "empty '#'"),
        ("vault://secret/x#1#2", "version"),
        (" gsm://p/s", "whitespace"),
        ("gsm://p/s\n", "control"),
        ("gsm://p/\u{e9}", "non-ASCII"),
        ("gsm://p/s\u{200B}", "format"),
        // Percent-encoded traversal / separators (a decoding resolver would
        // walk outside the prefix): `%` is refused outright.
        ("vault://kv/%2e%2e/%2e%2e/other-team/db", "'%'"),
        ("vault://kv/%2E%2E/other-team/db", "'%'"),
        ("vault://kv/%2e/db", "'%'"),
        ("gsm://projects/p/secrets/a%2Fb", "'%'"),
        ("gsm://projects/p/secrets/a%2fb", "'%'"),
        ("gsm://projects/p/secrets/a%5Cb", "'%'"),
        ("gsm://projects/p/secrets/a%41", "'%'"),
        ("gsm://projects/p/secrets/a#%33", "'%'"),
        ("gsm://projects/p/secrets/a%", "'%'"),
    ] {
        let e = SecretRef::parse(s).expect_err(s).to_string();
        assert!(e.starts_with("invalid secret ref: "), "{s:?}: {e}");
        assert!(e.contains(rule), "{s:?}: expected {rule:?} in {e:?}");
    }
    let long = format!("gsm://{}", "a".repeat(MAX_SECRET_REF_BYTES));
    assert!(SecretRef::parse(&long)
        .unwrap_err()
        .to_string()
        .contains("512"));
    let fits = format!("gsm://{}", "a".repeat(MAX_SECRET_REF_BYTES - 6));
    SecretRef::parse(&fits).unwrap();

    for s in [
        format!("vault://admin:{SECRET}@host/x"),
        format!("-----BEGIN PRIVATE KEY-----{SECRET}"),
        SECRET.to_string(),
        format!("vault://x?token={SECRET}"),
        format!("vault://x#{SECRET} "),
    ] {
        let e = SecretRef::parse(&s).expect_err(&s).to_string();
        assert!(!e.contains(SECRET), "error echoes the secret: {e}");
    }
}

#[test]
fn secret_ref_percent_refusal_never_echoes() {
    let s = format!("vault://kv/%2e%2e/{SECRET}");
    let e = SecretRef::parse(&s).unwrap_err().to_string();
    assert!(!e.contains(SECRET), "{e}");
    let e = serde_json::from_value::<SecretRef>(json!(s))
        .unwrap_err()
        .to_string();
    assert!(e.contains("'%'"), "{e}");
    assert!(!e.contains(SECRET), "{e}");
}

// ---------------------------------------------------------------------------
// CredentialRef
// ---------------------------------------------------------------------------

#[test]
fn credential_ref_serde_is_externally_tagged_and_checked() {
    let a = CredentialRef::alias("pg_main").unwrap();
    let s = CredentialRef::secret("gsm://projects/p/secrets/s#3").unwrap();
    assert_eq!(
        serde_json::to_value(&a).unwrap(),
        json!({"alias": "pg_main"})
    );
    assert_eq!(
        serde_json::to_value(&s).unwrap(),
        json!({"secret": "gsm://projects/p/secrets/s#3"})
    );
    for v in [&a, &s] {
        let back: CredentialRef = serde_json::from_str(&serde_json::to_string(v).unwrap()).unwrap();
        assert_eq!(&back, v);
    }
    for bad in [
        json!("pg_main"),
        json!({"value": "hunter2"}),
        json!({"alias": "a", "secret": "gsm://p/s"}),
        json!({"alias": "a", "password": "hunter2"}),
        json!({"secret": "pg_main"}),
        json!({"secret": "vault://u:pw@h/x"}),
        json!({"alias": "-----BEGIN-PRIVATE-KEY-----"}),
        json!({"alias": JWT}),
        json!({"alias": "gsm://p/s"}),
        json!({"alias": "token=abc"}),
        json!({"alias": "u:pw@host"}),
        json!({"alias": "has space"}),
        json!({"alias": ""}),
        json!({"alias": "{{ ctx.cred }}"}),
    ] {
        assert!(
            serde_json::from_value::<CredentialRef>(bad.clone()).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn credential_ref_validate_catches_a_directly_built_alias() {
    // `CredentialAlias` is the broad PR 5 type; the pointer's own rules apply on top.
    let a = CredentialAlias::new("-----BEGIN-PRIVATE-KEY-----").unwrap();
    let e = CredentialRef::Alias(a).validate().unwrap_err().to_string();
    assert!(e.contains("inline secret material"), "{e}");
    let a = CredentialAlias::new(format!("x\"password\"{SECRET}")).unwrap();
    let e = CredentialRef::Alias(a).validate().unwrap_err().to_string();
    assert!(!e.contains(SECRET), "{e}");
    let e = CredentialRef::alias(&format!("bad {SECRET}"))
        .unwrap_err()
        .to_string();
    assert!(!e.contains(SECRET), "{e}");
}

// ---------------------------------------------------------------------------
// DatasetPointer
// ---------------------------------------------------------------------------

fn full() -> DatasetPointer {
    DatasetPointer {
        locator: Locator::parse("s3://lake-raw/orders/2024/").unwrap(),
        version_id: Some("3/L4kqtJlcpXroDTDmJ+rmSpXd3dIbrHY".into()),
        content_digest: Some(Digest::sha256(b"bytes")),
        schema: Some(SchemaFingerprint {
            digest: Digest::sha256(b"schema"),
            format: SchemaFormat::Arrow,
            columns: Some(12),
        }),
        media_type: Some("application/vnd.apache.arrow.file".into()),
        auth: Some(CredentialRef::alias("lake_reader").unwrap()),
        freshness: Freshness {
            ttl_micros: Some(3_600_000_000),
            expires_at: Some(1_700_003_600_000_000),
            observed_at: Some(1_700_000_000_000_000),
            sla: Some("hourly".into()),
        },
        scope: Some(PointerScope::Permanent),
    }
}

#[test]
fn canonical_json_round_trips() {
    for p in [
        full(),
        DatasetPointer::new(Locator::parse("noetl://acme/p/results/1/s/0/0/1").unwrap()),
    ] {
        let c = p.to_canonical_json().unwrap();
        assert_eq!(DatasetPointer::from_canonical_json(&c).unwrap(), p);
        assert_eq!(
            DatasetPointer::from_canonical_json(&c)
                .unwrap()
                .to_canonical_json()
                .unwrap(),
            c
        );
    }
    let c = DatasetPointer::new(Locator::parse("gs://bkt/k").unwrap())
        .to_canonical_json()
        .unwrap();
    assert_eq!(c, r#"{"locator":"gs://bkt/k"}"#);
    let c = full().to_canonical_json().unwrap();
    assert!(c.contains(r#""format":"arrow""#), "{c}");
    assert!(c.contains(r#""scope":"permanent""#), "{c}");
    assert!(c.contains(r#""auth":{"alias":"lake_reader"}"#), "{c}");
}

#[test]
fn wire_spellings() {
    for (f, s) in [
        (SchemaFormat::Arrow, "arrow"),
        (SchemaFormat::Jsonschema, "jsonschema"),
        (SchemaFormat::SqlDdlDigest, "sql-ddl-digest"),
    ] {
        assert_eq!(serde_json::to_value(f).unwrap(), json!(s));
    }
    for (sc, s) in [
        (PointerScope::Step, "step"),
        (PointerScope::Execution, "execution"),
        (PointerScope::Workflow, "workflow"),
        (PointerScope::Permanent, "permanent"),
    ] {
        assert_eq!(serde_json::to_value(sc).unwrap(), json!(s));
    }
}

fn with(f: impl FnOnce(&mut DatasetPointer)) -> DatasetPointer {
    let mut p = full();
    f(&mut p);
    p
}

#[test]
fn validate_refuses_bad_fields_without_echo() {
    let cases: Vec<(DatasetPointer, &str)> = vec![
        (with(|p| p.version_id = Some(String::new())), "version_id"),
        (with(|p| p.version_id = Some("a b".into())), "whitespace"),
        (with(|p| p.version_id = Some("x".repeat(257))), "1..=256"),
        (
            with(|p| p.version_id = Some(format!("token={SECRET}"))),
            "credential-bearing",
        ),
        (
            with(|p| p.version_id = Some(format!("-----BEGIN-{SECRET}"))),
            "PEM",
        ),
        (
            with(|p| p.version_id = Some(format!("u:{SECRET}@h"))),
            "userinfo",
        ),
        (with(|p| p.version_id = Some(JWT.into())), "JWT"),
        (
            with(|p| p.version_id = Some(format!("\"{SECRET}\""))),
            "quote",
        ),
        (
            with(|p| p.media_type = Some("Application/JSON".into())),
            "media_type",
        ),
        (
            with(|p| p.media_type = Some("application/json; charset=utf-8".into())),
            "media_type",
        ),
        (with(|p| p.media_type = Some("json".into())), "media_type"),
        (with(|p| p.freshness.ttl_micros = Some(-1)), "negative"),
        (with(|p| p.freshness.observed_at = Some(-1)), "negative"),
        (
            with(|p| p.freshness.expires_at = Some(1)),
            "before observed_at",
        ),
        (
            with(|p| p.freshness.ttl_micros = Some(1)),
            "observed_at + ttl_micros",
        ),
        (
            with(|p| p.freshness.sla = Some(String::new())),
            "freshness.sla",
        ),
        (
            with(|p| p.freshness.sla = Some(format!("password={SECRET}"))),
            "credential-bearing",
        ),
        (
            with(|p| {
                p.auth = Some(CredentialRef::Alias(
                    CredentialAlias::new(format!("-----BEGIN{SECRET}")).unwrap(),
                ))
            }),
            "inline secret material",
        ),
    ];
    for (p, rule) in cases {
        let e = p.validate().expect_err(rule).to_string();
        assert!(e.contains(rule), "expected {rule:?} in {e:?}");
        assert!(!e.contains(SECRET), "error echoes the secret: {e}");
        assert!(p.to_canonical_json().is_err());
    }
    // Overflow in observed_at + ttl is refused, not wrapped.
    let p = with(|p| {
        p.freshness = Freshness {
            ttl_micros: Some(i64::MAX),
            observed_at: Some(1),
            expires_at: Some(i64::MAX),
            sla: None,
        }
    });
    assert!(p.validate().is_err());
    // Partial freshness is fine.
    with(|p| p.freshness.ttl_micros = None).validate().unwrap();
    with(|p| p.freshness = Freshness::default())
        .validate()
        .unwrap();
}

#[test]
fn content_cap_is_64_kib() {
    assert_eq!(MAX_POINTER_CONTENT_BYTES, 65_536);
    check_content_size(65_536).unwrap();
    let e = check_content_size(65_537).unwrap_err().to_string();
    assert!(e.contains("65536"), "{e}");
    // Over-cap content is refused before it is parsed.
    let big = format!(
        r#"{{"locator":"gs://bkt/k","version_id":"{}"}}"#,
        "a".repeat(MAX_POINTER_CONTENT_BYTES)
    );
    let e = DatasetPointer::from_canonical_json(&big)
        .unwrap_err()
        .to_string();
    assert!(e.contains("cap"), "{e}");
    // The largest pointer the field caps allow is far under the content cap.
    let max = with(|p| {
        p.locator = Locator::parse(&format!("s3://bkt/{}", "a".repeat(2048 - 9))).unwrap();
        p.version_id = Some("v".repeat(256));
        p.freshness.sla = Some("s".repeat(128));
        p.auth = Some(CredentialRef::secret(&format!("gsm://{}", "p".repeat(500))).unwrap());
    });
    assert!(max.to_canonical_json().unwrap().len() < MAX_POINTER_CONTENT_BYTES / 8);
}

#[test]
fn no_rows_no_columns_no_payload_can_be_smuggled() {
    let base = full().to_canonical_json().unwrap();
    let mut v: serde_json::Value = serde_json::from_str(&base).unwrap();
    let smuggle: Vec<(&str, serde_json::Value)> = vec![
        ("rows", json!([[1, "alice"], [2, "bob"]])),
        ("data", json!("aGVsbG8=")),
        ("payload", json!({"a": 1})),
        ("columns", json!(["id", "name"])),
        ("sample", json!([{"id": 1}])),
    ];
    for (k, val) in smuggle {
        let mut w = v.clone();
        w[k] = val;
        let s = catalog_model::ids::canonical_json(&w);
        let e = DatasetPointer::from_canonical_json(&s)
            .unwrap_err()
            .to_string();
        assert!(e.contains("unknown field"), "{k}: {e}");
        assert!(!e.contains("alice"), "{e}");
    }
    // Column names inside the schema fingerprint, or a schema body.
    for schema in [
        json!({"digest": Digest::sha256(b"s").to_string(), "format": "arrow", "columns": 2, "names": ["id", "name"]}),
        json!({"digest": Digest::sha256(b"s").to_string(), "format": "arrow", "columns": ["id", "name"]}),
        json!({"digest": Digest::sha256(b"s").to_string(), "format": "jsonschema", "body": {"type": "object"}}),
        json!({"digest": Digest::sha256(b"s").to_string(), "format": "avro"}),
    ] {
        v["schema"] = schema.clone();
        let s = catalog_model::ids::canonical_json(&v);
        assert!(DatasetPointer::from_canonical_json(&s).is_err(), "{schema}");
    }
    // Unknown fields in freshness and auth.
    let mut w: serde_json::Value = serde_json::from_str(&base).unwrap();
    w["freshness"]["rows"] = json!(1);
    assert!(DatasetPointer::from_canonical_json(&catalog_model::ids::canonical_json(&w)).is_err());
    let mut w: serde_json::Value = serde_json::from_str(&base).unwrap();
    w["auth"]["value"] = json!("hunter2");
    assert!(DatasetPointer::from_canonical_json(&catalog_model::ids::canonical_json(&w)).is_err());
}

#[test]
fn from_canonical_json_refuses_non_canonical_and_invalid_without_echo() {
    // Not canonical: whitespace, or a locator that normalizes differently.
    assert!(DatasetPointer::from_canonical_json(r#"{ "locator":"gs://bkt/k"}"#).is_err());
    let e = DatasetPointer::from_canonical_json(r#"{"locator":"GS://bkt/k"}"#)
        .unwrap_err()
        .to_string();
    assert!(e.contains("non-canonical"), "{e}");
    // An explicit empty freshness is a second spelling of the default.
    assert!(
        DatasetPointer::from_canonical_json(r#"{"freshness":{},"locator":"gs://bkt/k"}"#).is_err()
    );
    for (content, rule) in [
        (
            format!(r#"{{"locator":"https://admin:{SECRET}@data.example.com/x"}}"#),
            "userinfo",
        ),
        (
            format!(r#"{{"locator":"https://data.example.com/x?token={SECRET}"}}"#),
            "credential-bearing",
        ),
        (
            format!(r#"{{"auth":{{"secret":"vault://x?token={SECRET}"}},"locator":"gs://bkt/k"}}"#),
            "invalid secret ref",
        ),
        (
            format!(r#"{{"content_digest":"{SECRET}","locator":"gs://bkt/k"}}"#),
            "wrong type",
        ),
        (
            format!(r#"{{"locator":"gs://bkt/k","scope":"{SECRET}"}}"#),
            "wrong type",
        ),
        (
            format!(
                r#"{{"locator":"gs://bkt/k","schema":{{"columns":"{SECRET}","digest":"{}","format":"arrow"}}}}"#,
                Digest::sha256(b"s")
            ),
            "wrong type",
        ),
        (
            format!(r#"{{"locator":"gs://bkt/k","version_id":"password={SECRET}"}}"#),
            "credential-bearing",
        ),
        (
            format!(r#"{{"{SECRET}":1,"locator":"gs://bkt/k"}}"#),
            "unknown field",
        ),
        (
            r#"{"-----BEGIN PRIVATE KEY-----":1,"locator":"gs://bkt/k"}"#.to_string(),
            "unknown field",
        ),
        (format!(r#"{{"locator":"{SECRET}"#), "JSON"),
    ] {
        let e = DatasetPointer::from_canonical_json(&content)
            .expect_err(&content)
            .to_string();
        assert!(e.contains(rule), "expected {rule:?} in {e:?}");
        assert!(!e.contains(SECRET), "error echoes the secret: {e}");
        assert!(!e.contains("BEGIN"), "error echoes PEM: {e}");
    }
}

// ---------------------------------------------------------------------------
// Plain serde validates (no bypass of `validate()`)
// ---------------------------------------------------------------------------

#[test]
fn plain_serde_round_trips_valid_pointers() {
    for p in [
        full(),
        DatasetPointer::new(Locator::parse("gs://bkt/k").unwrap()),
    ] {
        let s = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<DatasetPointer>(&s).unwrap(), p);
        let v = serde_json::to_value(&p).unwrap();
        assert_eq!(serde_json::from_value::<DatasetPointer>(v).unwrap(), p);
    }
    // Plain serde is lenient about spelling (whitespace, key order, `{}`), but
    // never about validity.
    let p: DatasetPointer =
        serde_json::from_str(r#"{ "freshness": {}, "locator": "gs://bkt/k" }"#).unwrap();
    assert_eq!(
        p,
        DatasetPointer::new(Locator::parse("gs://bkt/k").unwrap())
    );
}

#[test]
fn plain_serde_refuses_what_validate_refuses_without_echo() {
    let big = "a".repeat(MAX_POINTER_CONTENT_BYTES + 1);
    let cases: Vec<(String, &str)> = vec![
        (
            format!(
                r#"{{"locator":"s3://bkt/k","version_id":"-----BEGIN-PRIVATE-KEY-----MII{SECRET}"}}"#
            ),
            "PEM",
        ),
        (
            format!(r#"{{"locator":"s3://bkt/k","version_id":"token={SECRET}"}}"#),
            "credential-bearing",
        ),
        (
            format!(r#"{{"locator":"s3://bkt/k","version_id":"private_token={SECRET}"}}"#),
            "credential-bearing",
        ),
        (
            format!(r#"{{"locator":"s3://bkt/k","version_id":"{JWT}"}}"#),
            "JWT",
        ),
        (
            format!(r#"{{"locator":"s3://bkt/k","media_type":"Application/{SECRET}"}}"#),
            "media_type",
        ),
        (
            r#"{"locator":"s3://bkt/k","media_type":"application/json; charset=utf-8"}"#.into(),
            "media_type",
        ),
        (
            r#"{"freshness":{"ttl_micros":-1},"locator":"s3://bkt/k"}"#.into(),
            "negative",
        ),
        (
            r#"{"freshness":{"expires_at":1,"observed_at":2},"locator":"s3://bkt/k"}"#.into(),
            "before observed_at",
        ),
        (
            r#"{"freshness":{"expires_at":5,"observed_at":2,"ttl_micros":1},"locator":"s3://bkt/k"}"#
                .into(),
            "observed_at + ttl_micros",
        ),
        (
            format!(r#"{{"freshness":{{"sla":"password={SECRET}"}},"locator":"s3://bkt/k"}}"#),
            "credential-bearing",
        ),
        (
            format!(r#"{{"freshness":{{"sla":"{}"}},"locator":"s3://bkt/k"}}"#, "s".repeat(1 << 20)),
            "1..=128",
        ),
        // Content over the 64 KiB cap: refused (here by the per-field cap,
        // which keeps every valid pointer far under 64 KiB).
        (
            format!(r#"{{"locator":"s3://bkt/k","version_id":"{big}"}}"#),
            "1..=256",
        ),
        (
            format!(r#"{{"locator":"s3://bkt/k","{SECRET}":1}}"#),
            "unknown field",
        ),
    ];
    for (content, rule) in &cases {
        let e = serde_json::from_str::<DatasetPointer>(content)
            .expect_err(rule)
            .to_string();
        assert!(e.contains(rule), "expected {rule:?} in {e:?}");
        assert!(!e.contains(SECRET), "error echoes the secret: {e}");
        let v: serde_json::Value = serde_json::from_str(content).unwrap();
        let e = serde_json::from_value::<DatasetPointer>(v)
            .expect_err(rule)
            .to_string();
        assert!(e.contains(rule), "from_value: expected {rule:?} in {e:?}");
        // The canonical decoder refuses it too, with a redacted message.
        let e = DatasetPointer::from_canonical_json(content)
            .expect_err(rule)
            .to_string();
        assert!(!e.contains(SECRET), "error echoes the secret: {e}");
    }
    // Over-cap content through the canonical decoder names the cap.
    let e = DatasetPointer::from_canonical_json(&cases[11].0)
        .unwrap_err()
        .to_string();
    assert!(e.contains("cap"), "{e}");
    // `Freshness` on its own validates too.
    assert!(serde_json::from_str::<Freshness>(r#"{"ttl_micros":-1}"#).is_err());
    assert!(serde_json::from_str::<Freshness>(r#"{"sla":"token=x"}"#).is_err());
    assert!(serde_json::from_str::<Freshness>(r#"{"bogus":1}"#).is_err());
    assert_eq!(
        serde_json::from_str::<Freshness>(r#"{"sla":"hourly"}"#).unwrap(),
        Freshness {
            sla: Some("hourly".into()),
            ..Freshness::default()
        }
    );
}

/// Left to the PR 20 publish-time scan (design §2.7 PR 7 notes): a bare base64
/// key body with no `-----BEGIN` / `PRIVATE KEY` marker, split across
/// `version_id` and `freshness.sla`, is not detected — each field is checked on
/// its own, by shape. Pinned so closing the gap is a visible change.
#[test]
fn bare_base64_split_across_fields_is_left_to_the_publish_scan() {
    let p = with(|p| {
        p.version_id = Some("MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7".into());
        p.freshness.sla = Some("VJTUt9Us8cKjMzEfYyjiWA4R4/M2bS1GB4t7NXp98C3SC6dVMvDu".into());
    });
    p.validate().unwrap();
    let c = p.to_canonical_json().unwrap();
    assert_eq!(DatasetPointer::from_canonical_json(&c).unwrap(), p);
}

// ---------------------------------------------------------------------------
// WasmModule.location (ModuleLocation) refuses inline credentials
// ---------------------------------------------------------------------------

#[test]
fn module_location_refuses_inline_credentials_without_echo() {
    use catalog_model::typed::ModuleLocation;
    for (s, rule) in [
        (
            format!("https://user:{SECRET}@host.example.com/m.wasm"),
            "userinfo",
        ),
        (
            format!("s3://b/m.wasm?X-Amz-Signature={SECRET}"),
            "signed-URL",
        ),
        (
            format!("https://h.example.com/m.wasm?private_token={SECRET}"),
            "credential-bearing",
        ),
        (
            format!("noetl://prod/plugins/x?token={SECRET}"),
            "credential-bearing",
        ),
        (format!("-----BEGIN-PRIVATE-KEY-----{SECRET}"), "PEM"),
        (format!("https://h.example.com/{JWT}"), "JWT"),
        (format!("u:{SECRET}@h"), "userinfo"),
    ] {
        let e = ModuleLocation::new(s.clone()).expect_err(&s).to_string();
        assert!(e.starts_with("invalid location: "), "{e}");
        assert!(e.contains(rule), "expected {rule:?} in {e:?}");
        assert!(!e.contains(SECRET), "error echoes the secret: {e}");
        // serde goes through the same constructor.
        let e = serde_json::from_value::<ModuleLocation>(json!(s))
            .expect_err(&s)
            .to_string();
        assert!(e.contains(rule), "serde: expected {rule:?} in {e:?}");
        assert!(!e.contains(SECRET), "serde error echoes the secret: {e}");
    }
    // Locations valid before this check still are.
    for s in [
        "noetl://prod/plugins/system/orchestrate@7",
        "s3://bkt/plugins/m.wasm",
        "https://plugins.example.com/m.wasm",
        "plugins/system/orchestrate.wasm",
    ] {
        ModuleLocation::new(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
}
