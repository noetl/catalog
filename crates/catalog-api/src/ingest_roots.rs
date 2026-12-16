//! **Ingest roots** (roadmap PR 21): where `POST /api/catalog/ingest` may read.
//!
//! # Configuration
//!
//! [`crate::INGEST_ROOTS_ENV`] (`CATALOG_INGEST_ROOTS`) is a list of directories in
//! the platform's `PATH` syntax ([`std::env::split_paths`]). **Unset or blank denies
//! every API ingest** (503). Every entry must be an absolute path to an existing
//! directory that is not world-writable; each is canonicalized once at startup and
//! duplicates are dropped. Any invalid entry fails startup with a fixed message that
//! names the variable and the entry's position, never its value. Unix hosts only
//! (every entry is refused elsewhere). The CLI (`catalog ingest`) is unaffected.
//!
//! # The request checks, in order (after auth and source parsing)
//!
//! 1. no roots → **503** [`UNCONFIGURED`];
//! 2. the source path (a `dir:` directory or a `git:` repository) must be absolute
//!    with only normal components (no `.`/`..`), must canonicalize, and its
//!    canonical form must lie under a root (component-wise [`Path::starts_with`],
//!    never a string prefix, so `/r/in` does not admit `/r/ingest`); **no component
//!    of the given path at or below any configured root may be a symlink** (one in
//!    root A pointing into root B included) — else **403**
//!    [`OUTSIDE`] (a canonicalize failure included; the path is never echoed);
//! 3. the subpath must be relative, `/`-separated normal segments: no leading `/`,
//!    no empty, `.` or `..` segment, no `\`, `:` (drive and UNC spellings), NUL or
//!    other control character — else 403; for a `dir:` source each joined component
//!    must exist and not be a symlink, and the joined path is canonicalized again and
//!    must stay under the canonical source and the root;
//! 4. the walk.
//!
//! # The walk (`dir:`)
//!
//! Symlinks are **never followed**, files or directories: each is recorded as a skip
//! with the fixed reason [`SYMLINK_SKIP_REASON`], so `scanned == registered +
//! skipped` still holds (these skips are reported in the answer but are not counted
//! by the `catalog_ingest_skipped_total` metric, whose label set is pinned). Only
//! regular `*.yaml`/`*.yml` files are read; sockets, FIFOs and devices are never
//! opened. Each regular file is opened **once**: its `lstat` (dev, ino) before the
//! open must equal the `fstat` of the opened handle, its canonical path must still be
//! itself, and its content is read from that handle; every directory's canonical path
//! must still be itself before it is listed. A mismatch aborts the whole request with
//! **409** [`CHANGED`] before anything is registered (collection finishes before the
//! first registration).
//!
//! ⚠ **Fails closed:** once a YAML entry has been enumerated, any failure to `lstat`,
//! open, `fstat` or read it (it vanished, became unreadable, …) is the same **409**
//! [`CHANGED`], and content that is not UTF-8 is **400** [`UNREADABLE`] — nothing is
//! registered. (The CLI walker, unchanged, silently drops such a file.) Likewise,
//! once the source is confined, a directory or entry that vanishes during the walk
//! (`NotFound`, or `ENOTDIR` for one replaced by a file) is **409** [`CHANGED`]; other
//! listing failures (e.g. permission denied) stay **400** [`UNREADABLE`].
//!
//! A regular file with **more than one link** (a hard link) is never read: it is a
//! skip with the fixed reason [`HARD_LINK_SKIP_REASON`] (counted like a symlink skip,
//! so the accounting still balances).
//!
//! ⚠ **Residual risk (documented, not closed):** these checks narrow, but cannot
//! remove, a time-of-check/time-of-use window against a process running **as the same
//! user** (or root) that rewrites the tree during the walk — e.g. replacing a parent
//! directory with a symlink between the directory check and the open, or swapping a
//! regular file for a FIFO between `lstat` and `open` (the open would block). A hard
//! link is the other way a file outside a root can appear inside one (a symlink check
//! cannot see it; on macOS anyone may hard-link a file they can read): the `nlink > 1`
//! refusal is the mitigation, and it too is checked, not locked, so a link created
//! after the check is the same race. The defence is that the roots are
//! operator-chosen, non-world-writable directories: anyone who can race the walk
//! inside one can already write what is ingested.
//!
//! # `git:`
//!
//! The repository must be under a root (the same checks as a `dir:` source) and hold
//! a `.git` **directory** (not a symlink, not a worktree `.git` file). Its metadata
//! must not point anywhere else or be able to fetch ([`check_git_metadata`], else
//! **403** [`GIT_REFUSED`]): **everything** below `.git` (refs, objects, packs,
//! `packed-refs`, `HEAD`, `config`, `info`, `worktrees`, …) is `lstat`ed in a bounded
//! walk ([`GIT_METADATA_MAX_DEPTH`], [`GIT_METADATA_MAX_ENTRIES`]; exceeding either is
//! refused) and every entry must be a regular file with one link or a directory (a
//! symlink, a hard link, a FIFO, a socket or a device is refused; a FIFO could block
//! git) — so
//! ⚠ a repository cloned with hard links (`git clone --local`, the default for a local
//! path) is refused and must be cloned with `--no-hardlinks`; `.git/objects` must be a
//! real directory; no `objects/info/alternates`
//! (or `http-alternates`), `commondir` or `gitdir` file, and no `config` /
//! `config.worktree` whose text contains `include` (`[include]`, `[includeIf]`),
//! `partialclone` or `promisor` anywhere, case-insensitively (deliberately
//! conservative). The ref must not start with `-` and must not contain `:`, `..`,
//! whitespace, NUL or another control character (400 [`BAD_REF`]). git runs with
//! `--git-dir=<repo>/.git`, `GIT_CEILING_DIRECTORIES=<root>`, `GIT_NO_LAZY_FETCH=1`,
//! `GIT_CONFIG_NOSYSTEM=1`, `GIT_CONFIG_GLOBAL=/dev/null` (so a repository owned by
//! another user is refused by git's `safe.directory` check, which only system, global
//! and command-line config can relax), `-c protocol.allow=never`,
//! `-c core.fsmonitor=false`, `-c core.hooksPath=/dev/null`, no pager, no terminal
//! prompt and the inherited `GIT_*` repository/config overrides removed. The tree is
//! listed with `ls-tree -r -z --full-tree`; a symlink entry (mode `120000`) is a
//! [`SYMLINK_SKIP_REASON`] skip, a submodule is ignored, and each blob is read by its
//! object id with `cat-file blob` (no `<ref>:<path>` spelling, no textconv); a listed
//! blob that cannot be read fails the whole request (400 [`GIT_FAILED`], nothing
//! registered), and a blob that is not UTF-8 is 400 [`UNREADABLE`] (strict, like a
//! `dir:` file; nothing registered), as is a tree entry name that is not UTF-8 (never
//! decoded lossily). The subpath is matched component-wise (a v1 deviation: before
//! PR 21 it was a string prefix, so `objs` also matched `objs2/…`).
//!
//! # Size cap
//!
//! A `dir:` file or a git blob larger than [`MAX_DOCUMENT_BYTES`] (4 MiB) is never
//! buffered whole: the read stops one byte past the cap and the request is **400**
//! [`UNREADABLE`], nothing registered.

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use catalog_ingest::{Source, SourceDoc};

use crate::StartupError;

/// The skip reason of a symlink the walk did not follow.
pub const SYMLINK_SKIP_REASON: &str = "symlink: not followed";
/// The skip reason of a regular file with more than one link (a hard link).
pub const HARD_LINK_SKIP_REASON: &str = "hard link refused";

/// 503: no ingest roots are configured.
pub const UNCONFIGURED: &str = "ingest not configured: CATALOG_INGEST_ROOTS is unset";
/// 403: the source (or subpath) is not under an ingest root, or could not be resolved.
pub const OUTSIDE: &str = "ingest source is outside the allowed ingest roots";
/// 400: a refused git ref.
pub const BAD_REF: &str = "ingest: the git ref is not accepted (it may not start with '-' or \
     contain ':', '..', whitespace or control characters)";
/// 400: the source subpath is not a directory.
pub const NOT_A_DIRECTORY: &str = "ingest: the source is not a directory";
/// 400: a directory could not be listed (or the tree is deeper than the walk allows).
pub const UNREADABLE: &str = "ingest: the source could not be read";
/// 400: git could not list or read the ref (or a listed blob).
pub const GIT_FAILED: &str = "ingest: the git ref could not be read";
/// 403: the repository's git metadata points outside itself or could fetch (an
/// alternate object store, a symlink or hard link anywhere below `.git`,
/// `commondir`/`gitdir`, a config include, a
/// partial clone or promisor remote).
pub const GIT_REFUSED: &str =
    "ingest: the git repository uses an indirection or remote the API does not follow";
/// 409: the tree changed under the walk; nothing was registered.
pub const CHANGED: &str =
    "ingest: the source changed while it was being read; nothing was ingested";

/// Deepest directory nesting the walk descends into.
pub const MAX_WALK_DEPTH: usize = 64;

/// Largest `dir:` file or git blob an API ingest reads (4 MiB); larger is 400
/// [`UNREADABLE`] (module docs, size cap).
pub const MAX_DOCUMENT_BYTES: u64 = 4 * 1024 * 1024;

/// Read at most [`MAX_DOCUMENT_BYTES`] + 1 bytes; `Ok(None)` when over the cap.
fn read_capped(r: impl std::io::Read) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    r.take(MAX_DOCUMENT_BYTES + 1).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= MAX_DOCUMENT_BYTES).then_some(bytes))
}

/// `ENOTDIR` (the same value on Linux and the BSDs/macOS).
#[cfg(unix)]
const ENOTDIR: i32 = 20;

/// How an I/O failure while listing the walk maps to a refusal once the source has
/// been confined: a vanished (`NotFound`) or replaced (`ENOTDIR`) entry means the tree
/// changed under the walk (409 [`Refusal::Changed`]); anything else (permission
/// denied, …) is 400 [`Refusal::Unreadable`].
#[cfg(unix)]
pub fn walk_io_refusal(e: &std::io::Error) -> Refusal {
    if e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(ENOTDIR) {
        Refusal::Changed
    } else {
        Refusal::Unreadable
    }
}

/// The validated, canonical ingest roots. Empty denies every API ingest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestRoots {
    roots: Vec<PathBuf>,
}

impl IngestRoots {
    /// No roots: every API ingest is 503.
    pub fn none() -> Self {
        Self::default()
    }

    /// Parse [`crate::INGEST_ROOTS_ENV`]'s value: `None` or blank is [`Self::none`];
    /// otherwise every [`std::env::split_paths`] entry must be valid ([`Self::new`]).
    pub fn from_env_value(value: Option<&OsStr>) -> Result<Self, StartupError> {
        let Some(value) = value else {
            return Ok(Self::none());
        };
        if value.to_str().is_some_and(|v| v.trim().is_empty()) {
            return Ok(Self::none());
        }
        Self::new(std::env::split_paths(value))
    }

    /// Validate and canonicalize every entry (module docs); the first invalid one is
    /// a [`StartupError`] naming its 1-based position, never its value.
    pub fn new<I, P>(paths: I) -> Result<Self, StartupError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut roots: Vec<PathBuf> = Vec::new();
        for (i, p) in paths.into_iter().enumerate() {
            let root = validate_root(p.as_ref()).map_err(|message| {
                StartupError::new(crate::INGEST_ROOTS_ENV, message).at_entry(i + 1)
            })?;
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        Ok(Self { roots })
    }

    /// Whether no root is configured (every API ingest is 503).
    pub fn is_empty(&self) -> bool {
        self.roots.is_empty()
    }

    /// The canonical roots.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }
}

#[cfg(unix)]
fn validate_root(p: &Path) -> Result<PathBuf, &'static str> {
    use std::os::unix::fs::PermissionsExt;
    if !p.is_absolute() {
        return Err("an entry is not an absolute path");
    }
    let canon =
        std::fs::canonicalize(p).map_err(|_| "an entry does not exist or cannot be resolved")?;
    let meta = std::fs::metadata(&canon).map_err(|_| "an entry cannot be read")?;
    if !meta.is_dir() {
        return Err("an entry is not a directory");
    }
    if meta.permissions().mode() & 0o002 != 0 {
        return Err("an entry is world-writable");
    }
    Ok(canon)
}

#[cfg(not(unix))]
fn validate_root(_: &Path) -> Result<PathBuf, &'static str> {
    Err("ingest roots are supported on unix hosts only")
}

/// Why an API ingest was refused before (or during) the walk. Each maps to one fixed
/// v1 plain-text answer (the constants above).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Unconfigured,
    Outside,
    BadRef,
    NotADirectory,
    Unreadable,
    GitFailed,
    GitRefused,
    Changed,
}

impl Refusal {
    /// The v1 status and fixed text.
    pub fn answer(self) -> (axum::http::StatusCode, &'static str) {
        use axum::http::StatusCode as S;
        match self {
            Refusal::Unconfigured => (S::SERVICE_UNAVAILABLE, UNCONFIGURED),
            Refusal::Outside => (S::FORBIDDEN, OUTSIDE),
            Refusal::BadRef => (S::BAD_REQUEST, BAD_REF),
            Refusal::NotADirectory => (S::BAD_REQUEST, NOT_A_DIRECTORY),
            Refusal::Unreadable => (S::BAD_REQUEST, UNREADABLE),
            Refusal::GitFailed => (S::BAD_REQUEST, GIT_FAILED),
            Refusal::GitRefused => (S::FORBIDDEN, GIT_REFUSED),
            Refusal::Changed => (S::CONFLICT, CHANGED),
        }
    }
}

/// What a confined walk produced: the documents (sorted by origin, as the CLI
/// walker sorts them) and the entries it refused to read, each with its fixed skip
/// reason ([`SYMLINK_SKIP_REASON`], [`HARD_LINK_SKIP_REASON`]; sorted).
#[derive(Default)]
pub struct Collected {
    pub docs: Vec<SourceDoc>,
    pub refused: Vec<(PathBuf, &'static str)>,
}

/// **Collect a source for an API ingest, confined to the roots** (module docs).
pub fn collect(roots: &IngestRoots, source: &Source, subpath: &str) -> Result<Collected, Refusal> {
    if roots.is_empty() {
        return Err(Refusal::Unconfigured);
    }
    let mut out = match source {
        Source::Dir(given) => collect_dir(roots, given, subpath)?,
        Source::GitRef { repo, reference } => collect_git(roots, repo, reference, subpath)?,
    };
    out.docs.sort_by(|a, b| a.origin.cmp(&b.origin));
    out.refused.sort();
    Ok(out)
}

/// `given`, canonical, and the root it lies under — or [`Refusal::Outside`].
fn confine(roots: &IngestRoots, given: &Path) -> Result<(PathBuf, PathBuf), Refusal> {
    if !given.is_absolute() {
        return Err(Refusal::Outside);
    }
    let normal = given
        .components()
        .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    if !normal {
        return Err(Refusal::Outside);
    }
    let canon = std::fs::canonicalize(given).map_err(|_| Refusal::Outside)?;
    let Some(root) = roots.roots.iter().find(|r| canon.starts_with(r)).cloned() else {
        return Err(Refusal::Outside);
    };
    // No symlink at or below **any** root: a symlink whose parent resolves under any
    // configured root is refused (one in root A pointing into root B included).
    let mut prefix = PathBuf::new();
    for component in given.components() {
        prefix.push(component);
        let Some(parent) = prefix.parent() else {
            continue;
        };
        let meta = std::fs::symlink_metadata(&prefix).map_err(|_| Refusal::Outside)?;
        if meta.file_type().is_symlink() {
            let parent = std::fs::canonicalize(parent).map_err(|_| Refusal::Outside)?;
            if roots.roots.iter().any(|r| parent.starts_with(r)) {
                return Err(Refusal::Outside);
            }
        }
    }
    Ok((canon, root))
}

/// The subpath's segments, or `None` when it is not a plain relative path (module
/// docs, step 3). Empty is the source itself.
pub fn subpath_segments(subpath: &str) -> Option<Vec<&str>> {
    if subpath.is_empty() {
        return Some(Vec::new());
    }
    let forbidden = subpath.contains(['\\', ':']) || subpath.chars().any(char::is_control);
    if forbidden || subpath.starts_with('/') {
        return None;
    }
    let segments: Vec<&str> = subpath.split('/').collect();
    for s in &segments {
        if s.is_empty() || *s == "." || *s == ".." {
            return None;
        }
        let one = Path::new(s).components().collect::<Vec<_>>();
        if !matches!(one.as_slice(), [Component::Normal(_)]) {
            return None;
        }
    }
    Some(segments)
}

fn collect_dir(roots: &IngestRoots, given: &Path, subpath: &str) -> Result<Collected, Refusal> {
    let (canon, root) = confine(roots, given)?;
    let segments = subpath_segments(subpath).ok_or(Refusal::Outside)?;
    let mut joined = canon.clone();
    for segment in &segments {
        joined.push(segment);
        let meta = std::fs::symlink_metadata(&joined).map_err(|_| Refusal::Outside)?;
        if meta.file_type().is_symlink() {
            return Err(Refusal::Outside);
        }
    }
    let real = std::fs::canonicalize(&joined).map_err(|_| Refusal::Outside)?;
    if !(real.starts_with(&canon) && real.starts_with(&root)) {
        return Err(Refusal::Outside);
    }
    let meta = std::fs::symlink_metadata(&real).map_err(|_| Refusal::Outside)?;
    if !meta.is_dir() {
        return Err(Refusal::NotADirectory);
    }
    // Origins are labelled exactly as the CLI walker labels them: the given source
    // joined with the subpath, then each entry name.
    let label = given.join(subpath);
    let mut out = Collected::default();
    walk(&real, &label, 0, &mut out)?;
    Ok(out)
}

fn is_yaml_name(p: &Path) -> bool {
    let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
    ext == "yaml" || ext == "yml"
}

#[cfg(unix)]
fn walk(dir: &Path, label: &Path, depth: usize, out: &mut Collected) -> Result<(), Refusal> {
    if depth > MAX_WALK_DEPTH {
        return Err(Refusal::Unreadable);
    }
    // The directory must still be itself: no symlink anywhere in its real path.
    let now = std::fs::canonicalize(dir).map_err(|_| Refusal::Changed)?;
    if now != dir {
        return Err(Refusal::Changed);
    }
    let entries = std::fs::read_dir(dir).map_err(|e| walk_io_refusal(&e))?;
    for entry in entries {
        let entry = entry.map_err(|e| walk_io_refusal(&e))?;
        let name = entry.file_name();
        let real = dir.join(&name);
        let origin = label.join(&name);
        // `DirEntry::file_type` never follows a symlink.
        let ft = entry.file_type().map_err(|e| walk_io_refusal(&e))?;
        if ft.is_symlink() {
            out.refused.push((origin, SYMLINK_SKIP_REASON));
            continue;
        }
        if ft.is_dir() {
            walk(&real, &origin, depth + 1, out)?;
            continue;
        }
        if !ft.is_file() || !is_yaml_name(&real) {
            continue;
        }
        match read_regular(&real)? {
            Regular::Body(body) => out.docs.push(SourceDoc { origin, body }),
            Regular::HardLink => out.refused.push((origin, HARD_LINK_SKIP_REASON)),
        }
    }
    Ok(())
}

/// What [`read_regular`] found.
#[cfg(unix)]
enum Regular {
    Body(String),
    /// More than one link: refused unread ([`HARD_LINK_SKIP_REASON`]).
    HardLink,
}

/// Open a regular file once and read it from that handle, refusing a swap (module
/// docs). ⚠ **Fails closed:** once a YAML entry was enumerated, any failure to
/// `lstat`, open, `fstat` or read it aborts the whole request with
/// [`Refusal::Changed`] (409; nothing is registered), and content that is not UTF-8
/// or larger than [`MAX_DOCUMENT_BYTES`] with [`Refusal::Unreadable`] (400) — never a
/// silently dropped file (the CLI walker still drops one). A file with more than one
/// link is [`Regular::HardLink`].
#[cfg(unix)]
fn read_regular(path: &Path) -> Result<Regular, Refusal> {
    use std::os::unix::fs::MetadataExt;
    let before = std::fs::symlink_metadata(path).map_err(|_| Refusal::Changed)?;
    if !before.file_type().is_file() {
        return Err(Refusal::Changed);
    }
    let mut file = std::fs::File::open(path).map_err(|_| Refusal::Changed)?;
    let after = file.metadata().map_err(|_| Refusal::Changed)?;
    if !after.is_file() || after.dev() != before.dev() || after.ino() != before.ino() {
        return Err(Refusal::Changed);
    }
    if std::fs::canonicalize(path).ok().as_deref() != Some(path) {
        return Err(Refusal::Changed);
    }
    // A hard link may name a file outside the root that the server can read; it is
    // refused unread (module docs, residual risk).
    if before.nlink() > 1 || after.nlink() > 1 {
        return Ok(Regular::HardLink);
    }
    // Capped: a file over MAX_DOCUMENT_BYTES is never buffered whole.
    let bytes = read_capped(&mut file)
        .map_err(|_| Refusal::Changed)?
        .ok_or(Refusal::Unreadable)?;
    String::from_utf8(bytes)
        .map(Regular::Body)
        .map_err(|_| Refusal::Unreadable)
}

#[cfg(not(unix))]
fn walk(_: &Path, _: &Path, _: usize, _: &mut Collected) -> Result<(), Refusal> {
    Err(Refusal::Unreadable)
}

/// Whether a git ref is accepted (module docs).
pub fn is_acceptable_git_ref(reference: &str) -> bool {
    !reference.is_empty()
        && reference.len() <= 256
        && !reference.starts_with('-')
        && !reference.contains(':')
        && !reference.contains("..")
        && !reference
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
}

/// Inherited variables that could point git somewhere else or run something.
const GIT_ENV_REMOVED: [&str; 18] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_CONFIG",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_EXTERNAL_DIFF",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_EXEC_PATH",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "GIT_REPLACE_REF_BASE",
];

/// A hardened `git` invocation against `<repo>/.git` (module docs).
fn git(repo: &Path, root: &Path) -> Command {
    let mut c = Command::new("git");
    for var in GIT_ENV_REMOVED {
        c.env_remove(var);
    }
    let mut git_dir = OsString::from("--git-dir=");
    git_dir.push(repo.join(".git"));
    c.env("GIT_CEILING_DIRECTORIES", root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .arg("--no-pager")
        .args(["-c", "protocol.allow=never"])
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.pager=cat"])
        .arg(git_dir)
        .stdin(Stdio::null());
    c
}

/// Files in `.git` that redirect git elsewhere: a shared common directory, a
/// worktree's back-pointer, alternate object stores (local and HTTP).
const GIT_INDIRECTIONS: [&str; 4] = [
    "commondir",
    "gitdir",
    "objects/info/alternates",
    "objects/info/http-alternates",
];

/// Config files git reads from `.git` (the second only with `worktreeConfig`).
const GIT_CONFIG_FILES: [&str; 2] = ["config", "config.worktree"];

/// Lowercased fragments refused anywhere in a repository config file: an include
/// (`[include]`, `[includeIf ...]`), a partial clone (`extensions.partialClone`) or a
/// promisor remote (`remote.<name>.promisor`). Deliberately conservative: matched as
/// substrings of the whole lowercased text, so a comment or value naming one refuses
/// the repository too (a false refusal, never a missed key).
const GIT_CONFIG_REFUSED: [&[u8]; 3] = [b"include", b"partialclone", b"promisor"];

/// Deepest directory nesting below `.git` that the metadata walk inspects (loose
/// objects are at depth 2, nested refs rarely deeper than a handful); deeper is a
/// refusal.
pub const GIT_METADATA_MAX_DEPTH: usize = 32;

/// Most entries (files, directories, anything) below `.git` that the metadata walk
/// inspects; a repository with more is refused rather than walked unboundedly
/// (`git gc` packs loose objects and refs well below this).
pub const GIT_METADATA_MAX_ENTRIES: usize = 100_000;

/// **Refuse git metadata that points outside the repository or could fetch** (module
/// docs): `.git` must be a real directory; **every** entry below it (refs, objects,
/// packs, `packed-refs`, `HEAD`, `config`, `info`, `worktrees`, …) is `lstat`ed and
/// each must be a directory or a regular file with one link (no symlink, FIFO,
/// socket or device, and no hard link: a hard link may
/// name an object or ref outside the root; a repository cloned with
/// `git clone --local` hard-links its objects and must be cloned with
/// `--no-hardlinks`); `.git/objects` must be a real directory; none of
/// [`GIT_INDIRECTIONS`] may exist; and no config file may contain any of
/// [`GIT_CONFIG_REFUSED`]. The walk is bounded ([`GIT_METADATA_MAX_DEPTH`],
/// [`GIT_METADATA_MAX_ENTRIES`]); exceeding either, or any failure to inspect, is a
/// refusal too.
#[cfg(unix)]
pub fn check_git_metadata(dot_git: &Path) -> Result<(), Refusal> {
    let refused = |_| Refusal::GitRefused;
    let meta = std::fs::symlink_metadata(dot_git).map_err(|_| Refusal::Outside)?;
    if !meta.file_type().is_dir() {
        return Err(Refusal::Outside);
    }
    let mut seen = 0usize;
    no_link_below(dot_git, 0, &mut seen)?;
    let objects = dot_git.join("objects");
    let meta = std::fs::symlink_metadata(&objects).map_err(refused)?;
    if !meta.file_type().is_dir() {
        return Err(Refusal::GitRefused);
    }
    for name in GIT_INDIRECTIONS {
        match std::fs::symlink_metadata(dot_git.join(name)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(Refusal::GitRefused),
        }
    }
    for name in GIT_CONFIG_FILES {
        let path = dot_git.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_file() => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            // A FIFO or device is never opened.
            _ => return Err(Refusal::GitRefused),
        }
        let text = match std::fs::read(&path) {
            Ok(text) => text.to_ascii_lowercase(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(Refusal::GitRefused),
        };
        let hit = GIT_CONFIG_REFUSED
            .iter()
            .any(|needle| text.windows(needle.len()).any(|w| w == *needle));
        if hit {
            return Err(Refusal::GitRefused);
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn check_git_metadata(_: &Path) -> Result<(), Refusal> {
    Err(Refusal::GitRefused)
}

/// Recursively `lstat` everything below `dir`: anything but a directory or a regular
/// file with one link (a symlink, a hard link, a FIFO, a socket, a device), an entry
/// past [`GIT_METADATA_MAX_DEPTH`] or the
/// [`GIT_METADATA_MAX_ENTRIES`]th entry, or any inspection failure is
/// [`Refusal::GitRefused`].
#[cfg(unix)]
fn no_link_below(dir: &Path, depth: usize, seen: &mut usize) -> Result<(), Refusal> {
    use std::os::unix::fs::MetadataExt;
    if depth >= GIT_METADATA_MAX_DEPTH {
        return Err(Refusal::GitRefused);
    }
    for entry in std::fs::read_dir(dir).map_err(|_| Refusal::GitRefused)? {
        let entry = entry.map_err(|_| Refusal::GitRefused)?;
        *seen += 1;
        if *seen > GIT_METADATA_MAX_ENTRIES {
            return Err(Refusal::GitRefused);
        }
        let path = entry.path();
        // `symlink_metadata` never follows a symlink (and, unlike
        // `DirEntry::file_type`, always carries the link count).
        let meta = std::fs::symlink_metadata(&path).map_err(|_| Refusal::GitRefused)?;
        let ft = meta.file_type();
        // Only a regular file with one link, or a directory: a symlink, a hard link, a
        // FIFO (which could block git), a socket or a device is refused.
        let plain_file = ft.is_file() && meta.nlink() == 1;
        if !(plain_file || ft.is_dir()) {
            return Err(Refusal::GitRefused);
        }
        if ft.is_dir() {
            no_link_below(&path, depth + 1, seen)?;
        }
    }
    Ok(())
}

fn collect_git(
    roots: &IngestRoots,
    repo: &Path,
    reference: &str,
    subpath: &str,
) -> Result<Collected, Refusal> {
    let (canon, root) = confine(roots, repo)?;
    check_git_metadata(&canon.join(".git"))?;
    if !is_acceptable_git_ref(reference) {
        return Err(Refusal::BadRef);
    }
    let segments = subpath_segments(subpath).ok_or(Refusal::Outside)?;
    let sub: PathBuf = segments.iter().collect();
    let listing = git(&canon, &root)
        .args(["ls-tree", "-r", "-z", "--full-tree", reference])
        .output()
        .map_err(|_| Refusal::GitFailed)?;
    if !listing.status.success() {
        // A bad ref is an error, never an empty listing (see catalog-ingest).
        return Err(Refusal::GitFailed);
    }
    let mut out = Collected::default();
    for record in listing.stdout.split(|b| *b == 0) {
        if record.is_empty() {
            continue;
        }
        // `<mode> SP <type> SP <object> TAB <name>`; names are not quoted with -z.
        let Some(tab) = record.iter().position(|b| *b == b'\t') else {
            return Err(Refusal::GitFailed);
        };
        let meta = std::str::from_utf8(&record[..tab]).map_err(|_| Refusal::GitFailed)?;
        // Strict: a name that is not UTF-8 is refused, never decoded lossily (two
        // different names must never share an origin label).
        let name = std::str::from_utf8(&record[tab + 1..]).map_err(|_| Refusal::Unreadable)?;
        let fields: Vec<&str> = meta.split(' ').collect();
        let [mode, kind, object] = fields.as_slice() else {
            return Err(Refusal::GitFailed);
        };
        let origin = PathBuf::from(name);
        if !origin.starts_with(&sub) {
            continue;
        }
        if *mode == "120000" {
            out.refused.push((origin, SYMLINK_SKIP_REASON));
            continue;
        }
        if *kind != "blob" || !(name.ends_with(".yaml") || name.ends_with(".yml")) {
            continue;
        }
        // ⚠ Fails closed: a listed blob that cannot be read aborts the whole request
        // (nothing registered), never a silently shorter result.
        let bytes = read_blob(&canon, &root, object)?;
        // Strict, like a `dir:` file: content that is not UTF-8 is 400, never decoded
        // lossily.
        let body = String::from_utf8(bytes).map_err(|_| Refusal::Unreadable)?;
        out.docs.push(SourceDoc { origin, body });
    }
    Ok(out)
}

/// `git cat-file blob <object>`, capped at [`MAX_DOCUMENT_BYTES`]: over the cap is
/// [`Refusal::Unreadable`] (git is killed, never buffered whole); a failed read or a
/// non-zero exit is [`Refusal::GitFailed`].
fn read_blob(repo: &Path, root: &Path, object: &str) -> Result<Vec<u8>, Refusal> {
    let mut child = git(repo, root)
        .args(["cat-file", "blob", object])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Refusal::GitFailed)?;
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Refusal::GitFailed);
    };
    let read = read_capped(stdout);
    let Ok(Some(bytes)) = read else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(match read {
            Ok(None) => Refusal::Unreadable,
            _ => Refusal::GitFailed,
        });
    };
    let status = child.wait().map_err(|_| Refusal::GitFailed)?;
    if !status.success() {
        return Err(Refusal::GitFailed);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subpaths_are_plain_relative_segments() {
        for ok in ["", "objs", "a/b", "a/b.c", "café"] {
            assert!(subpath_segments(ok).is_some(), "{ok:?}");
        }
        for bad in [
            "/abs",
            "..",
            "a/../b",
            "./a",
            "a/.",
            "a//b",
            "a/",
            "a\\b",
            "..\\x",
            "C:\\x",
            "C:/x",
            "c:x",
            "\\\\server\\share",
            "//server/share",
            "a\0b",
            "a\nb",
        ] {
            assert!(subpath_segments(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn git_refs_cannot_inject_options_or_paths() {
        for ok in ["main", "origin/main", "v1.2.3", "HEAD", "HEAD~1", "abc123"] {
            assert!(is_acceptable_git_ref(ok), "{ok}");
        }
        for bad in [
            "",
            "-h",
            "--output=/tmp/x",
            "main:secret.yaml",
            "main..other",
            "ma in",
            "main\0",
            "main\n",
            "\tmain",
        ] {
            assert!(!is_acceptable_git_ref(bad), "{bad:?}");
        }
    }

    /// (Codex round-3 P2) Once the source is confined, a vanished or replaced entry is
    /// 409 CHANGED; other listing failures stay 400 UNREADABLE.
    #[cfg(unix)]
    #[test]
    fn walk_io_failures_after_confinement_map_to_changed() {
        use std::io::{Error, ErrorKind};
        let not_found = Error::from(ErrorKind::NotFound);
        assert_eq!(walk_io_refusal(&not_found), Refusal::Changed);
        let not_dir = Error::from_raw_os_error(ENOTDIR);
        assert_eq!(walk_io_refusal(&not_dir), Refusal::Changed);
        let denied = Error::from(ErrorKind::PermissionDenied);
        assert_eq!(walk_io_refusal(&denied), Refusal::Unreadable);
        // A confined directory deleted before it is walked.
        let t = tempfile::tempdir().expect("tempdir");
        let gone = std::fs::canonicalize(t.path()).expect("canon").join("gone");
        std::fs::create_dir(&gone).expect("mkdir");
        std::fs::remove_dir(&gone).expect("rmdir");
        let mut out = Collected::default();
        let got = walk(&gone, Path::new("label"), 0, &mut out);
        assert_eq!(got.err(), Some(Refusal::Changed));
    }

    /// (Claude round-3 P3) Reads stop one byte past the cap.
    #[test]
    fn reads_are_capped() {
        use std::io::Read;
        let at_cap = std::io::repeat(b'a').take(MAX_DOCUMENT_BYTES);
        let read = read_capped(at_cap).expect("read").expect("at the cap");
        assert_eq!(read.len() as u64, MAX_DOCUMENT_BYTES);
        let endless = std::io::repeat(b'a');
        assert!(read_capped(endless).expect("read").is_none());
    }

    #[test]
    fn unset_or_blank_roots_deny_everything() {
        assert!(IngestRoots::from_env_value(None).expect("unset").is_empty());
        let blank = IngestRoots::from_env_value(Some(OsStr::new("  "))).expect("blank");
        assert!(blank.is_empty());
    }
}
