//! `CatalogRef::parse` vs the server's `PlaybookRef::parse`, catalog-local forms
//! (design/unified-catalog.md §2.2, first invariant).
//!
//! The claim is "a strict superset, except for a named list of non-canonical
//! forms". This file makes it checkable:
//!
//! * [`server_parse`] is a port of noetl/server `orchestrate-core`
//!   `catalog::PlaybookRef::parse` + `validate_path` (catalog-local arms only; a
//!   `://` input is a source URI on both sides and is covered elsewhere);
//! * every table row must be **accepted by the server port**, and is either an
//!   expected [`CatalogRef`] or a named [`Exception`];
//! * [`Exception`] is the documented list: each variant's phrase must appear in
//!   §2.2, and §2.2 lists exactly as many exceptions as there are variants;
//! * a property test sweeps server-accepted inputs over a hostile alphabet: the
//!   catalog accepts each one with the server's meaning, or [`exception_for`]
//!   names why it does not — and an input with a named exception is always
//!   refused, so the list is neither missing entries nor over-broad.

use catalog_model::ids::{
    CatalogPath, CatalogRef, Digest, Revision, VersionSelector, MAX_REF_BYTES,
};
use proptest::prelude::*;

const H: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

// ---------------------------------------------------------------------------
// The server grammar (port)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
enum ServerSel {
    Default,
    Latest,
    Exact(i32),
    Digest(String),
}

#[derive(Debug, Clone, PartialEq)]
enum ServerRef {
    Name { path: String, version: ServerSel },
    Digest(String),
}

fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|h| {
        h.len() == 64
            && h.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn server_validate_path(p: &str) -> bool {
    !(p.is_empty()
        || p.len() > 512
        || p.starts_with('/')
        || p.contains("..")
        || p.chars().any(|c| c.is_control() || c == '@' || c == '#'))
}

/// `PlaybookRef::parse`, catalog-local forms. `None` = the server refuses it (or
/// it is a source URI, out of scope here).
fn server_parse(s: &str) -> Option<ServerRef> {
    let s = s.trim();
    if s.is_empty() || s.contains("://") {
        return None;
    }
    if is_digest(s) {
        return Some(ServerRef::Digest(s.to_string()));
    }
    if s.starts_with("sha256:") {
        return None;
    }
    let (path, version) = match s.split_once('@') {
        None => (s, ServerSel::Default),
        Some((p, "latest")) => (p, ServerSel::Latest),
        Some((p, v)) if is_digest(v) => (p, ServerSel::Digest(v.to_string())),
        Some((p, v)) => match v.parse::<i32>() {
            Ok(n) if n > 0 => (p, ServerSel::Exact(n)),
            _ => return None,
        },
    };
    server_validate_path(path).then(|| ServerRef::Name {
        path: path.to_string(),
        version,
    })
}

/// The catalog meaning of a server reference. `Default` and `Latest` both map to
/// `Latest` (§2.2: the pinning distinction is the server's).
fn catalog_meaning(r: &ServerRef) -> Option<CatalogRef> {
    Some(match r {
        ServerRef::Digest(d) => CatalogRef::bare_digest(Digest::parse(d).ok()?),
        ServerRef::Name { path, version } => {
            let sel = match version {
                ServerSel::Default | ServerSel::Latest => VersionSelector::Latest,
                ServerSel::Exact(n) => VersionSelector::Revision(Revision(*n as u32)),
                ServerSel::Digest(d) => VersionSelector::Digest(Digest::parse(d).ok()?),
            };
            CatalogRef::new(CatalogPath::parse(path).ok()?, sel)
        }
    })
}

// ---------------------------------------------------------------------------
// The documented exceptions
// ---------------------------------------------------------------------------

/// Server-accepted forms the catalog refuses. One variant per bullet in §2.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Exception {
    SingleSegment,
    EmptySegment,
    DotSegment,
    SegmentEdgeWhitespace,
    PercentOrBackslash,
    NamespaceCharset,
    FormatCharacter,
    PlusRevision,
    TooLong,
}

const ALL: &[Exception] = &[
    Exception::SingleSegment,
    Exception::EmptySegment,
    Exception::DotSegment,
    Exception::SegmentEdgeWhitespace,
    Exception::PercentOrBackslash,
    Exception::NamespaceCharset,
    Exception::FormatCharacter,
    Exception::PlusRevision,
    Exception::TooLong,
];

impl Exception {
    /// Text that must appear in §2.2's exception list.
    fn doc_phrase(self) -> &'static str {
        match self {
            Exception::SingleSegment => "single-segment paths (`a`)",
            Exception::EmptySegment => "empty segments and a trailing `/`",
            Exception::DotSegment => "`.` segments",
            Exception::SegmentEdgeWhitespace => "whitespace at the start or end of a segment",
            Exception::PercentOrBackslash => "`%` and `\\` anywhere in the path",
            Exception::NamespaceCharset => "a namespace outside ASCII `[A-Za-z0-9_.-]+`",
            Exception::FormatCharacter => "Unicode format characters (category Cf",
            Exception::PlusRevision => "`@+3`",
            Exception::TooLong => "longer than 2048 bytes after trimming",
        }
    }
}

/// Same table as `catalog_model::ids`' private `FORMAT_CHARS`, spot-checked
/// through the public `is_format_char` below.
fn is_cf(c: char) -> bool {
    catalog_model::ids::is_format_char(c)
}

/// Which documented exception covers a **server-accepted** input, if any. Written
/// from the §2.2 list, not from the implementation's check order.
fn exception_for(input: &str) -> Option<Exception> {
    let s = input.trim();
    if s.len() > MAX_REF_BYTES {
        return Some(Exception::TooLong);
    }
    if is_digest(s) {
        return None;
    }
    let (path, sel) = match s.split_once('@') {
        Some((p, v)) => (p, Some(v)),
        None => (s, None),
    };
    if sel.is_some_and(|v| v.starts_with('+')) {
        return Some(Exception::PlusRevision);
    }
    if path.chars().any(is_cf) {
        return Some(Exception::FormatCharacter);
    }
    if path.contains('%') || path.contains('\\') {
        return Some(Exception::PercentOrBackslash);
    }
    let segs: Vec<&str> = path.split('/').collect();
    if segs.len() < 2 {
        return Some(Exception::SingleSegment);
    }
    if segs.iter().any(|g| g.is_empty()) {
        return Some(Exception::EmptySegment);
    }
    if segs.contains(&".") {
        return Some(Exception::DotSegment);
    }
    if segs
        .iter()
        .any(|g| g.starts_with(char::is_whitespace) || g.ends_with(char::is_whitespace))
    {
        return Some(Exception::SegmentEdgeWhitespace);
    }
    if !segs[0]
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
    {
        return Some(Exception::NamespaceCharset);
    }
    None
}

// ---------------------------------------------------------------------------
// The table
// ---------------------------------------------------------------------------

enum Expect {
    Ref(CatalogRef),
    Except(Exception),
}

fn at(path: &str, sel: VersionSelector) -> Expect {
    Expect::Ref(CatalogRef::new(CatalogPath::parse(path).unwrap(), sel))
}

fn rev(n: u32) -> VersionSelector {
    VersionSelector::Revision(Revision(n))
}

fn dg() -> Digest {
    Digest::parse(&format!("sha256:{H}")).unwrap()
}

fn table() -> Vec<(String, Expect)> {
    use Exception::*;
    use Expect::Except;
    use VersionSelector::Latest;
    let long_zeros = format!("a/b@{}3", "0".repeat(MAX_REF_BYTES));
    vec![
        // Accepted, same meaning.
        ("a/b".into(), at("a/b", Latest)),
        ("a/b@latest".into(), at("a/b", Latest)),
        ("a/b@3".into(), at("a/b", rev(3))),
        ("a/b@007".into(), at("a/b", rev(7))),
        ("a/b@2147483647".into(), at("a/b", rev(i32::MAX as u32))),
        (
            format!("a/b@sha256:{H}"),
            at("a/b", VersionSelector::Digest(dg())),
        ),
        (
            format!("sha256:{H}"),
            Expect::Ref(CatalogRef::bare_digest(dg())),
        ),
        (
            "  muno/flights/search@12\n".into(),
            at("muno/flights/search", rev(12)),
        ),
        (
            "system/orchestrate".into(),
            at("system/orchestrate", Latest),
        ),
        (
            "My_ns-2.x/Deep/Path".into(),
            at("My_ns-2.x/Deep/Path", Latest),
        ),
        ("a/my playbook@1".into(), at("a/my playbook", rev(1))),
        ("a/b:c/x".into(), at("a/b:c/x", Latest)),
        ("a/.hidden/x".into(), at("a/.hidden/x", Latest)),
        ("a/naïve/日本語".into(), at("a/naïve/日本語", Latest)),
        ("a/b.c-d_e".into(), at("a/b.c-d_e", Latest)),
        (
            format!("a/{}", "b".repeat(510)),
            at(&format!("a/{}", "b".repeat(510)), Latest),
        ),
        // Documented exceptions.
        ("a".into(), Except(SingleSegment)),
        ("playbook@3".into(), Except(SingleSegment)),
        ("a//b".into(), Except(EmptySegment)),
        ("a/b/".into(), Except(EmptySegment)),
        ("a/b/@3".into(), Except(EmptySegment)),
        ("a/./b".into(), Except(DotSegment)),
        ("./a".into(), Except(DotSegment)),
        ("a/.".into(), Except(DotSegment)),
        ("a /b".into(), Except(SegmentEdgeWhitespace)),
        ("a/ b".into(), Except(SegmentEdgeWhitespace)),
        ("a/b @3".into(), Except(SegmentEdgeWhitespace)),
        ("a/\u{a0}b".into(), Except(SegmentEdgeWhitespace)),
        ("a/b%2Fc".into(), Except(PercentOrBackslash)),
        ("a\\b/c".into(), Except(PercentOrBackslash)),
        ("a/b\\c".into(), Except(PercentOrBackslash)),
        ("ns:x/b".into(), Except(NamespaceCharset)),
        ("café/x".into(), Except(NamespaceCharset)),
        ("ѕystem/orchestrate".into(), Except(NamespaceCharset)),
        ("a+b/c".into(), Except(NamespaceCharset)),
        ("a b/c".into(), Except(NamespaceCharset)),
        ("system\u{200b}/orchestrate".into(), Except(FormatCharacter)),
        ("\u{202e}metsys/orchestrate".into(), Except(FormatCharacter)),
        ("\u{feff}system/orchestrate".into(), Except(FormatCharacter)),
        ("a/b\u{200d}c".into(), Except(FormatCharacter)),
        ("a/b@+3".into(), Except(PlusRevision)),
        (long_zeros, Except(TooLong)),
    ]
}

#[test]
fn every_server_accepted_row_is_accepted_with_its_meaning_or_a_named_exception() {
    let rows = table();
    let mut wrong = Vec::new();
    let (mut accepted, mut excepted) = (0, 0);
    let mut used = std::collections::BTreeSet::new();
    for (input, want) in &rows {
        let Some(server) = server_parse(input) else {
            wrong.push(format!(
                "{input:?}: the server port refuses it; not a compat row"
            ));
            continue;
        };
        let got = CatalogRef::parse(input);
        match want {
            Expect::Ref(r) => {
                accepted += 1;
                match &got {
                    Ok(g) if g == r => {}
                    other => wrong.push(format!("{input:?}: want {r:?}, got {other:?}")),
                }
                if catalog_meaning(&server).as_ref() != Some(r) {
                    wrong.push(format!("{input:?}: server meaning {server:?} != {r:?}"));
                }
                if let Some(x) = exception_for(input) {
                    wrong.push(format!("{input:?}: accepted but classified as {x:?}"));
                }
            }
            Expect::Except(x) => {
                excepted += 1;
                used.insert(*x);
                if let Ok(g) = &got {
                    wrong.push(format!("{input:?}: exception {x:?}, but parsed as {g:?}"));
                }
                if exception_for(input) != Some(*x) {
                    wrong.push(format!(
                        "{input:?}: row says {x:?}, classifier says {:?}",
                        exception_for(input)
                    ));
                }
            }
        }
    }
    println!(
        "server compat: {} server-accepted inputs, {accepted} accepted, {excepted} named exceptions",
        rows.len()
    );
    assert!(wrong.is_empty(), "\n  {}", wrong.join("\n  "));
    let unused: Vec<_> = ALL.iter().filter(|x| !used.contains(*x)).collect();
    assert!(unused.is_empty(), "exceptions with no row: {unused:?}");
}

/// The exception list in design §2.2 is exactly [`ALL`]: same count, each phrase.
#[test]
fn the_exception_list_is_the_documented_one() {
    let doc_path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../design/unified-catalog.md");
    let doc = std::fs::read_to_string(&doc_path).expect("design/unified-catalog.md");
    let start = doc.find("### 2.2 ").expect("§2.2 heading");
    let end = start + doc[start..].find("### 2.3 ").expect("§2.3 heading");
    let section = &doc[start..end];
    for x in ALL {
        assert!(
            section.contains(x.doc_phrase()),
            "§2.2 does not list {x:?} ({:?})",
            x.doc_phrase()
        );
    }
    let list_start = section
        .find("**except**")
        .expect("§2.2 superset invariant names its exceptions");
    let bullets = section[list_start..]
        .lines()
        .skip(1)
        .take_while(|l| l.starts_with("  - "))
        .count();
    assert_eq!(
        bullets,
        ALL.len(),
        "§2.2 lists {bullets} exceptions, the test knows {}",
        ALL.len()
    );
}

/// Exception classification is exact in both directions: a server-accepted input
/// the catalog refuses always has a named exception, and one with a named
/// exception is always refused.
fn check_server_accepted(input: &str) -> Result<(), TestCaseError> {
    let Some(server) = server_parse(input) else {
        return Ok(());
    };
    match (CatalogRef::parse(input), exception_for(input)) {
        (Ok(r), None) => {
            prop_assert_eq!(Some(r), catalog_meaning(&server), "{:?}", input);
        }
        (Ok(r), Some(x)) => {
            prop_assert!(false, "{:?}: named {:?} but parsed as {:?}", input, x, r);
        }
        (Err(e), None) => {
            prop_assert!(
                false,
                "{:?}: server accepts, catalog refuses ({}) with no named exception",
                input,
                e
            );
        }
        (Err(_), Some(_)) => {}
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    #[test]
    fn server_accepted_paths_are_accepted_or_named(
        path in "[ab./%:\\\\ é\u{200b}\u{202e}+-]{1,10}",
        sel in prop::sample::select(vec!["", "@3", "@007", "@+3", "@latest", "@sha256:"]),
    ) {
        let sel = if sel == "@sha256:" { format!("@sha256:{H}") } else { sel.to_string() };
        check_server_accepted(&format!("{path}{sel}"))?;
    }

    #[test]
    fn server_accepted_arbitrary_text_is_accepted_or_named(s in "\\PC{0,24}") {
        check_server_accepted(&s)?;
    }
}

#[test]
fn format_char_spot_checks_match_the_documented_set() {
    for c in [
        '\u{200b}',
        '\u{202e}',
        '\u{feff}',
        '\u{00ad}',
        '\u{2066}',
        '\u{e0001}',
    ] {
        assert!(is_cf(c), "U+{:04X}", c as u32);
    }
}
