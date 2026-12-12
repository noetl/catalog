//! Inputs the reference grammar must refuse (design/unified-catalog.md §2.2, ADR-2).
//!
//! Table-driven so a new ambiguous spelling is one row. Each row names the class of
//! refusal, and every refused *selector* must carry the hint naming the three
//! unambiguous spellings (`@2`, `@2.0.0`, `@^2.0`): a user who typed `@2.0` must
//! learn what to type instead, not just that it was wrong.

use catalog_model::ids::{parse_ref, CatalogRef, IdError, VersionSelector};

const H: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Class {
    /// Ambiguous or invalid selector; must carry the hint.
    Selector,
    /// Zero, signed, or overflowing revision.
    Revision,
    Path,
    Digest,
    /// The reference shape (fragment, scheme, empty, contradicting digests).
    Ref,
}

fn class_of(e: &IdError) -> Class {
    match e {
        IdError::InvalidSelector { .. } => Class::Selector,
        IdError::RevisionNotPositive(_) | IdError::RevisionOverflow(_) => Class::Revision,
        IdError::InvalidPath { .. } => Class::Path,
        IdError::InvalidDigest(_) => Class::Digest,
        IdError::InvalidRef { .. } => Class::Ref,
        other => panic!("unexpected error class {other:?}"),
    }
}

fn corpus() -> Vec<(String, Class)> {
    use Class::*;
    let mut rows: Vec<(String, Class)> = [
        // Partial versions: the core ambiguity ADR-2 exists to refuse.
        ("a/b@2.0", Selector),
        ("a/b@1.4", Selector),
        ("a/b@1.", Selector),
        ("a/b@0.1", Selector),
        ("a/b@10.20", Selector),
        ("a/b@1.2.3.4", Selector),
        ("a/b@1.2.x", Selector),
        ("a/b@1.2.*", Selector),
        ("a/b@01.2.3", Selector),
        ("a/b@1.02.3", Selector),
        ("a/b@1.2.3-", Selector),
        ("a/b@1.2.3+", Selector),
        ("a/b@2e3", Selector),
        ("a/b@0x10", Selector),
        // `v`-prefixed versions read as versions, so they are not tags.
        ("a/b@v1", Selector),
        ("a/b@v1.2", Selector),
        ("a/b@v1.2.3", Selector),
        ("a/b@V1.2.3", Selector),
        ("a/b@v1.2.3-rc.1", Selector),
        // Not tags: case, leading characters, spaces, punctuation.
        ("a/b@Prod", Selector),
        ("a/b@PROD", Selector),
        ("a/b@Latest", Selector),
        ("a/b@LATEST", Selector),
        ("a/b@_prod", Selector),
        ("a/b@.prod", Selector),
        ("a/b@-prod", Selector),
        ("a/b@prod tag", Selector),
        ("a/b@prod!", Selector),
        ("a/b@prod/x", Selector),
        ("a/b@café", Selector),
        ("a/b@", Selector),
        ("a/b@@3", Selector),
        ("a/b@3@4", Selector),
        ("a/b@latest@3", Selector),
        // Malformed digests after '@'.
        ("a/b@sha256:abc", Selector),
        ("a/b@sha256:", Selector),
        ("a/b@SHA256:abc", Selector),
        // Malformed ranges.
        ("a/b@^", Selector),
        ("a/b@^not-a-req", Selector),
        ("a/b@<", Selector),
        ("a/b@>=x", Selector),
        ("a/b@~~1", Selector),
        ("a/b@^1.2.3.4", Selector),
        ("a/b@=v1", Selector),
        ("catalog://x/y@2.0", Selector),
        // Revisions.
        ("a/b@0", Revision),
        ("a/b@00", Revision),
        ("a/b@4294967296", Revision),
        ("a/b@+3", Selector),
        ("a/b@-1", Selector),
        // Paths.
        ("a", Path),
        ("a@3", Path),
        ("@3", Path),
        ("/a/b", Path),
        ("a/b/", Path),
        ("a//b", Path),
        ("a/../b", Path),
        ("a/./b", Path),
        ("a/b%20c", Path),
        ("a /b", Path),
        ("ns:x/b@3", Path),
        // Bare digests.
        ("sha256:abc", Digest),
        ("sha256:", Digest),
        // Reference shape.
        ("", Ref),
        ("   ", Ref),
        ("a/b#", Ref),
        ("a/b#prod", Ref),
        ("a/b#sha256:abc", Ref),
        ("ftp://h/x", Ref),
        ("catalog://gs://b/x", Ref),
    ]
    .into_iter()
    .map(|(s, c)| (s.to_string(), c))
    .collect();
    rows.extend([
        (format!("a/b@{H}"), Selector), // hex without the prefix
        // Whitespace inside the selector (the whole reference is trimmed, as the
        // server trims it, so the space must be interior to matter).
        (format!("a/b@1.2.3 #sha256:{H}"), Selector),
        (format!("a/b@sha256:{}", H.to_uppercase()), Selector),
        (format!("sha256:{}", H.to_uppercase()), Digest),
        (format!("sha256:{H}@3"), Ref), // "a bare digest reference takes no selector"
        (format!("#sha256:{H}"), Ref),
        (format!("a/b#sha256:{H}#sha256:{H}"), Ref),
        (
            format!("a/b@sha256:{H}#sha256:{}", H.replace('0', "f")),
            Ref,
        ),
        (format!("sha256:{H}#sha256:{}", H.replace('0', "f")), Ref),
    ]);
    rows
}

#[test]
fn every_ambiguous_or_invalid_input_is_refused_with_its_class() {
    let rows = corpus();
    let mut wrong = Vec::new();
    for (input, want) in &rows {
        match CatalogRef::parse(input) {
            Ok(r) => wrong.push(format!("{input:?} parsed as {r:?}")),
            Err(e) => {
                let got = class_of(&e);
                if got != *want {
                    wrong.push(format!("{input:?}: want {want:?}, got {got:?} ({e})"));
                }
                // `parse_ref` must refuse it too, not hand it back as a source.
                if parse_ref(input).is_ok() {
                    wrong.push(format!("{input:?}: parse_ref accepted it"));
                }
            }
        }
    }
    println!("ref ambiguity corpus: {} inputs examined", rows.len());
    assert!(rows.len() >= 70, "corpus shrank to {}", rows.len());
    assert!(wrong.is_empty(), "misclassified:\n  {}", wrong.join("\n  "));
}

#[test]
fn every_refused_selector_carries_the_hint() {
    let mut checked = 0;
    for (input, class) in corpus() {
        if class != Class::Selector {
            continue;
        }
        checked += 1;
        let msg = CatalogRef::parse(&input).unwrap_err().to_string();
        for spelling in ["@2 ", "@2.0.0", "@^2.0"] {
            assert!(
                msg.contains(spelling),
                "{input:?}: hint {spelling:?} missing from: {msg}"
            );
        }
    }
    println!("ref ambiguity corpus: {checked} selector refusals carry the hint");
    assert!(checked >= 40);
}

/// The unambiguous spellings the hint recommends do parse, each to its own class,
/// so the hint never sends a user to another refusal.
#[test]
fn the_hinted_spellings_parse_to_distinct_classes() {
    let classes: Vec<&str> = ["a/b@2", "a/b@2.0.0", "a/b@^2.0"]
        .iter()
        .map(|s| match CatalogRef::parse(s).unwrap().selector {
            VersionSelector::Revision(_) => "revision",
            VersionSelector::Semver(_) => "semver",
            VersionSelector::Range(_) => "range",
            other => panic!("{s}: {other:?}"),
        })
        .collect();
    assert_eq!(classes, ["revision", "semver", "range"]);
}
