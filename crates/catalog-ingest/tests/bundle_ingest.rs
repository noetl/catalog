//! **`bundle:` ingest end to end against a real store** (roadmap PR 18).
//!
//! Signed, unsigned and tampered bundles built by the test-only port of the noetl/cli
//! writer and signer (`common`), under every trust mode:
//!
//! * a trusted signed bundle registers its member playbooks (v1 rows, store-allocated
//!   revisions) and then the bundle entity; an unchanged re-ingest appends nothing;
//! * every refusal — tampered manifest, member or signature, a swapped key, the wrong
//!   context, an unknown or revoked publisher, an unsigned bundle under `Trusted`,
//!   `DenyAll`, a namespace mismatch, a type conflict — writes **nothing**;
//! * bundle ingest writes **no v2 row**, with `CATALOG_V2_WRITES` off or on, and
//!   the two runs are identical;
//! * no refusal's text carries key or signature bytes, base64, config contents,
//!   member contents or parser messages.

mod common;

use catalog_ingest::bundle::{
    self, BundleError, BundleReport, TrustConfig, TrustUnavailable, ATTR_BUNDLE,
    ATTR_MANIFEST_DIGEST, ATTR_PUBLISHER, ATTR_SEMVER, ATTR_SOURCE, UNSIGNED,
};
use catalog_model::{
    canonical_digest, AttributeValue, Bundle, Digest, Entity, Parts, RelationKind,
};
use catalog_store::CatalogStore;
use common::*;

const ENTRY: &str = "demo/entry";
const CHILD: &str = "demo/child";
const BUNDLE_PATH: &str = "demo/bundles/demo_entry";

fn ingest(
    store: &mut CatalogStore,
    bytes: &[u8],
    trust: &TrustConfig,
) -> Result<BundleReport, BundleError> {
    bundle::ingest_bundle(store, bytes, NS, trust, AT)
}

fn text(store: &CatalogStore, path: &str, name: &str) -> Option<String> {
    match store
        .attributes(path)
        .expect("attributes")
        .get(name)?
        .value
        .clone()
    {
        AttributeValue::Text(s) => Some(s),
        other => panic!("{name} on {path} is not Text: {other:?}"),
    }
}

/// Nothing at all is recorded for the fixture's paths or types.
fn assert_nothing_written(store: &CatalogStore, what: &str) {
    for path in [ENTRY, CHILD, BUNDLE_PATH] {
        assert!(
            store.versions(path).expect("versions").is_empty(),
            "{what}: {path} was registered"
        );
        assert!(
            store.attributes(path).expect("attributes").is_empty(),
            "{what}: {path} has attributes"
        );
        assert!(
            store.relations_from(path).expect("relations").is_empty(),
            "{what}: {path} has relations"
        );
    }
    assert!(
        store.resource_types().expect("types").is_empty(),
        "{what}: a resource type was declared"
    );
}

/// Run `bytes` under `trust` into a fresh store; it must be refused as `want` and
/// write nothing.
fn assert_refused(bytes: &[u8], trust: &TrustConfig, want: BundleError, what: &str) {
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    let err = ingest(&mut store, bytes, trust).expect_err(what);
    assert_eq!(err, want, "{what}: {err}");
    assert_nothing_written(&store, what);
}

#[test]
fn a_trusted_signed_bundle_registers_its_members_then_the_bundle() {
    let key = Key::test();
    let fx = Fixture::demo();
    let bytes = fx.signed(&key);
    let manifest = fx.manifest_bytes();
    let manifest_digest = Digest::sha256(&manifest);
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);

    let report = ingest(&mut store, &bytes, &trusted_trust(&key)).expect("ingest");
    assert_eq!(report.registered, 2);
    assert_eq!(report.unchanged, 0);
    assert_eq!(report.bundle_path.as_str(), BUNDLE_PATH);
    assert_eq!(report.bundle_revision, 1);
    assert!(!report.bundle_unchanged);
    assert_eq!(report.semver, "1.0.0");
    assert_eq!(report.manifest_digest, manifest_digest);
    assert_eq!(
        report.publisher.as_ref().map(|p| p.as_str()),
        Some(key.id.as_str())
    );

    // Members: v1 rows, revision 1, content byte for byte, the bundle attributes.
    for (path, member) in [(ENTRY, "src/entry.yaml"), (CHILD, "src/child.yaml")] {
        let latest = store.latest(path).expect("latest").expect(path);
        assert_eq!(latest.resource_type, "playbook");
        assert_eq!(latest.version, 1);
        assert!(latest.meta.is_none(), "{path} carries meta");
        let source = String::from_utf8(fx.files[member].clone()).expect("utf8");
        assert_eq!(latest.content.as_deref(), Some(source.as_str()));
        assert_eq!(
            text(&store, path, ATTR_SOURCE).as_deref(),
            Some(format!("bundle:{}", manifest_digest.hex()).as_str())
        );
        assert_eq!(
            text(&store, path, ATTR_MANIFEST_DIGEST),
            Some(manifest_digest.to_string())
        );
        assert_eq!(text(&store, path, ATTR_PUBLISHER), Some(key.id.clone()));
        assert_eq!(
            text(&store, path, ATTR_BUNDLE).as_deref(),
            Some(BUNDLE_PATH)
        );
        // A full-semver metadata.version is not a label (same rule as dir:/git:).
        assert_eq!(
            text(&store, path, catalog_ingest::METADATA_VERSION_ATTRIBUTE),
            None
        );
    }

    // The bundle entity: the PR 5 facade, signed, with its derived attributes.
    let entity = store.latest(BUNDLE_PATH).expect("latest").expect("bundle");
    assert_eq!(entity.resource_type, "bundle");
    assert!(entity.meta.is_none());
    let attrs = store.attributes(BUNDLE_PATH).expect("attrs");
    assert_eq!(
        text(&store, BUNDLE_PATH, ATTR_SEMVER).as_deref(),
        Some("1.0.0")
    );
    let parts = Parts {
        entity: entity.clone(),
        attributes: attrs.values().cloned().collect(),
        relations: Vec::new(),
        meta: None,
        lifecycle: None,
    };
    let facade = Bundle::from_parts(&parts).expect("the stored bundle reads back as a facade");
    assert_eq!(facade.entry, ENTRY);
    let sig = facade.signature.as_ref().expect("signed");
    assert_eq!(sig.publisher.as_str(), key.id);
    assert_eq!(sig.over, manifest_digest);
    assert_eq!(sig.context, "noetl-bundle/v1");
    let paths: Vec<&str> = facade.playbooks.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(paths, [CHILD, ENTRY]);
    let entry_pb = facade
        .playbooks
        .iter()
        .find(|p| p.path.as_str() == ENTRY)
        .unwrap();
    assert_eq!(entry_pb.children.len(), 1);
    assert_eq!(entry_pb.children[0].as_str(), CHILD);
    assert_eq!(
        facade
            .capabilities
            .tools
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["playbook", "shell"]
    );

    // The in-memory lock: complete, pinned to the registered revisions and the
    // catalog canonical digests (not persisted: no lock entity exists).
    let lock = &report.lock;
    lock.validate().expect("lock validates");
    assert_eq!(lock.entry.as_str(), ENTRY);
    assert_eq!(lock.bundle.as_str(), BUNDLE_PATH);
    for e in &lock.entries {
        let source = String::from_utf8(fx.files[&e.member].clone()).unwrap();
        assert_eq!(e.revision, 1);
        assert_eq!(e.digest, canonical_digest(&source).unwrap());
        assert_eq!(e.raw_digest, Digest::sha256(source.as_bytes()));
    }
    assert!(store.resources_of_type("lock").expect("locks").is_empty());

    // Types declared once, with noetl's declarations.
    assert!(store.resource_type("playbook").expect("type").is_some());
    assert!(store.resource_type("bundle").expect("type").is_some());
}

#[test]
fn re_ingesting_an_unchanged_bundle_appends_nothing() {
    let key = Key::test();
    let bytes = Fixture::demo().signed(&key);
    let trust = trusted_trust(&key);
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    let first = ingest(&mut store, &bytes, &trust).expect("first");
    let parts = store.part_counts();
    let types = store.resource_types().expect("types");
    let second = ingest(&mut store, &bytes, &trust).expect("second");
    assert_eq!(second.registered, 2);
    assert_eq!(second.unchanged, 2);
    assert!(second.bundle_unchanged);
    assert_eq!(second.bundle_revision, first.bundle_revision);
    assert_eq!(second.lock, first.lock);
    assert_eq!(second.relations + second.attributes, 0);
    assert_eq!(store.resource_types().expect("types"), types);
    assert_eq!(store.part_counts(), parts);
    for path in [ENTRY, CHILD, BUNDLE_PATH] {
        assert_eq!(store.versions(path).expect("versions").len(), 1, "{path}");
    }
}

#[test]
fn an_unsigned_bundle_ingests_under_open_and_is_refused_under_trusted() {
    let fx = Fixture::demo();
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    let report = ingest(&mut store, &fx.unsigned(), &open_trust()).expect("open admits");
    assert_eq!(report.publisher, None);
    assert_eq!(
        text(&store, ENTRY, ATTR_PUBLISHER).as_deref(),
        Some(UNSIGNED)
    );
    let entity = store.latest(BUNDLE_PATH).expect("latest").expect("bundle");
    assert!(
        !entity.content.unwrap_or_default().contains("signature"),
        "an unsigned bundle records no SignatureRef"
    );

    assert_refused(
        &fx.unsigned(),
        &trusted_trust(&Key::test()),
        BundleError::Unsigned,
        "unsigned under trusted",
    );
}

#[test]
fn a_valid_signature_from_an_unknown_publisher_ingests_only_under_open() {
    let other = Key::other();
    let bytes = Fixture::demo().signed(&other);
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    let report = ingest(&mut store, &bytes, &open_trust()).expect("open admits");
    assert_eq!(
        report.publisher.map(|p| p.to_string()),
        Some(other.id.clone())
    );

    assert_refused(
        &bytes,
        &trusted_trust(&Key::test()),
        BundleError::Untrusted("the publisher is not trusted in the target namespace"),
        "unknown publisher under trusted",
    );
}

#[test]
fn tampering_is_refused_under_every_mode_and_writes_nothing() {
    let key = Key::test();
    let other = Key::other();
    let fx = Fixture::demo();
    let m = fx.manifest_bytes();
    let sig = key.raw_signature(&m, b"noetl-bundle/v1");

    // The manifest changed after signing (version bumped, digests intact).
    let mut tampered = fx.clone();
    tampered.manifest.version = "1.0.1".into();
    let manifest_changed =
        tampered.with_signature(&tampered.manifest_bytes(), key.sign_manifest(&m));

    // A member byte changed after signing: the signature still verifies, the
    // manifest's sha256 does not.
    let mut member_changed_fx = fx.clone();
    member_changed_fx
        .files
        .get_mut("src/child.yaml")
        .unwrap()
        .extend_from_slice(b"# appended\n");
    let member_changed = member_changed_fx.with_signature(&m, key.sign_manifest(&m));

    let cases: Vec<(&str, Vec<u8>, BundleError)> = vec![
        (
            "manifest changed after signing",
            manifest_changed,
            BundleError::BadSignature("the signature does not verify over the manifest"),
        ),
        (
            "member changed after signing",
            member_changed,
            BundleError::DigestMismatch("a member's size does not match the manifest"),
        ),
        (
            "key swapped (another key's id and key, the original signature)",
            fx.with_signature(&m, key.envelope(&other.id, &other.public_key, &sig)),
            BundleError::BadSignature("the signature does not verify over the manifest"),
        ),
        (
            "publisher id of another key",
            fx.with_signature(&m, key.envelope(&other.id, &key.public_key, &sig)),
            BundleError::BadSignature("the publisher id does not match the public key"),
        ),
        (
            "wrong FIPS 204 context",
            fx.with_signature(
                &m,
                key.envelope(
                    &key.id,
                    &key.public_key,
                    &key.raw_signature(&m, b"noetl-bundle/v2"),
                ),
            ),
            BundleError::BadSignature("the signature does not verify over the manifest"),
        ),
        (
            "empty context",
            fx.with_signature(
                &m,
                key.envelope(&key.id, &key.public_key, &key.raw_signature(&m, b"")),
            ),
            BundleError::BadSignature("the signature does not verify over the manifest"),
        ),
        (
            "unsupported algorithm",
            fx.with_signature(
                &m,
                envelope_json("ML-DSA-65", &key.id, &b64(&key.public_key), &b64(&sig)),
            ),
            BundleError::BadSignature("unsupported signature algorithm"),
        ),
        (
            "truncated signature",
            fx.with_signature(&m, key.envelope(&key.id, &key.public_key, &sig[..100])),
            BundleError::BadSignature("the signature has the wrong length"),
        ),
        (
            "truncated public key",
            fx.with_signature(
                &m,
                envelope_json(
                    "ML-DSA-87",
                    &catalog_model::PublisherId::from_public_key(&key.public_key[..64]).to_string(),
                    &b64(&key.public_key[..64]),
                    &b64(&sig),
                ),
            ),
            BundleError::BadSignature("the public key has the wrong length"),
        ),
        (
            "non-canonical envelope (pretty-printed)",
            fx.with_signature(&m, {
                let v: serde_json::Value = serde_json::from_slice(&key.sign_manifest(&m)).unwrap();
                let mut out = serde_json::to_vec_pretty(&v).unwrap();
                out.push(b'\n');
                out
            }),
            BundleError::BadSignature("signature.json is not in canonical form"),
        ),
        (
            "envelope with an unknown field",
            fx.with_signature(&m, {
                let mut s = key.sign_manifest(&m);
                s.truncate(s.len() - 2);
                s.extend_from_slice(b",\"seed\":\"AAAA\"}\n");
                s
            }),
            BundleError::BadSignature("signature.json is not a signature envelope"),
        ),
        (
            "non-JSON envelope",
            fx.with_signature(&m, b"not json\n".to_vec()),
            BundleError::BadSignature("signature.json is not a signature envelope"),
        ),
    ];
    let trusts: [(&str, TrustConfig); 2] =
        [("trusted", trusted_trust(&key)), ("open", open_trust())];
    for (what, bytes, want) in &cases {
        for (mode, trust) in &trusts {
            assert_refused(bytes, trust, *want, &format!("{what} ({mode})"));
        }
    }

    // A stripped signature is an unsigned bundle: refused under Trusted.
    assert_refused(
        &fx.unsigned(),
        &trusted_trust(&key),
        BundleError::Unsigned,
        "signature stripped",
    );
}

#[test]
fn a_revoked_key_is_refused_under_every_mode() {
    let key = Key::test();
    let bytes = Fixture::demo().signed(&key);
    let configs = [
        (
            "trusted, revoked in the namespace",
            trust(
                vec![key_entry(NS, &key, revoked())],
                vec![policy(NS, trusted_mode(&[&key.id]))],
            ),
        ),
        (
            "open, revoked in the namespace",
            trust(
                vec![key_entry(NS, &key, revoked())],
                vec![policy(NS, open_mode())],
            ),
        ),
        (
            "open, revoked in another namespace",
            trust(
                vec![key_entry("elsewhere", &key, revoked())],
                vec![policy(NS, open_mode())],
            ),
        ),
    ];
    for (what, t) in &configs {
        assert_refused(&bytes, t, BundleError::RevokedKey, what);
    }
}

#[test]
fn trusted_requires_an_active_configured_key_in_the_namespace() {
    let key = Key::test();
    let bytes = Fixture::demo().signed(&key);
    assert_refused(
        &bytes,
        &trust(vec![], vec![policy(NS, trusted_mode(&[&key.id]))]),
        BundleError::Untrusted("the publisher has no configured key in the target namespace"),
        "trusted id, no key",
    );
    assert_refused(
        &bytes,
        &trust(
            vec![key_entry("elsewhere", &key, active())],
            vec![policy(NS, trusted_mode(&[&key.id]))],
        ),
        BundleError::Untrusted("the publisher has no configured key in the target namespace"),
        "trusted id, key only in another namespace",
    );
    // A configured key of another algorithm label never satisfies Trusted.
    let mut odd = key_entry(NS, &key, active());
    odd["alg"] = serde_json::json!("ML-DSA-65");
    assert_refused(
        &bytes,
        &trust(vec![odd], vec![policy(NS, trusted_mode(&[&key.id]))]),
        BundleError::Untrusted("the publisher's configured key is not an ML-DSA-87 key"),
        "trusted id, key of another algorithm",
    );
}

#[test]
fn deny_all_refuses_before_any_json_in_the_bundle_is_parsed() {
    // A structurally valid archive whose manifest and signature are not JSON at all:
    // under DenyAll the refusal is the policy's, never a parse error.
    let mut files = std::collections::BTreeMap::new();
    files.insert("signature.json".to_string(), b"{{{ not json".to_vec());
    files.insert("src/a.yaml".to_string(), b"kind: Playbook\n".to_vec());
    let garbage = write_archive(b"{{{ not json", &files);
    let signed = Fixture::demo().signed(&Key::test());

    for bytes in [&garbage, &signed] {
        assert_refused(
            bytes,
            &trust(vec![], vec![policy(NS, deny_all_mode())]),
            BundleError::PolicyDenied,
            "explicit deny_all",
        );
        assert_refused(
            bytes,
            &trust(vec![], vec![policy("elsewhere", open_mode())]),
            BundleError::PolicyDenied,
            "no policy for the namespace",
        );
        assert_refused(
            bytes,
            &TrustConfig::unavailable(TrustUnavailable::Unset),
            BundleError::TrustUnavailable(TrustUnavailable::Unset),
            "trust config unset",
        );
    }
    // The same garbage under Open is refused by the parser, which proves the order.
    assert_refused(
        &garbage,
        &open_trust(),
        BundleError::BadSignature("signature.json is not a signature envelope"),
        "garbage under open",
    );
}

#[test]
fn members_must_name_their_own_path_in_the_target_namespace() {
    let entry = "kind: Playbook\nmetadata:\n  name: e\n  path: demo/e\n";
    let build = |child_src: &str| {
        Fixture::build(
            "b",
            "0.1.0",
            "src/e.yaml",
            &[
                Pb {
                    member: "src/e.yaml",
                    name: "e",
                    source: entry,
                    children: &["src/c.yaml"],
                },
                Pb {
                    member: "src/c.yaml",
                    name: "c",
                    source: child_src,
                    children: &[],
                },
            ],
            &["playbook"],
        )
        .unsigned()
    };
    let open = open_trust();
    assert_refused(
        &build("kind: Playbook\nmetadata:\n  name: c\n  path: other/c\n"),
        &open,
        BundleError::NamespaceMismatch(
            "a bundle playbook's metadata.path is outside the target namespace",
        ),
        "cross-namespace member",
    );
    assert_refused(
        &build("kind: Playbook\nmetadata:\n  name: c\n"),
        &open,
        BundleError::NamespaceMismatch("a bundle playbook has no metadata.path"),
        "member without metadata.path",
    );
    assert_refused(
        &build("kind: Playbook\nmetadata:\n  name: c\n  path: demo/e\n"),
        &open,
        BundleError::Malformed("two bundle playbooks declare the same metadata.path"),
        "two members, one path",
    );
    // A member may not claim a reserved typed segment (`catalog_model::typed`): not
    // the bundle's own path, nor another bundle's, a key's, the trust policy's, a
    // tool's or a lock's — under Open any publisher could otherwise squat them.
    for (path, what) in [
        ("demo/bundles/b", "member at the bundle's own path"),
        ("demo/bundles/other", "member at another bundle's path"),
        (
            "demo/keys/np-0123456789abcdef0123456789abcdef",
            "member at a key path",
        ),
        ("demo/trust/policy", "member at the trust policy path"),
        ("demo/tools/http", "member at a tool path"),
        ("demo/locks/e", "member at a lock path"),
    ] {
        assert_refused(
            &build(&format!(
                "kind: Playbook\nmetadata:\n  name: c\n  path: {path}\n"
            )),
            &open,
            BundleError::NamespaceMismatch(
                "a bundle playbook's metadata.path is under a reserved typed segment",
            ),
            what,
        );
    }
    assert_refused(
        &build("kind: Credential\nmetadata:\n  name: c\n  path: demo/c\n"),
        &open,
        BundleError::Malformed("a bundle member is not kind: Playbook"),
        "non-playbook member",
    );

    // The whole demo bundle into another namespace (which is Open there).
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    let err = bundle::ingest_bundle(
        &mut store,
        &Fixture::demo().unsigned(),
        "other",
        &trust(vec![], vec![policy("other", open_mode())]),
        AT,
    )
    .expect_err("cross namespace");
    assert_eq!(err.category(), "namespace_mismatch");
    assert!(store.resource_types().expect("types").is_empty());

    // The read-only system namespace is never a target.
    let err = bundle::verify_bundle(
        &Fixture::demo().unsigned(),
        "system",
        &trust(vec![], vec![policy("system", open_mode())]),
    )
    .expect_err("system");
    assert_eq!(
        err,
        BundleError::NamespaceMismatch("the system namespace is read-only")
    );
}

#[test]
fn manifest_inconsistencies_are_refused() {
    let base = Fixture::demo();
    let open = open_trust();
    let mut cases: Vec<(&str, Fixture, BundleError)> = Vec::new();

    let mut f = base.clone();
    f.manifest.entry = "src/missing.yaml".into();
    cases.push((
        "entry not a playbook",
        f,
        BundleError::Malformed("the entry is not one of the bundle's playbooks"),
    ));
    let mut f = base.clone();
    f.manifest.playbooks[1].children = vec!["src/missing.yaml".into()];
    cases.push((
        "child not carried",
        f,
        BundleError::Malformed("a playbook calls a child the bundle does not carry"),
    ));
    let mut f = base.clone();
    f.manifest.playbooks[0].digest = format!("sha256:{}", "0".repeat(64));
    cases.push((
        "playbook digest mismatch",
        f,
        BundleError::DigestMismatch("a playbook's digest does not match its bytes"),
    ));
    let mut f = base.clone();
    f.manifest.files[0].sha256 = "0".repeat(64);
    cases.push((
        "file sha256 mismatch",
        f,
        BundleError::DigestMismatch("a member's sha256 does not match the manifest"),
    ));
    let mut f = base.clone();
    f.manifest.format = "noetl-bundle/2".into();
    cases.push((
        "unsupported format",
        f,
        BundleError::Malformed("unsupported bundle format"),
    ));
    let mut f = base.clone();
    f.manifest.version = "1.0".into();
    cases.push((
        "non-semver version",
        f,
        BundleError::Malformed("the bundle version is not semver"),
    ));
    let mut f = base.clone();
    f.manifest.name = "../evil".into();
    cases.push((
        "invalid name",
        f,
        BundleError::Malformed("invalid bundle name"),
    ));
    let mut f = base.clone();
    let extra = b"kind: Playbook\nmetadata:\n  path: demo/extra\n".to_vec();
    f.manifest.files.push(catalog_extract::bundle::FileEntry {
        path: "src/extra.yaml".into(),
        sha256: sha256_hex(&extra),
        size: extra.len() as u64,
    });
    f.files.insert("src/extra.yaml".into(), extra);
    cases.push((
        "a file that is not a playbook",
        f,
        BundleError::Malformed("the bundle carries a file that is not a playbook"),
    ));
    let mut f = base.clone();
    f.manifest.files.pop();
    cases.push((
        "a member not listed",
        f,
        BundleError::Malformed("a bundle member is not listed in the manifest"),
    ));
    let mut f = base.clone();
    let listed = f.manifest.files[0].clone();
    f.manifest.files.push(listed);
    cases.push((
        "a file listed twice",
        f,
        BundleError::Malformed("the manifest lists a file twice"),
    ));
    let mut f = base.clone();
    f.manifest.capabilities.tools.push("a\u{7}b".into());
    cases.push((
        "control character",
        f,
        BundleError::Malformed("the manifest has a control character"),
    ));

    for (what, f, want) in cases {
        assert_refused(&f.unsigned(), &open, want, what);
    }

    // A listed file missing from the archive.
    let mut f = base.clone();
    f.files.remove("src/child.yaml");
    let bytes = write_archive(&base.manifest_bytes(), &f.files);
    assert_refused(
        &bytes,
        &open,
        BundleError::Malformed("a manifest file is not in the bundle"),
        "listed but missing",
    );
}

#[test]
fn a_type_conflict_is_refused_before_anything_is_written() {
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    let src = "kind: Credential\nmetadata:\n  path: demo/child\n";
    store
        .register(Entity {
            resource_type: "credential".into(),
            path: CHILD.into(),
            version: 1,
            entity_id: 0,
            content: Some(src.into()),
            content_sha256: catalog_ingest::sha256_hex(src.as_bytes()),
            archived_at: None,
            meta: None,
        })
        .expect("seed");
    let parts = store.part_counts();
    let err = ingest(&mut store, &Fixture::demo().unsigned(), &open_trust()).expect_err("conflict");
    assert_eq!(
        err,
        BundleError::TypeConflict("a target path is recorded under another resource type")
    );
    assert!(store.versions(ENTRY).expect("v").is_empty());
    assert!(store.versions(BUNDLE_PATH).expect("v").is_empty());
    assert_eq!(store.versions(CHILD).expect("v").len(), 1);
    assert_eq!(store.part_counts(), parts);
}

/// Seed `path` as a `credential` at version 1 and archive it, so the other type is
/// recorded **only on archived rows** (no live version).
fn seed_archived_credential(store: &mut CatalogStore, path: &str) {
    let src = format!("kind: Credential\nmetadata:\n  path: {path}\n");
    store
        .register(Entity {
            resource_type: "credential".into(),
            path: path.into(),
            version: 1,
            entity_id: 0,
            content: Some(src.clone()),
            content_sha256: catalog_ingest::sha256_hex(src.as_bytes()),
            archived_at: None,
            meta: None,
        })
        .expect("seed");
    store.archive(path, 1, AT).expect("archive");
    assert!(
        store.versions(path).expect("v").is_empty(),
        "no live version"
    );
    let recorded: Vec<String> = store
        .revisions(path)
        .expect("revisions")
        .into_iter()
        .map(|r| r.entity.resource_type)
        .collect();
    assert_eq!(
        recorded,
        ["credential"],
        "the archived type is still recorded"
    );
}

/// Regression (PR 18 round 1, P1): the pre-flight reads the **full recorded
/// history**, not the live `versions()`. A type recorded only on archived rows of a
/// **later** member (`src/entry.yaml` → `demo/entry`, registered after
/// `src/child.yaml` → `demo/child`) must refuse the whole bundle before the first
/// append — the earlier member is not written.
#[test]
fn an_archived_type_conflict_on_a_later_member_refuses_the_whole_bundle() {
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    seed_archived_credential(&mut store, ENTRY);
    let parts = store.part_counts();
    let entry_revisions = store.revisions(ENTRY).expect("revisions");

    let err = ingest(&mut store, &Fixture::demo().unsigned(), &open_trust()).expect_err("conflict");
    assert_eq!(
        err,
        BundleError::TypeConflict("a target path is recorded under another resource type")
    );
    // The earlier member was NOT written: no live and no recorded rows at all.
    assert!(store.versions(CHILD).expect("v").is_empty());
    assert!(store.revisions(CHILD).expect("revisions").is_empty());
    assert!(store.attributes(CHILD).expect("attributes").is_empty());
    assert!(store.relations_from(CHILD).expect("relations").is_empty());
    assert!(store.revisions(BUNDLE_PATH).expect("revisions").is_empty());
    // The conflicting path is untouched, and nothing at all was appended.
    assert_eq!(store.revisions(ENTRY).expect("revisions"), entry_revisions);
    assert_eq!(store.part_counts(), parts);
}

/// The same for the bundle entity itself, registered last: an archived other-type
/// record at `<ns>/bundles/<name>` refuses before any member is written.
#[test]
fn an_archived_type_conflict_on_the_bundle_path_refuses_before_any_member() {
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    seed_archived_credential(&mut store, BUNDLE_PATH);
    let parts = store.part_counts();

    let err = ingest(&mut store, &Fixture::demo().unsigned(), &open_trust()).expect_err("conflict");
    assert_eq!(
        err,
        BundleError::TypeConflict("a target path is recorded under another resource type")
    );
    for path in [ENTRY, CHILD] {
        assert!(
            store.revisions(path).expect("revisions").is_empty(),
            "{path}"
        );
    }
    assert_eq!(store.part_counts(), parts);
}

/// Everything bundle ingest left at `path`, comparable across stores.
fn snapshot(store: &CatalogStore, path: &str) -> String {
    format!(
        "{:?}|{:?}|{:?}",
        store.versions(path).expect("versions"),
        store.attributes(path).expect("attributes"),
        store.relations_from(path).expect("relations"),
    )
}

#[test]
fn bundle_ingest_writes_no_v2_row_with_the_gate_off_or_on() {
    let key = Key::test();
    let fx = Fixture::demo();
    let bytes = fx.signed(&key);
    let trust = trusted_trust(&key);
    let mut snapshots = Vec::new();
    for v2 in [false, true] {
        let dir = tempfile::tempdir().expect("td");
        let mut store = open_store(dir.path(), v2);
        assert_eq!(store.v2_writes_enabled(), v2);
        let report = ingest(&mut store, &bytes, &trust).expect("ingest");
        for path in [ENTRY, CHILD, BUNDLE_PATH] {
            for rv in store.revisions(path).expect("revisions") {
                assert!(rv.entity.meta.is_none(), "v2={v2}: {path} carries meta");
            }
            for r in store.relations_from(path).expect("relations") {
                assert!(
                    !matches!(
                        r.kind,
                        RelationKind::DependsOn(_)
                            | RelationKind::Produces
                            | RelationKind::Consumes
                    ),
                    "v2={v2}: {path} has a v2 relation {:?}",
                    r.kind
                );
            }
            let v1 = "1.0.0".parse().expect("semver");
            assert_eq!(store.revision_by_semver(path, &v1).expect("semver"), None);
        }
        // No digest index row (written only by the gated publish/import).
        for e in &report.lock.entries {
            assert!(
                store
                    .paths_with_digest(&e.digest)
                    .expect("digest")
                    .is_empty(),
                "v2={v2}: a digest index row exists for {}",
                e.path
            );
        }
        assert!(store.resources_of_type("lock").expect("locks").is_empty());
        snapshots.push((
            report.lock.clone(),
            [ENTRY, CHILD, BUNDLE_PATH].map(|p| snapshot(&store, p)),
            store.resource_types().expect("types"),
        ));
    }
    assert_eq!(snapshots[0], snapshots[1], "the gate changes nothing");
}

/// Every refusal's Display and Debug is category-only: none carries secrets or
/// attacker-controlled bytes.
#[test]
fn refusals_carry_no_key_signature_config_or_content_text() {
    let key = Key::test();
    let other = Key::other();
    let fx = Fixture::demo();
    let m = fx.manifest_bytes();
    let sig = key.raw_signature(&m, b"noetl-bundle/v1");
    let pk_b64 = b64(&key.public_key);
    let sig_b64 = b64(&sig);

    let config_secret_reason = "compromised-by-operator-xyzzy";
    let mut revoked_entry = key_entry(NS, &key, revoked());
    revoked_entry["status"]["reason"] = serde_json::json!(config_secret_reason);

    let mut bad_member = fx.clone();
    bad_member.files.insert(
        "src/child.yaml".into(),
        b"echo SECRET-MEMBER-CONTENT".to_vec(),
    );

    let runs: Vec<(Vec<u8>, TrustConfig)> = vec![
        (
            fx.with_signature(&m, key.envelope(&other.id, &other.public_key, &sig)),
            open_trust(),
        ),
        (
            fx.with_signature(&m, envelope_json("ML-DSA-65", &key.id, &pk_b64, &sig_b64)),
            open_trust(),
        ),
        (
            fx.with_signature(
                &m,
                envelope_json("ML-DSA-87", &key.id, "!!notb64", &sig_b64),
            ),
            open_trust(),
        ),
        (
            fx.signed(&key),
            trust(vec![revoked_entry], vec![policy(NS, open_mode())]),
        ),
        (fx.signed(&other), trusted_trust(&key)),
        (fx.unsigned(), trusted_trust(&key)),
        (write_archive(&m, &bad_member.files), open_trust()),
        (
            write_archive(b"{\"format\": SECRET-MANIFEST", &fx.files),
            open_trust(),
        ),
        (
            fx.signed(&key),
            TrustConfig::from_json_bytes(
                format!("{{\"publisher_keys\":[],\"seed\":\"{pk_b64}\"}}").as_bytes(),
            ),
        ),
    ];
    let forbidden: Vec<String> = vec![
        pk_b64[..48].to_string(),
        sig_b64[..48].to_string(),
        b64(&other.public_key)[..48].to_string(),
        config_secret_reason.to_string(),
        "SECRET".to_string(),
        "seed".to_string(),
        "echo".to_string(),
        "line ".to_string(),
        "column".to_string(),
        "expected".to_string(),
        "src/child".to_string(),
        "demo/child".to_string(),
    ];
    let mut seen = std::collections::BTreeSet::new();
    for (bytes, trust) in &runs {
        let err = bundle::verify_bundle(bytes, NS, trust).expect_err("refused");
        seen.insert(err.category());
        for rendered in [err.to_string(), format!("{err:?}"), format!("{trust:?}")] {
            for f in &forbidden {
                assert!(
                    !rendered.contains(f.as_str()),
                    "{rendered:?} contains {f:?}"
                );
            }
        }
    }
    assert!(
        seen.len() >= 6,
        "the corpus must cover several categories: {seen:?}"
    );
}

// ---------------------------------------------------------------------------
// PR 18 round 2: the store planning pre-flight, stale provenance, manifest identity
// ---------------------------------------------------------------------------

/// Seed `path` as `resource_type` at revision `u32::MAX` with content no bundle
/// carries, so the next registration of different content has no revision left.
fn seed_at_u32_max(store: &mut CatalogStore, resource_type: &str, path: &str) {
    let src = format!("seeded at u32::MAX: {path}\n");
    store
        .register(Entity {
            resource_type: resource_type.into(),
            path: path.into(),
            version: u32::MAX,
            entity_id: 0,
            content: Some(src.clone()),
            content_sha256: catalog_ingest::sha256_hex(src.as_bytes()),
            archived_at: None,
            meta: None,
        })
        .expect("seed at u32::MAX");
}

/// Regression (PR 18 round 2, P1): revision exhaustion on a **later** member
/// (`demo/entry`, registered after `demo/child`) is refused by the pre-flight,
/// before the first append: the earlier member is not written.
#[test]
fn revision_exhaustion_on_a_later_member_refuses_before_any_append() {
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    seed_at_u32_max(&mut store, "playbook", ENTRY);
    let parts = store.part_counts();
    let entry_revisions = store.revisions(ENTRY).expect("revisions");

    let err =
        ingest(&mut store, &Fixture::demo().unsigned(), &open_trust()).expect_err("exhausted");
    assert_eq!(
        err,
        BundleError::Store {
            stage: "pre-flight",
            registered: 0
        }
    );
    for path in [CHILD, BUNDLE_PATH] {
        assert!(
            store.revisions(path).expect("revisions").is_empty(),
            "{path}"
        );
        assert!(
            store.attributes(path).expect("attributes").is_empty(),
            "{path}"
        );
        assert!(
            store.relations_from(path).expect("relations").is_empty(),
            "{path}"
        );
    }
    assert_eq!(store.revisions(ENTRY).expect("revisions"), entry_revisions);
    assert_eq!(store.part_counts(), parts, "nothing at all was appended");
}

/// The same for the bundle path, registered last: refused before any member.
#[test]
fn revision_exhaustion_on_the_bundle_path_refuses_before_any_member() {
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    seed_at_u32_max(&mut store, "bundle", BUNDLE_PATH);
    let parts = store.part_counts();

    let err =
        ingest(&mut store, &Fixture::demo().unsigned(), &open_trust()).expect_err("exhausted");
    assert_eq!(
        err,
        BundleError::Store {
            stage: "pre-flight",
            registered: 0
        }
    );
    for path in [ENTRY, CHILD] {
        assert!(
            store.revisions(path).expect("revisions").is_empty(),
            "{path}"
        );
        assert!(
            store.attributes(path).expect("attributes").is_empty(),
            "{path}"
        );
    }
    assert!(store.resource_type("playbook").expect("type").is_none());
    assert_eq!(store.part_counts(), parts, "nothing at all was appended");
}

/// Every `ingest.bundle.*` name is under the store's ingest-label prefix, so the
/// store's stale-label unset covers all of them.
#[test]
fn every_bundle_provenance_attribute_is_an_ingest_label() {
    for name in [
        ATTR_SOURCE,
        ATTR_MANIFEST_DIGEST,
        ATTR_PUBLISHER,
        ATTR_BUNDLE,
        ATTR_SEMVER,
    ] {
        assert!(
            name.starts_with(catalog_store::BUNDLE_PROVENANCE_PREFIX),
            "{name}"
        );
        assert!(catalog_store::is_ingest_label(name), "{name}");
    }
}

/// Regression (PR 18 round 2, P2): a signed bundle registers `demo/child` with its
/// publisher; a later `dir:` ingest of **changed** content at the same path appends
/// a new revision that must carry **no** `ingest.bundle.*` attribute (v1 `Unset`
/// rows), so unsigned content is never attributed to the bundle's publisher.
#[test]
fn a_later_dir_ingest_clears_bundle_provenance() {
    let key = Key::test();
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    ingest(
        &mut store,
        &Fixture::demo().signed(&key),
        &trusted_trust(&key),
    )
    .expect("bundle");
    assert_eq!(text(&store, CHILD, ATTR_PUBLISHER), Some(key.id.clone()));

    let src_dir = tempfile::tempdir().expect("src");
    let child = std::fs::read_to_string(fixtures_dir().join("cli_input/child.yaml"))
        .expect("child.yaml")
        .replace("echo child", "echo changed child");
    std::fs::write(src_dir.path().join("child.yaml"), child).expect("write");
    let run = catalog_ingest::ingest(
        &mut store,
        &catalog_ingest::Source::Dir(src_dir.path().to_path_buf()),
        "",
        AT + 1,
    )
    .expect("dir ingest");
    assert_eq!((run.registered, run.unchanged), (1, 0), "{}", run.summary());

    let latest = store.latest(CHILD).expect("latest").expect("child");
    assert_eq!(latest.version, 2, "a new revision");
    let attrs = store.attributes(CHILD).expect("attributes");
    let stale: Vec<&String> = attrs
        .keys()
        .filter(|n| n.starts_with("ingest.bundle."))
        .collect();
    assert!(stale.is_empty(), "stale bundle provenance: {stale:?}");
    // The untouched member keeps its (accurate) provenance.
    assert_eq!(text(&store, ENTRY, ATTR_PUBLISHER), Some(key.id.clone()));
}

/// Regression (PR 18 round 2, P2): a changed manifest whose bundle facade is
/// identical (only `version` changed) must not deduplicate onto the old bundle
/// revision: a new bundle revision records the new manifest digest and semver. The
/// members' bytes are unchanged, so they deduplicate — and the report says their
/// provenance was **not** recorded (it is still the first manifest's).
#[test]
fn a_changed_manifest_with_an_identical_facade_records_a_new_bundle_revision() {
    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    let first_fx = Fixture::demo();
    let first_digest = Digest::sha256(&first_fx.manifest_bytes());
    let first = ingest(&mut store, &first_fx.unsigned(), &open_trust()).expect("first");
    assert_eq!(first.bundle_revision, 1);
    assert_eq!(first.members.len(), 2);
    assert!(first.members.iter().all(|m| m.provenance_recorded));

    let mut fx = Fixture::demo();
    fx.manifest.version = "1.0.1".into();
    let digest = Digest::sha256(&fx.manifest_bytes());
    assert_ne!(digest, first_digest);
    let second = ingest(&mut store, &fx.unsigned(), &open_trust()).expect("second");
    assert!(!second.bundle_unchanged, "{}", second.summary());
    assert_eq!(second.bundle_revision, 2);
    assert_eq!(second.lock.bundle_revision, 2);
    assert_eq!(second.semver, "1.0.1");
    // Same facade content in both revisions; the recorded provenance is the new one.
    let revs = store.revisions(BUNDLE_PATH).expect("revisions");
    assert_eq!(revs.len(), 2);
    assert_eq!(revs[0].entity.content, revs[1].entity.content);
    assert_eq!(
        text(&store, BUNDLE_PATH, ATTR_MANIFEST_DIGEST),
        Some(digest.to_string())
    );
    assert_eq!(
        text(&store, BUNDLE_PATH, ATTR_SEMVER).as_deref(),
        Some("1.0.1")
    );

    // Members: same bytes, deduplicated, provenance NOT recorded — and reported so.
    assert_eq!(second.unchanged, 2);
    for m in &second.members {
        assert_eq!(m.revision, 1, "{}", m.path);
        assert!(!m.provenance_recorded, "{}", m.path);
        assert_eq!(
            text(&store, m.path.as_str(), ATTR_MANIFEST_DIGEST),
            Some(first_digest.to_string()),
            "{}: still the first manifest's",
            m.path
        );
    }
    assert!(
        second.summary().contains("provenance_recorded=0"),
        "{}",
        second.summary()
    );

    // Re-ingesting the second manifest is now a full no-op.
    let parts = store.part_counts();
    let third = ingest(&mut store, &fx.unsigned(), &open_trust()).expect("third");
    assert!(third.bundle_unchanged);
    assert_eq!(third.bundle_revision, 2);
    assert_eq!(store.part_counts(), parts);
}
