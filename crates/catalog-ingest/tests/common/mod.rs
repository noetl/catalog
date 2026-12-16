//! Test-only `.noetl` bundle builder and trust-config helpers (roadmap PR 18).
//!
//! The writer and signer are an **independent port** of noetl/cli, not a call into
//! the catalog's reader code, so a test that reads what this writes checks the reader
//! against the producer's format rather than against itself:
//!
//! * [`header`] / [`write_archive`] — `src/bundle/mod.rs` `append_member` / `write`;
//! * [`manifest_bytes`] — `src/bundle/compile.rs`: `to_vec_pretty(&manifest)` + `\n`;
//! * [`Key::sign_manifest`] — `src/bundle/sign.rs` `PublisherKey::sign_manifest`
//!   (deterministic ML-DSA-87, context `noetl-bundle/v1`), seeded with
//!   [`TEST_SEED`], the seed the CLI's own signature test uses.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use catalog_extract::bundle::{
    Capabilities, FileEntry, Manifest, NoetlVersions, PlaybookEntry, FORMAT,
};
use catalog_ingest::bundle::TrustConfig;
use catalog_store::{CatalogStore, StoreConfig};
use ml_dsa::{Keypair, MlDsa87, SigningKey};
use serde_json::{json, Value};

/// The CLI's test seed (`sign.rs` tests: `PublisherKey::from_seed([9u8; 32])`).
pub const TEST_SEED: [u8; 32] = [9; 32];
/// A second key, for "another publisher" cases.
pub const OTHER_SEED: [u8; 32] = [8; 32];
/// The namespace every fixture playbook lives in.
pub const NS: &str = "demo";
/// Extraction timestamp (epoch micros) the tests register at.
pub const AT: i64 = 1_760_000_000_000_000;

const B64: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::STANDARD;

pub fn b64(bytes: &[u8]) -> String {
    B64.encode(bytes)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    catalog_model::Digest::sha256(bytes).hex().to_string()
}

// ---------------------------------------------------------------------------
// The ustar writer (noetl/cli `append_member` / `write`)
// ---------------------------------------------------------------------------

fn ustar_split(path: &str) -> Option<(&str, &str)> {
    if path.len() <= 100 {
        return Some(("", path));
    }
    path.match_indices('/')
        .map(|(i, _)| (&path[..i], &path[i + 1..]))
        .find(|(prefix, name)| prefix.len() <= 155 && !name.is_empty() && name.len() <= 100)
}

/// The canonical header the CLI writes for a regular file.
pub fn header(path: &str, size: usize) -> [u8; 512] {
    let (prefix, name) = ustar_split(path).expect("a storable path");
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    let octal = |h: &mut [u8; 512], at: usize, width: usize, value: u64| {
        let text = format!("{:0w$o}", value, w = width - 1);
        h[at..at + width - 1].copy_from_slice(text.as_bytes());
    };
    octal(&mut h, 100, 8, 0o644);
    octal(&mut h, 108, 8, 0);
    octal(&mut h, 116, 8, 0);
    octal(&mut h, 124, 12, size as u64);
    octal(&mut h, 136, 12, 0);
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    fix_checksum(&mut h);
    h
}

/// Recompute a header's checksum (6 octal digits, NUL, space), so a test can drift
/// another field and still reach the canonical-header check.
pub fn fix_checksum(h: &mut [u8; 512]) {
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

/// Append one member: `header` as given, then `data` zero-padded to 512.
pub fn append_raw(out: &mut Vec<u8>, header: &[u8; 512], data: &[u8]) {
    out.extend_from_slice(header);
    out.extend_from_slice(data);
    out.resize(out.len().div_ceil(512) * 512, 0);
}

/// Append one canonical member.
pub fn append_member(out: &mut Vec<u8>, path: &str, data: &[u8]) {
    append_raw(out, &header(path, data.len()), data);
}

/// The end-of-archive marker: two zero blocks.
pub fn finish(out: &mut Vec<u8>) {
    out.extend_from_slice(&[0u8; 1024]);
}

/// The CLI's `write`: the manifest first, then every other member in `BTreeMap`
/// order, then two zero blocks.
pub fn write_archive(manifest: &[u8], files: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    append_member(&mut out, "manifest.json", manifest);
    for (path, data) in files {
        append_member(&mut out, path, data);
    }
    finish(&mut out);
    out
}

/// `compile.rs`: `serde_json::to_vec_pretty(&manifest)` plus `\n`.
pub fn manifest_bytes(m: &Manifest) -> Vec<u8> {
    let mut out = serde_json::to_vec_pretty(m).expect("serialize manifest");
    out.push(b'\n');
    out
}

// ---------------------------------------------------------------------------
// Signing (noetl/cli `PublisherKey`)
// ---------------------------------------------------------------------------

pub struct Key {
    sk: SigningKey<MlDsa87>,
    pub public_key: Vec<u8>,
    pub id: String,
}

impl Key {
    pub fn from_seed(seed: [u8; 32]) -> Self {
        let sk = SigningKey::<MlDsa87>::from_seed(&seed.into());
        // Through the trait, as the CLI's `Keypair` import implies.
        let public_key = Keypair::verifying_key(&sk).encode().as_slice().to_vec();
        let id = catalog_model::PublisherId::from_public_key(&public_key).to_string();
        Key { sk, public_key, id }
    }

    pub fn test() -> Self {
        Self::from_seed(TEST_SEED)
    }

    pub fn other() -> Self {
        Self::from_seed(OTHER_SEED)
    }

    /// The raw signature over `msg` with FIPS 204 context `ctx`.
    pub fn raw_signature(&self, msg: &[u8], ctx: &[u8]) -> Vec<u8> {
        self.sk
            .expanded_key()
            .sign_deterministic(msg, ctx)
            .expect("short context")
            .encode()
            .as_slice()
            .to_vec()
    }

    /// The `signature.json` member, exactly as the CLI writes it.
    pub fn sign_manifest(&self, manifest: &[u8]) -> Vec<u8> {
        self.envelope(
            &self.id,
            &self.public_key,
            &self.raw_signature(manifest, b"noetl-bundle/v1"),
        )
    }

    /// A `signature.json` with arbitrary parts (field order as the CLI's).
    pub fn envelope(&self, publisher: &str, public_key: &[u8], sig: &[u8]) -> Vec<u8> {
        envelope_json("ML-DSA-87", publisher, &b64(public_key), &b64(sig))
    }
}

/// `serde_json::to_vec` of `{alg, publisher, public_key, signature}` plus `\n`.
pub fn envelope_json(alg: &str, publisher: &str, public_key: &str, sig: &str) -> Vec<u8> {
    let mut out = format!(
        "{{\"alg\":{},\"publisher\":{},\"public_key\":{},\"signature\":{}}}",
        json!(alg),
        json!(publisher),
        json!(public_key),
        json!(sig)
    )
    .into_bytes();
    out.push(b'\n');
    out
}

// ---------------------------------------------------------------------------
// The demo bundle
// ---------------------------------------------------------------------------

pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/bundle_fixtures")
}

/// A bundle's parts: the manifest DTO and its members.
#[derive(Clone)]
pub struct Fixture {
    pub manifest: Manifest,
    pub files: BTreeMap<String, Vec<u8>>,
}

/// One playbook to put in a [`Fixture`].
pub struct Pb<'a> {
    pub member: &'a str,
    pub name: &'a str,
    pub source: &'a str,
    pub children: &'a [&'a str],
}

impl Fixture {
    /// A manifest exactly as `noetl compile` would write it for these playbooks
    /// (sorted by member path; `tools`/`hosts` as given).
    pub fn build(name: &str, version: &str, entry: &str, pbs: &[Pb], tools: &[&str]) -> Self {
        let mut files = BTreeMap::new();
        let mut playbooks = Vec::new();
        for pb in pbs {
            files.insert(pb.member.to_string(), pb.source.as_bytes().to_vec());
            let mut children: Vec<String> = pb.children.iter().map(|c| c.to_string()).collect();
            children.sort();
            playbooks.push(PlaybookEntry {
                path: pb.member.to_string(),
                name: pb.name.to_string(),
                digest: format!("sha256:{}", sha256_hex(pb.source.as_bytes())),
                children,
            });
        }
        playbooks.sort_by(|a, b| a.path.cmp(&b.path));
        let manifest = Manifest {
            format: FORMAT.to_string(),
            name: name.to_string(),
            version: version.to_string(),
            entry: entry.to_string(),
            noetl: NoetlVersions {
                min: "9.15.0".to_string(),
                built_with: "9.20.0".to_string(),
            },
            playbooks,
            capabilities: Capabilities {
                tools: tools.iter().map(|t| t.to_string()).collect(),
                hosts: Vec::new(),
            },
            files: files
                .iter()
                .map(|(path, data)| FileEntry {
                    path: path.clone(),
                    sha256: sha256_hex(data),
                    size: data.len() as u64,
                })
                .collect(),
        };
        Fixture { manifest, files }
    }

    /// The two `cli_input/` playbooks: `src/entry.yaml` (`demo/entry`) calls
    /// `src/child.yaml` (`demo/child`).
    pub fn demo() -> Self {
        let dir = fixtures_dir().join("cli_input");
        let entry = std::fs::read_to_string(dir.join("entry.yaml")).expect("entry.yaml");
        let child = std::fs::read_to_string(dir.join("child.yaml")).expect("child.yaml");
        Self::build(
            "demo_entry",
            "1.0.0",
            "src/entry.yaml",
            &[
                Pb {
                    member: "src/entry.yaml",
                    name: "demo_entry",
                    source: &entry,
                    children: &["src/child.yaml"],
                },
                Pb {
                    member: "src/child.yaml",
                    name: "demo_child",
                    source: &child,
                    children: &[],
                },
            ],
            &["playbook", "shell"],
        )
    }

    pub fn manifest_bytes(&self) -> Vec<u8> {
        manifest_bytes(&self.manifest)
    }

    /// The unsigned `.noetl` bytes.
    pub fn unsigned(&self) -> Vec<u8> {
        write_archive(&self.manifest_bytes(), &self.files)
    }

    /// Signed by `key`, as `noetl bundle sign` writes it.
    pub fn signed(&self, key: &Key) -> Vec<u8> {
        let m = self.manifest_bytes();
        self.with_signature(&m, key.sign_manifest(&m))
    }

    /// The archive of `manifest` (exact bytes), this fixture's files and the given
    /// `signature.json` member.
    pub fn with_signature(&self, manifest: &[u8], signature: Vec<u8>) -> Vec<u8> {
        let mut all = self.files.clone();
        all.insert("signature.json".to_string(), signature);
        write_archive(manifest, &all)
    }
}

// ---------------------------------------------------------------------------
// Trust configs
// ---------------------------------------------------------------------------

/// A `publisher_keys[]` entry for `key` in `ns`.
pub fn key_entry(ns: &str, key: &Key, status: Value) -> Value {
    json!({
        "path": format!("{ns}/keys/{}", key.id),
        "revision": 1,
        "id": key.id,
        "alg": "ML-DSA-87",
        "public_key_b64": b64(&key.public_key),
        "status": status,
    })
}

pub fn active() -> Value {
    json!({"status": "active"})
}

pub fn revoked() -> Value {
    json!({"status": "revoked", "at": 1_700_000_000_000_000_i64, "reason": "compromised"})
}

/// A `trust_policies[]` entry.
pub fn policy(ns: &str, mode: Value) -> Value {
    json!({"namespace": ns, "revision": 1, "mode": mode})
}

pub fn open_mode() -> Value {
    json!({"mode": "open"})
}

pub fn deny_all_mode() -> Value {
    json!({"mode": "deny_all"})
}

/// `{"mode":"trusted","publishers":[ids sorted]}`.
pub fn trusted_mode(ids: &[&str]) -> Value {
    let mut ids: Vec<&str> = ids.to_vec();
    ids.sort();
    ids.dedup();
    json!({"mode": "trusted", "publishers": ids})
}

pub fn config_json(keys: Vec<Value>, policies: Vec<Value>) -> Vec<u8> {
    serde_json::to_vec(&json!({"publisher_keys": keys, "trust_policies": policies}))
        .expect("config json")
}

pub fn trust(keys: Vec<Value>, policies: Vec<Value>) -> TrustConfig {
    let t = TrustConfig::from_json_bytes(&config_json(keys, policies));
    assert_eq!(t.unavailable_reason(), None, "test config must load: {t:?}");
    t
}

/// `demo` is `Open`, no keys.
pub fn open_trust() -> TrustConfig {
    trust(vec![], vec![policy(NS, open_mode())])
}

/// `demo` trusts exactly `key`, which is configured and active there.
pub fn trusted_trust(key: &Key) -> TrustConfig {
    trust(
        vec![key_entry(NS, key, active())],
        vec![policy(NS, trusted_mode(&[&key.id]))],
    )
}

// ---------------------------------------------------------------------------
// Stores
// ---------------------------------------------------------------------------

pub fn open_store(root: &Path, v2_writes: bool) -> CatalogStore {
    CatalogStore::open(&StoreConfig::new(root).with_v2_writes(v2_writes)).expect("open store")
}
