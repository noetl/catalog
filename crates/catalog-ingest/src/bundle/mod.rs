//! `bundle:<file.noetl>` ingest: canonical ustar reading, ML-DSA-87 signature
//! verification and `CATALOG_TRUST_CONFIG` enforcement (roadmap PR 18,
//! design/unified-catalog.md §4.2, §2.8, §6).
//!
//! # Order of checks — refuse at the first failure, write nothing until all pass
//!
//! 1. the target namespace (valid, not the read-only `system`);
//! 2. the file: a regular file of at most 64 MiB, read with a size limit
//!    ([`read_bundle_file`]);
//! 3. the archive structure ([`ustar`]): canonical ustar exactly as noetl/cli
//!    writes it, every cap checked before a member is used;
//! 4. the trust **pre-check**: a namespace that is effectively `DenyAll` (explicit,
//!    no policy, or the config unavailable) refuses here, **before any JSON in the
//!    bundle is parsed**;
//! 5. a present `signature.json` is verified over the exact manifest bytes
//!    ([`sign`]); a bad one refuses under every mode;
//! 6. the trust decision for the (verified) signer or an unsigned bundle ([`trust`]);
//! 7. the manifest: parsed strictly and bound to the members (sizes, raw-byte
//!    sha256s, playbook digests, children, entry) — `catalog_extract::bundle`;
//! 8. each member playbook's identity: `kind: Playbook` and a `metadata.path` in the
//!    target namespace, unique, never the bundle's own path, never under a reserved
//!    typed segment (`<ns>/{bundles,keys,trust,tools,locks}/…`);
//! 9. the bundle facade, and a store pre-flight over **every** target (each member
//!    and the bundle entity) before the first append:
//!    [`CatalogStore::plan_next_from_source`], the read-only planning half of the
//!    store's own `register_next_from_source` (that method calls it, so the two
//!    cannot drift). It refuses exactly what the registration would refuse before
//!    appending: a path recorded under another resource type (full history,
//!    archived and restored versions included), a revision space exhausted at
//!    `u32::MAX`, a synthetic-key path, `meta`. Only a storage failure during the
//!    appends themselves can still stop a run part-way ([`BundleError::Store`]).
//!
//! The store is opened only after steps 1–8 pass; a pre-flight refusal appends
//! nothing. Only then is anything written, and only v1 rows ([`ingest_bundle`]).
//!
//! # What is written (conservative: no v2 writes, no persisted-format change)
//!
//! * each member playbook through `register_next_from_source` (store-allocated
//!   revision, dedup against the latest revision), with informational attributes
//!   [`ATTR_SOURCE`] (`bundle:<manifest sha256>`), [`ATTR_MANIFEST_DIGEST`],
//!   [`ATTR_PUBLISHER`] (a publisher id or `unsigned`) and [`ATTR_BUNDLE`], plus the
//!   same `labels.metadata_version` rule as `dir:`/`git:` ingest. A member whose
//!   content equals its latest revision is deduplicated: nothing is appended, so it
//!   keeps the earlier registration's provenance, and the report says so per member
//!   ([`MemberOutcome::provenance_recorded`]);
//! * then, last, the bundle entity: resource type `bundle` at
//!   `<ns>/bundles/<manifest name>`, content the [`catalog_model::Bundle`] facade
//!   (with its `SignatureRef` when signed), its `sys.bundle.*` derived attributes, the
//!   same `ingest.bundle.*` attributes and [`ATTR_SEMVER`] (`meta.semver` is a gated
//!   v2 field). No `meta`. Its dedup **also** requires the recorded
//!   [`ATTR_MANIFEST_DIGEST`] to equal this manifest's
//!   ([`CatalogStore::register_next_from_source_with`]): a changed manifest with an
//!   identical facade gets a new bundle revision with the new digest and semver.
//!
//! The `ingest.bundle.*` names are ingest labels
//! ([`catalog_store::BUNDLE_PROVENANCE_PREFIX`]): when a later registration of the
//! same path (`dir:`, `git:` or another bundle) appends a new revision without them,
//! the store unsets them, so unsigned content never inherits a bundle's publisher.
//!
//! The lock the manifest implies is **computed and validated in memory** and returned
//! in the [`BundleReport`]; it is not persisted (`record_lock`, `DependsOn` edges and
//! `publish` need v2 writes and land after PR 14 merges with the gate on).
//!
//! # Errors
//!
//! Every refusal is a [`BundleError`] whose `Display` is a category and a fixed
//! reason: never key or signature bytes, base64, trust config contents, member or
//! manifest content, paths from the bundle, or parser messages.

pub mod sign;
pub mod trust;
mod ustar;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;

use catalog_extract::bundle::{
    self as manifest, Manifest, ManifestError, MemberIdentity, MAX_BUNDLE_BYTES,
};
use catalog_model::typed::{PublisherId, SignatureRef, BUNDLE_SIGNATURE_CONTEXT};
use catalog_model::{
    Attribute, AttributeValue, Bundle, CatalogPath, Digest, Entity, ResourceType, TypeConflict,
};
use catalog_store::CatalogStore;

pub use sign::VerifiedSignature;
pub use trust::{TrustConfig, TrustUnavailable, MAX_TRUST_CONFIG_BYTES, TRUST_CONFIG_ENV};

/// `bundle:<manifest sha256 hex>` — the bundle id the member came from (§2.3 `source`).
pub const ATTR_SOURCE: &str = "ingest.bundle.source";
/// `sha256:<hex>` of the exact manifest bytes.
pub const ATTR_MANIFEST_DIGEST: &str = "ingest.bundle.manifest_digest";
/// The verified publisher id, or [`UNSIGNED`].
pub const ATTR_PUBLISHER: &str = "ingest.bundle.publisher";
/// The bundle's catalog path, `<ns>/bundles/<name>`.
pub const ATTR_BUNDLE: &str = "ingest.bundle.path";
/// The manifest's semver (bundle entity only; informational, never `meta.semver`).
pub const ATTR_SEMVER: &str = "ingest.bundle.semver";
/// [`ATTR_PUBLISHER`] of an unsigned bundle.
pub const UNSIGNED: &str = "unsigned";

/// Why a bundle was refused (or, for [`BundleError::Store`], why its registration
/// stopped). Category plus a fixed reason only — see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BundleError {
    #[error("bundle refused: unreadable bundle file ({0})")]
    Unreadable(&'static str),
    #[error("bundle refused: malformed ({0})")]
    Malformed(&'static str),
    #[error("bundle refused: not in canonical form ({0}); rebuild it with `noetl compile`")]
    NotCanonical(&'static str),
    #[error("bundle refused: limit exceeded ({0})")]
    LimitExceeded(&'static str),
    #[error("bundle refused: bad signature ({0})")]
    BadSignature(&'static str),
    #[error("bundle refused: unsigned, and the target namespace admits only signed bundles")]
    Unsigned,
    #[error("bundle refused: untrusted publisher ({0})")]
    Untrusted(&'static str),
    #[error("bundle refused: the signing key is revoked")]
    RevokedKey,
    #[error("bundle refused: trust configuration unavailable ({0}); every bundle is refused")]
    TrustUnavailable(TrustUnavailable),
    #[error(
        "bundle refused: the target namespace's trust policy denies every bundle \
         (deny_all, or no policy for the namespace)"
    )]
    PolicyDenied,
    #[error("bundle refused: namespace mismatch ({0})")]
    NamespaceMismatch(&'static str),
    #[error("bundle refused: digest mismatch ({0})")]
    DigestMismatch(&'static str),
    #[error("bundle refused: resource type conflict ({0})")]
    TypeConflict(&'static str),
    /// The catalog store failed **after** every check passed. Registrations made
    /// before the failure are kept (v1 rows; a re-ingest is idempotent).
    #[error(
        "bundle ingest failed in the catalog store during {stage} after {registered} \
         registration(s); earlier registrations are kept and a re-ingest is idempotent"
    )]
    Store {
        stage: &'static str,
        registered: usize,
    },
}

impl BundleError {
    /// A stable snake_case category label.
    pub fn category(&self) -> &'static str {
        match self {
            Self::Unreadable(_) => "unreadable",
            Self::Malformed(_) => "malformed",
            Self::NotCanonical(_) => "not_canonical",
            Self::LimitExceeded(_) => "limit_exceeded",
            Self::BadSignature(_) => "bad_signature",
            Self::Unsigned => "unsigned",
            Self::Untrusted(_) => "untrusted",
            Self::RevokedKey => "revoked_key",
            Self::TrustUnavailable(_) => "trust_unavailable",
            Self::PolicyDenied => "policy_denied",
            Self::NamespaceMismatch(_) => "namespace_mismatch",
            Self::DigestMismatch(_) => "digest_mismatch",
            Self::TypeConflict(_) => "type_conflict",
            Self::Store { .. } => "store",
        }
    }
}

impl From<ManifestError> for BundleError {
    fn from(e: ManifestError) -> Self {
        match e {
            ManifestError::Malformed(r) => Self::Malformed(r),
            ManifestError::LimitExceeded(r) => Self::LimitExceeded(r),
            ManifestError::DigestMismatch(r) => Self::DigestMismatch(r),
            ManifestError::NamespaceMismatch(r) => Self::NamespaceMismatch(r),
        }
    }
}

/// One member playbook of a verified bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedMember {
    /// The member path (`src/...`).
    pub member: String,
    /// Its catalog path (its own `metadata.path`).
    pub path: CatalogPath,
    /// The member source, byte for byte.
    pub source: String,
    /// `sha256:` of the raw member bytes (the manifest's `playbooks[].digest`).
    pub raw_digest: Digest,
    /// The catalog canonical digest of the source.
    pub canonical_digest: Digest,
    /// Catalog paths of the members it calls (sorted, deduplicated).
    pub children: Vec<CatalogPath>,
}

/// A bundle that passed every check, before anything is written.
///
/// ⚠ **Only [`verify_bundle`] constructs one.** Every field is private and there is
/// no public constructor, so code using this library cannot hand-build a "verified"
/// bundle (a made-up signer, members or facade) and pass it to
/// [`register_verified`], skipping the signature and trust checks. Read it through
/// the getters.
#[derive(Debug, Clone)]
pub struct VerifiedBundle {
    namespace: String,
    manifest: Manifest,
    /// `sha256:` of the exact manifest bytes: the bundle id.
    manifest_digest: Digest,
    /// The verified signer; `None` for an unsigned bundle the policy admitted.
    signer: Option<VerifiedSignature>,
    /// In manifest (member path) order.
    members: Vec<VerifiedMember>,
    /// The bundle facade the entity is registered from.
    facade: Bundle,
}

impl VerifiedBundle {
    /// The target namespace the bundle was verified for.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// The parsed manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// `sha256:` of the exact manifest bytes: the bundle id.
    pub fn manifest_digest(&self) -> &Digest {
        &self.manifest_digest
    }

    /// The verified signer; `None` for an unsigned bundle the policy admitted.
    pub fn signer(&self) -> Option<&VerifiedSignature> {
        self.signer.as_ref()
    }

    /// The member playbooks, in manifest (member path) order.
    pub fn members(&self) -> &[VerifiedMember] {
        &self.members
    }

    /// The bundle facade the entity is registered from.
    pub fn facade(&self) -> &Bundle {
        &self.facade
    }

    /// The bundle id: the manifest sha256 hex.
    pub fn id(&self) -> &str {
        self.manifest_digest.hex()
    }

    /// The publisher id, or [`UNSIGNED`].
    pub fn publisher_label(&self) -> String {
        self.signer
            .as_ref()
            .map(|s| s.publisher.to_string())
            .unwrap_or_else(|| UNSIGNED.to_string())
    }
}

/// One pinned member in the in-memory bundle lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleLockEntry {
    pub member: String,
    pub path: CatalogPath,
    /// The revision now holding the member's content (allocated, or the latest one
    /// when the content was unchanged).
    pub revision: u32,
    /// The catalog canonical digest of that revision.
    pub digest: Digest,
    /// The manifest's raw-byte digest of the member.
    pub raw_digest: Digest,
    pub children: Vec<CatalogPath>,
}

/// The lock the manifest implies, **computed and validated in memory, never
/// persisted** in PR 18 (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleLock {
    pub bundle: CatalogPath,
    pub bundle_revision: u32,
    pub manifest_digest: Digest,
    pub entry: CatalogPath,
    /// In manifest (member path) order.
    pub entries: Vec<BundleLockEntry>,
}

impl BundleLock {
    /// Every revision is positive, paths are unique, the entry and every child are
    /// entries: the closure is complete.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.bundle_revision == 0 || self.entries.iter().any(|e| e.revision == 0) {
            return Err("a lock pins revision 0");
        }
        let paths: BTreeSet<&CatalogPath> = self.entries.iter().map(|e| &e.path).collect();
        if paths.len() != self.entries.len() {
            return Err("a lock pins one path twice");
        }
        if !paths.contains(&self.entry) {
            return Err("the lock does not pin the entry");
        }
        if self
            .entries
            .iter()
            .flat_map(|e| &e.children)
            .any(|c| !paths.contains(c))
        {
            return Err("the lock's closure is incomplete");
        }
        Ok(())
    }
}

/// What happened to one member playbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberOutcome {
    pub path: CatalogPath,
    /// The revision now holding the member's content.
    pub revision: u32,
    /// `true`: a new revision was appended carrying this bundle's `ingest.bundle.*`
    /// provenance. `false`: **deduplicated** — the content equalled the path's latest
    /// revision, so nothing was appended and the path's provenance attributes (if any)
    /// are still the **earlier** registration's (another bundle's, or none for a
    /// `dir:`/`git:` one), not this bundle's. Same bytes either way.
    pub provenance_recorded: bool,
}

/// What one bundle ingest wrote.
///
/// The bundle entity itself is never deduplicated across manifests: its dedup also
/// requires the recorded [`ATTR_MANIFEST_DIGEST`] to be this manifest's, so when
/// `bundle_unchanged` is set its recorded provenance is this manifest's.
#[derive(Debug, Clone)]
pub struct BundleReport {
    pub namespace: String,
    pub manifest_digest: Digest,
    pub publisher: Option<PublisherId>,
    pub bundle_path: CatalogPath,
    pub bundle_revision: u32,
    /// The bundle entity's content equalled its latest revision (nothing appended).
    pub bundle_unchanged: bool,
    /// The manifest's semver.
    pub semver: String,
    /// Member playbooks registered, **including** `unchanged` ones.
    pub registered: usize,
    /// Of `registered`, members whose content equalled the path's latest revision.
    pub unchanged: usize,
    /// Per member, in manifest (member path) order: whether **this** bundle's
    /// provenance was recorded for it (see [`MemberOutcome::provenance_recorded`]).
    pub members: Vec<MemberOutcome>,
    /// Relations and attributes appended, members and bundle entity together.
    pub relations: usize,
    pub attributes: usize,
    pub lock: BundleLock,
}

impl BundleReport {
    /// A one-line summary; the denominator (members) first.
    pub fn summary(&self) -> String {
        format!(
            "bundle={}@{} rev={}{} id=sha256:{} publisher={} members={} registered={} \
             unchanged={} provenance_recorded={} relations={} attributes={} lock_entries={} \
             lock_persisted=false",
            self.bundle_path,
            self.semver,
            self.bundle_revision,
            if self.bundle_unchanged {
                " (unchanged)"
            } else {
                ""
            },
            self.manifest_digest.hex(),
            self.publisher
                .as_ref()
                .map(|p| p.to_string())
                .unwrap_or_else(|| UNSIGNED.to_string()),
            self.lock.entries.len(),
            self.registered,
            self.unchanged,
            self.members
                .iter()
                .filter(|m| m.provenance_recorded)
                .count(),
            self.relations,
            self.attributes,
            self.lock.entries.len(),
        )
    }
}

/// Read a bundle file: a regular file of at most [`MAX_BUNDLE_BYTES`], read with a
/// size limit (a file that grows while being read is still capped).
pub fn read_bundle_file(path: &Path) -> Result<Vec<u8>, BundleError> {
    let meta = std::fs::metadata(path)
        .map_err(|_| BundleError::Unreadable("cannot stat the bundle file"))?;
    if !meta.is_file() {
        return Err(BundleError::Unreadable("the bundle is not a regular file"));
    }
    if meta.len() > MAX_BUNDLE_BYTES {
        return Err(BundleError::LimitExceeded("bundle larger than 64 MiB"));
    }
    let file = std::fs::File::open(path)
        .map_err(|_| BundleError::Unreadable("cannot open the bundle file"))?;
    let mut bytes = Vec::new();
    file.take(MAX_BUNDLE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| BundleError::Unreadable("cannot read the bundle file"))?;
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(BundleError::LimitExceeded("bundle larger than 64 MiB"));
    }
    Ok(bytes)
}

/// Run every check (steps 1, 3–9 of the module docs except the store pre-flight) on
/// bundle `bytes` for `namespace` under `trust`. Pure: nothing is read or written.
pub fn verify_bundle(
    bytes: &[u8],
    namespace: &str,
    trust: &TrustConfig,
) -> Result<VerifiedBundle, BundleError> {
    manifest::check_target_namespace(namespace)?;
    let archive = ustar::read(bytes)?;
    trust.precheck(namespace)?;
    let signer = archive
        .signature
        .map(|s| sign::verify(s, archive.manifest))
        .transpose()?;
    trust.admit(namespace, signer.as_ref())?;

    let m = manifest::parse_manifest(archive.manifest)?;
    manifest::check_members(&m, &archive.members)?;
    let manifest_digest = Digest::sha256(archive.manifest);
    let bundle_path = manifest::bundle_path(namespace, &m)?;

    let mut identities: BTreeMap<String, MemberIdentity> = BTreeMap::new();
    let mut sources: BTreeMap<String, String> = BTreeMap::new();
    let mut claimed: BTreeSet<CatalogPath> = BTreeSet::new();
    for pb in &m.playbooks {
        let data = archive.members.get(&pb.path).ok_or(BundleError::Malformed(
            "a manifest playbook is not a bundle file",
        ))?;
        let source = std::str::from_utf8(data)
            .map_err(|_| BundleError::Malformed("a bundle playbook is not UTF-8"))?;
        let id = manifest::member_identity(source, namespace)?;
        if id.path == bundle_path {
            return Err(BundleError::Malformed(
                "a bundle playbook's metadata.path is the bundle's own path",
            ));
        }
        if !claimed.insert(id.path.clone()) {
            return Err(BundleError::Malformed(
                "two bundle playbooks declare the same metadata.path",
            ));
        }
        identities.insert(pb.path.clone(), id);
        sources.insert(pb.path.clone(), source.to_string());
    }

    let signature = signer.as_ref().map(|s| SignatureRef {
        publisher: s.publisher.clone(),
        context: BUNDLE_SIGNATURE_CONTEXT.to_string(),
        over: manifest_digest.clone(),
        sig_b64: s.signature_b64.clone(),
    });
    let facade = manifest::bundle_facade(namespace, &m, &identities, signature)?;

    let mut members = Vec::with_capacity(m.playbooks.len());
    for (pb, fp) in m.playbooks.iter().zip(&facade.playbooks) {
        let id = &identities[&pb.path];
        members.push(VerifiedMember {
            member: pb.path.clone(),
            path: id.path.clone(),
            source: sources.remove(&pb.path).unwrap_or_default(),
            raw_digest: Digest::parse(&pb.digest)
                .map_err(|_| BundleError::Malformed("a playbook digest is not sha256:<hex>"))?,
            canonical_digest: id.canonical_digest.clone(),
            children: fp.children.clone(),
        });
    }
    Ok(VerifiedBundle {
        namespace: namespace.to_string(),
        manifest: m,
        manifest_digest,
        signer,
        members,
        facade,
    })
}

/// Verify `bytes` ([`verify_bundle`]) and, only if every check passes, register its
/// members and then the bundle entity (module docs). `at` is the extraction
/// timestamp in epoch microseconds.
///
/// Writes only v1 rows, whatever `CATALOG_V2_WRITES` says: every write goes through
/// [`CatalogStore::register_next_from_source_with`] (which refuses `meta`) and
/// [`CatalogStore::declare_type`].
pub fn ingest_bundle(
    store: &mut CatalogStore,
    bytes: &[u8],
    namespace: &str,
    trust: &TrustConfig,
    at: i64,
) -> Result<BundleReport, BundleError> {
    let v = verify_bundle(bytes, namespace, trust)?;
    register_verified(store, &v, at)
}

/// Declare resource type `name` once per run, and only when the store's recorded
/// declaration is absent or differs (as `dir:`/`git:` ingest does, so an unchanged
/// re-ingest appends nothing to c4). noetl's own declaration when `name` is one of
/// noetl's types.
fn declare_once(
    store: &mut CatalogStore,
    declared: &mut BTreeSet<&'static str>,
    name: &'static str,
    registered: usize,
) -> Result<(), BundleError> {
    if !declared.insert(name) {
        return Ok(());
    }
    let want = catalog_model::noetl_resource_types()
        .into_iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| ResourceType::new(name, true, true));
    let failed = BundleError::Store {
        stage: "resource type declaration",
        registered,
    };
    let recorded = store.resource_type(name).map_err(|_| failed)?;
    if recorded.as_ref() != Some(&want) {
        store.declare_type(want).map_err(|_| failed)?;
    }
    Ok(())
}

/// The store pre-flight for one target: [`CatalogStore::plan_next_from_source`],
/// the read-only form of **exactly** the checks `register_next_from_source_with`
/// makes before its first append (it calls the same function): path guard, no
/// `meta`, one type per path over the full recorded history (archived and restored
/// revisions included), dedup, and revision allocation including exhaustion. Run for
/// every target before the first append, so a refusal on a later member or on the
/// bundle path never leaves earlier members written.
fn preflight(
    store: &CatalogStore,
    entity: &Entity,
    dedup_requires: Option<&Attribute>,
) -> Result<(), BundleError> {
    store
        .plan_next_from_source(entity, dedup_requires)
        .map(|_| ())
        .map_err(|e| {
            if TypeConflict::from_error(&e).is_some() {
                BundleError::TypeConflict("a target path is recorded under another resource type")
            } else {
                BundleError::Store {
                    stage: "pre-flight",
                    registered: 0,
                }
            }
        })
}

/// The v1 entity a member is registered as (the store allocates the revision).
fn member_entity(m: &VerifiedMember) -> Entity {
    Entity {
        resource_type: catalog_model::typed::resource_types::PLAYBOOK.to_string(),
        path: m.path.to_string(),
        // Ignored: the store allocates the revision.
        version: 0,
        entity_id: 0,
        content: Some(m.source.clone()),
        content_sha256: crate::sha256_hex(m.source.as_bytes()),
        archived_at: None,
        meta: None,
    }
}

/// The store pre-flight, then the writes. Separate from [`verify_bundle`] so the
/// pure checks are testable without a store.
///
/// Takes the concrete [`CatalogStore`]: the pre-flight
/// ([`CatalogStore::plan_next_from_source`]) and the manifest-aware bundle
/// registration ([`CatalogStore::register_next_from_source_with`]) are inherent
/// store methods, not part of the [`catalog_model::CatalogRepository`] trait.
pub fn register_verified(
    store: &mut CatalogStore,
    v: &VerifiedBundle,
    at: i64,
) -> Result<BundleReport, BundleError> {
    use catalog_model::typed::resource_types::{BUNDLE, PLAYBOOK};

    // Every target's entity, built before anything is read or written.
    let member_entities: Vec<Entity> = v.members.iter().map(member_entity).collect();
    let parts = v.facade.to_parts().map_err(|_| BundleError::Store {
        stage: "bundle facade",
        registered: 0,
    })?;
    let bundle_content = parts.entity.content.clone().unwrap_or_default();
    let mut bundle_entity = parts.entity;
    bundle_entity.meta = None;
    // The bundle entity's dedup also requires the recorded manifest digest to be
    // this manifest's: a changed manifest with an identical facade (only `version`,
    // `built_with` or unknown fields changed) records a new revision with the new
    // provenance instead of leaving another manifest's digest and semver in place.
    let manifest_identity = text_attr(ATTR_MANIFEST_DIGEST, v.manifest_digest.to_string());

    // The pre-flight: every target planned before the first append.
    for e in &member_entities {
        preflight(store, e, None)?;
    }
    preflight(store, &bundle_entity, Some(&manifest_identity))?;

    let publisher = v.publisher_label();
    let provenance = |extra: Option<&str>| {
        let mut a = vec![
            text_attr(ATTR_SOURCE, format!("bundle:{}", v.id())),
            text_attr(ATTR_MANIFEST_DIGEST, v.manifest_digest.to_string()),
            text_attr(ATTR_PUBLISHER, publisher.clone()),
            text_attr(ATTR_BUNDLE, v.facade.path.to_string()),
        ];
        if let Some(semver) = extra {
            a.push(text_attr(ATTR_SEMVER, semver.to_string()));
        }
        a
    };

    let mut registered = 0usize;
    let mut unchanged = 0usize;
    let mut relations = 0usize;
    let mut attributes = 0usize;
    let mut declared: BTreeSet<&'static str> = BTreeSet::new();

    let mut entries = Vec::with_capacity(v.members.len());
    let mut members = Vec::with_capacity(v.members.len());
    for (m, entity) in v.members.iter().zip(member_entities) {
        let mut informational = provenance(None);
        if let Some(label) = metadata_version_label(&m.source) {
            informational.push(text_attr(crate::METADATA_VERSION_ATTRIBUTE, label));
        }
        let reg = store
            .register_next_from_source(entity, &m.source, at, &informational)
            .map_err(|_| BundleError::Store {
                stage: "member registration",
                registered,
            })?;
        registered += 1;
        if reg.deduplicated {
            unchanged += 1;
        }
        relations += reg.relations;
        attributes += reg.attributes;
        declare_once(store, &mut declared, PLAYBOOK, registered)?;
        members.push(MemberOutcome {
            path: m.path.clone(),
            revision: reg.revision,
            provenance_recorded: !reg.deduplicated,
        });
        entries.push(BundleLockEntry {
            member: m.member.clone(),
            path: m.path.clone(),
            revision: reg.revision,
            digest: m.canonical_digest.clone(),
            raw_digest: m.raw_digest.clone(),
            children: m.children.clone(),
        });
    }

    let mut informational = parts.attributes;
    informational.extend(provenance(Some(v.manifest.version.as_str())));
    let reg = store
        .register_next_from_source_with(
            bundle_entity,
            &bundle_content,
            at,
            &informational,
            Some(&manifest_identity),
        )
        .map_err(|_| BundleError::Store {
            stage: "bundle registration",
            registered,
        })?;
    declare_once(store, &mut declared, BUNDLE, registered)?;
    relations += reg.relations;
    attributes += reg.attributes;

    let entry = v
        .members
        .iter()
        .find(|m| m.member == v.manifest.entry)
        .map(|m| m.path.clone())
        .ok_or(BundleError::Store {
            stage: "lock computation",
            registered,
        })?;
    let lock = BundleLock {
        bundle: v.facade.path.clone(),
        bundle_revision: reg.revision,
        manifest_digest: v.manifest_digest.clone(),
        entry,
        entries,
    };
    lock.validate().map_err(|_| BundleError::Store {
        stage: "lock validation",
        registered,
    })?;
    catalog_store::metrics::record_ingest(v.members.len(), registered, 0);
    Ok(BundleReport {
        namespace: v.namespace.clone(),
        manifest_digest: v.manifest_digest.clone(),
        publisher: v.signer.as_ref().map(|s| s.publisher.clone()),
        bundle_path: v.facade.path.clone(),
        bundle_revision: reg.revision,
        bundle_unchanged: reg.deduplicated,
        semver: v.manifest.version.clone(),
        registered,
        unchanged,
        members,
        relations,
        attributes,
        lock,
    })
}

fn text_attr(name: &str, value: String) -> Attribute {
    Attribute::new(0, name, AttributeValue::Text(value))
}

/// The `labels.metadata_version` value `dir:`/`git:` ingest would record for this
/// source, so a bundle registration and a directory registration of the same file
/// carry the same label.
fn metadata_version_label(source: &str) -> Option<String> {
    let doc: serde_yaml::Value = serde_yaml::from_str(source).ok()?;
    let v = doc.get("metadata")?.get("version")?;
    crate::informational_metadata_version(v)
}
