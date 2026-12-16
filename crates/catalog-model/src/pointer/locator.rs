//! [`Locator`]: where a dataset, object or artifact lives (design/unified-catalog.md
//! §2.7). A checked, normalized URI from a fixed scheme allowlist.
//!
//! # The catalog never dereferences a locator
//!
//! Nothing in the catalog fetches, lists or connects to a locator. The host and
//! IP rules below are **defense in depth for downstream consumers** (the server,
//! the worker, the GUI) that might: a pointer the catalog accepted should not be
//! a ready-made SSRF vector. They are syntactic: a public DNS name that resolves
//! to a private address (DNS rebinding, `*.nip.io`) is not, and cannot be, caught
//! here; resolving and connecting safely remains the fetcher's job.
//!
//! # Scheme allowlist
//!
//! Mirrors noetl/server `orchestrate-core/src/catalog.rs` `SOURCE_SCHEMES`
//! (noetl/server@d946ad25, the same list as [`crate::ids::SOURCE_SCHEMES`]),
//! plus three catalog-only schemes, minus plaintext `http`:
//!
//! | scheme | variant ([`LocatorScheme`]) | grammar | vs server |
//! | :-- | :-- | :-- | :-- |
//! | `noetl` | `Noetl` | `noetl://<tenant>/<project>/<datasets\|results\|models>/<path>[@<version>]` (noetl/tools `noetl-locator` @740a2c2) | server: yes |
//! | `gs` | `Gs` | `gs://<bucket>/<object>` (GCS bucket rules) | yes |
//! | `s3` | `S3` | `s3://<bucket>/<key>` (S3 bucket rules) | yes |
//! | `az` | `Az` | `az://<container>/<blob>` (Azure container rules) | yes |
//! | `minio+http`, `minio+https` | `MinioHttp` | `<scheme>://<host>[:port]/<bucket>/<key>` (S3 bucket rules, 1-2 byte names allowed) | yes (both) |
//! | `https` | `Https` | `https://<host>[:port]/<path>[?<query>]` | yes |
//! | `db` | `Db` | `db://<alias>/<schema>.<table>` (no query) | yes |
//! | `ehdb` | `Ehdb` | `ehdb://catalog/<id>` or `ehdb://<dataset>/<key>` | yes |
//! | `file` | `File` | `file:///<absolute path>`; dev only, see [`Locator::is_dev_only`] | yes |
//! | `http` | — | **refused**: plaintext. The server fetches playbook *sources* over it; a catalogued dataset location must not be | yes, refused here |
//! | `r2` | `R2` | `r2://<bucket>/<key>` | **ASSUMPTION: catalog-only**, not in the server allowlist |
//! | `iceberg` | `Iceberg` | `iceberg://<catalog>/<namespace>/<table>` | **ASSUMPTION: catalog-only** (§9); accepted by [`Locator::parse`] with no feature or opt-in gate — a doc label only, pending owner confirmation |
//! | `nats` | `Nats` | `nats://<bucket>/<key>` (ResultRef type `nats`) | catalog-only |
//!
//! `minio+http` is the one plaintext scheme kept: the server allowlists it for
//! in-cluster MinIO (`catalog_peer::object_store_for`), where TLS is commonly
//! terminated elsewhere.
//!
//! # Normal form (what [`Locator`]'s `Display` writes)
//!
//! * the scheme is lowercased; an `https`/`minio+*` host is lowercased; a
//!   default port (`:443` for `https`/`minio+https`, `:80` for `minio+http`) is
//!   dropped; an IPv6 literal is rewritten in RFC 5952 form; an `https` URL
//!   with an empty path gets `/`;
//! * percent-escape hex digits are uppercased (`%2f` is never valid anyway, see
//!   below; `%c3%a9` → `%C3%A9`);
//! * nothing else is rewritten. Buckets, containers and identifiers that break
//!   their provider's rules (e.g. an uppercase S3 bucket) are **refused**, not
//!   lowercased, and tenant/project/table identifiers keep their case.
//!
//! So `parse(display(x)) == x`, and `display` is idempotent.
//!
//! # Refusals (every scheme)
//!
//! * longer than [`MAX_LOCATOR_BYTES`] (2048, the same bound as a catalog
//!   reference, [`crate::ids::MAX_REF_BYTES`]);
//! * anything outside printable ASCII: whitespace, control characters, NUL,
//!   backslash, Unicode format characters, any non-ASCII character (an IDN host
//!   must be written in punycode, a non-ASCII key percent-encoded), and the
//!   characters `"'<>{}|^` and backtick;
//! * a fragment (`#`): a digest belongs in `DatasetPointer.content_digest`;
//! * a query string, except on `https`;
//! * [`super::refuse_inline_credentials`]: userinfo in the authority (also
//!   `%40`, and also for `noetl://`), signed-URL markers, credential-bearing
//!   keys, PEM markers, JWTs;
//! * a malformed `%` escape, or one that encodes an unreserved character
//!   (`%2E`, `%41`: non-canonical, and `%2E%2E` is traversal), `/` or `\`
//!   (`%2F`, `%5C`), `%` (double encoding) or a control character;
//! * `.` and `..` path segments and empty segments (`a//b`); a trailing `/`
//!   is kept on object keys, `https` and `file` paths (a prefix/directory).
//!
//! # Hosts (`https`, `minio+http(s)`)
//!
//! A host is a DNS name (labels `[a-z0-9-]{1,63}`, no leading/trailing `-`, at
//! most 253 bytes, no trailing dot), a canonical dotted-quad IPv4 address, or a
//! bracketed IPv6 literal (no zone id). A name whose last label is numeric or
//! starts with `0x` must be a **canonical dotted quad**, so the alternative
//! encodings `2130706433`, `0x7f.0.0.1`, `0177.0.0.1` and `127.1` are refused.
//! The port, if any, is decimal without leading zeros, in 1..=65535 (so `:0`
//! and `:http` are refused). Non-default ports are allowed.
//!
//! `https` hosts must be public: refused are single-label names, `localhost`
//! and names under `localhost`, `local`, `localdomain`, `internal` (including
//! `metadata.google.internal`), `home.arpa`, `lan`, `intranet`, `corp`,
//! `private`, `svc`, `test`, `invalid`, `example`; IPv4 in 0/8, 10/8,
//! 100.64/10, 127/8, 169.254/16 (incl. 169.254.169.254), 172.16/12,
//! 192.0.0/24, 192.0.2/24, 192.88.99/24, 192.168/16, 198.18/15,
//! 198.51.100/24, 203.0.113/24, 224/4, 240/4; IPv6 `::`, `::1`, fc00::/7,
//! fe80::/10, fec0::/10, ff00::/8, 2001:db8::/32, 3fff::/20, 2001:2::/48,
//! 2001:10::/28, 5f00::/16, 100::/64, the Azure WireServer address
//! 168.63.129.16, and every form that
//! embeds an IPv4 address (`::ffff:0:0/96`, `::/96`, `::ffff:0:0:0/96`,
//! 64:ff9b::/96, 64:ff9b:1::/48, 2002::/16, 2001::/32).
//!
//! `minio+http(s)` hosts are **in-cluster by design** (`minio:9000`,
//! `10.0.0.5:9000`), so private ranges are allowed there; only addresses that
//! are never a MinIO are refused: unspecified, link-local (incl. the
//! 169.254.169.254 metadata address), multicast/broadcast/reserved, the
//! Alibaba (100.100.100.200), Oracle (192.0.0.192) and Azure WireServer
//! (168.63.129.16) metadata addresses,
//! AWS's IPv6 metadata address (fd00:ec2::254), IPv4-embedding IPv6 forms, and
//! the names `metadata`, `metadata.google.internal` and `instance-data`, and any
//! `*.internal` name whose first label is one of those (`instance-data.ec2.internal`).

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::refuse::{char_violation, hex_val, refuse_inline_credentials};
use crate::ids::Digest;
use crate::typed::{CredentialAlias, ModelError};

/// Longest accepted locator, in bytes (before normalization; normalization never
/// lengthens a locator).
pub const MAX_LOCATOR_BYTES: usize = 2048;

/// Every scheme [`Locator::parse`] accepts, in canonical (lowercase) spelling.
pub const LOCATOR_SCHEMES: &[&str] = &[
    "noetl",
    "gs",
    "s3",
    "az",
    "minio+http",
    "minio+https",
    "https",
    "db",
    "ehdb",
    "file",
    "r2",
    "iceberg",
    "nats",
];

/// Server `SOURCE_SCHEMES` entries a locator refuses, with the reason.
pub const REFUSED_SERVER_SCHEMES: &[(&str, &str)] = &[(
    "http",
    "plaintext; a catalogued dataset location must use https (or minio+http in-cluster)",
)];

/// Locator schemes that are not in the server's `SOURCE_SCHEMES`.
pub const CATALOG_ONLY_SCHEMES: &[(&str, &str)] = &[
    (
        "r2",
        "ASSUMPTION: Cloudflare R2 (§2.7 `R2`); the server reaches R2 through minio+https",
    ),
    (
        "iceberg",
        "ASSUMPTION: new scheme, not in the server allowlist yet (§9)",
    ),
    (
        "nats",
        "ResultRef type `nats` (§2.7); results, not playbook sources",
    ),
];

/// The noetl-locator `kind` segments a pointer may name (§2.7).
pub const NOETL_POINTER_KINDS: [&str; 3] = ["datasets", "results", "models"];

/// The §2.7 `Locator` variants. `MinioHttp` covers `minio+http` and
/// `minio+https`; [`Locator::scheme_str`] tells them apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum LocatorScheme {
    Noetl,
    Gs,
    S3,
    Az,
    MinioHttp,
    R2,
    Https,
    Db,
    Ehdb,
    File,
    Iceberg,
    Nats,
}

/// Parsed components; private, derived deterministically from `canonical`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Detail {
    Noetl {
        tenant: String,
        project: String,
        kind: String,
        path: String,
        version: Option<String>,
    },
    /// gs, s3, az, r2, nats.
    Object {
        bucket: String,
        key: String,
    },
    Minio {
        tls: bool,
        host: String,
        bucket: String,
        key: String,
    },
    Https {
        host: String,
    },
    Db {
        alias: CredentialAlias,
        schema: String,
        table: String,
    },
    Ehdb {
        namespace: String,
        key: String,
    },
    File,
    Iceberg {
        catalog: String,
        namespace: String,
        table: String,
    },
}

/// A checked, normalized dataset/object locator (§2.7). Valid by construction:
/// the only ways to get one are [`Locator::parse`] / `FromStr` / serde, which
/// all go through the same checks. See the [module docs](self) for the grammar.
///
/// Serde form: the canonical string (`"s3://bucket/key"`). Deserialization
/// parses (so an invalid locator can never be deserialized) and normalizes; a
/// caller that needs byte-stable content re-serializes (as
/// [`super::DatasetPointer::from_canonical_json`] does).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Locator {
    canonical: String,
    scheme: LocatorScheme,
    detail: Detail,
}

type R<T> = Result<T, String>;

fn bad<T>(reason: impl Into<String>) -> R<T> {
    Err(reason.into())
}

impl Locator {
    /// Parse and normalize. Errors are `invalid locator: <rule>` and **never
    /// contain the input** (it may be the very credential being refused).
    pub fn parse(input: &str) -> Result<Self, ModelError> {
        parse(input).map_err(|reason| ModelError::Invalid {
            field: "locator".into(),
            reason,
        })
    }

    /// The canonical string, as `Display` writes it.
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    pub fn scheme(&self) -> LocatorScheme {
        self.scheme
    }

    /// The canonical scheme text (`minio+http` and `minio+https` differ here).
    pub fn scheme_str(&self) -> &str {
        self.canonical
            .split_once("://")
            .map(|(s, _)| s)
            .expect("a canonical locator has a scheme")
    }

    /// The normalized key used for reverse lookup by URI: the canonical string.
    pub fn normalized_key(&self) -> &str {
        &self.canonical
    }

    /// Lowercase hex sha256 of [`Self::normalized_key`]: the `<hash>` of the
    /// `sys.at_uri.<hash>` attribute (§2.7). Nothing here writes it; the store
    /// does (`register_pointer`, PR 15).
    pub fn uri_hash(&self) -> String {
        Digest::sha256(self.canonical.as_bytes()).hex().to_string()
    }

    /// `file://` locators are for development only. The model accepts them; the
    /// store refuses them on every pointer write since PR 15 (a per-namespace dev
    /// policy is PR 20).
    pub fn is_dev_only(&self) -> bool {
        self.scheme == LocatorScheme::File
    }

    /// The lowercase host (with `[…]` for IPv6, without the port) of an `https`
    /// or `minio+http(s)` locator.
    pub fn host(&self) -> Option<&str> {
        match &self.detail {
            Detail::Https { host } | Detail::Minio { host, .. } => Some(host),
            _ => None,
        }
    }

    /// The bucket/container of a `gs`, `s3`, `az`, `r2`, `nats` or `minio+*`
    /// locator.
    pub fn bucket(&self) -> Option<&str> {
        match &self.detail {
            Detail::Object { bucket, .. } | Detail::Minio { bucket, .. } => Some(bucket),
            _ => None,
        }
    }

    /// The object key of a `gs`, `s3`, `az`, `r2`, `nats`, `minio+*` or
    /// non-catalog `ehdb` locator.
    pub fn key(&self) -> Option<&str> {
        match &self.detail {
            Detail::Object { key, .. } | Detail::Minio { key, .. } | Detail::Ehdb { key, .. } => {
                Some(key)
            }
            _ => None,
        }
    }

    /// `(alias, schema, table)` of a `db://` locator.
    pub fn db_table(&self) -> Option<(&CredentialAlias, &str, &str)> {
        match &self.detail {
            Detail::Db {
                alias,
                schema,
                table,
            } => Some((alias, schema, table)),
            _ => None,
        }
    }

    /// `(catalog, namespace, table)` of an `iceberg://` locator.
    pub fn iceberg_table(&self) -> Option<(&str, &str, &str)> {
        match &self.detail {
            Detail::Iceberg {
                catalog,
                namespace,
                table,
            } => Some((catalog, namespace, table)),
            _ => None,
        }
    }

    /// `(tenant, project, kind, logical path, version)` of a `noetl://` locator.
    pub fn noetl_parts(&self) -> Option<(&str, &str, &str, &str, Option<&str>)> {
        match &self.detail {
            Detail::Noetl {
                tenant,
                project,
                kind,
                path,
                version,
            } => Some((tenant, project, kind, path, version.as_deref())),
            _ => None,
        }
    }

    /// The EHDB dataset/namespace of an `ehdb://` locator (`catalog`, `d9`, …).
    pub fn ehdb_namespace(&self) -> Option<&str> {
        match &self.detail {
            Detail::Ehdb { namespace, .. } => Some(namespace),
            _ => None,
        }
    }

    /// Whether a `minio+*` locator uses TLS (`minio+https`).
    pub fn minio_tls(&self) -> Option<bool> {
        match &self.detail {
            Detail::Minio { tls, .. } => Some(*tls),
            _ => None,
        }
    }
}

impl fmt::Display for Locator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical)
    }
}

impl FromStr for Locator {
    type Err = ModelError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for Locator {
    type Error = ModelError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        Self::parse(&s)
    }
}

impl From<Locator> for String {
    fn from(l: Locator) -> Self {
        l.canonical
    }
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// RFC 3986 unreserved + sub-delims (minus `'`) + `:/?@%[]`. `#` is excluded
/// (no fragments) and handled with its own message.
fn is_uri_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~!$&()*+,;=:/?@%[]".contains(&b)
}

fn is_unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~".contains(&b)
}

/// Validate every `%XX` and uppercase its hex digits.
fn normalize_percent(s: &str) -> R<String> {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'%' {
            out.push(b[i] as char);
            i += 1;
            continue;
        }
        let (Some(h), Some(l)) = (
            b.get(i + 1).copied().and_then(hex_val),
            b.get(i + 2).copied().and_then(hex_val),
        ) else {
            return bad("has a malformed percent-escape (expected %XX)");
        };
        let v = h << 4 | l;
        if is_unreserved(v) {
            return bad(
                "percent-encodes an unreserved character (non-canonical; '%2E' is refused as \
                 traversal); write the character literally",
            );
        }
        if v == b'/' || v == b'\\' {
            return bad("percent-encodes a path separator ('%2F' or '%5C')");
        }
        if v == b'%' {
            return bad("is double percent-encoded ('%25')");
        }
        if v < 0x20 || v == 0x7f {
            return bad("percent-encodes a control character");
        }
        out.push('%');
        out.push_str(&format!("{v:02X}"));
        i += 3;
    }
    Ok(out)
}

fn parse(input: &str) -> R<Locator> {
    if input.is_empty() {
        return bad("is empty");
    }
    if input.len() > MAX_LOCATOR_BYTES {
        return bad(format!("is longer than {MAX_LOCATOR_BYTES} bytes"));
    }
    if let Some(what) = char_violation(input) {
        return bad(format!("contains {what}"));
    }
    if input.contains('#') {
        return bad("has a fragment ('#'); a locator has none (put a digest in content_digest)");
    }
    if !input.bytes().all(is_uri_byte) {
        return bad("contains a character outside the URI set (one of \"'<>{}|^ or backtick)");
    }
    refuse_inline_credentials(input).map_err(|e| e.to_string())?;
    let s = normalize_percent(input)?;
    let Some((scheme, rest)) = s.split_once("://") else {
        return bad("has no '<scheme>://'");
    };
    let scheme = scheme.to_ascii_lowercase();
    let which = match scheme.as_str() {
        "noetl" => LocatorScheme::Noetl,
        "gs" => LocatorScheme::Gs,
        "s3" => LocatorScheme::S3,
        "az" => LocatorScheme::Az,
        "minio+http" | "minio+https" => LocatorScheme::MinioHttp,
        "r2" => LocatorScheme::R2,
        "https" => LocatorScheme::Https,
        "db" => LocatorScheme::Db,
        "ehdb" => LocatorScheme::Ehdb,
        "file" => LocatorScheme::File,
        "iceberg" => LocatorScheme::Iceberg,
        "nats" => LocatorScheme::Nats,
        "http" => {
            return bad("the plaintext http:// scheme is refused; use https:// (or minio+http:// for in-cluster MinIO)")
        }
        _ => {
            return bad(format!(
                "the scheme is not in the locator allowlist ({})",
                LOCATOR_SCHEMES.join(", ")
            ))
        }
    };
    if which != LocatorScheme::Https && rest.contains('?') {
        return bad("has a query string; only https:// locators may carry one");
    }
    let (canonical_rest, detail) = match which {
        LocatorScheme::Noetl => parse_noetl(rest)?,
        LocatorScheme::Gs => object(rest, gcs_bucket)?,
        LocatorScheme::S3 => object(rest, s3_bucket)?,
        LocatorScheme::Az => object(rest, az_container)?,
        LocatorScheme::R2 => object(rest, r2_bucket)?,
        LocatorScheme::Nats => object(rest, nats_bucket)?,
        LocatorScheme::MinioHttp => parse_minio(rest, scheme == "minio+https")?,
        LocatorScheme::Https => parse_https(rest)?,
        LocatorScheme::Db => parse_db(rest)?,
        LocatorScheme::Ehdb => parse_ehdb(rest)?,
        LocatorScheme::File => parse_file(rest)?,
        LocatorScheme::Iceberg => parse_iceberg(rest)?,
    };
    Ok(Locator {
        canonical: format!("{scheme}://{canonical_rest}"),
        scheme: which,
        detail,
    })
}

/// Path segments: non-empty, not `.`/`..`, no `[`/`]`. A trailing `/` is kept
/// when `trailing_ok`. `what` names the part in messages.
fn segments(p: &str, trailing_ok: bool, what: &str) -> R<()> {
    let body = if trailing_ok {
        p.strip_suffix('/').unwrap_or(p)
    } else {
        p
    };
    if body.is_empty() {
        return bad(format!("has an empty {what}"));
    }
    for seg in body.split('/') {
        if seg.is_empty() {
            return bad(format!("has an empty segment in its {what} ('//')"));
        }
        if seg == "." || seg == ".." {
            return bad(format!("has a '.' or '..' segment in its {what}"));
        }
        if seg.contains(['[', ']']) {
            return bad(format!("has '[' or ']' in its {what}"));
        }
    }
    Ok(())
}

fn object(rest: &str, bucket_rule: fn(&str) -> R<()>) -> R<(String, Detail)> {
    let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
    bucket_rule(bucket)?;
    if !rest.contains('/') {
        return bad("needs '<bucket>/<key>'");
    }
    segments(key, true, "object key")?;
    Ok((
        rest.to_string(),
        Detail::Object {
            bucket: bucket.to_string(),
            key: key.to_string(),
        },
    ))
}

fn all_bytes(s: &str, ok: impl Fn(u8) -> bool) -> bool {
    s.bytes().all(ok)
}

fn edge_alnum(s: &str) -> bool {
    let b = s.as_bytes();
    let ok = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    !b.is_empty() && ok(b[0]) && ok(b[b.len() - 1])
}

fn looks_like_ipv4(s: &str) -> bool {
    s.split('.').count() == 4
        && s.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()))
}

/// S3: 3–63 of `[a-z0-9.-]`, alphanumeric at both ends, no `..`, not an IPv4
/// address, not `xn--…`, `sthree-…`, `…-s3alias` or `…--ol-s3`.
fn s3_bucket(b: &str) -> R<()> {
    if !(3..=63).contains(&b.len())
        || !all_bytes(b, |c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'.' || c == b'-'
        })
        || !edge_alnum(b)
        || b.contains("..")
        || looks_like_ipv4(b)
        || b.starts_with("xn--")
        || b.starts_with("sthree-")
        || b.ends_with("-s3alias")
        || b.ends_with("--ol-s3")
    {
        return bad("has a bucket name that breaks the S3 naming rules");
    }
    Ok(())
}

/// MinIO: the S3 rules with a minimum length of 1, not 3. MinIO's non-strict
/// mode accepts short names and the server's own configuration uses one
/// (`minio+http://minio:9000/pb/*`, `catalog_peer.rs`).
fn minio_bucket(b: &str) -> R<()> {
    if b.len() < 3 && !b.is_empty() && edge_alnum(b) {
        return Ok(());
    }
    s3_bucket(b).map_err(|_| "has a bucket name that breaks the S3/MinIO naming rules".into())
}

/// GCS: `[a-z0-9._-]`, alphanumeric at both ends, 3–63 (up to 222 with dots,
/// each dot-separated component ≤ 63 and non-empty), not an IPv4 address, not
/// `goog…`, no `google`.
fn gcs_bucket(b: &str) -> R<()> {
    let max = if b.contains('.') { 222 } else { 63 };
    if !(3..=max).contains(&b.len())
        || !all_bytes(b, |c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c)
        })
        || !edge_alnum(b)
        || b.split('.').any(|c| c.is_empty() || c.len() > 63)
        || looks_like_ipv4(b)
        || b.starts_with("goog")
        || b.contains("google")
    {
        return bad("has a bucket name that breaks the GCS naming rules");
    }
    Ok(())
}

/// Azure container: 3–63 of `[a-z0-9-]`, alphanumeric at both ends, no `--`.
fn az_container(b: &str) -> R<()> {
    if !(3..=63).contains(&b.len())
        || !all_bytes(b, |c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'
        })
        || !edge_alnum(b)
        || b.contains("--")
    {
        return bad("has a container name that breaks the Azure naming rules");
    }
    Ok(())
}

/// R2: 3–63 of `[a-z0-9-]`, alphanumeric at both ends.
fn r2_bucket(b: &str) -> R<()> {
    if !(3..=63).contains(&b.len())
        || !all_bytes(b, |c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-'
        })
        || !edge_alnum(b)
    {
        return bad("has a bucket name that breaks the R2 naming rules");
    }
    Ok(())
}

/// NATS JetStream bucket: 1–64 of `[A-Za-z0-9_-]`. A `host:port` is a server
/// address, not a bucket.
fn nats_bucket(b: &str) -> R<()> {
    if b.contains(':') {
        return bad("names a NATS server (host:port), not a bucket; write nats://<bucket>/<key>");
    }
    if !(1..=64).contains(&b.len())
        || !all_bytes(b, |c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return bad("has a NATS bucket name outside [A-Za-z0-9_-]{1,64}");
    }
    Ok(())
}

/// `[A-Za-z0-9_.-]{1,128}`, not `.` or `..`.
fn name_segment(s: &str, what: &str) -> R<()> {
    if !(1..=128).contains(&s.len())
        || s == "."
        || s == ".."
        || !all_bytes(s, |c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return bad(format!("has a {what} outside [A-Za-z0-9_.-]{{1,128}}"));
    }
    Ok(())
}

/// noetl/tools `noetl-locator` `ResourceLocator::parse` (@740a2c2), restricted
/// to the pointer kinds, with checked segments and no `@` outside the version.
fn parse_noetl(rest: &str) -> R<(String, Detail)> {
    let (body, version) = match rest.rsplit_once('@') {
        Some((b, v)) => {
            if v.contains('/') {
                return bad("has an '@' that is not the version suffix of the last segment");
            }
            (b, Some(v))
        }
        None => (rest, None),
    };
    if body.contains('@') {
        return bad("has more than one '@'");
    }
    let parts: Vec<&str> = body.splitn(4, '/').collect();
    let [tenant, project, kind, path] = parts.as_slice() else {
        return bad("needs noetl://<tenant>/<project>/<kind>/<path>[@<version>]");
    };
    name_segment(tenant, "tenant")?;
    name_segment(project, "project")?;
    if !NOETL_POINTER_KINDS.contains(kind) {
        return bad("has a kind that is not one of datasets, results, models");
    }
    segments(path, false, "logical path")?;
    if let Some(v) = version {
        if !(1..=128).contains(&v.len())
            || !all_bytes(v, |c| c.is_ascii_alphanumeric() || b"._~+-".contains(&c))
        {
            return bad("has a version outside [A-Za-z0-9._~+-]{1,128}");
        }
    }
    Ok((
        rest.to_string(),
        Detail::Noetl {
            tenant: tenant.to_string(),
            project: project.to_string(),
            kind: kind.to_string(),
            path: path.to_string(),
            version: version.map(str::to_string),
        },
    ))
}

fn parse_minio(rest: &str, tls: bool) -> R<(String, Detail)> {
    let Some((auth, after)) = rest.split_once('/') else {
        return bad("needs '<host>[:port]/<bucket>/<key>'");
    };
    let (host, hostport) = parse_host(auth, if tls { 443 } else { 80 }, HostPolicy::InCluster)?;
    let Some((bucket, key)) = after.split_once('/') else {
        return bad("needs '<host>[:port]/<bucket>/<key>'");
    };
    minio_bucket(bucket)?;
    segments(key, true, "object key")?;
    Ok((
        format!("{hostport}/{bucket}/{key}"),
        Detail::Minio {
            tls,
            host,
            bucket: bucket.to_string(),
            key: key.to_string(),
        },
    ))
}

fn parse_https(rest: &str) -> R<(String, Detail)> {
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (auth, tail) = rest.split_at(end);
    let (host, hostport) = parse_host(auth, 443, HostPolicy::Public)?;
    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (tail, None),
    };
    let path = if path.is_empty() { "/" } else { path };
    if path != "/" {
        segments(&path[1..], true, "path")?;
    }
    let mut out = format!("{hostport}{path}");
    if let Some(q) = query {
        if q.is_empty() {
            return bad("has an empty query string");
        }
        for pair in q.split('&') {
            let key = pair.split('=').next().unwrap_or("");
            if key.is_empty() {
                return bad("has a query parameter without a key");
            }
            if pair.contains(['[', ']']) {
                return bad("has '[' or ']' in its query string");
            }
        }
        out.push('?');
        out.push_str(q);
    }
    Ok((out, Detail::Https { host }))
}

/// `[A-Za-z_][A-Za-z0-9_]{0,62}`: the server's `db://` identifier rule
/// (`src/services/catalog_sources.rs`, noetl/server@d946ad25).
fn sql_ident(s: &str, what: &str) -> R<()> {
    let b = s.as_bytes();
    if b.is_empty()
        || b.len() > 63
        || !(b[0].is_ascii_alphabetic() || b[0] == b'_')
        || !all_bytes(s, |c| c.is_ascii_alphanumeric() || c == b'_')
    {
        return bad(format!(
            "has a {what} that is not an identifier [A-Za-z_][A-Za-z0-9_]{{0,62}}"
        ));
    }
    Ok(())
}

fn parse_db(rest: &str) -> R<(String, Detail)> {
    let Some((alias, table_ref)) = rest.split_once('/') else {
        return bad("needs db://<alias>/<schema>.<table>");
    };
    if !(1..=256).contains(&alias.len())
        || alias == "."
        || alias == ".."
        || !all_bytes(alias, |c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
    {
        return bad("has a credential alias outside [A-Za-z0-9_.-]{1,256}");
    }
    let alias = CredentialAlias::new(alias).map_err(|_| "has an invalid credential alias")?;
    let Some((schema, table)) = table_ref.split_once('.') else {
        return bad("needs db://<alias>/<schema>.<table>");
    };
    sql_ident(schema, "schema")?;
    sql_ident(table, "table")?;
    Ok((
        rest.to_string(),
        Detail::Db {
            alias,
            schema: schema.to_string(),
            table: table.to_string(),
        },
    ))
}

/// `ehdb://catalog/<positive i64>` (the server's `parse_ehdb`, canonical decimal)
/// or `ehdb://<dataset>/<object key>` for a d9/d5-style object.
fn parse_ehdb(rest: &str) -> R<(String, Detail)> {
    let Some((ns, key)) = rest.split_once('/') else {
        return bad("needs ehdb://<namespace>/<key>");
    };
    let nb = ns.as_bytes();
    if nb.is_empty()
        || nb.len() > 63
        || !nb[0].is_ascii_lowercase()
        || !all_bytes(ns, |c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || b"_-".contains(&c)
        })
    {
        return bad("has an EHDB namespace outside [a-z][a-z0-9_-]{0,62}");
    }
    if ns == "catalog" {
        let ok = !key.is_empty()
            && !key.starts_with('0')
            && key.bytes().all(|c| c.is_ascii_digit())
            && key.parse::<i64>().is_ok();
        if !ok {
            return bad("needs ehdb://catalog/<id> with a positive decimal catalog id");
        }
    } else {
        segments(key, true, "object key")?;
    }
    Ok((
        rest.to_string(),
        Detail::Ehdb {
            namespace: ns.to_string(),
            key: key.to_string(),
        },
    ))
}

fn parse_file(rest: &str) -> R<(String, Detail)> {
    let Some(path) = rest.strip_prefix('/') else {
        return bad("needs an empty authority and an absolute path (file:///…)");
    };
    segments(path, true, "path")?;
    Ok((rest.to_string(), Detail::File))
}

fn iceberg_ident(s: &str, what: &str) -> R<()> {
    if !(1..=128).contains(&s.len())
        || !all_bytes(s, |c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
    {
        return bad(format!(
            "has an Iceberg {what} outside [A-Za-z0-9_-]{{1,128}}"
        ));
    }
    Ok(())
}

fn parse_iceberg(rest: &str) -> R<(String, Detail)> {
    let parts: Vec<&str> = rest.split('/').collect();
    let [catalog, namespace, table] = parts.as_slice() else {
        return bad("needs iceberg://<catalog>/<namespace>/<table>");
    };
    iceberg_ident(catalog, "catalog")?;
    for level in namespace.split('.') {
        iceberg_ident(level, "namespace level")?;
    }
    iceberg_ident(table, "table")?;
    Ok((
        rest.to_string(),
        Detail::Iceberg {
            catalog: catalog.to_string(),
            namespace: namespace.to_string(),
            table: table.to_string(),
        },
    ))
}

// ---------------------------------------------------------------------------
// Hosts
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostPolicy {
    /// `https`: public hosts only.
    Public,
    /// `minio+*`: in-cluster hosts allowed; metadata/link-local refused.
    InCluster,
}

/// Special-use and commonly-private suffixes refused for `https` hosts.
const PRIVATE_SUFFIXES: &[&str] = &[
    "localhost",
    "local",
    "localdomain",
    "internal",
    "home.arpa",
    "lan",
    "intranet",
    "corp",
    "private",
    "svc",
    "test",
    "invalid",
    "example",
];

/// Cloud metadata host names refused even for in-cluster MinIO.
const METADATA_HOSTS: &[&str] = &["metadata", "metadata.google.internal", "instance-data"];

/// `(host, host[:port])` in canonical form.
fn parse_host(auth: &str, default_port: u16, policy: HostPolicy) -> R<(String, String)> {
    if auth.is_empty() {
        return bad("has no host");
    }
    let (host_raw, port_raw) = if let Some(inner) = auth.strip_prefix('[') {
        let Some(end) = inner.find(']') else {
            return bad("has an unterminated IPv6 literal");
        };
        let after = &inner[end + 1..];
        let port = if after.is_empty() {
            None
        } else if let Some(p) = after.strip_prefix(':') {
            Some(p)
        } else {
            return bad("has characters after its IPv6 literal");
        };
        (&auth[..end + 2], port)
    } else {
        match auth.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (auth, None),
        }
    };
    let host = if let Some(inner) = host_raw.strip_prefix('[') {
        let inner = inner.strip_suffix(']').unwrap_or(inner);
        let addr = Ipv6Addr::from_str(inner).map_err(|_| "has an invalid IPv6 literal host")?;
        check_v6(addr, policy)?;
        format!("[{addr}]")
    } else {
        let h = host_raw.to_ascii_lowercase();
        dns_or_ipv4(&h, policy)?;
        h
    };
    let mut hostport = host.clone();
    if let Some(p) = port_raw {
        if p.is_empty() {
            return bad("has an empty port");
        }
        if !p.bytes().all(|c| c.is_ascii_digit()) {
            return bad("has a non-numeric port");
        }
        if p.len() > 1 && p.starts_with('0') {
            return bad("has a port with a leading zero (non-canonical)");
        }
        let n: u32 = p.parse().map_err(|_| "has a port out of range (1-65535)")?;
        if !(1..=65535).contains(&n) {
            return bad("has a port out of range (1-65535)");
        }
        if n != u32::from(default_port) {
            hostport.push_str(&format!(":{n}"));
        }
    }
    Ok((host, hostport))
}

fn dns_or_ipv4(h: &str, policy: HostPolicy) -> R<()> {
    if h.is_empty() {
        return bad("has no host");
    }
    if h.contains(['[', ']']) {
        return bad("has '[' or ']' outside an IPv6 literal");
    }
    if h.ends_with('.') {
        return bad("has a host with a trailing dot");
    }
    let last = h.rsplit('.').next().unwrap_or("");
    if last.starts_with(|c: char| c.is_ascii_digit()) || last.starts_with("0x") {
        let Some(addr) = canonical_ipv4(h) else {
            return bad(
                "has a numeric host that is not a canonical dotted-quad IPv4 address \
                 (decimal, octal and hex encodings are refused)",
            );
        };
        return check_v4(addr, policy);
    }
    if h.len() > 253
        || h.split('.').any(|l| {
            l.is_empty()
                || l.len() > 63
                || l.starts_with('-')
                || l.ends_with('-')
                || !l
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        })
    {
        return bad("has a host that is not a valid DNS name");
    }
    match policy {
        HostPolicy::Public => {
            if !h.contains('.') {
                return bad(
                    "has a single-label host; an https host must be a fully-qualified public name",
                );
            }
            if PRIVATE_SUFFIXES
                .iter()
                .any(|s| h == *s || h.ends_with(&format!(".{s}")))
            {
                return bad(
                    "has a localhost, internal, metadata or special-use host name; \
                     an https host must be public",
                );
            }
        }
        HostPolicy::InCluster => {
            // Exact names, and any `*.internal` name whose first label is a
            // metadata name (`instance-data.ec2.internal`, `metadata.foo.internal`).
            let first = h.split('.').next().unwrap_or("");
            if METADATA_HOSTS.contains(&h)
                || (h.ends_with(".internal") && METADATA_HOSTS.contains(&first))
            {
                return bad("names a cloud metadata service host");
            }
        }
    }
    Ok(())
}

/// Four decimal octets without leading zeros.
fn canonical_ipv4(h: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = h.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut o = [0u8; 4];
    for (i, p) in parts.iter().enumerate() {
        if p.is_empty()
            || p.len() > 3
            || (p.len() > 1 && p.starts_with('0'))
            || !p.bytes().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        o[i] = p.parse().ok()?;
    }
    Some(Ipv4Addr::from(o))
}

fn in_v4(a: Ipv4Addr, net: [u8; 4], bits: u32) -> bool {
    let mask = if bits == 0 {
        0
    } else {
        u32::MAX << (32 - bits)
    };
    (u32::from(a) & mask) == (u32::from(Ipv4Addr::from(net)) & mask)
}

/// Non-public IPv4 ranges refused for `https`.
const NON_PUBLIC_V4: &[([u8; 4], u32)] = &[
    ([0, 0, 0, 0], 8),
    ([10, 0, 0, 0], 8),
    ([100, 64, 0, 0], 10),
    ([127, 0, 0, 0], 8),
    ([169, 254, 0, 0], 16),
    ([172, 16, 0, 0], 12),
    ([192, 0, 0, 0], 24),
    ([192, 0, 2, 0], 24),
    ([192, 88, 99, 0], 24),
    ([192, 168, 0, 0], 16),
    ([198, 18, 0, 0], 15),
    ([198, 51, 100, 0], 24),
    ([203, 0, 113, 0], 24),
    ([224, 0, 0, 0], 4),
    ([240, 0, 0, 0], 4),
    // Azure WireServer / host metadata.
    ([168, 63, 129, 16], 32),
];

/// IPv4 ranges refused even for in-cluster MinIO.
const NEVER_V4: &[([u8; 4], u32)] = &[
    ([0, 0, 0, 0], 8),
    ([169, 254, 0, 0], 16),
    ([224, 0, 0, 0], 4),
    ([240, 0, 0, 0], 4),
    ([100, 100, 100, 200], 32),
    ([192, 0, 0, 192], 32),
    // Azure WireServer / host metadata.
    ([168, 63, 129, 16], 32),
];

fn check_v4(a: Ipv4Addr, policy: HostPolicy) -> R<()> {
    let list = match policy {
        HostPolicy::Public => NON_PUBLIC_V4,
        HostPolicy::InCluster => NEVER_V4,
    };
    if list.iter().any(|(net, bits)| in_v4(a, *net, *bits)) {
        return ip_refused(policy);
    }
    Ok(())
}

fn ip_refused(policy: HostPolicy) -> R<()> {
    bad(match policy {
        HostPolicy::Public => {
            "has a private, loopback, link-local, metadata or otherwise non-public IP address host"
        }
        HostPolicy::InCluster => {
            "has an unspecified, link-local, metadata, multicast or reserved IP address host"
        }
    })
}

/// IPv6 forms that embed an IPv4 address.
fn embeds_v4(s: [u16; 8]) -> bool {
    let zero5 = s[..5].iter().all(|&x| x == 0);
    (zero5 && (s[5] == 0 || s[5] == 0xffff))                   // ::/96 compat, ::ffff:0:0/96 mapped
        || (s[..4].iter().all(|&x| x == 0) && s[4] == 0xffff && s[5] == 0) // ::ffff:0:0:0/96 SIIT
        || (s[0] == 0x64 && s[1] == 0xff9b)                     // NAT64 64:ff9b::/96, 64:ff9b:1::/48
        || s[0] == 0x2002                                        // 6to4
        || (s[0] == 0x2001 && s[1] == 0) // Teredo
}

fn check_v6(a: Ipv6Addr, policy: HostPolicy) -> R<()> {
    let s = a.segments();
    let never = a.is_unspecified()
        || (s[0] & 0xffc0) == 0xfe80       // link-local
        || (s[0] & 0xff00) == 0xff00       // multicast
        || embeds_v4(s)
        || a == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254); // AWS IMDS
    let non_public = never
        || a.is_loopback()
        || (s[0] & 0xfe00) == 0xfc00       // unique local
        || (s[0] & 0xffc0) == 0xfec0       // site-local
        || (s[0] == 0x2001 && s[1] == 0x0db8) // documentation
        || (s[0] == 0x3fff && (s[1] & 0xf000) == 0) // documentation 3fff::/20 (RFC 9637)
        || (s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0) // benchmarking 2001:2::/48
        || (s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0010) // ORCHID 2001:10::/28
        || s[0] == 0x5f00 // SRv6 SIDs 5f00::/16
        || (s[0] == 0x0100 && s[1..4].iter().all(|&x| x == 0)); // discard
    let refused = match policy {
        HostPolicy::Public => non_public,
        HostPolicy::InCluster => never,
    };
    if refused {
        return ip_refused(policy);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_canonical_form_only() {
        assert_eq!(canonical_ipv4("8.8.8.8"), Some(Ipv4Addr::new(8, 8, 8, 8)));
        for bad in [
            "127.1",
            "0177.0.0.1",
            "0x7f.0.0.1",
            "2130706433",
            "1.2.3.256",
            "1..2.3",
        ] {
            assert_eq!(canonical_ipv4(bad), None, "{bad}");
        }
    }

    #[test]
    fn v4_ranges() {
        assert!(in_v4(Ipv4Addr::new(172, 31, 255, 255), [172, 16, 0, 0], 12));
        assert!(!in_v4(Ipv4Addr::new(172, 32, 0, 0), [172, 16, 0, 0], 12));
        assert!(check_v4(Ipv4Addr::new(10, 1, 2, 3), HostPolicy::InCluster).is_ok());
        assert!(check_v4(Ipv4Addr::new(10, 1, 2, 3), HostPolicy::Public).is_err());
        assert!(check_v4(Ipv4Addr::new(169, 254, 169, 254), HostPolicy::InCluster).is_err());
    }

    #[test]
    fn percent_normalization() {
        assert_eq!(normalize_percent("a%c3%a9").unwrap(), "a%C3%A9");
        assert!(normalize_percent("%2e").is_err());
        assert!(normalize_percent("%2f").is_err());
        assert!(normalize_percent("%25").is_err());
        assert!(normalize_percent("%0a").is_err());
        assert!(normalize_percent("%g1").is_err());
        assert!(normalize_percent("%2").is_err());
    }
}
