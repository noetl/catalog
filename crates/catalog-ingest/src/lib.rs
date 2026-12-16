//! Ingestion — the part that makes the rest of the catalog *reachable*.
//!
//! # Why this crate exists
//!
//! Before it, `catalog-store` had three library crates and **zero binaries**, and a grep
//! for non-test callers of its two most important entry points returned nothing:
//!
//! ```text
//! tick()                 0 non-test call sites
//! register_from_source    0 non-test call sites
//! ```
//!
//! Every acceptance criterion was satisfied by a test. That is the failure class
//! `representation-drift.md` calls reachability-versus-existence: the code existed, was
//! documented, had 89 passing tests, and nothing could run it against a real document.
//! `tick`'s own doc comment says it **must be called on a timer** — and nothing called it
//! at all.
//!
//! # Reading from a git ref, not the working tree
//!
//! [`Source::GitRef`] exists because of a measurement that was wrong on this very repo.
//! A sweep for the catalog's input population reported:
//!
//! ```text
//! repos/travel: 4 yaml under a playbook path
//! adiona yaml: 0
//! ```
//!
//! while `origin/main` carries **53** `adiona/playbooks/*.yaml`. The checkout was on a
//! side branch, 41 commits behind. A stale working tree is the single most reliable way
//! to produce a confident zero, so ingestion names the ref it read and reports it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use catalog_model::{CatalogRepository, Entity};

/// Why one document was not registered.
///
/// ⚠ Every skip carries its reason. A count of successes alone cannot distinguish "the
/// source held 4 documents" from "the walker found 4 of 53", which is exactly the
/// mistake this crate's doc comment records.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum SkipReason {
    /// The file is not YAML we can parse at all.
    Unparseable(String),
    /// Parsed, but the document has no `metadata.path`, so it has no catalog identity.
    NoMetadataPath,
    /// Parsed, but no top-level `kind:`, so its resource type is unknown.
    NoKind,
    /// The file's `(metadata.path, metadata.version)` is already registered with
    /// **different content** (roadmap PR 9: a `(path, version)` is immutable once
    /// written). The store refused it and appended nothing; the recorded content still
    /// resolves. Carries the identity and the file, **never** the content.
    ///
    /// ⚠ A skip, not a run-aborting error: one edited-but-not-re-versioned file must not
    /// stop the rest of a source from being catalogued, and aborting mid-run would leave
    /// the earlier files registered with no accounting for the later ones. Bump
    /// `metadata.version` to register the change. (PR 16 stops using
    /// `metadata.version` as the revision.)
    VersionConflict {
        /// `metadata.path` of the document.
        path: String,
        /// `metadata.version` (or the default 1) of the document.
        version: u32,
        /// The file the document came from.
        origin: String,
    },
    /// The file's `metadata.path` is already recorded under a **different resource
    /// type** (roadmap PR 10: a path has one resource type for its whole history, and
    /// archiving its versions does not free it). The store refused it and appended
    /// nothing. Carries the identity, the types and the file, **never** the content.
    ///
    /// ⚠ A skip, not a run-aborting error, for the same reason as
    /// [`Self::VersionConflict`]. Reachable within one run (two files declaring the
    /// same `metadata.path` with different `kind:`) and across runs.
    TypeConflict {
        /// `metadata.path` of the document.
        path: String,
        /// The lowercase `kind` of the document — the type the store refused.
        requested: String,
        /// Every type the store has recorded for the path (sorted, lowercase).
        recorded: Vec<String>,
        /// The file the document came from.
        origin: String,
    },
    // ⚠ There is deliberately NO `UnknownKind` arm any more. Removing the allowlist
    // made it unreachable — nothing can construct it — and an unreachable skip reason
    // is an inert series that reads 0 forever and looks healthy, which is the exact
    // shape `metrics::SKIP_REASONS`'s reachability check exists to forbid. Keeping it
    // "for later" would be the inert-mechanism pattern this codebase keeps finding.
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unparseable(e) => write!(f, "unparseable: {e}"),
            Self::NoMetadataPath => write!(f, "no metadata.path"),
            Self::NoKind => write!(f, "no top-level kind:"),
            Self::VersionConflict {
                path,
                version,
                origin,
            } => write!(
                f,
                "version conflict: {path}@{version} is already registered with different \
                 content (file {origin}); a (path, version) is immutable — bump \
                 metadata.version"
            ),
            Self::TypeConflict {
                path,
                requested,
                recorded,
                origin,
            } => write!(
                f,
                "type conflict: {path} is recorded as resource type {} and cannot be \
                 registered as {requested} (file {origin}); a path has one resource type \
                 — use a different metadata.path",
                recorded.join(", ")
            ),
        }
    }
}

/// What one ingestion run saw — the population, not only the successes.
#[derive(Debug, Clone, Default)]
pub struct Ingested {
    /// Files the walker considered. **The denominator.**
    pub scanned: usize,
    /// Documents registered as entities.
    pub registered: usize,
    /// Relations recorded across all registrations.
    pub relations: usize,
    /// Attributes recorded across all registrations.
    pub attributes: usize,
    /// Per-file skips, with the reason.
    pub skipped: Vec<(PathBuf, SkipReason)>,
    /// Registered count per `kind`, so a run says *what* it catalogued.
    pub by_kind: BTreeMap<String, usize>,
    /// Types this run catalogued that are **not** among noetl's known types (six discovered + ten v2) — internal
    /// object types.
    ///
    /// ⚠ This is what replaced the allowlist. Accepting every kind is required for a
    /// generic catalog, but accepting silently would let a typo invent a type. A run
    /// prints these, so the operator sees `dashbaord` and fixes it — the same
    /// print-the-denominator discipline as `scanned`.
    pub new_types: std::collections::BTreeSet<String>,
}

impl Ingested {
    /// `scanned` must equal `registered + skipped`, or the walk lost a file silently.
    ///
    /// This is asserted rather than assumed because a run that drops files reports a
    /// clean "N registered, 0 skipped" — indistinguishable from a healthy run.
    pub fn accounts_for_every_file(&self) -> bool {
        self.registered + self.skipped.len() == self.scanned
    }

    /// A one-line summary that always prints the denominator.
    pub fn summary(&self) -> String {
        let mut out = format!(
            "scanned={} registered={} skipped={} relations={} attributes={} kinds={:?}",
            self.scanned,
            self.registered,
            self.skipped.len(),
            self.relations,
            self.attributes,
            self.by_kind
        );
        if !self.new_types.is_empty() {
            out.push_str(&format!(
                " ⚠ types not among noetl's known types (six discovered + ten v2): {:?}",
                self.new_types
            ));
        }
        out
    }
}

/// A document the walker produced, with the path it came from.
pub struct SourceDoc {
    pub origin: PathBuf,
    pub body: String,
}

/// Where documents come from.
pub enum Source {
    /// A directory on disk. ⚠ Whatever the working tree currently holds, which may be a
    /// side branch — see this module's note.
    Dir(PathBuf),
    /// A git ref in a repository, read with `git ls-tree` / `git show`, so the
    /// population is the ref's and not the checkout's.
    GitRef { repo: PathBuf, reference: String },
}

impl Source {
    /// A label naming exactly what was read, for the run's output.
    pub fn label(&self) -> String {
        match self {
            Self::Dir(p) => format!("dir:{}", p.display()),
            Self::GitRef { repo, reference } => {
                format!("git:{}@{}", repo.display(), reference)
            }
        }
    }

    /// Collect every `*.yaml` / `*.yml` the source holds under `subpath`.
    pub fn collect(&self, subpath: &str) -> std::io::Result<Vec<SourceDoc>> {
        match self {
            Self::Dir(root) => {
                let mut out = Vec::new();
                collect_dir(&root.join(subpath), &mut out)?;
                out.sort_by(|a, b| a.origin.cmp(&b.origin));
                Ok(out)
            }
            Self::GitRef { repo, reference } => {
                let listing = std::process::Command::new("git")
                    .arg("-C")
                    .arg(repo)
                    .args(["ls-tree", "-r", "--name-only", reference])
                    .output()?;
                if !listing.status.success() {
                    // ⚠ A bad ref must be an error, never an empty listing. An empty
                    // listing satisfies "0 unparseable, 0 skipped" and reads as a clean
                    // run over a source that happened to be empty.
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!(
                            "git ls-tree failed for ref {reference}: {}",
                            String::from_utf8_lossy(&listing.stderr).trim()
                        ),
                    ));
                }
                let names = String::from_utf8_lossy(&listing.stdout);
                let mut out = Vec::new();
                for name in names.lines() {
                    if !name.starts_with(subpath) {
                        continue;
                    }
                    if !(name.ends_with(".yaml") || name.ends_with(".yml")) {
                        continue;
                    }
                    let show = std::process::Command::new("git")
                        .arg("-C")
                        .arg(repo)
                        .args(["show", &format!("{reference}:{name}")])
                        .output()?;
                    if show.status.success() {
                        out.push(SourceDoc {
                            origin: PathBuf::from(name),
                            body: String::from_utf8_lossy(&show.stdout).into_owned(),
                        });
                    }
                }
                Ok(out)
            }
        }
    }
}

fn collect_dir(dir: &Path, out: &mut Vec<SourceDoc>) -> std::io::Result<()> {
    if !dir.exists() {
        return Ok(());
    }
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let p = e.path();
        if e.file_type()?.is_dir() {
            collect_dir(&p, out)?;
        } else {
            let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
            if ext == "yaml" || ext == "yml" {
                if let Ok(body) = std::fs::read_to_string(&p) {
                    out.push(SourceDoc { origin: p, body });
                }
            }
        }
    }
    Ok(())
}

/// Register every document a source holds.
///
/// `version` is taken from the document when it carries one and defaults to 1 otherwise —
/// matching `noetl/server`, which re-versions on each `catalog load` rather than trusting
/// the document.
///
/// Generic over the [`CatalogRepository`] (`?Sized`, so the API can pass the
/// `dyn CatalogRepository` behind its mutex and the CLI a concrete `CatalogStore`).
pub fn ingest<S: CatalogRepository + ?Sized>(
    store: &mut S,
    source: &Source,
    subpath: &str,
    at: i64,
) -> std::io::Result<Ingested> {
    let docs = source.collect(subpath)?;
    ingest_docs(store, docs, at)
}

/// Register documents a caller has already collected — exactly what [`ingest`] does
/// after [`Source::collect`], with the same accounting, skips and metrics.
///
/// The API (roadmap PR 21) collects through its own **confined** walker (ingest
/// roots, no symlink following, open-once reads) and registers through this, so the
/// registration semantics cannot drift between the CLI and the API.
pub fn ingest_docs<S: CatalogRepository + ?Sized>(
    store: &mut S,
    docs: Vec<SourceDoc>,
    at: i64,
) -> std::io::Result<Ingested> {
    let mut result = Ingested {
        scanned: docs.len(),
        ..Default::default()
    };

    for doc in docs {
        let parsed: serde_yaml::Value = match serde_yaml::from_str(&doc.body) {
            Ok(v) => v,
            Err(e) => {
                result
                    .skipped
                    .push((doc.origin, SkipReason::Unparseable(e.to_string())));
                catalog_store::metrics::record_skip("unparseable");
                continue;
            }
        };
        let kind = match parsed.get("kind").and_then(|k| k.as_str()) {
            Some(k) => k.to_string(),
            None => {
                result.skipped.push((doc.origin, SkipReason::NoKind));
                catalog_store::metrics::record_skip("no_kind");
                continue;
            }
        };
        // The catalog's resource-type name is the lowercase `kind`, which is what
        // `resource_type()` folds on. ⚠ Case matters: noetl/server#429 was a real prod
        // bug where `kind = $1` compared a mixed-case column to a lowercase parameter
        // and returned 650 rows where 1,525 existed.
        let type_name = kind.to_lowercase();

        // ⚠⚠ THERE IS NO ALLOWLIST. A catalog that admits only a hard-coded set of
        // types is not a generic catalog, and this was `matches!(type_name,
        // "playbook" | "subscription")` — so four of noetl's OWN six internal object
        // types (`credential`, `mcp`, `agent`, `memory`, all seeded in
        // `noetl.resource`) were rejected as `UnknownKind`, and a seventh type would
        // have needed a code change to be catalogued at all.
        //
        // Every kind is now accepted. What replaces the gate is REPORTING: a type the
        // run catalogued that is not one of noetl's is recorded in `new_types` and
        // printed (after a successful registration, below), so nothing is silently
        // dropped AND nothing is silently invented. A typo becomes a visible new type
        // rather than an invisible skip.
        let path = match parsed
            .get("metadata")
            .and_then(|m| m.get("path"))
            .and_then(|p| p.as_str())
        {
            Some(p) => p.to_string(),
            None => {
                result
                    .skipped
                    .push((doc.origin, SkipReason::NoMetadataPath));
                catalog_store::metrics::record_skip("no_metadata_path");
                continue;
            }
        };
        let version = parsed
            .get("metadata")
            .and_then(|m| m.get("version"))
            .and_then(|v| v.as_u64())
            .unwrap_or(1) as u32;

        let entity = Entity {
            resource_type: type_name.clone(),
            path,
            version,
            entity_id: 0,
            content: Some(doc.body.clone()),
            content_sha256: sha256_hex(doc.body.as_bytes()),
            archived_at: None,
            meta: None,
        };
        // ⚠ Re-running ingest over unchanged files is idempotent: the store treats the
        // same `(path, version)` + same `content_sha256` as a no-op (PR 9) and reports
        // zero new relations/attributes, while the file still counts as `registered`
        // (the population accounting is unchanged). A file whose content CHANGED but
        // whose `metadata.version` did not is refused by the store (`AlreadyExists`,
        // nothing appended); it is recorded as a `VersionConflict` skip and the run
        // CONTINUES with the remaining files, so `scanned == registered + skipped`
        // still holds. A file whose `metadata.path` is already recorded under another
        // resource type (PR 10) is likewise refused with nothing appended and recorded
        // as a `TypeConflict` skip — checked first, because the store checks the type
        // first. Any other store error still aborts the run, naming the file.
        let origin = doc.origin.display().to_string();
        let (conflict_path, conflict_version) = (entity.path.clone(), entity.version);
        let reg = match store.register_from_source(entity, &doc.body, at) {
            Ok(reg) => reg,
            Err(e) => {
                let (reason, label) = match (catalog_model::TypeConflict::from_error(&e), e) {
                    (Some(c), _) => (
                        SkipReason::TypeConflict {
                            path: c.path,
                            requested: type_name,
                            recorded: c.recorded,
                            origin,
                        },
                        "type_conflict",
                    ),
                    // ⚠ A type-conflict refusal whose message no longer parses is a
                    // store/model contract break, not a version conflict: misreporting it
                    // as `VersionConflict` would tell the operator to bump a version that
                    // cannot help. Abort, naming the file.
                    (None, catalog_model::CatalogError::AlreadyExists(msg))
                        if msg.starts_with(catalog_model::TypeConflict::MARKER) =>
                    {
                        return Err(std::io::Error::other(format!(
                            "unparseable type-conflict refusal from the store: \
                             already exists: {msg} (file {origin})"
                        )));
                    }
                    (None, catalog_model::CatalogError::AlreadyExists(_)) => (
                        SkipReason::VersionConflict {
                            path: conflict_path,
                            version: conflict_version,
                            origin,
                        },
                        "version_conflict",
                    ),
                    (None, e) => return Err(std::io::Error::other(format!("{e} (file {origin})"))),
                };
                result.skipped.push((doc.origin, reason));
                catalog_store::metrics::record_skip(label);
                continue;
            }
        };

        // ⚠ Declare the resource type on first use, so the two views of one state
        // agree. Before this, ingesting 53 playbooks left `resource_type("playbook")`
        // returning None while `resources_of_type("playbook")` returned all 53 — the
        // CLI printed "type playbook is not declared in this store" directly above a
        // successful listing of 53 of them. A catalogue that contradicts itself about
        // whether a type exists is worse than one that is merely incomplete.
        //
        // ⚠ Only AFTER a successful registration (`register_from_source` does not read
        // the c4 declaration). Declaring first appended c4 rows for a file the store
        // then refused (`TypeConflict` / `VersionConflict`) — again on every re-run —
        // and a refused `kind: Dashbaord` would have put `dashbaord` into the type
        // listing with no resource of that type. A refused file appends nothing.
        //
        // `executable` follows `ResourceType`'s own documented split: playbook and
        // subscription are executable. Idempotent — declaring is an append whose fold
        // is latest-op-wins, and re-declaring the same shape is a no-op in effect.
        if !result.by_kind.contains_key(&type_name) {
            // ⚠ The flags come from noetl's own `noetl.resource` seed where the type is
            // one of its six, and default to executable+catalogued otherwise. Guessing
            // `executable: true` for `credential` would be wrong — noetl declares it
            // `executable:false`, and the catalog should not contradict the platform
            // about what can be executed.
            let declared = catalog_model::noetl_resource_types()
                .into_iter()
                .find(|t| t.name == type_name)
                .unwrap_or_else(|| catalog_model::ResourceType::new(&type_name, true, true));
            store
                .declare_type(declared)
                .map_err(|e| std::io::Error::other(format!("{e} (file {origin})")))?;
        }
        if !catalog_model::is_known_noetl_type(&type_name) {
            result.new_types.insert(type_name.clone());
        }
        result.registered += 1;
        result.relations += reg.relations;
        result.attributes += reg.attributes;
        *result.by_kind.entry(type_name).or_insert(0) += 1;
    }
    // The denominator first: `scanned` is what makes `registered` interpretable.
    catalog_store::metrics::record_ingest(result.scanned, result.registered, result.skipped.len());
    Ok(result)
}

/// A dependency-free SHA-256, so ingestion adds no crypto dependency for a content hash
/// that is an identity, never a security boundary.
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bitlen = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bitlen.to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ ((!v[4]) & v[6]);
            let t1 = v[7]
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v[7] = v[6];
            v[6] = v[5];
            v[5] = v[4];
            v[4] = v[3].wrapping_add(t1);
            v[3] = v[2];
            v[2] = v[1];
            v[1] = v[0];
            v[0] = t1.wrapping_add(t2);
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}
