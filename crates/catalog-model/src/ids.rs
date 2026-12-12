//! Catalog identity: paths, revisions, digests, version selectors and references
//! (design/unified-catalog.md §2.2, ADR-2, ADR-5).
//!
//! Pure parsing and hashing. Nothing here is persisted yet: these types are the
//! vocabulary later PRs store and resolve, so the grammar is fixed first and on
//! its own, where it can be tested exhaustively.
//!
//! # The reference grammar
//!
//! ```text
//! ref       = [ "catalog://" ] ( path [ "@" selector ] | digest ) [ "#" digest ]
//! path      = namespace "/" segment *( "/" segment )      ; see CatalogPath
//! digest    = "sha256:" 64( %x30-39 / %x61-66 )           ; lowercase hex only
//! selector  = revision | digest | semver | range | "latest" | tag
//! ```
//!
//! Selector classification depends **only** on the text after `@`, in this order,
//! so one string never has two meanings (ADR-2):
//!
//! 1. all ASCII decimal digits → [`VersionSelector::Revision`] (`@3` is revision 3,
//!    never semver `3.0.0`);
//! 2. `sha256:<64 hex>` → [`VersionSelector::Digest`];
//! 3. a full `MAJOR.MINOR.PATCH[-pre][+build]` → [`VersionSelector::Semver`];
//! 4. starts with `^ ~ = < > *` → [`VersionSelector::Range`];
//! 5. `latest` → [`VersionSelector::Latest`];
//! 6. a tag `[a-z][a-z0-9._-]*` that does not read as a `v`-prefixed version.
//!
//! Anything else — `2.0`, `1.4`, `v1.2.3`, `Prod`, `sha256:abc`, `^not-a-req`, the
//! empty string — is refused with a hint naming the three unambiguous spellings.
//!
//! # Relationship to the server's `PlaybookRef` grammar
//!
//! [`CatalogRef::parse`] accepts every catalog-local form noetl/server
//! `orchestrate-core` `PlaybookRef::parse` accepts (`a/b`, `a/b@3`, `a/b@latest`,
//! `a/b@sha256:…`, bare `sha256:…`, surrounding whitespace, leading zeros in a
//! revision) and adds semver, range and tag selectors, the `#sha256:` expect
//! fragment on catalog refs, and an optional `catalog://` prefix (the spelling the
//! CLI uses, roadmap PR 24) — **except** for the server-accepted forms below, each
//! refused because the design requires a canonical path (§2.2, §6, ADR-5) or an
//! unambiguous selector. The list is the one in design §2.2, and
//! `tests/ref_server_compat.rs` checks every entry against the server's grammar:
//!
//! * single-segment paths (`a`) — every path needs `<namespace>/<rest>`;
//! * empty segments and a trailing `/` (`a//b`, `a/b/`);
//! * `.` segments (`a/./b`; the server refuses only `..`);
//! * whitespace at the start or end of a segment (`a /b`);
//! * `%` and `\` anywhere;
//! * a namespace outside ASCII `[A-Za-z0-9_.-]+` — this covers a `:` in the
//!   namespace and every non-ASCII namespace;
//! * Unicode format characters (category Cf: zero-width space, bidi overrides,
//!   BOM, …) anywhere in the path, see [`is_format_char`];
//! * `@+3` — the server's `str::parse::<i32>` takes a leading `+`; a revision here
//!   is digits only;
//! * a reference longer than [`MAX_REF_BYTES`] after trimming (the server bounds
//!   only the path, so it takes e.g. thousands of leading zeros in a revision).
//!
//! The server also tells a bare name (`Default`, pinned inside an execution tree)
//! apart from `@latest` (a hot-reload request). Both parse to
//! [`VersionSelector::Latest`] here and render as the bare path, so the
//! `Display` of a [`CatalogRef`] must never be used to rebuild a server reference.
//!
//! **Known limitation:** outside the namespace, NFC and NFD spellings of the same
//! text (`café` as one code point or as `e` + U+0301) are two different paths.
//! Nothing is normalized; that would need a Unicode normalization dependency.
//!
//! Source URIs (`noetl://<instance>/…`, `gs://`, `db://`, …) are a different thing:
//! they name content *outside* the catalog, and peer import is a server concern.
//! [`parse_ref`] hands them back as a [`SourceRef`]; [`CatalogRef::parse`] refuses
//! them with [`IdError::SourceUri`]. Nothing in this crate resolves one.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

/// Prefix of every digest's text form.
pub const DIGEST_PREFIX: &str = "sha256:";

/// Optional prefix of a catalog reference (`catalog://a/b@3`). Parsed and dropped:
/// the canonical rendering never carries it.
pub const CATALOG_SCHEME_PREFIX: &str = "catalog://";

/// Longest canonical path, in bytes. The server's `validate_path` bound.
pub const MAX_PATH_BYTES: usize = 512;

/// Longest reference [`CatalogRef::parse`], [`SourceRef::parse`] and [`parse_ref`]
/// look at, in bytes after trimming surrounding whitespace. Checked before anything
/// else, so no other rule ever runs over an unbounded string.
pub const MAX_REF_BYTES: usize = 2048;

/// Longest tag name, in bytes (§2.2). Tags are persisted, so they are bounded.
pub const MAX_TAG_BYTES: usize = 128;

/// How much of a refused input an error message repeats, in bytes.
pub const MAX_ECHO_BYTES: usize = 96;

/// `s` for an error message: at most [`MAX_ECHO_BYTES`] bytes (cut on a char
/// boundary), with `…` appended when something was cut.
fn clip(s: &str) -> String {
    if s.len() <= MAX_ECHO_BYTES {
        return s.to_string();
    }
    let mut end = MAX_ECHO_BYTES;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// Unicode format characters (general category Cf, Unicode 15.1), as inclusive
/// ranges. Hand-written rather than a dependency: the set is small and stable.
///
/// Every one of them is invisible or changes how surrounding text is displayed
/// (zero-width space and joiners, bidi embeddings/overrides/isolates, BOM, soft
/// hyphen, tag characters), so a path holding one looks identical to a path
/// without it. `char::is_control` only covers category Cc.
const FORMAT_CHARS: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),
    ('\u{0600}', '\u{0605}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{06DD}', '\u{06DD}'),
    ('\u{070F}', '\u{070F}'),
    ('\u{0890}', '\u{0891}'),
    ('\u{08E2}', '\u{08E2}'),
    ('\u{180E}', '\u{180E}'),
    ('\u{200B}', '\u{200F}'),
    ('\u{202A}', '\u{202E}'),
    ('\u{2060}', '\u{2064}'),
    ('\u{2066}', '\u{206F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFF9}', '\u{FFFB}'),
    ('\u{110BD}', '\u{110BD}'),
    ('\u{110CD}', '\u{110CD}'),
    ('\u{13430}', '\u{1343F}'),
    ('\u{1BCA0}', '\u{1BCA3}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0001}', '\u{E0001}'),
    ('\u{E0020}', '\u{E007F}'),
];

/// True for a Unicode format character (category Cf), see [`FORMAT_CHARS`].
pub fn is_format_char(c: char) -> bool {
    FORMAT_CHARS.iter().any(|&(lo, hi)| lo <= c && c <= hi)
}

/// The reserved, global, read-only namespace for builtin and seeded definitions
/// (§2.2, ADR-5).
pub const SYSTEM_NAMESPACE: &str = "system";

/// URI schemes a [`SourceRef`] may use. Copied from noetl/server
/// `orchestrate-core` `SOURCE_SCHEMES` (RFC §3.3) so the catalog hands back exactly
/// what the server would accept.
pub const SOURCE_SCHEMES: &[&str] = &[
    "noetl",
    "gs",
    "s3",
    "az",
    "minio+http",
    "minio+https",
    "https",
    "http",
    "db",
    "ehdb",
    "file",
];

/// Characters that make the text after `@` a [`VersionSelector::Range`].
const RANGE_COMPARATORS: &[char] = &['^', '~', '=', '<', '>', '*'];

/// Attached to every refused selector, so a user who typed `@2.0` learns the three
/// spellings that do mean something instead of just "invalid".
pub const SELECTOR_HINT: &str = "write @2 for a revision, @2.0.0 for an exact semver, \
     or @^2.0 for a range";

/// Why an identifier, reference or document was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    /// The path is not a canonical [`CatalogPath`].
    #[error("invalid catalog path '{path}': {reason}")]
    InvalidPath { path: String, reason: String },

    /// The revision text is zero, or not decimal digits. The message is the
    /// server's (`orchestrate-core` `PlaybookRef::parse`), so both refuse alike.
    #[error("version '{0}' is not a positive number")]
    RevisionNotPositive(String),

    /// The revision is all digits but does not fit a `u32`.
    #[error("version '{0}' exceeds the largest revision ({max})", max = u32::MAX)]
    RevisionOverflow(String),

    /// Not `sha256:` followed by exactly 64 lowercase hex characters.
    #[error("invalid digest '{0}': expected sha256: followed by 64 lowercase hex characters")]
    InvalidDigest(String),

    /// The text after `@` is ambiguous or matches no selector class.
    #[error("ambiguous or invalid version selector '@{selector}': {reason}; {hint}", hint = SELECTOR_HINT)]
    InvalidSelector { selector: String, reason: String },

    /// The name cannot be created as a tag (it is malformed, or would classify as
    /// another selector).
    #[error("invalid tag name '{name}': {reason}")]
    InvalidTag { name: String, reason: String },

    /// The reference as a whole is malformed.
    #[error("invalid catalog reference '{input}': {reason}")]
    InvalidRef { input: String, reason: String },

    /// A source URI reached [`CatalogRef::parse`]. Not an error in the input: it is
    /// a different kind of reference, which [`parse_ref`] returns as a [`SourceRef`].
    #[error(
        "'{input}' is a {scheme}:// source URI, not a catalog reference; \
         source URIs are passed to the server and never resolved by the catalog"
    )]
    SourceUri { input: String, scheme: String },

    /// A malformed source URI.
    #[error("invalid source URI '{input}': {reason}")]
    InvalidSource { input: String, reason: String },

    /// The YAML did not parse, or has no JSON form (non-string keys, tags, numbers
    /// JSON cannot hold). Same class as the server's `CatalogError::BadContent`.
    #[error("content has no canonical digest: {0}")]
    BadContent(String),
}

// ---------------------------------------------------------------------------
// CatalogPath
// ---------------------------------------------------------------------------

/// A canonical catalog path, `<namespace>/<rest>` (ADR-5).
///
/// Validated once, here, so every authorization check downstream can trust
/// [`CatalogPath::namespace`] instead of a raw string prefix (§6). The rules exist
/// because each refused shape is an *alias*: two strings that would name the same
/// thing, or a string whose namespace reads differently to different code.
///
/// * at least two non-empty `/`-separated segments; no leading or trailing `/`;
/// * no `.` or `..` segment;
/// * no control characters (this also refuses the `\u{1}` synthetic-key prefix)
///   and no Unicode format characters ([`is_format_char`]: zero-width, bidi
///   overrides, BOM, …), which would make two paths display identically;
/// * no `@` or `#` (reference syntax), `%` (percent-encoding), `\` (a separator on
///   some ingest hosts);
/// * no whitespace at the start or end of a segment (`muno ` is not `muno`);
/// * the namespace is ASCII `[A-Za-z0-9_.-]+` (and not `.`/`..`), so it never
///   reads as `sha256:…` or `scheme://` and has no look-alike spelling;
/// * at most [`MAX_PATH_BYTES`] bytes. Case is preserved; non-ASCII text is
///   allowed after the namespace (not NFC-normalized: see the module docs).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CatalogPath(String);

impl CatalogPath {
    /// Validate `s` as a canonical path. Nothing is normalized: a non-canonical
    /// input is refused, never silently rewritten into a different path.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        validate_path(s)?;
        Ok(CatalogPath(s.to_string()))
    }

    /// Owned-string form of [`CatalogPath::parse`].
    pub fn new(s: impl Into<String>) -> Result<Self, IdError> {
        let s = s.into();
        validate_path(&s)?;
        Ok(CatalogPath(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The first segment: the tenancy unit (ADR-5).
    pub fn namespace(&self) -> &str {
        self.split().0
    }

    /// Everything after the namespace and its `/`. Never empty.
    pub fn rest(&self) -> &str {
        self.split().1
    }

    /// True for the reserved `system` namespace (§2.2): readable from every
    /// namespace, writable only by internal seeding.
    pub fn is_system(&self) -> bool {
        self.namespace() == SYSTEM_NAMESPACE
    }

    fn split(&self) -> (&str, &str) {
        self.0
            .split_once('/')
            .expect("a validated path has at least two segments")
    }
}

fn validate_path(p: &str) -> Result<(), IdError> {
    let refuse = |reason: &str| {
        Err(IdError::InvalidPath {
            path: clip(p),
            reason: reason.to_string(),
        })
    };
    if p.is_empty() {
        return refuse("empty");
    }
    if p.len() > MAX_PATH_BYTES {
        return refuse(&format!(
            "{} bytes, longer than the {MAX_PATH_BYTES}-byte limit",
            p.len()
        ));
    }
    if p.chars().any(char::is_control) {
        return refuse("contains a control character");
    }
    if let Some(c) = p.chars().find(|&c| is_format_char(c)) {
        return refuse(&format!(
            "contains the invisible format character U+{:04X}",
            c as u32
        ));
    }
    if let Some(c) = p.chars().find(|c| matches!(c, '@' | '#')) {
        return refuse(&format!("'{c}' is reserved for reference syntax"));
    }
    if p.contains('%') {
        return refuse("percent-encoding is not canonical");
    }
    if p.contains('\\') {
        return refuse("'\\' is not a path separator");
    }
    if p.starts_with('/') || p.ends_with('/') {
        return refuse("leading or trailing '/'");
    }
    let segments: Vec<&str> = p.split('/').collect();
    if segments.len() < 2 {
        return refuse("needs <namespace>/<rest>: at least two segments");
    }
    for seg in &segments {
        if seg.is_empty() {
            return refuse("empty segment");
        }
        if *seg == "." || *seg == ".." {
            return refuse("'.' and '..' segments are not canonical");
        }
        if seg.starts_with(char::is_whitespace) || seg.ends_with(char::is_whitespace) {
            return refuse("a segment may not start or end with whitespace");
        }
    }
    if let Some(c) = segments[0]
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
    {
        return refuse(&format!(
            "the namespace may only hold ASCII [A-Za-z0-9_.-], not {c:?}"
        ));
    }
    Ok(())
}

impl fmt::Display for CatalogPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for CatalogPath {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for CatalogPath {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

impl From<CatalogPath> for String {
    fn from(p: CatalogPath) -> Self {
        p.0
    }
}

impl AsRef<str> for CatalogPath {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

// ---------------------------------------------------------------------------
// Revision
// ---------------------------------------------------------------------------

/// A store-allocated, per-path, monotonic revision number (ADR-2). Persisted as
/// `Entity.version`.
///
/// Positive only, like the server (`version '0' is not a positive number`): there
/// is no revision 0, so `@0` is refused rather than meaning "before the first".
/// Serialized as a bare number; deserializing `0` is refused for the same reason.
///
/// The field is public (§2.2), so `Revision(0)` can be built without
/// [`Revision::new`]; serializing it is an error rather than writing a value that
/// can never be read back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "u32")]
pub struct Revision(pub u32);

impl Serialize for Revision {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.0 == 0 {
            return Err(serde::ser::Error::custom(
                "revision 0 is not a positive number and cannot be serialized",
            ));
        }
        serializer.serialize_u32(self.0)
    }
}

impl Revision {
    /// `Revision(n)` for `n > 0`.
    pub fn new(n: u32) -> Result<Self, IdError> {
        if n == 0 {
            return Err(IdError::RevisionNotPositive(n.to_string()));
        }
        Ok(Revision(n))
    }

    /// Parse the text of `@<n>`.
    ///
    /// ASCII digits only, so `+3` and `-3` are refused. Leading zeros are accepted
    /// (`007` is revision 7) because the server's `str::parse` accepts them and a
    /// strict superset must too; the canonical rendering drops them.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(IdError::RevisionNotPositive(clip(s)));
        }
        let n: u32 = s.parse().map_err(|_| IdError::RevisionOverflow(clip(s)))?;
        if n == 0 {
            return Err(IdError::RevisionNotPositive(clip(s)));
        }
        Ok(Revision(n))
    }

    pub fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for Revision {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<u32> for Revision {
    type Error = IdError;
    fn try_from(n: u32) -> Result<Self, Self::Error> {
        Self::new(n)
    }
}

impl From<Revision> for u32 {
    fn from(r: Revision) -> Self {
        r.0
    }
}

// ---------------------------------------------------------------------------
// Digest
// ---------------------------------------------------------------------------

/// The hash algorithm of a [`Digest`]. One today; an enum so a second one is a
/// variant, not a format change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DigestAlg {
    Sha256,
}

impl DigestAlg {
    pub fn as_str(self) -> &'static str {
        match self {
            DigestAlg::Sha256 => "sha256",
        }
    }
}

impl fmt::Display for DigestAlg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A content digest, `sha256:<64 lowercase hex>`.
///
/// Exactly the server's `is_digest`: uppercase hex is refused, because a digest is
/// compared as a string in the server's tables and two spellings of one hash would
/// be two identities. Fields are private so every value is valid by construction.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest {
    alg: DigestAlg,
    hex: String,
}

impl Digest {
    /// Parse `sha256:<64 lowercase hex>`.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let hex = s
            .strip_prefix(DIGEST_PREFIX)
            .filter(|h| {
                h.len() == 64
                    && h.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
            .ok_or_else(|| IdError::InvalidDigest(clip(s)))?;
        Ok(Digest {
            alg: DigestAlg::Sha256,
            hex: hex.to_string(),
        })
    }

    /// The sha256 of raw bytes.
    pub fn sha256(bytes: &[u8]) -> Self {
        Digest {
            alg: DigestAlg::Sha256,
            hex: hex::encode(Sha256::digest(bytes)),
        }
    }

    /// True when `s` is a valid digest text form (the server's `is_digest`).
    pub fn is_digest(s: &str) -> bool {
        Self::parse(s).is_ok()
    }

    pub fn alg(&self) -> DigestAlg {
        self.alg
    }

    /// The lowercase hex, without the `sha256:` prefix.
    pub fn hex(&self) -> &str {
        &self.hex
    }
}

impl fmt::Display for Digest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.alg, self.hex)
    }
}

impl FromStr for Digest {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for Digest {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<Digest> for String {
    fn from(d: Digest) -> Self {
        d.to_string()
    }
}

// ---------------------------------------------------------------------------
// VersionSelector
// ---------------------------------------------------------------------------

/// Which version of a path a reference asks for. The classification rules are in
/// the module docs and are normative (§2.2, ADR-2).
///
/// Serialized as its text form (the part after `@`), validated on deserialize.
///
/// The variants are public (§2.2) and **unchecked**: `Tag("3")`, `Tag("latest")`
/// or `Revision(Revision(0))` can be built directly, though their text would
/// parse back as something else or not at all. Build tags with
/// [`VersionSelector::tag`]. Serializing such a value is an error, so stored data
/// never silently changes class: a selector serializes only if its text parses
/// back to the same selector.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub enum VersionSelector {
    /// No selector, or `@latest`: the newest `Published`, non-yanked revision.
    ///
    /// The server distinguishes a bare name (pinned inside an execution tree) from
    /// an explicit `@latest` (a hot-reload request). That is execution pinning, a
    /// server concern; the catalog resolves both the same way, so both parse to
    /// `Latest` and render as the bare path. Do not rebuild a server reference
    /// from a [`CatalogRef`]'s `Display`: it turns `@latest` into "pinned".
    Latest,
    /// `@3`.
    Revision(Revision),
    /// `@1.4.2`.
    Semver(semver::Version),
    /// `@^1.4`.
    Range(semver::VersionReq),
    /// `@prod`. Unchecked; use [`VersionSelector::tag`] to build one.
    Tag(String),
    /// `@sha256:…`, or a bare `sha256:…` reference.
    Digest(Digest),
}

impl VersionSelector {
    /// A [`VersionSelector::Tag`], checked with [`validate_tag_name`] so `@name`
    /// can only ever mean this tag.
    pub fn tag(name: impl Into<String>) -> Result<Self, IdError> {
        let name = name.into();
        validate_tag_name(&name)?;
        Ok(VersionSelector::Tag(name))
    }

    /// Classify the text after `@`.
    pub fn parse(s: &str) -> Result<Self, IdError> {
        let refuse = |reason: String| {
            Err(IdError::InvalidSelector {
                selector: clip(s),
                reason,
            })
        };
        if s.is_empty() {
            return refuse("empty selector".into());
        }
        if s.len() > MAX_REF_BYTES {
            return refuse(format!(
                "{} bytes, longer than the {MAX_REF_BYTES}-byte limit",
                s.len()
            ));
        }
        // 1. All digits: a revision, whatever else it might look like.
        if s.bytes().all(|b| b.is_ascii_digit()) {
            return Revision::parse(s).map(VersionSelector::Revision);
        }
        // 2. A digest, or a malformed one (never a tag: tags cannot hold ':').
        if s.starts_with(DIGEST_PREFIX) {
            return match Digest::parse(s) {
                Ok(d) => Ok(VersionSelector::Digest(d)),
                Err(e) => refuse(e.to_string()),
            };
        }
        // 3. A full semver triple.
        if let Ok(v) = semver::Version::parse(s) {
            return Ok(VersionSelector::Semver(v));
        }
        // 4. A range.
        if s.starts_with(RANGE_COMPARATORS) {
            let req = match semver::VersionReq::parse(s) {
                Ok(r) => r,
                Err(e) => return refuse(format!("not a valid semver range ({e})")),
            };
            // `Display` must round-trip (`parse(display(r)) == r`). semver renders a
            // requirement in its own normal form; refusing the rare one whose normal
            // form would classify differently keeps that guarantee by construction.
            let rendered = req.to_string();
            if !rendered.starts_with(RANGE_COMPARATORS)
                || semver::VersionReq::parse(&rendered).ok().as_ref() != Some(&req)
            {
                return refuse(format!(
                    "range has no stable text form (normalizes to '{}')",
                    clip(&rendered)
                ));
            }
            return Ok(VersionSelector::Range(req));
        }
        // 5. The explicit latest.
        if s == "latest" {
            return Ok(VersionSelector::Latest);
        }
        // 6. A tag, unless it reads as something else.
        match tag_shape_problem(s) {
            None => Ok(VersionSelector::Tag(s.to_string())),
            Some(reason) => refuse(reason),
        }
    }

    /// The text after `@`. For [`VersionSelector::Latest`] that is `latest`, though
    /// a [`CatalogRef`] renders it as the bare path.
    pub fn as_text(&self) -> String {
        self.to_string()
    }

    /// The name of this selector's class, for messages.
    pub fn kind(&self) -> &'static str {
        match self {
            VersionSelector::Latest => "latest",
            VersionSelector::Revision(_) => "revision",
            VersionSelector::Semver(_) => "semver",
            VersionSelector::Range(_) => "range",
            VersionSelector::Tag(_) => "tag",
            VersionSelector::Digest(_) => "digest",
        }
    }
}

/// Why `s` (already known not to be any earlier selector class) is not a tag, or
/// `None` if it is one.
fn tag_shape_problem(s: &str) -> Option<String> {
    let mut bytes = s.bytes();
    let first = bytes.next()?;
    let shown = clip(s);
    if first.is_ascii_digit() {
        return Some(format!(
            "'{shown}' is not a revision, a full MAJOR.MINOR.PATCH semver, or a range"
        ));
    }
    if first == b'+' || first == b'-' {
        return Some("a revision is unsigned decimal digits".into());
    }
    // `v1`, `v1.2.3`, `V2.0`: people mean a version, and it would silently be a tag.
    if matches!(first, b'v' | b'V') && s.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
        return Some(format!("'{shown}' reads as a 'v'-prefixed version"));
    }
    let is_tag = first.is_ascii_lowercase()
        && bytes.all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    if !is_tag {
        return Some(format!("'{shown}' is not a tag name ([a-z][a-z0-9._-]*)"));
    }
    // Checked last so a long string that is not tag-shaped gets the shape reason.
    if s.len() > MAX_TAG_BYTES {
        return Some(format!(
            "a tag name is at most {MAX_TAG_BYTES} bytes, not {}",
            s.len()
        ));
    }
    None
}

/// Check that `name` can be created as a tag: it is well-formed **and** classifies
/// as [`VersionSelector::Tag`], so `@name` can only ever mean this tag (§2.2).
/// `latest`, `3`, `1.2.3`, `sha256:…`, `^1` and `v1` are therefore refused, and so
/// is anything longer than [`MAX_TAG_BYTES`].
pub fn validate_tag_name(name: &str) -> Result<(), IdError> {
    if name.len() > MAX_TAG_BYTES {
        return Err(IdError::InvalidTag {
            name: clip(name),
            reason: format!(
                "{} bytes, longer than the {MAX_TAG_BYTES}-byte limit",
                name.len()
            ),
        });
    }
    match VersionSelector::parse(name) {
        Ok(VersionSelector::Tag(_)) => Ok(()),
        Ok(other) => Err(IdError::InvalidTag {
            name: clip(name),
            reason: format!(
                "'@{}' already means a {} selector",
                clip(name),
                other.kind()
            ),
        }),
        Err(e) => Err(IdError::InvalidTag {
            name: clip(name),
            reason: e.to_string(),
        }),
    }
}

/// `validate_tag_name(name).is_ok()`.
pub fn is_valid_tag_name(name: &str) -> bool {
    validate_tag_name(name).is_ok()
}

impl fmt::Display for VersionSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VersionSelector::Latest => f.write_str("latest"),
            VersionSelector::Revision(r) => write!(f, "{r}"),
            VersionSelector::Semver(v) => write!(f, "{v}"),
            VersionSelector::Range(r) => write!(f, "{r}"),
            VersionSelector::Tag(t) => f.write_str(t),
            VersionSelector::Digest(d) => write!(f, "{d}"),
        }
    }
}

impl FromStr for VersionSelector {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for VersionSelector {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<VersionSelector> for String {
    fn from(v: VersionSelector) -> Self {
        v.to_string()
    }
}

/// The text form, but only when it parses back to this same selector. An
/// unchecked variant (`Tag("3")`, `Tag("latest")`, `Revision(Revision(0))`, …)
/// is a serialization error instead of a value that reads back as another class.
impl Serialize for VersionSelector {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = self.to_string();
        match VersionSelector::parse(&text) {
            Ok(back) if back == *self => serializer.serialize_str(&text),
            Ok(back) => Err(serde::ser::Error::custom(format!(
                "{} selector '{}' would deserialize as a {} selector",
                self.kind(),
                clip(&text),
                back.kind()
            ))),
            Err(e) => Err(serde::ser::Error::custom(format!(
                "{} selector does not serialize to a valid selector: {e}",
                self.kind()
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// CatalogRef
// ---------------------------------------------------------------------------

/// A reference to something in the catalog (§2.2).
///
/// Well-formed when `path` is `Some`, or `path` is `None` and `selector` is a
/// [`VersionSelector::Digest`] (a bare digest reference); and when a `Digest`
/// selector and `expect` do not name two different digests (such a reference
/// could never resolve). [`CatalogRef::parse`] and deserialization only produce
/// well-formed refs, and for those `parse(&r.to_string()) == r` when
/// `resource_type` is `None`.
///
/// `resource_type` has **no textual syntax**: the design infers it from the path
/// when absent and defines no spelling for it, so `parse` always leaves it `None`
/// and `Display` omits it. Callers that know the type set it. Serde uses the
/// struct form, so it survives a JSON round trip.
///
/// `Display` is the catalog's canonical text, **not** a server reference: a bare
/// path and `@latest` both parse to [`VersionSelector::Latest`] and render as the
/// bare path, which the server reads as "pinned" rather than "hot-reload". Never
/// rebuild a server `PlaybookRef` from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "CatalogRefWire", into = "CatalogRefWire")]
pub struct CatalogRef {
    pub resource_type: Option<String>,
    pub path: Option<CatalogPath>,
    pub selector: VersionSelector,
    /// The trailing `#sha256:…` integrity assertion.
    pub expect: Option<Digest>,
}

impl CatalogRef {
    /// `path` at `selector`, no expectation.
    pub fn new(path: CatalogPath, selector: VersionSelector) -> Self {
        CatalogRef {
            resource_type: None,
            path: Some(path),
            selector,
            expect: None,
        }
    }

    /// A bare `sha256:…` reference.
    pub fn bare_digest(digest: Digest) -> Self {
        CatalogRef {
            resource_type: None,
            path: None,
            selector: VersionSelector::Digest(digest),
            expect: None,
        }
    }

    /// Parse a catalog reference. Source URIs are refused with
    /// [`IdError::SourceUri`]; use [`parse_ref`] to accept both.
    pub fn parse(input: &str) -> Result<Self, IdError> {
        let refuse = |reason: &str| {
            Err(IdError::InvalidRef {
                input: clip(input),
                reason: reason.to_string(),
            })
        };
        let s = input.trim();
        if s.len() > MAX_REF_BYTES {
            return refuse(&too_long(s));
        }
        if s.is_empty() {
            return refuse("empty");
        }
        let s = match s.strip_prefix(CATALOG_SCHEME_PREFIX) {
            Some(rest) => {
                if rest.contains("://") {
                    return refuse("a catalog:// reference cannot wrap another URI");
                }
                rest
            }
            None => {
                if let Some((scheme, _)) = s.split_once("://") {
                    if SOURCE_SCHEMES.contains(&scheme) {
                        return Err(IdError::SourceUri {
                            input: clip(input),
                            scheme: scheme.to_string(),
                        });
                    }
                    return refuse(&format!("unknown scheme '{}://'", clip(scheme)));
                }
                s
            }
        };

        let (body, expect) = match s.split_once('#') {
            None => (s, None),
            Some((body, frag)) => match Digest::parse(frag) {
                Ok(d) => (body, Some(d)),
                Err(_) => {
                    return refuse(&format!(
                        "fragment '#{}' is not a sha256 digest",
                        clip(frag)
                    ));
                }
            },
        };
        if body.is_empty() {
            return refuse("nothing before the '#' fragment");
        }

        let (path, selector) = if body.starts_with(DIGEST_PREFIX) {
            // A namespace cannot contain ':', so this is a digest, never a path.
            if let Some((digest, _)) = body.split_once('@') {
                return refuse(&format!(
                    "a bare digest reference takes no selector; qualify it as path@{}",
                    clip(digest)
                ));
            }
            (None, VersionSelector::Digest(Digest::parse(body)?))
        } else {
            match body.split_once('@') {
                None => (Some(CatalogPath::parse(body)?), VersionSelector::Latest),
                Some((p, sel)) => (Some(CatalogPath::parse(p)?), VersionSelector::parse(sel)?),
            }
        };

        let r = CatalogRef {
            resource_type: None,
            path,
            selector,
            expect,
        };
        r.check().map_err(|reason| IdError::InvalidRef {
            input: clip(input),
            reason,
        })?;
        Ok(r)
    }

    /// The well-formedness rules in the type docs.
    fn check(&self) -> Result<(), String> {
        if self.path.is_none() && !matches!(self.selector, VersionSelector::Digest(_)) {
            return Err(format!(
                "a reference without a path must be a digest, not a {} selector",
                self.selector.kind()
            ));
        }
        if let (VersionSelector::Digest(d), Some(e)) = (&self.selector, &self.expect) {
            if d != e {
                return Err(format!(
                    "selects {d} but expects {e}; the reference can never resolve"
                ));
            }
        }
        Ok(())
    }
}

impl fmt::Display for CatalogRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (&self.path, &self.selector) {
            (Some(p), VersionSelector::Latest) => write!(f, "{p}")?,
            (Some(p), sel) => write!(f, "{p}@{sel}")?,
            (None, VersionSelector::Digest(d)) => write!(f, "{d}")?,
            // Not well-formed; rendered visibly rather than silently dropped.
            (None, sel) => write!(f, "@{sel}")?,
        }
        if let Some(e) = &self.expect {
            write!(f, "#{e}")?;
        }
        Ok(())
    }
}

impl FromStr for CatalogRef {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Serde shape of [`CatalogRef`]: the same fields, validated on the way in.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogRefWire {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resource_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<CatalogPath>,
    selector: VersionSelector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expect: Option<Digest>,
}

impl TryFrom<CatalogRefWire> for CatalogRef {
    type Error = IdError;
    fn try_from(w: CatalogRefWire) -> Result<Self, Self::Error> {
        let r = CatalogRef {
            resource_type: w.resource_type,
            path: w.path,
            selector: w.selector,
            expect: w.expect,
        };
        r.check().map_err(|reason| IdError::InvalidRef {
            input: clip(&r.to_string()),
            reason,
        })?;
        Ok(r)
    }
}

impl From<CatalogRef> for CatalogRefWire {
    fn from(r: CatalogRef) -> Self {
        CatalogRefWire {
            resource_type: r.resource_type,
            path: r.path,
            selector: r.selector,
            expect: r.expect,
        }
    }
}

// ---------------------------------------------------------------------------
// SourceRef and the top-level parse
// ---------------------------------------------------------------------------

/// A source URI (`noetl://<instance>/…`, `gs://…`, `db://…`, …), parsed but never
/// resolved: peer import and source fetches belong to the server (§2.2).
///
/// The rules are the server's `PlaybookRef::parse` `Source` arm, so anything the
/// catalog hands back the server accepts: the scheme is in [`SOURCE_SCHEMES`], an
/// optional trailing `#sha256:…` is the expected digest, credentials in the
/// authority are refused (except for `noetl://`, whose authority is an instance
/// name), and a location is required (`file://` may have an empty authority).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct SourceRef {
    scheme: String,
    location: String,
    expect: Option<Digest>,
}

impl SourceRef {
    pub fn parse(input: &str) -> Result<Self, IdError> {
        let refuse = |reason: String| {
            Err(IdError::InvalidSource {
                input: clip(input),
                reason,
            })
        };
        let s = input.trim();
        if s.len() > MAX_REF_BYTES {
            return refuse(too_long(s));
        }
        let Some((scheme, rest)) = s.split_once("://") else {
            return refuse("no '<scheme>://'".into());
        };
        if !SOURCE_SCHEMES.contains(&scheme) {
            return refuse(format!("unknown scheme '{}://'", clip(scheme)));
        }
        let (location, expect) = match rest.rsplit_once('#') {
            Some((b, frag)) => match Digest::parse(frag) {
                Ok(d) => (b, Some(d)),
                Err(_) => {
                    return refuse(format!("fragment '#{}' is not a sha256 digest", clip(frag)))
                }
            },
            None => (rest, None),
        };
        let authority = location.split('/').next().unwrap_or("");
        if authority.contains('@') && scheme != "noetl" {
            return refuse("credentials in a source URI are refused; use a keychain alias".into());
        }
        if location.is_empty() || (scheme != "file" && authority.is_empty()) {
            return refuse("no location".into());
        }
        Ok(SourceRef {
            scheme: scheme.to_string(),
            location: location.to_string(),
            expect,
        })
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    /// Everything after `<scheme>://`, without the fragment.
    pub fn location(&self) -> &str {
        &self.location
    }

    /// The URI without the fragment, as the server's `PlaybookRef::Source.uri`.
    pub fn uri(&self) -> String {
        format!("{}://{}", self.scheme, self.location)
    }

    pub fn expect(&self) -> Option<&Digest> {
        self.expect.as_ref()
    }
}

impl fmt::Display for SourceRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}://{}", self.scheme, self.location)?;
        if let Some(e) = &self.expect {
            write!(f, "#{e}")?;
        }
        Ok(())
    }
}

impl FromStr for SourceRef {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for SourceRef {
    type Error = IdError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<SourceRef> for String {
    fn from(s: SourceRef) -> Self {
        s.to_string()
    }
}

/// Any reference a user may write: a catalog reference, or a source URI to hand to
/// the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedRef {
    Catalog(CatalogRef),
    Source(SourceRef),
}

impl fmt::Display for ParsedRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParsedRef::Catalog(r) => write!(f, "{r}"),
            ParsedRef::Source(s) => write!(f, "{s}"),
        }
    }
}

impl FromStr for ParsedRef {
    type Err = IdError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_ref(s)
    }
}

/// Parse any reference. A `<scheme>://` in [`SOURCE_SCHEMES`] yields
/// [`ParsedRef::Source`]; everything else (including `catalog://…`) is parsed as a
/// [`CatalogRef`].
pub fn parse_ref(input: &str) -> Result<ParsedRef, IdError> {
    let s = input.trim();
    if s.len() > MAX_REF_BYTES {
        return Err(IdError::InvalidRef {
            input: clip(input),
            reason: too_long(s),
        });
    }
    match CatalogRef::parse(input) {
        Ok(r) => Ok(ParsedRef::Catalog(r)),
        Err(IdError::SourceUri { .. }) => SourceRef::parse(input).map(ParsedRef::Source),
        Err(e) => Err(e),
    }
}

/// The reason given for a reference over [`MAX_REF_BYTES`].
fn too_long(trimmed: &str) -> String {
    format!(
        "{} bytes, longer than the {MAX_REF_BYTES}-byte limit",
        trimmed.len()
    )
}

// ---------------------------------------------------------------------------
// canonical_digest
// ---------------------------------------------------------------------------

/// The canonical digest of a YAML document: `sha256` of [`canonical_json`] of its
/// JSON value.
///
/// **Byte-identical to noetl/server `orchestrate-core` `catalog::playbook_digest`**
/// (`playbook_value` + `yaml_to_json` + `dsl::digest`); the fixture parity test
/// (`tests/canonical_digest_parity.rs`, vectors produced by the real server) is
/// the contract. Formatting and comments never change it; any value change does.
pub fn canonical_digest(yaml: &str) -> Result<Digest, IdError> {
    Ok(digest_of_value(&canonical_value(yaml)?))
}

/// The JSON value a digest is computed over. A port of the server's
/// `playbook_value`: serde_yaml 0.9 parse (one document, duplicate keys refused),
/// then non-string mapping keys and YAML tags refused, and numbers converted with
/// `serde_json::to_value` (so a NaN or infinity becomes `null`, exactly as there).
pub fn canonical_value(yaml: &str) -> Result<Value, IdError> {
    let y: serde_yaml::Value =
        serde_yaml::from_str(yaml).map_err(|e| IdError::BadContent(e.to_string()))?;
    yaml_to_json(&y)
}

fn yaml_to_json(y: &serde_yaml::Value) -> Result<Value, IdError> {
    use serde_yaml::Value as Y;
    Ok(match y {
        Y::Null => Value::Null,
        Y::Bool(b) => Value::Bool(*b),
        Y::Number(n) => serde_json::to_value(n).map_err(|e| IdError::BadContent(e.to_string()))?,
        Y::String(s) => Value::String(s.clone()),
        Y::Sequence(items) => {
            Value::Array(items.iter().map(yaml_to_json).collect::<Result<_, _>>()?)
        }
        Y::Mapping(m) => {
            let mut out = serde_json::Map::new();
            for (k, v) in m {
                let key = match k {
                    Y::String(s) => s.clone(),
                    other => {
                        return Err(IdError::BadContent(format!(
                            "mapping key {other:?} is not a string"
                        )))
                    }
                };
                out.insert(key, yaml_to_json(v)?);
            }
            Value::Object(out)
        }
        Y::Tagged(t) => {
            return Err(IdError::BadContent(format!(
                "YAML tag {} has no JSON form",
                t.tag
            )))
        }
    })
}

/// Serialize `v` with object keys sorted by byte order at every level and no
/// whitespace. A port of the server's `dsl::canonical_json`.
///
/// Key order is fixed here rather than inherited from `serde_json::Map`, because
/// Cargo feature unification can turn on `preserve_order` from any crate in the
/// build, and the digest must not depend on that.
pub fn canonical_json(v: &Value) -> String {
    let mut out = String::new();
    write_canonical(v, &mut out);
    out
}

fn write_canonical(v: &Value, out: &mut String) {
    match v {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, k) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).expect("a string serializes"));
                out.push(':');
                write_canonical(&map[*k], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        scalar => out.push_str(&serde_json::to_string(scalar).expect("a scalar serializes")),
    }
}

/// `sha256` of [`canonical_json`]: the server's `dsl::digest`.
pub fn digest_of_value(v: &Value) -> Digest {
    Digest::sha256(canonical_json(v).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const H2: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn d(h: &str) -> Digest {
        Digest::parse(&format!("sha256:{h}")).unwrap()
    }

    fn path(s: &str) -> CatalogPath {
        CatalogPath::parse(s).unwrap()
    }

    fn cref(s: &str) -> CatalogRef {
        CatalogRef::parse(s).unwrap_or_else(|e| panic!("{s:?} should parse: {e}"))
    }

    fn roundtrip(s: &str) -> CatalogRef {
        let r = cref(s);
        assert_eq!(
            CatalogRef::parse(&r.to_string()).unwrap(),
            r,
            "round trip of {s:?}"
        );
        r
    }

    // ---- CatalogPath ----

    #[test]
    fn path_accepts_canonical_forms_and_splits_namespace() {
        let p = path("muno/flights/search");
        assert_eq!(p.namespace(), "muno");
        assert_eq!(p.rest(), "flights/search");
        assert_eq!(p.as_str(), "muno/flights/search");
        assert!(!p.is_system());
        assert!(path("system/orchestrate").is_system());
        // Case is preserved, not folded: `System` is not the reserved namespace.
        let upper = path("System/Orchestrate");
        assert_eq!(upper.as_str(), "System/Orchestrate");
        assert!(!upper.is_system());
        // `rest` may contain ':' and dots that are not whole segments.
        assert_eq!(path("a/b:c/.hidden/x..y").rest(), "b:c/.hidden/x..y");
        // Internal spaces are kept.
        assert_eq!(path("a/my playbook").rest(), "my playbook");
    }

    #[test]
    fn path_preserves_unicode_after_the_namespace() {
        let p = path("muno/naïve/日本語");
        assert_eq!(p.namespace(), "muno");
        assert_eq!(p.rest(), "naïve/日本語");
        // The namespace is ASCII [A-Za-z0-9_.-]+.
        assert_eq!(path("My_ns-2.x/a").namespace(), "My_ns-2.x");
        assert!(CatalogPath::parse("café/x").is_err());
        // Known limitation (module docs): NFC and NFD stay two distinct paths.
        let nfc = path("muno/caf\u{e9}");
        let nfd = path("muno/cafe\u{301}");
        assert_ne!(nfc, nfd);
    }

    #[test]
    fn format_char_table_covers_the_known_invisibles() {
        for c in [
            '\u{00AD}',
            '\u{0600}',
            '\u{0605}',
            '\u{061C}',
            '\u{06DD}',
            '\u{070F}',
            '\u{180E}',
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{200E}',
            '\u{200F}',
            '\u{202A}',
            '\u{202E}',
            '\u{2060}',
            '\u{2064}',
            '\u{2066}',
            '\u{206F}',
            '\u{FEFF}',
            '\u{FFF9}',
            '\u{FFFB}',
            '\u{E0001}',
            '\u{E0020}',
            '\u{E007F}',
        ] {
            assert!(is_format_char(c), "U+{:04X}", c as u32);
            let p = format!("muno/a{c}b");
            assert!(CatalogPath::parse(&p).is_err(), "U+{:04X}", c as u32);
        }
        for c in [
            'a',
            ' ',
            'é',
            '日',
            '\u{2065}',
            '\u{FFFC}',
            '\u{E0002}',
            '\u{E0080}',
        ] {
            assert!(!is_format_char(c), "U+{:04X}", c as u32);
        }
        // Ranges are well-formed and sorted, so the table reads as a list.
        for w in FORMAT_CHARS.windows(2) {
            assert!(w[0].0 <= w[0].1 && w[0].1 < w[1].0, "{w:?}");
        }
    }

    #[test]
    fn path_length_boundary_is_exactly_512_bytes() {
        let ok = format!("a/{}", "b".repeat(MAX_PATH_BYTES - 2));
        assert_eq!(ok.len(), 512);
        assert!(CatalogPath::parse(&ok).is_ok());
        let long = format!("a/{}", "b".repeat(MAX_PATH_BYTES - 1));
        assert_eq!(long.len(), 513);
        assert!(CatalogPath::parse(&long).is_err());
        // Bytes, not chars: 'é' is two bytes.
        let multibyte = format!("a/{}", "é".repeat(255)); // 2 + 510 = 512
        assert_eq!(multibyte.len(), 512);
        assert!(CatalogPath::parse(&multibyte).is_ok());
        let multibyte = format!("a/b{}", "é".repeat(255)); // 513
        assert!(CatalogPath::parse(&multibyte).is_err());
    }

    #[test]
    fn path_refuses_every_aliasing_shape() {
        for bad in [
            "",
            "single",
            "/a/b",
            "a/b/",
            "a//b",
            "a/./b",
            "a/../b",
            "../a",
            "./a",
            "a/..",
            "\u{1}a/b",
            "\u{1}digest/abc",
            "a/b\nc",
            "a/b\tc",
            "a/\u{7f}",
            "a/b@3",
            "a/b#x",
            "a/b%2Fc",
            "a\\b/c",
            " a/b",
            "a /b",
            "a/ b",
            "a/b ",
            "a/\u{a0}b",
            "ns:x/b",
            "sha256:abc/b",
            "gs:/b",
            // Invisible and direction-changing characters: visual aliases.
            "system\u{200b}/orchestrate",
            "system/orch\u{200b}estrate",
            "sys\u{200d}tem/orchestrate",
            "\u{202e}metsys/orchestrate",
            "system/\u{202e}etartsehcro",
            "\u{feff}system/orchestrate",
            "system/orchestrate\u{feff}",
            "a/b\u{00ad}c",
            // Non-ASCII and non-word namespaces.
            "café/x",
            "ѕystem/orchestrate", // Cyrillic 'ѕ'
            "日本/x",
            "a+b/c",
            "a~b/c",
            "a b/c",
            "./b",
            "../b",
        ] {
            assert!(
                matches!(CatalogPath::parse(bad), Err(IdError::InvalidPath { .. })),
                "{bad:?} must be refused"
            );
        }
    }

    #[test]
    fn path_serde_validates_on_deserialize() {
        let p = path("a/b");
        assert_eq!(serde_json::to_string(&p).unwrap(), "\"a/b\"");
        assert_eq!(serde_json::from_str::<CatalogPath>("\"a/b\"").unwrap(), p);
        assert!(serde_json::from_str::<CatalogPath>("\"a/../b\"").is_err());
        assert!(serde_json::from_str::<CatalogPath>("\"a\"").is_err());
        assert_eq!("a/b".parse::<CatalogPath>().unwrap(), p);
    }

    // ---- Revision ----

    #[test]
    fn revision_bounds() {
        assert_eq!(Revision::parse("1").unwrap(), Revision(1));
        assert_eq!(Revision::parse("4294967295").unwrap(), Revision(u32::MAX));
        assert!(matches!(
            Revision::parse("4294967296"),
            Err(IdError::RevisionOverflow(_))
        ));
        assert!(matches!(
            Revision::parse("99999999999999999999999"),
            Err(IdError::RevisionOverflow(_))
        ));
        // Zero is refused with the server's message.
        let e = Revision::parse("0").unwrap_err();
        assert_eq!(e.to_string(), "version '0' is not a positive number");
        assert!(Revision::parse("000").is_err());
        assert!(Revision::new(0).is_err());
        for bad in ["", "+3", "-3", " 3", "3 ", "3a", "٣"] {
            assert!(Revision::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn revision_leading_zeros_are_accepted_and_dropped() {
        // Server-compatible (`str::parse` accepts them); canonical form drops them.
        assert_eq!(Revision::parse("007").unwrap(), Revision(7));
        let r = cref("a/b@007");
        assert_eq!(r.selector, VersionSelector::Revision(Revision(7)));
        assert_eq!(r.to_string(), "a/b@7");
    }

    #[test]
    fn revision_serde_is_a_positive_number() {
        assert_eq!(serde_json::to_string(&Revision(3)).unwrap(), "3");
        assert_eq!(serde_json::from_str::<Revision>("3").unwrap(), Revision(3));
        assert!(serde_json::from_str::<Revision>("0").is_err());
        assert!(serde_json::from_str::<Revision>("-1").is_err());
        assert!(serde_json::from_str::<Revision>("4294967296").is_err());
    }

    // ---- Digest ----

    #[test]
    fn digest_text_form_matches_server_is_digest() {
        let dg = d(H);
        assert_eq!(dg.alg(), DigestAlg::Sha256);
        assert_eq!(dg.hex(), H);
        assert_eq!(dg.to_string(), format!("sha256:{H}"));
        assert!(Digest::is_digest(&format!("sha256:{H}")));
        for bad in [
            format!("sha256:{}", H.to_uppercase()),
            format!("SHA256:{H}"),
            format!("sha256:{}", &H[..63]),
            format!("sha256:{H}0"),
            format!("sha256:{}g", &H[..63]),
            format!("sha512:{H}"),
            H.to_string(),
            "sha256:".to_string(),
            format!(" sha256:{H}"),
        ] {
            assert!(Digest::parse(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn digest_of_bytes_is_lowercase_sha256() {
        // sha256("") is a well-known constant.
        assert_eq!(
            Digest::sha256(b"").to_string(),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn digest_serde_is_the_text_form() {
        let dg = d(H);
        let j = serde_json::to_string(&dg).unwrap();
        assert_eq!(j, format!("\"sha256:{H}\""));
        assert_eq!(serde_json::from_str::<Digest>(&j).unwrap(), dg);
        assert!(serde_json::from_str::<Digest>("\"sha256:abc\"").is_err());
        assert!(serde_json::from_str::<Digest>(&j.to_uppercase()).is_err());
    }

    // ---- VersionSelector ----

    #[test]
    fn selector_classification_covers_every_class() {
        use VersionSelector as S;
        assert_eq!(S::parse("3").unwrap(), S::Revision(Revision(3)));
        assert_eq!(S::parse(&format!("sha256:{H}")).unwrap(), S::Digest(d(H)));
        assert_eq!(
            S::parse("1.4.2").unwrap(),
            S::Semver(semver::Version::new(1, 4, 2))
        );
        assert!(matches!(
            S::parse("1.4.2-rc.1+build.5").unwrap(),
            S::Semver(_)
        ));
        assert!(matches!(S::parse("0.0.0").unwrap(), S::Semver(_)));
        for range in [
            "^1.4", "~1.4.2", "=1.2.3", ">=1, <2", "<2", ">1.0.0", "*", "^0",
        ] {
            assert!(
                matches!(S::parse(range), Ok(S::Range(_))),
                "{range:?} should be a range"
            );
        }
        assert_eq!(S::parse("latest").unwrap(), S::Latest);
        for tag in [
            "prod",
            "a",
            "rc-1",
            "stable_2",
            "release.candidate",
            "sha256",
            "x9",
        ] {
            assert_eq!(S::parse(tag).unwrap(), S::Tag(tag.to_string()), "{tag:?}");
        }
    }

    #[test]
    fn digits_are_always_a_revision_never_semver() {
        // `@3` is revision 3, not semver 3.0.0 (ADR-2).
        assert_eq!(
            VersionSelector::parse("3").unwrap(),
            VersionSelector::Revision(Revision(3))
        );
    }

    #[test]
    fn selector_rejections_carry_the_hint() {
        for bad in [
            "",
            "2.0",
            "1.4",
            "1.",
            "1.2.3.4",
            "01.2.3",
            "v1.2.3",
            "v1",
            "V2.0",
            "Prod",
            "LATEST",
            "+3",
            "-3",
            "sha256:abc",
            "^not-a-req",
            "<",
            ">=x",
            "1.2.3 ",
            "prod tag",
            "prod!",
            "_x",
            ".x",
            "-x",
            "é",
        ] {
            let e = VersionSelector::parse(bad).expect_err(bad);
            assert!(
                matches!(e, IdError::InvalidSelector { .. }),
                "{bad:?} gave {e:?}"
            );
            let msg = e.to_string();
            for spelling in ["@2 ", "@2.0.0", "@^2.0"] {
                assert!(msg.contains(spelling), "{bad:?}: {msg}");
            }
        }
    }

    #[test]
    fn revision_errors_from_a_selector_keep_the_server_message() {
        assert_eq!(
            VersionSelector::parse("0").unwrap_err().to_string(),
            "version '0' is not a positive number"
        );
        assert!(matches!(
            VersionSelector::parse("4294967296"),
            Err(IdError::RevisionOverflow(_))
        ));
    }

    #[test]
    fn selector_display_round_trips() {
        for s in [
            "3",
            "latest",
            "1.4.2",
            "1.0.0-alpha+001",
            "^1.4",
            "~1",
            "prod",
            "*",
        ] {
            let sel = VersionSelector::parse(s).unwrap();
            assert_eq!(
                VersionSelector::parse(&sel.to_string()).unwrap(),
                sel,
                "{s}"
            );
        }
    }

    #[test]
    fn selector_serde_is_the_text_form() {
        let sel = VersionSelector::parse("^1.4").unwrap();
        let j = serde_json::to_string(&sel).unwrap();
        assert_eq!(j, "\"^1.4\"");
        assert_eq!(serde_json::from_str::<VersionSelector>(&j).unwrap(), sel);
        assert!(serde_json::from_str::<VersionSelector>("\"2.0\"").is_err());
    }

    #[test]
    fn tag_names_that_mean_something_else_are_refused() {
        for ok in ["prod", "staging", "rc-1", "canary.2", "sha256", "version"] {
            assert!(is_valid_tag_name(ok), "{ok:?}");
        }
        for bad in [
            "latest",
            "3",
            "007",
            "1.2.3",
            "1.2.3-rc.1",
            "^1",
            "*",
            "=1.0.0",
            &format!("sha256:{H}"),
            "2.0",
            "v1",
            "v1.2.3",
            "Prod",
            "",
            "a b",
        ] {
            let e = validate_tag_name(bad).expect_err(bad);
            assert!(matches!(e, IdError::InvalidTag { .. }), "{bad:?}: {e:?}");
        }
        assert!(validate_tag_name("latest")
            .unwrap_err()
            .to_string()
            .contains("latest selector"));
    }

    #[test]
    fn tag_length_is_capped() {
        let ok = format!("t{}", "a".repeat(MAX_TAG_BYTES - 1));
        assert!(is_valid_tag_name(&ok));
        assert_eq!(
            cref(&format!("a/b@{ok}")).selector,
            VersionSelector::Tag(ok)
        );
        let long = format!("t{}", "a".repeat(MAX_TAG_BYTES));
        let e = validate_tag_name(&long).unwrap_err();
        assert!(e.to_string().contains("128-byte limit"), "{e}");
        assert!(e.to_string().len() < 400, "echo is bounded: {e}");
        // A tag that can never be created is not a selector either.
        assert!(matches!(
            CatalogRef::parse(&format!("a/b@{long}")),
            Err(IdError::InvalidSelector { .. })
        ));
    }

    #[test]
    fn checked_tag_constructor() {
        assert_eq!(
            VersionSelector::tag("prod").unwrap(),
            VersionSelector::Tag("prod".into())
        );
        for bad in ["3", "latest", "1.2.3", "^1", "v1", "Prod", ""] {
            assert!(
                matches!(VersionSelector::tag(bad), Err(IdError::InvalidTag { .. })),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn unchecked_values_refuse_to_serialize_rather_than_change_class() {
        use VersionSelector as S;
        assert!(serde_json::to_string(&Revision(0)).is_err());
        for bad in [
            S::Revision(Revision(0)),
            S::Tag("3".into()),
            S::Tag("latest".into()),
            S::Tag("1.2.3".into()),
            S::Tag("Prod".into()),
            S::Tag(String::new()),
            S::Tag("a".repeat(MAX_TAG_BYTES + 1)),
        ] {
            assert!(serde_json::to_string(&bad).is_err(), "{bad:?}");
        }
        // Inside a ref, too.
        let r = CatalogRef::new(path("a/b"), S::Tag("3".into()));
        assert!(serde_json::to_string(&r).is_err());
        // Checked values still serialize.
        assert_eq!(
            serde_json::to_string(&S::tag("prod").unwrap()).unwrap(),
            "\"prod\""
        );
        assert_eq!(serde_json::to_string(&S::Latest).unwrap(), "\"latest\"");
    }

    #[test]
    fn long_inputs_are_refused_first_and_never_echoed_whole() {
        let body = format!("a/{}", "b".repeat(500));
        let at_limit = format!(
            "{body}@{}",
            "0".repeat(MAX_REF_BYTES - body.len() - 2) + "3"
        );
        assert_eq!(at_limit.len(), MAX_REF_BYTES);
        assert_eq!(
            cref(&at_limit).selector,
            VersionSelector::Revision(Revision(3))
        );
        // Surrounding whitespace is trimmed before the bound applies.
        assert!(CatalogRef::parse(&format!("  {at_limit}  ")).is_ok());

        // One more leading zero: the same reference, one byte over.
        let over = at_limit.replacen('@', "@0", 1);
        assert_eq!(over.len(), MAX_REF_BYTES + 1);
        for e in [
            CatalogRef::parse(&over).unwrap_err(),
            parse_ref(&over).unwrap_err(),
        ] {
            assert!(matches!(e, IdError::InvalidRef { .. }), "{e:?}");
            assert!(e.to_string().contains("2048-byte limit"), "{e}");
            assert!(e.to_string().len() < 400, "{}", e.to_string().len());
        }
        let src = format!("gs://bucket/{}", "x".repeat(MAX_REF_BYTES));
        let e = SourceRef::parse(&src).unwrap_err();
        assert!(matches!(e, IdError::InvalidSource { .. }), "{e:?}");
        assert!(e.to_string().len() < 400);
        assert!(matches!(parse_ref(&src), Err(IdError::InvalidRef { .. })));

        // A 10 MB selector is refused without being echoed.
        let huge = format!("a/b@{}", "x".repeat(10 * 1024 * 1024));
        let e = CatalogRef::parse(&huge).unwrap_err();
        assert!(e.to_string().len() < 400);
        let e = VersionSelector::parse(&huge[4..]).unwrap_err();
        assert!(e.to_string().len() < 600, "{}", e.to_string().len());

        // Every echo-carrying error stays bounded, multibyte input included.
        let wide = "é".repeat(300);
        for e in [
            CatalogPath::parse(&format!("a/{wide}")).unwrap_err(),
            Digest::parse(&wide).unwrap_err(),
            Revision::parse(&"9".repeat(300)).unwrap_err(),
            VersionSelector::parse(&wide).unwrap_err(),
            CatalogRef::parse(&format!("a/b#{wide}")).unwrap_err(),
            CatalogRef::parse(&format!("{wide}://x")).unwrap_err(),
            SourceRef::parse(&format!("gs://b/x#{wide}")).unwrap_err(),
        ] {
            assert!(e.to_string().len() < 600, "{e}");
        }
        assert_eq!(clip("short"), "short");
        let c = clip(&wide);
        assert!(c.len() <= MAX_ECHO_BYTES + '…'.len_utf8() && c.ends_with('…'));
    }

    #[test]
    fn bare_digest_with_a_selector_gets_a_clear_error() {
        for s in [
            format!("sha256:{H}@3"),
            format!("sha256:{H}@latest"),
            format!("catalog://sha256:{H}@prod"),
        ] {
            let e = CatalogRef::parse(&s).unwrap_err();
            assert!(matches!(e, IdError::InvalidRef { .. }), "{s}: {e:?}");
            let msg = e.to_string();
            assert!(
                msg.contains("a bare digest reference takes no selector")
                    && msg.contains(&format!("path@sha256:{H}")),
                "{msg}"
            );
        }
    }

    // ---- CatalogRef ----

    #[test]
    fn ref_server_forms() {
        let r = roundtrip("a/b");
        assert_eq!(r.path, Some(path("a/b")));
        assert_eq!(r.selector, VersionSelector::Latest);
        assert_eq!(r.expect, None);
        assert_eq!(r.resource_type, None);

        assert_eq!(
            roundtrip("a/b@3").selector,
            VersionSelector::Revision(Revision(3))
        );
        let latest = roundtrip("a/b@latest");
        assert_eq!(latest.selector, VersionSelector::Latest);
        assert_eq!(latest, cref("a/b"));
        assert_eq!(latest.to_string(), "a/b");

        let r = roundtrip(&format!("a/b@sha256:{H}"));
        assert_eq!(r.selector, VersionSelector::Digest(d(H)));

        let r = roundtrip(&format!("sha256:{H}"));
        assert_eq!(r.path, None);
        assert_eq!(r, CatalogRef::bare_digest(d(H)));

        // The server trims surrounding whitespace; so does the catalog.
        assert_eq!(cref("  a/b@3\n"), cref("a/b@3"));
    }

    #[test]
    fn ref_catalog_extensions() {
        assert!(matches!(
            roundtrip("a/b@1.4.2").selector,
            VersionSelector::Semver(_)
        ));
        assert!(matches!(
            roundtrip("a/b@^1.4").selector,
            VersionSelector::Range(_)
        ));
        assert!(matches!(
            roundtrip("a/b@>=1, <2").selector,
            VersionSelector::Range(_)
        ));
        assert_eq!(
            roundtrip("a/b/c@prod").selector,
            VersionSelector::Tag("prod".into())
        );
    }

    #[test]
    fn ref_catalog_scheme_prefix_is_accepted_and_dropped() {
        let r = cref("catalog://a/b@3");
        assert_eq!(r, cref("a/b@3"));
        assert_eq!(r.to_string(), "a/b@3");
        assert_eq!(cref(&format!("catalog://sha256:{H}")).path, None);
        assert!(CatalogRef::parse("catalog://").is_err());
        assert!(CatalogRef::parse("catalog://gs://b/x").is_err());
        assert!(CatalogRef::parse("CATALOG://a/b").is_err());
        // The CLI's PR 24 case: partial version via the scheme is ambiguous too.
        assert!(matches!(
            CatalogRef::parse("catalog://x/y@2.0"),
            Err(IdError::InvalidSelector { .. })
        ));
    }

    #[test]
    fn ref_expect_fragment() {
        let r = roundtrip(&format!("a/b#sha256:{H}"));
        assert_eq!(r.selector, VersionSelector::Latest);
        assert_eq!(r.expect, Some(d(H)));

        let r = roundtrip(&format!("a/b@3#sha256:{H}"));
        assert_eq!(r.selector, VersionSelector::Revision(Revision(3)));
        assert_eq!(r.expect, Some(d(H)));

        let r = roundtrip(&format!("a/b@prod#sha256:{H}"));
        assert_eq!(r.selector, VersionSelector::Tag("prod".into()));

        // A digest selector with the same expectation is redundant but consistent.
        let r = roundtrip(&format!("a/b@sha256:{H}#sha256:{H}"));
        assert_eq!(r.expect, Some(d(H)));
        // Two different digests can never resolve.
        assert!(CatalogRef::parse(&format!("a/b@sha256:{H}#sha256:{H2}")).is_err());
    }

    #[test]
    fn ref_expect_on_bare_digest() {
        let r = roundtrip(&format!("sha256:{H}#sha256:{H}"));
        assert_eq!(r.path, None);
        assert_eq!(r.expect, Some(d(H)));
        assert!(CatalogRef::parse(&format!("sha256:{H}#sha256:{H2}")).is_err());
    }

    #[test]
    fn ref_malformed_shapes() {
        for bad in [
            "",
            "   ",
            "a",
            "a@3",
            "@3",
            "a/b@",
            "a/b@3@4",
            "a/b@@3",
            "a/b#",
            "a/b#foo",
            "a/b#sha256:abc",
            &format!("a/b#sha256:{H}#sha256:{H}"),
            &format!("#sha256:{H}"),
            &format!("a/b#{H}"),
            "sha256:abc",
            &format!("sha256:{H}@3"),
            &format!("sha256:{}", H.to_uppercase()),
            "a/b@0",
            "a/b@-1",
            "a/b@+3",
            "a/b@2.0",
            "a/../b@3",
            "/a/b",
            "ftp://host/x",
            "Gs://b/x",
        ] {
            let e = CatalogRef::parse(bad).expect_err(bad);
            assert!(!matches!(e, IdError::SourceUri { .. }), "{bad:?}: {e:?}");
        }
    }

    #[test]
    fn ref_source_uris_are_handed_back_not_parsed() {
        for src in [
            "noetl://peer-1/a/b@3",
            "gs://bucket/pb.yaml",
            "s3://bucket/key",
            "az://acct/c/b",
            "minio+https://h/b/k",
            "https://example.com/pb.yaml",
            "http://example.com/pb.yaml",
            "db://catalog/x",
            "ehdb://root/x",
            "file:///tmp/pb.yaml",
        ] {
            let e = CatalogRef::parse(src).expect_err(src);
            assert!(matches!(e, IdError::SourceUri { .. }), "{src:?}: {e:?}");
            match parse_ref(src).unwrap_or_else(|e| panic!("{src:?}: {e}")) {
                ParsedRef::Source(s) => {
                    assert_eq!(s.to_string(), src);
                    assert_eq!(SourceRef::parse(&s.to_string()).unwrap(), s);
                }
                other => panic!("{src:?} parsed as {other:?}"),
            }
        }
    }

    #[test]
    fn source_ref_follows_the_server_rules() {
        let s = SourceRef::parse(&format!("gs://bucket/pb.yaml#sha256:{H}")).unwrap();
        assert_eq!(s.scheme(), "gs");
        assert_eq!(s.location(), "bucket/pb.yaml");
        assert_eq!(s.uri(), "gs://bucket/pb.yaml");
        assert_eq!(s.expect(), Some(&d(H)));
        assert_eq!(s.to_string(), format!("gs://bucket/pb.yaml#sha256:{H}"));

        // noetl:// may carry '@' in the authority (an instance name, not credentials).
        assert!(SourceRef::parse("noetl://user@peer/a/b").is_ok());
        for bad in [
            "gs://user:pw@bucket/x",
            "gs://",
            "gs:///x",
            "gs://bucket/x#nope",
            "ftp://h/x",
            "catalog://a/b",
            "no-scheme",
        ] {
            assert!(SourceRef::parse(bad).is_err(), "{bad:?}");
        }
        // file:// may have an empty authority.
        assert!(SourceRef::parse("file:///x").is_ok());
        // A bad source is reported as a bad source by the top-level parse.
        assert!(matches!(
            parse_ref("gs://user:pw@bucket/x"),
            Err(IdError::InvalidSource { .. })
        ));
    }

    #[test]
    fn parse_ref_returns_catalog_refs_for_catalog_forms() {
        assert_eq!(
            parse_ref("catalog://a/b@3").unwrap(),
            ParsedRef::Catalog(cref("a/b@3"))
        );
        assert_eq!(
            parse_ref(&format!("sha256:{H}")).unwrap(),
            ParsedRef::Catalog(CatalogRef::bare_digest(d(H)))
        );
        assert_eq!(parse_ref("a/b").unwrap().to_string(), "a/b");
    }

    #[test]
    fn ref_resource_type_has_no_text_form_but_survives_serde() {
        let mut r = cref("a/tools/http@prod");
        r.resource_type = Some("tool".into());
        assert_eq!(r.to_string(), "a/tools/http@prod");
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(
            j,
            serde_json::json!({
                "resource_type": "tool",
                "path": "a/tools/http",
                "selector": "prod",
            })
        );
        assert_eq!(serde_json::from_value::<CatalogRef>(j).unwrap(), r);
    }

    #[test]
    fn ref_serde_round_trips_and_validates() {
        for s in [
            "a/b",
            "a/b@3",
            "a/b@^1.4",
            &format!("sha256:{H}#sha256:{H}"),
        ] {
            let r = cref(s);
            let j = serde_json::to_string(&r).unwrap();
            assert_eq!(serde_json::from_str::<CatalogRef>(&j).unwrap(), r, "{s}");
        }
        // No path and a non-digest selector is not a reference.
        assert!(serde_json::from_str::<CatalogRef>(r#"{"selector":"3"}"#).is_err());
        // Contradicting digests.
        let j = format!(r#"{{"selector":"sha256:{H}","expect":"sha256:{H2}"}}"#);
        assert!(serde_json::from_str::<CatalogRef>(&j).is_err());
        // Each field validates.
        assert!(serde_json::from_str::<CatalogRef>(r#"{"path":"a","selector":"3"}"#).is_err());
        assert!(serde_json::from_str::<CatalogRef>(r#"{"path":"a/b","selector":"2.0"}"#).is_err());
        assert!(
            serde_json::from_str::<CatalogRef>(r#"{"path":"a/b","selector":"3","x":1}"#).is_err()
        );
    }

    #[test]
    fn source_ref_serde_is_the_text_form() {
        let s = SourceRef::parse("gs://b/x").unwrap();
        let j = serde_json::to_string(&s).unwrap();
        assert_eq!(j, "\"gs://b/x\"");
        assert_eq!(serde_json::from_str::<SourceRef>(&j).unwrap(), s);
        assert!(serde_json::from_str::<SourceRef>("\"gs://u:p@b/x\"").is_err());
    }

    // ---- canonical_digest ----

    #[test]
    fn canonical_json_sorts_keys_at_every_level_by_byte_order() {
        let v = serde_json::json!({"b": 1, "a": {"z": [3, {"y": true, "B": null}], "Z": "s"}});
        assert_eq!(
            canonical_json(&v),
            r#"{"a":{"Z":"s","z":[3,{"B":null,"y":true}]},"b":1}"#
        );
    }

    #[test]
    fn canonical_digest_ignores_formatting_and_comments() {
        let a = canonical_digest("b: 1\na: [x, y]\n").unwrap();
        let b = canonical_digest("# c\na:\n  - x\n  - y   # trailing\nb:    1\n").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, canonical_digest("a: [x, y]\nb: 2\n").unwrap());
        assert_eq!(
            a,
            digest_of_value(&serde_json::json!({"a": ["x", "y"], "b": 1}))
        );
    }

    #[test]
    fn canonical_digest_refusals_are_bad_content() {
        for bad in ["1: a", "!custom x", "a: [", "a: 1\na: 2", "a: 1\n---\nb: 2"] {
            assert!(
                matches!(canonical_digest(bad), Err(IdError::BadContent(_))),
                "{bad:?}"
            );
        }
    }
}
