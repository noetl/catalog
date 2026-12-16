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
//!
//! # Revisions are the store's (roadmap PR 16)
//!
//! Ingest registers through [`CatalogRepository::register_next_from_source`]: the store
//! allocates each path's next revision, an unchanged file is a counted no-op
//! ([`Ingested::unchanged`]), and `metadata.version` is never the revision (see
//! [`ingest`]). Extraction timestamps are epoch microseconds ([`now_micros`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use catalog_model::{CatalogRepository, Entity};

/// `bundle:<file.noetl>` ingest with signature verification and
/// `CATALOG_TRUST_CONFIG` enforcement (roadmap PR 18). **CLI-only** in PR 18: the
/// `POST /api/catalog/ingest` route does not accept it (exposure is PR 21's
/// ingest-roots work).
pub mod bundle;

pub use bundle::{ingest_bundle, BundleError, BundleReport, TrustConfig};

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
    /// The file's `metadata.path` is already recorded under a **different resource
    /// type** (roadmap PR 10: a path has one resource type for its whole history, and
    /// archiving its versions does not free it). The store refused it and appended
    /// nothing. Carries the identity, the types and the file, **never** the content.
    ///
    /// ⚠ A skip, not a run-aborting error: one conflicting file must not stop the rest
    /// of a source from being catalogued, and aborting mid-run would leave the earlier
    /// files registered with no accounting for the later ones. Reachable within one run
    /// (two files declaring the same `metadata.path` with different `kind:`) and across
    /// runs.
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
    /// Another file **earlier in this same run** (in the source's deterministic scan
    /// order) already claimed this `metadata.path` with the same resource type, so
    /// this file is not registered and nothing is appended (roadmap PR 16).
    ///
    /// ⚠ Without it, re-ingest was not idempotent: with latest-only dedup two files A
    /// and B at one path registered A → rev 1, B → rev 2, and every re-run then saw A
    /// differ from the latest (B) and appended A → rev 3, B → rev 4, forever. The
    /// first file in scan order wins; every later one is this skip, on every run.
    /// (Same path with a **different** `kind:` is left to the store and is a
    /// [`SkipReason::TypeConflict`].)
    DuplicatePath {
        /// `metadata.path` both files declare.
        path: String,
        /// The file that claimed the path first in this run (the one registered).
        first: String,
        /// The file that was skipped.
        origin: String,
    },
    // ⚠ There is deliberately NO `VersionConflict` arm any more (removed by roadmap
    // PR 16). It skipped a changed file whose `metadata.version` was unchanged, because
    // ingest used `metadata.version` as the revision. The store now allocates the
    // revision (`register_next_from_source`), so a changed file is a new revision and
    // nothing can construct that skip — and an unreachable arm is the inert series the
    // note below forbids. Its `version_conflict` metric label went with it.
    //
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
            Self::DuplicatePath {
                path,
                first,
                origin,
            } => write!(
                f,
                "duplicate path: {path} is already declared by {first} in this source; \
                 {origin} was not registered (one file per metadata.path)"
            ),
        }
    }
}

/// What one ingestion run saw — the population, not only the successes.
#[derive(Debug, Clone, Default)]
pub struct Ingested {
    /// Files the walker considered. **The denominator.**
    pub scanned: usize,
    /// Documents registered as entities — **including** `unchanged` ones, so
    /// `scanned == registered + skipped` still holds.
    pub registered: usize,
    /// Of `registered`, the documents whose content equalled the path's latest
    /// revision: a counted no-op that appended nothing (roadmap PR 16). So
    /// `registered - unchanged` is how many new revisions this run created.
    pub unchanged: usize,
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
            "scanned={} registered={} unchanged={} skipped={} relations={} attributes={} \
             kinds={:?}",
            self.scanned,
            self.registered,
            self.unchanged,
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
/// # The revision is the store's, never `metadata.version` (roadmap PR 16)
///
/// Each document goes through [`CatalogRepository::register_next_from_source`]: the
/// store allocates the next revision of `metadata.path`, and a document whose content
/// equals the path's **latest** revision is a counted no-op (`unchanged`). So a changed
/// file is a new revision rather than a skip.
///
/// # Idempotent re-runs
///
/// Re-running over an unchanged source appends **nothing** to c1–c4: every document is
/// `unchanged`, and a resource type is declared only when the store's recorded
/// declaration is absent or differs. This needs one file per `metadata.path`: a later
/// file (in scan order) declaring a path an earlier file of the same `kind` already
/// claimed in this run is a [`SkipReason::DuplicatePath`] and is never registered —
/// otherwise latest-only dedup would make the two files alternate as new revisions on
/// every run.
/// `metadata.version` is only a semver candidate (ADR-2, design §4.2):
///
/// * a **full semver** (`1.2.3`, `2.0.0-rc.1`) is not recorded as an attribute — it stays
///   in the stored content; binding it as the revision's semver label needs `meta`, a
///   v2 write (roadmap PR 20/21);
/// * any **other string or number** (`"1.0"`, `2`, `v3`) is recorded, as written, as
///   the informational `Text` attribute `labels.metadata_version` (an explicit
///   `metadata.labels.metadata_version` label wins), never as the revision. It is
///   per path, latest wins: a new revision without one (a full semver, or no
///   `metadata.version` at all) **unsets** the previous revision's label;
/// * a boolean, null, mapping or sequence is ignored.
///
/// `at` is the extraction timestamp in epoch **microseconds** ([`now_micros`]).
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
    let mut result = Ingested {
        scanned: docs.len(),
        ..Default::default()
    };
    // path -> (lowercase type, origin) of the first file in this run that registered
    // it (including an unchanged no-op). See `SkipReason::DuplicatePath`.
    let mut claimed: BTreeMap<String, (String, String)> = BTreeMap::new();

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
        let origin = doc.origin.display().to_string();
        if let Some((claimed_type, first)) = claimed.get(&path) {
            // A different type is left to the store: it refuses it as a
            // `TypeConflict`, appending nothing, which is idempotent and more precise.
            if *claimed_type == type_name {
                let first = first.clone();
                result.skipped.push((
                    doc.origin,
                    SkipReason::DuplicatePath {
                        path,
                        first,
                        origin,
                    },
                ));
                catalog_store::metrics::record_skip("duplicate_path");
                continue;
            }
        }
        let informational: Vec<catalog_model::Attribute> = parsed
            .get("metadata")
            .and_then(|m| m.get("version"))
            .and_then(informational_metadata_version)
            .map(|v| {
                catalog_model::Attribute::new(
                    0,
                    METADATA_VERSION_ATTRIBUTE,
                    catalog_model::AttributeValue::Text(v),
                )
            })
            .into_iter()
            .collect();

        let entity = Entity {
            resource_type: type_name.clone(),
            path: path.clone(),
            // Ignored by `register_next_from_source`: the store allocates the revision.
            version: 0,
            entity_id: 0,
            content: Some(doc.body.clone()),
            content_sha256: sha256_hex(doc.body.as_bytes()),
            archived_at: None,
            meta: None,
        };
        // ⚠ Re-running ingest over unchanged files is idempotent: content equal to the
        // path's latest revision appends nothing and counts as `registered` and
        // `unchanged` (the population accounting is unchanged), and a second file at
        // the same path was already skipped above (`DuplicatePath`). Changed content
        // is a new revision. A file whose `metadata.path` is already recorded under another
        // resource type (PR 10) is refused with nothing appended and recorded as a
        // `TypeConflict` skip; the run CONTINUES, so `scanned == registered + skipped`
        // still holds. Any other store error aborts the run, naming the file.
        let reg = match store.register_next_from_source(entity, &doc.body, at, &informational) {
            Ok(reg) => reg,
            Err(e) => match catalog_model::TypeConflict::from_error(&e) {
                Some(c) => {
                    result.skipped.push((
                        doc.origin,
                        SkipReason::TypeConflict {
                            path: c.path,
                            requested: type_name,
                            recorded: c.recorded,
                            origin,
                        },
                    ));
                    catalog_store::metrics::record_skip("type_conflict");
                    continue;
                }
                // ⚠ A type-conflict refusal whose message no longer parses is a
                // store/model contract break; abort, naming the file, rather than guess.
                None => {
                    return Err(std::io::Error::other(format!("{e} (file {origin})")));
                }
            },
        };

        // ⚠ Declare the resource type on first use, so the two views of one state
        // agree. Before this, ingesting 53 playbooks left `resource_type("playbook")`
        // returning None while `resources_of_type("playbook")` returned all 53 — the
        // CLI printed "type playbook is not declared in this store" directly above a
        // successful listing of 53 of them. A catalogue that contradicts itself about
        // whether a type exists is worse than one that is merely incomplete.
        //
        // ⚠ Only AFTER a successful registration (`register_next_from_source` does not
        // read the c4 declaration). Declaring first appended c4 rows for a file the store
        // then refused (`TypeConflict`) — again on every re-run —
        // and a refused `kind: Dashbaord` would have put `dashbaord` into the type
        // listing with no resource of that type. A refused file appends nothing.
        //
        // `executable` follows `ResourceType`'s own documented split: playbook and
        // subscription are executable.
        //
        // ⚠ Declared only when the store's recorded declaration is ABSENT or DIFFERS.
        // `declare_type` always appends (two c4 rows), so declaring once per run made
        // an unchanged re-run append to c4 on every run — not idempotent.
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
            let recorded = store
                .resource_type(&type_name)
                .map_err(|e| std::io::Error::other(format!("{e} (file {origin})")))?;
            if recorded.as_ref() != Some(&declared) {
                store
                    .declare_type(declared)
                    .map_err(|e| std::io::Error::other(format!("{e} (file {origin})")))?;
            }
        }
        claimed.insert(path, (type_name.clone(), origin));
        if !catalog_model::is_known_noetl_type(&type_name) {
            result.new_types.insert(type_name.clone());
        }
        result.registered += 1;
        if reg.deduplicated {
            result.unchanged += 1;
        }
        result.relations += reg.relations;
        result.attributes += reg.attributes;
        *result.by_kind.entry(type_name).or_insert(0) += 1;
    }
    // The denominator first: `scanned` is what makes `registered` interpretable.
    catalog_store::metrics::record_ingest(result.scanned, result.registered, result.skipped.len());
    Ok(result)
}

/// The attribute a non-semver `metadata.version` is recorded under (design §4.2);
/// re-exported from `catalog_model`, whose store unsets it when a new revision no
/// longer carries it.
pub use catalog_model::METADATA_VERSION_ATTRIBUTE;

/// The longest `metadata.version` (in bytes) recorded as
/// [`METADATA_VERSION_ATTRIBUTE`]. A longer value is not recorded at all (it stays in
/// the stored content): the attribute is informational, and an unbounded free-text
/// value copied out of every document is a cost with no use.
pub const MAX_METADATA_VERSION_BYTES: usize = 128;

/// What [`ingest`] records for a document's `metadata.version`, if anything: the value
/// as written when it is a string or number that is **not** a full semver; `None` for
/// a full semver (a semver candidate, never an attribute), for a value longer than
/// [`MAX_METADATA_VERSION_BYTES`] (skipped, not truncated) and for any other YAML value.
///
/// ⚠ "As written" is the parsed scalar: a string verbatim, a number in `serde_yaml`'s
/// rendering (`2` → `"2"`, `1.0` → `"1.0"`). A float's original spelling beyond that
/// (`1.10`) is not recoverable from the parsed document.
pub fn informational_metadata_version(v: &serde_yaml::Value) -> Option<String> {
    let text = match v {
        serde_yaml::Value::String(s) => s.clone(),
        serde_yaml::Value::Number(n) => n.to_string(),
        _ => return None,
    };
    let is_full_semver = matches!(
        catalog_model::VersionSelector::parse(&text),
        Ok(catalog_model::VersionSelector::Semver(_))
    );
    (!is_full_semver && text.len() <= MAX_METADATA_VERSION_BYTES).then_some(text)
}

/// Why the clock could not give an extraction timestamp.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("clock error: {0}")]
pub struct ClockError(String);

/// Epoch **microseconds** of `t` — the unit `Provenance::Extracted { at }` documents
/// (roadmap PR 16; it was seconds before). Checked: a time before the epoch, or one
/// whose microseconds overflow an `i64`, is an error rather than a clamp, a wrap or a
/// panic.
pub fn epoch_micros(t: std::time::SystemTime) -> Result<i64, ClockError> {
    let d = t
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| ClockError(format!("system time is before the Unix epoch: {e}")))?;
    duration_micros(d)
}

/// A duration since the epoch, in microseconds that fit an `i64`.
pub fn duration_micros(d: std::time::Duration) -> Result<i64, ClockError> {
    i64::try_from(d.as_micros()).map_err(|_| {
        ClockError(format!(
            "{} µs since the Unix epoch does not fit an i64",
            d.as_micros()
        ))
    })
}

/// Now, in epoch microseconds — the extraction timestamp every producer of
/// `Provenance::Extracted` (the API's register and ingest, the CLI's ingest) uses.
pub fn now_micros() -> Result<i64, ClockError> {
    epoch_micros(std::time::SystemTime::now())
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

#[cfg(test)]
mod tests {
    use super::informational_metadata_version as info;

    fn y(s: &str) -> serde_yaml::Value {
        serde_yaml::from_str(s).expect("yaml")
    }

    #[test]
    fn only_a_non_semver_string_or_number_is_informational() {
        assert_eq!(info(&y("\"1.0\"")).as_deref(), Some("1.0"));
        assert_eq!(info(&y("1.0")).as_deref(), Some("1.0"));
        assert_eq!(info(&y("2")).as_deref(), Some("2"));
        assert_eq!(info(&y("v3")).as_deref(), Some("v3"));
        assert_eq!(info(&y("1.2")).as_deref(), Some("1.2"));
        assert_eq!(info(&y("1.2.3")), None);
        assert_eq!(info(&y("2.0.0-rc.1+build.5")), None);
        assert_eq!(info(&y("true")), None);
        assert_eq!(info(&y("null")), None);
        assert_eq!(info(&y("[1]")), None);
        assert_eq!(info(&y("{a: 1}")), None);
        // Bounded: at the cap it is recorded, one byte over it is skipped (not cut).
        let at_cap = "v".repeat(super::MAX_METADATA_VERSION_BYTES);
        assert_eq!(info(&y(&at_cap)).as_deref(), Some(at_cap.as_str()));
        let over = "v".repeat(super::MAX_METADATA_VERSION_BYTES + 1);
        assert_eq!(info(&y(&over)), None);
    }
}
