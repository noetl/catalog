//! `canonical_digest` is byte-identical to noetl/server `playbook_digest`.
//!
//! The vectors in `fixtures/canonical_digest/vectors.json` were produced by running
//! the REAL server function (orchestrate-core `catalog::playbook_digest`, commit
//! recorded in the file's `_provenance`) over the `.yaml` files beside it. They are
//! the contract (design/unified-catalog.md §2.2, roadmap PR 4): this test does not
//! re-derive the server's rules, it checks agreement on every vector.
//!
//! # The denominator
//!
//! Every `.yaml` in the directory must have a vector and every vector a file, and
//! the counts are printed. A test that silently found zero fixtures would pass and
//! prove nothing (`agents/rules/representation-drift.md`, "Print the denominator").
//! Refusals are compared by class (`BadContent`), not by message: the messages are
//! the server's and parity of wording is not required.

use std::collections::BTreeSet;
use std::path::PathBuf;

use catalog_model::ids::{canonical_digest, IdError};

/// A floor on the fixture count, so a renamed directory cannot pass as "0 of 0".
const MIN_VECTORS: usize = 38;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/canonical_digest")
}

#[test]
fn canonical_digest_matches_every_server_vector() {
    let dir = fixture_dir();
    let raw = std::fs::read_to_string(dir.join("vectors.json")).expect("vectors.json is readable");
    let doc: serde_json::Value = serde_json::from_str(&raw).expect("vectors.json is JSON");
    let vectors = doc["vectors"]
        .as_object()
        .expect("vectors.json has a `vectors` object");

    let on_disk: BTreeSet<String> = std::fs::read_dir(&dir)
        .expect("fixture dir is readable")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|n| n.ends_with(".yaml"))
        .collect();
    let in_vectors: BTreeSet<String> = vectors.keys().cloned().collect();

    let no_vector: Vec<_> = on_disk.difference(&in_vectors).collect();
    let no_file: Vec<_> = in_vectors.difference(&on_disk).collect();
    assert!(
        no_vector.is_empty(),
        "fixtures with no server vector: {no_vector:?}"
    );
    assert!(
        no_file.is_empty(),
        "vectors with no fixture file: {no_file:?}"
    );
    assert!(
        on_disk.len() >= MIN_VECTORS,
        "only {} fixtures found in {}; expected at least {MIN_VECTORS}",
        on_disk.len(),
        dir.display()
    );

    let (mut digests, mut refusals) = (0usize, 0usize);
    let mut failures = Vec::new();
    for (name, expected) in vectors {
        // Read bytes and convert without any normalization: the BOM and CRLF
        // fixtures exist to test that those bytes reach the parser unchanged.
        let bytes = std::fs::read(dir.join(name)).expect("fixture is readable");
        let yaml = String::from_utf8(bytes).expect("fixture is UTF-8");
        let got = canonical_digest(&yaml);
        match (expected.get("digest"), expected.get("error")) {
            (Some(want), None) => {
                digests += 1;
                let want = want.as_str().expect("digest is a string");
                match got {
                    Ok(d) if d.to_string() == want => {}
                    Ok(d) => failures.push(format!("{name}: got {d}, server {want}")),
                    Err(e) => failures.push(format!("{name}: refused ({e}), server {want}")),
                }
            }
            (None, Some(msg)) => {
                refusals += 1;
                match got {
                    Err(IdError::BadContent(_)) => {}
                    Err(e) => failures.push(format!("{name}: wrong error class {e:?}")),
                    Ok(d) => failures.push(format!("{name}: got {d}, server refused: {msg}")),
                }
            }
            _ => panic!("{name}: a vector must have exactly one of `digest` or `error`"),
        }
    }

    let total = vectors.len();
    let agreed = total - failures.len();
    println!(
        "canonical_digest parity: {agreed}/{total} server vectors agree \
         ({digests} digests, {refusals} refusals)"
    );
    assert!(
        failures.is_empty(),
        "disagreements:\n  {}",
        failures.join("\n  ")
    );
    assert_eq!(agreed, total, "100% parity is required");
}

/// The CRLF and BOM fixtures only test something while their bytes survive
/// checkout. `.gitattributes` marks the fixtures `-text`; this catches a checkout
/// (or an editor) that normalized them anyway, which the digest alone would not:
/// the parsed value is the same either way.
#[test]
fn line_ending_and_bom_fixtures_keep_their_bytes() {
    let dir = fixture_dir();
    let crlf = std::fs::read(dir.join("27_crlf_line_endings.yaml")).expect("fixture 27");
    assert!(
        crlf.windows(2).any(|w| w == b"\r\n"),
        "27_crlf_line_endings.yaml lost its CRLF line endings"
    );
    let bom = std::fs::read(dir.join("28_bom_prefix.yaml")).expect("fixture 28");
    assert!(
        bom.starts_with(&[0xEF, 0xBB, 0xBF]),
        "28_bom_prefix.yaml lost its UTF-8 BOM"
    );
}
