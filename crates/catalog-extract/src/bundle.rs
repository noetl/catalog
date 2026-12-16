//! The `.noetl` bundle manifest (`noetl-bundle/1`, roadmap PR 18): a strict DTO of
//! what noetl/cli writes, its semantic checks against the archive members, the
//! member → catalog path mapping, and the [`catalog_model::Bundle`] facade.
//!
//! **Pure.** No archive reading, no signature, no trust, no I/O and no crypto beyond
//! the sha256 `catalog-model` already links: the archive reader, ML-DSA-87
//! verification and trust enforcement live in `catalog-ingest::bundle`, which calls
//! this module only after the archive structure, the trust pre-check and any present
//! signature have passed.
//!
//! # The producer (noetl/cli `src/bundle/{mod,compile}.rs`)
//!
//! `noetl compile` writes `manifest.json` as `serde_json::to_vec_pretty(&Manifest)`
//! plus `\n`, with the fields in [`Manifest`]'s declaration order. The CLI's
//! `Manifest` does **not** deny unknown fields (only its `signature.json` envelope
//! does), so neither does [`Manifest`]: an unknown key is ignored, exactly as the CLI
//! reader ignores it. Every check the CLI reader makes on the manifest is made here,
//! plus the catalog's own (marked *catalog* below).
//!
//! # Errors are category-only
//!
//! [`ManifestError`] carries a `&'static str` reason and nothing else: never a member
//! path, a file's content, a digest or serde error text, so a refusal can be logged
//! and returned without echoing attacker-controlled bytes.

use std::collections::{BTreeMap, BTreeSet};

use catalog_model::deps::LOCKS_SEGMENT;
use catalog_model::typed::{
    Bundle, BundleCaps, BundlePlaybook, SignatureRef, BUNDLES_SEGMENT, BUNDLE_FORMAT, KEYS_SEGMENT,
    TOOLS_SEGMENT, TRUST_POLICY_SUFFIX,
};
use catalog_model::{CatalogPath, Digest, Revision};
use serde::{Deserialize, Serialize};

/// The one format this reader accepts (noetl/cli `FORMAT`).
pub const FORMAT: &str = BUNDLE_FORMAT;
/// The manifest member; always the first archive member.
pub const MANIFEST: &str = "manifest.json";
/// The signature member (noetl/cli `sign::SIGNATURE`); right after the manifest.
pub const SIGNATURE: &str = "signature.json";
/// Where playbook sources live in a bundle.
pub const SRC_PREFIX: &str = "src/";
/// The largest bundle accepted (noetl/cli `MAX_BUNDLE_BYTES`).
pub const MAX_BUNDLE_BYTES: u64 = 64 * 1024 * 1024;
/// The largest single member (noetl/cli `MAX_FILE_BYTES`).
pub const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// The most archive members, manifest and signature included (noetl/cli `MAX_FILES`).
pub const MAX_FILES: usize = 4096;
/// The longest member path, in bytes (noetl/cli `MAX_PATH_LEN`).
pub const MAX_PATH_LEN: usize = 240;
/// The most `/`-separated components in a member path. *Catalog*: stricter than the
/// CLI, which caps only the length (owner sign-off item, design §7 row 18).
pub const MAX_PATH_DEPTH: usize = 16;
/// The longest bundle name (noetl/cli `check_name`).
pub const MAX_NAME_LEN: usize = 128;

// ---------------------------------------------------------------------------
// The DTO — field order is the CLI's serialized order
// ---------------------------------------------------------------------------

/// `manifest.json`, field for field and in the same order as noetl/cli `Manifest`, so
/// `serde_json::to_vec_pretty` of a parsed manifest reproduces the CLI's bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// `noetl-bundle/1`.
    pub format: String,
    pub name: String,
    /// Semver.
    pub version: String,
    /// The member path of the entry playbook.
    pub entry: String,
    pub noetl: NoetlVersions,
    /// Every playbook, sorted by member path.
    pub playbooks: Vec<PlaybookEntry>,
    pub capabilities: Capabilities,
    /// Every member except the manifest (and the signature), sorted by path.
    pub files: Vec<FileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoetlVersions {
    /// The oldest noetl that may load the bundle. Recorded, not gated here.
    pub min: String,
    /// The noetl that compiled it.
    pub built_with: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybookEntry {
    /// Member path (`src/...`).
    pub path: String,
    /// `metadata.name`.
    pub name: String,
    /// `sha256:<hex>` of the **raw member bytes** (not the catalog canonical digest).
    pub digest: String,
    /// Member paths of the playbooks this one calls; sorted.
    pub children: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capabilities {
    pub tools: Vec<String>,
    pub hosts: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    /// Lowercase hex sha256 of the raw member bytes.
    pub sha256: String,
    pub size: u64,
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why a manifest (or a member identity) was refused. Category plus a fixed reason;
/// see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestError {
    /// Not a well-formed `noetl-bundle/1` manifest, or a member that is not a
    /// catalogable playbook.
    Malformed(&'static str),
    /// A cap was exceeded.
    LimitExceeded(&'static str),
    /// A size or sha256 in the manifest does not match the member bytes.
    DigestMismatch(&'static str),
    /// A member's `metadata.path` is missing or outside the target namespace.
    NamespaceMismatch(&'static str),
}

impl ManifestError {
    /// The fixed reason, without the category.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Malformed(r)
            | Self::LimitExceeded(r)
            | Self::DigestMismatch(r)
            | Self::NamespaceMismatch(r) => r,
        }
    }
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let category = match self {
            Self::Malformed(_) => "malformed",
            Self::LimitExceeded(_) => "limit exceeded",
            Self::DigestMismatch(_) => "digest mismatch",
            Self::NamespaceMismatch(_) => "namespace mismatch",
        };
        write!(f, "{category}: {}", self.reason())
    }
}

impl std::error::Error for ManifestError {}

// ---------------------------------------------------------------------------
// Member paths
// ---------------------------------------------------------------------------

/// A member path is relative, `/`-separated ASCII made of plain names only
/// (noetl/cli `check_member_path`), at most [`MAX_PATH_LEN`] bytes and
/// [`MAX_PATH_DEPTH`] components (*catalog*).
pub fn check_member_path(path: &str) -> Result<(), ManifestError> {
    if path.is_empty() {
        return Err(ManifestError::Malformed("empty member path"));
    }
    if path.len() > MAX_PATH_LEN {
        return Err(ManifestError::LimitExceeded(
            "member path longer than 240 bytes",
        ));
    }
    if !path.is_ascii() || path.chars().any(|c| c.is_ascii_control()) {
        return Err(ManifestError::Malformed(
            "member path is not printable ASCII",
        ));
    }
    if path.starts_with('/') {
        return Err(ManifestError::Malformed("absolute member path"));
    }
    if path.contains('\\') {
        return Err(ManifestError::Malformed("backslash in a member path"));
    }
    if path
        .split('/')
        .any(|c| c.is_empty() || c == "." || c == "..")
    {
        return Err(ManifestError::Malformed(
            "member path has an empty, '.' or '..' component",
        ));
    }
    if path.split('/').count() > MAX_PATH_DEPTH {
        return Err(ManifestError::LimitExceeded(
            "member path deeper than 16 components",
        ));
    }
    Ok(())
}

/// A bundle name: 1–128 of `[A-Za-z0-9._-]`, starting with a letter or digit
/// (noetl/cli `check_name`).
pub fn check_name(name: &str) -> Result<(), ManifestError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(ManifestError::Malformed("invalid bundle name"))
    }
}

// ---------------------------------------------------------------------------
// Parsing and checks
// ---------------------------------------------------------------------------

/// Parse the exact manifest bytes and check everything the manifest says about
/// itself (format, name, versions, control characters).
///
/// `noetl.min` must be semver but is **not** gated: the catalog stores bundles, it
/// does not run them.
pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest, ManifestError> {
    let m: Manifest = serde_json::from_slice(bytes)
        .map_err(|_| ManifestError::Malformed("manifest.json is not a noetl-bundle manifest"))?;
    if manifest_strings(&m).any(|s| s.chars().any(char::is_control)) {
        return Err(ManifestError::Malformed(
            "the manifest has a control character",
        ));
    }
    if m.format != FORMAT {
        return Err(ManifestError::Malformed("unsupported bundle format"));
    }
    check_name(&m.name)?;
    if semver::Version::parse(&m.version).is_err() {
        return Err(ManifestError::Malformed("the bundle version is not semver"));
    }
    if semver::Version::parse(&m.noetl.min).is_err() {
        return Err(ManifestError::Malformed("noetl.min is not semver"));
    }
    Ok(m)
}

/// Every free-text manifest field (noetl/cli `m_strings`, plus `name`).
fn manifest_strings(m: &Manifest) -> impl Iterator<Item = &String> {
    [
        &m.format,
        &m.name,
        &m.version,
        &m.entry,
        &m.noetl.min,
        &m.noetl.built_with,
    ]
    .into_iter()
    .chain(m.playbooks.iter().flat_map(|p| {
        [&p.path, &p.name, &p.digest]
            .into_iter()
            .chain(p.children.iter())
    }))
    .chain(m.files.iter().map(|f| &f.path))
    .chain(m.capabilities.tools.iter())
    .chain(m.capabilities.hosts.iter())
}

/// Bind the manifest to the archive's members (every member except `manifest.json`
/// and `signature.json`), as noetl/cli `read` does:
///
/// * `files[]` is unique; every member is listed and every listed file is a member
///   under `src/`, with the listed size and raw-byte sha256;
/// * `playbooks[]` is unique; each is a listed file, UTF-8, with the listed
///   `sha256:<hex>` raw-byte digest; every child is one of the playbooks; the entry
///   is one of the playbooks;
/// * *catalog*: `files[]` and `playbooks[]` name the same members (the CLI compiler
///   only ever writes playbooks, and a non-playbook file would be carried by the
///   bundle but catalogued nowhere).
pub fn check_members(m: &Manifest, members: &BTreeMap<String, &[u8]>) -> Result<(), ManifestError> {
    let listed: BTreeSet<&str> = m.files.iter().map(|f| f.path.as_str()).collect();
    if listed.len() != m.files.len() {
        return Err(ManifestError::Malformed("the manifest lists a file twice"));
    }
    if members.keys().any(|p| !listed.contains(p.as_str())) {
        return Err(ManifestError::Malformed(
            "a bundle member is not listed in the manifest",
        ));
    }
    for file in &m.files {
        check_member_path(&file.path)?;
        if !file.path.starts_with(SRC_PREFIX) {
            return Err(ManifestError::Malformed("a manifest file is outside src/"));
        }
        let data = members.get(&file.path).ok_or(ManifestError::Malformed(
            "a manifest file is not in the bundle",
        ))?;
        if data.len() as u64 != file.size {
            return Err(ManifestError::DigestMismatch(
                "a member's size does not match the manifest",
            ));
        }
        if Digest::sha256(data).hex() != file.sha256 {
            return Err(ManifestError::DigestMismatch(
                "a member's sha256 does not match the manifest",
            ));
        }
    }

    let playbooks: BTreeSet<&str> = m.playbooks.iter().map(|p| p.path.as_str()).collect();
    if playbooks.len() != m.playbooks.len() {
        return Err(ManifestError::Malformed(
            "the manifest lists a playbook twice",
        ));
    }
    for pb in &m.playbooks {
        let data = members.get(&pb.path).ok_or(ManifestError::Malformed(
            "a manifest playbook is not a bundle file",
        ))?;
        if std::str::from_utf8(data).is_err() {
            return Err(ManifestError::Malformed("a bundle playbook is not UTF-8"));
        }
        if pb.digest != format!("sha256:{}", Digest::sha256(data).hex()) {
            return Err(ManifestError::DigestMismatch(
                "a playbook's digest does not match its bytes",
            ));
        }
        if pb.children.iter().any(|c| !playbooks.contains(c.as_str())) {
            return Err(ManifestError::Malformed(
                "a playbook calls a child the bundle does not carry",
            ));
        }
    }
    if !playbooks.contains(m.entry.as_str()) {
        return Err(ManifestError::Malformed(
            "the entry is not one of the bundle's playbooks",
        ));
    }
    if playbooks != listed {
        return Err(ManifestError::Malformed(
            "the bundle carries a file that is not a playbook",
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Member identity: member path -> catalog path
// ---------------------------------------------------------------------------

/// The catalog identity of one member playbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberIdentity {
    /// The member's own `metadata.path`: its catalog path.
    pub path: CatalogPath,
    /// [`catalog_model::canonical_digest`] of the member source — the digest the
    /// catalog pins (the manifest's `digest` is the raw-byte sha256).
    pub canonical_digest: Digest,
}

/// Whether `namespace` may receive a bundle: a valid namespace segment and not the
/// reserved, read-only `system` namespace (design §2.2: only internal seeding writes
/// it).
pub fn check_target_namespace(namespace: &str) -> Result<(), ManifestError> {
    let probe = CatalogPath::parse(&format!("{namespace}/{BUNDLES_SEGMENT}/probe"))
        .map_err(|_| ManifestError::NamespaceMismatch("invalid target namespace"))?;
    if probe.namespace() != namespace {
        return Err(ManifestError::NamespaceMismatch("invalid target namespace"));
    }
    if probe.is_system() {
        return Err(ManifestError::NamespaceMismatch(
            "the system namespace is read-only",
        ));
    }
    Ok(())
}

/// The second path segments the typed facades own (`catalog_model::typed`):
/// `<ns>/bundles/…`, `<ns>/keys/…`, `<ns>/trust/…`, `<ns>/tools/…` and
/// `<ns>/locks/…`. A member playbook may not claim one, or (under an `open` policy)
/// any publisher could squat e.g. `demo/bundles/foo` as a playbook and make a later
/// bundle named `foo` fail with a type conflict.
pub fn reserved_typed_segments() -> [&'static str; 5] {
    let trust = TRUST_POLICY_SUFFIX
        .split('/')
        .next()
        .unwrap_or(TRUST_POLICY_SUFFIX);
    [
        BUNDLES_SEGMENT,
        KEYS_SEGMENT,
        trust,
        TOOLS_SEGMENT,
        LOCKS_SEGMENT,
    ]
}

/// Whether `path`'s second segment (the first after the namespace) is one of
/// [`reserved_typed_segments`], compared ASCII case-insensitively (stricter).
fn is_reserved_typed_path(path: &CatalogPath) -> bool {
    let second = path.rest().split('/').next().unwrap_or("");
    reserved_typed_segments()
        .iter()
        .any(|s| second.eq_ignore_ascii_case(s))
}

/// The catalog identity of a member playbook source: it must be YAML with a
/// top-level `kind: Playbook` (any case) and a `metadata.path` that is a canonical
/// catalog path in `namespace`. A bundle never chooses a catalog path for a member;
/// the member names its own, and a missing or cross-namespace one refuses the whole
/// bundle.
pub fn member_identity(source: &str, namespace: &str) -> Result<MemberIdentity, ManifestError> {
    let doc: serde_yaml::Value = serde_yaml::from_str(source)
        .map_err(|_| ManifestError::Malformed("a bundle playbook is not YAML"))?;
    let kind = doc.get("kind").and_then(|k| k.as_str());
    if !kind.is_some_and(|k| k.eq_ignore_ascii_case("playbook")) {
        return Err(ManifestError::Malformed(
            "a bundle member is not kind: Playbook",
        ));
    }
    let raw = doc
        .get("metadata")
        .and_then(|m| m.get("path"))
        .and_then(|p| p.as_str())
        .ok_or(ManifestError::NamespaceMismatch(
            "a bundle playbook has no metadata.path",
        ))?;
    let path = CatalogPath::parse(raw).map_err(|_| {
        ManifestError::NamespaceMismatch("a bundle playbook's metadata.path is not canonical")
    })?;
    if path.namespace() != namespace {
        return Err(ManifestError::NamespaceMismatch(
            "a bundle playbook's metadata.path is outside the target namespace",
        ));
    }
    if is_reserved_typed_path(&path) {
        return Err(ManifestError::NamespaceMismatch(
            "a bundle playbook's metadata.path is under a reserved typed segment",
        ));
    }
    let canonical_digest = catalog_model::canonical_digest(source)
        .map_err(|_| ManifestError::Malformed("a bundle playbook has no canonical digest"))?;
    Ok(MemberIdentity {
        path,
        canonical_digest,
    })
}

/// `<namespace>/bundles/<manifest name>`.
pub fn bundle_path(namespace: &str, m: &Manifest) -> Result<CatalogPath, ManifestError> {
    check_name(&m.name)?;
    CatalogPath::parse(&format!("{namespace}/{BUNDLES_SEGMENT}/{}", m.name))
        .map_err(|_| ManifestError::Malformed("the bundle path is not canonical"))
}

// ---------------------------------------------------------------------------
// The facade
// ---------------------------------------------------------------------------

/// The [`Bundle`] facade for a checked manifest.
///
/// * `identities` maps every playbook member path to its [`MemberIdentity`]
///   ([`member_identity`]); a missing entry is refused;
/// * playbook `path`s, `children` and `entry` are **catalog paths**, `digest`s the
///   catalog **canonical** digests (the manifest's raw-byte digests are bound by the
///   manifest digest, which `signature.over` and the ingest attributes record);
/// * `children` are sorted and deduplicated; capabilities become sets;
/// * `revision` is a placeholder 1: the store allocates the real one, and the
///   revision is identity, not content;
/// * no `meta` (a v2 field; `meta.semver` is gated) and no `lifecycle`.
pub fn bundle_facade(
    namespace: &str,
    m: &Manifest,
    identities: &BTreeMap<String, MemberIdentity>,
    signature: Option<SignatureRef>,
) -> Result<Bundle, ManifestError> {
    let missing = ManifestError::Malformed("a bundle playbook has no catalog identity");
    let mut playbooks = Vec::with_capacity(m.playbooks.len());
    for pb in &m.playbooks {
        let id = identities.get(&pb.path).ok_or(missing)?;
        let mut children = Vec::with_capacity(pb.children.len());
        for c in &pb.children {
            children.push(identities.get(c).ok_or(missing)?.path.clone());
        }
        children.sort();
        children.dedup();
        playbooks.push(BundlePlaybook {
            path: id.path.clone(),
            digest: id.canonical_digest.clone(),
            children,
        });
    }
    let entry = identities.get(&m.entry).ok_or(missing)?.path.to_string();
    let noetl_min = semver::Version::parse(&m.noetl.min)
        .map_err(|_| ManifestError::Malformed("noetl.min is not semver"))?;
    let bundle = Bundle {
        path: bundle_path(namespace, m)?,
        revision: Revision(1),
        meta: None,
        lifecycle: None,
        format: m.format.clone(),
        entry,
        noetl_min,
        playbooks,
        capabilities: BundleCaps {
            tools: m.capabilities.tools.iter().cloned().collect(),
            hosts: m.capabilities.hosts.iter().cloned().collect(),
        },
        signature,
    };
    bundle
        .validate()
        .map_err(|_| ManifestError::Malformed("the bundle does not form a valid bundle facade"))?;
    Ok(bundle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_paths_follow_the_cli_rules_plus_a_depth_cap() {
        for ok in ["src/a.yaml", "src/lib/b.yaml", "manifest.json"] {
            assert_eq!(check_member_path(ok), Ok(()), "{ok}");
        }
        let deep_ok = format!("src/{}x.yaml", "d/".repeat(MAX_PATH_DEPTH - 2));
        assert_eq!(check_member_path(&deep_ok), Ok(()));
        let deep = format!("src/{}x.yaml", "d/".repeat(MAX_PATH_DEPTH - 1));
        assert!(matches!(
            check_member_path(&deep),
            Err(ManifestError::LimitExceeded(_))
        ));
        for bad in [
            "",
            "/src/a.yaml",
            "src/../a.yaml",
            "src/./a.yaml",
            "src//a.yaml",
            "src\\a.yaml",
            "src/\u{e9}.yaml",
            "src/a\n.yaml",
        ] {
            assert!(
                matches!(check_member_path(bad), Err(ManifestError::Malformed(_))),
                "{bad:?}"
            );
        }
        let long = format!("src/{}", "a".repeat(MAX_PATH_LEN));
        assert!(matches!(
            check_member_path(&long),
            Err(ManifestError::LimitExceeded(_))
        ));
    }

    #[test]
    fn names_follow_the_cli_rules() {
        for ok in ["a", "demo_entry", "A.b-c_1"] {
            assert_eq!(check_name(ok), Ok(()), "{ok}");
        }
        let long = "a".repeat(MAX_NAME_LEN + 1);
        for bad in ["", "-a", ".a", "a/b", "a b", long.as_str()] {
            assert!(check_name(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_target_namespace_is_checked_and_system_is_read_only() {
        assert_eq!(check_target_namespace("demo"), Ok(()));
        for bad in ["", "system", "a/b", "a b", "..", "a@b"] {
            assert!(check_target_namespace(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_member_names_its_own_path_in_the_target_namespace() {
        let src = "kind: Playbook\nmetadata:\n  name: x\n  path: demo/x\n";
        let id = member_identity(src, "demo").expect("identity");
        assert_eq!(id.path.as_str(), "demo/x");
        assert_eq!(
            id.canonical_digest,
            catalog_model::canonical_digest(src).unwrap()
        );
        assert!(matches!(
            member_identity(src, "other"),
            Err(ManifestError::NamespaceMismatch(_))
        ));
        assert!(matches!(
            member_identity("kind: Playbook\nmetadata:\n  name: x\n", "demo"),
            Err(ManifestError::NamespaceMismatch(_))
        ));
        assert!(matches!(
            member_identity("kind: Credential\nmetadata:\n  path: demo/x\n", "demo"),
            Err(ManifestError::Malformed(_))
        ));
        assert!(matches!(
            member_identity("kind: [", "demo"),
            Err(ManifestError::Malformed(_))
        ));
    }

    #[test]
    fn a_member_may_not_claim_a_reserved_typed_segment() {
        assert_eq!(
            reserved_typed_segments(),
            ["bundles", "keys", "trust", "tools", "locks"]
        );
        for path in [
            "demo/bundles/foo",
            "demo/keys/np-0123456789abcdef0123456789abcdef",
            "demo/trust/policy",
            "demo/tools/http",
            "demo/locks/x",
            "demo/Bundles/foo",
            "demo/bundles",
        ] {
            let src = format!("kind: Playbook\nmetadata:\n  name: x\n  path: {path}\n");
            assert!(
                matches!(
                    member_identity(&src, "demo"),
                    Err(ManifestError::NamespaceMismatch(
                        "a bundle playbook's metadata.path is under a reserved typed segment"
                    ))
                ),
                "{path}"
            );
        }
        // Only the second segment is reserved: deeper or look-alike segments are fine.
        for path in ["demo/x/bundles/foo", "demo/bundles_x/foo", "demo/trusty"] {
            let src = format!("kind: Playbook\nmetadata:\n  name: x\n  path: {path}\n");
            assert!(member_identity(&src, "demo").is_ok(), "{path}");
        }
    }

    #[test]
    fn errors_render_category_and_fixed_reason_only() {
        let e = ManifestError::DigestMismatch("a member's sha256 does not match the manifest");
        assert_eq!(
            e.to_string(),
            "digest mismatch: a member's sha256 does not match the manifest"
        );
    }
}
