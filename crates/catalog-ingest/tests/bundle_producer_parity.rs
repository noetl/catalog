//! **Producer parity with the real noetl CLI** (roadmap PR 18).
//!
//! `tests/bundle_fixtures/cli_unsigned.noetl` is produced by the installed noetl CLI
//! (`noetl compile cli_input/entry.yaml -o cli_unsigned.noetl`; provenance in
//! `tests/bundle_fixtures/README.md`), never by this repo. When it is present:
//!
//! 1. the catalog's reader accepts it, and it ingests (unsigned, under `Open`);
//! 2. the test builder (`common`, a port of the CLI writer) produces **byte-identical**
//!    bytes from `cli_input/` — so every other test's in-memory bundles are the
//!    producer's format, not a format the reader merely agrees with itself about.
//!
//! When it is absent, each check prints a notice and passes vacuously; the
//! self-consistency checks below always run.

mod common;

use catalog_ingest::bundle;
use common::*;

fn cli_fixture() -> Option<Vec<u8>> {
    let path = fixtures_dir().join("cli_unsigned.noetl");
    match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(_) => {
            println!(
                "NOTICE: {} is absent; CLI producer parity is NOT checked in this run",
                path.display()
            );
            None
        }
    }
}

#[test]
fn the_cli_produced_bundle_reads_and_ingests_under_open() {
    let Some(bytes) = cli_fixture() else {
        return;
    };
    let v = bundle::verify_bundle(&bytes, NS, &open_trust()).expect("the CLI bundle verifies");
    assert!(v.signer().is_none(), "cli_unsigned.noetl must be unsigned");
    assert_eq!(v.manifest().entry, "src/entry.yaml");
    let paths: Vec<&str> = v.members().iter().map(|m| m.path.as_str()).collect();
    assert_eq!(paths, ["demo/child", "demo/entry"]);

    let dir = tempfile::tempdir().expect("td");
    let mut store = open_store(dir.path(), false);
    let report = bundle::ingest_bundle(&mut store, &bytes, NS, &open_trust(), AT).expect("ingest");
    assert_eq!(report.registered, 2);
    assert_eq!(report.bundle_path.as_str(), "demo/bundles/demo_entry");
    report.lock.validate().expect("lock");
}

#[test]
fn the_test_builder_is_byte_identical_to_the_cli() {
    let Some(cli) = cli_fixture() else {
        return;
    };
    let v = bundle::verify_bundle(&cli, NS, &open_trust()).expect("the CLI bundle verifies");
    let mut fx = Fixture::demo();
    // Only the producer's own version stamps come from the CLI file; everything else
    // (names, version, entry, digests, children, capabilities, files) is computed
    // from `cli_input/` by the builder.
    fx.manifest.noetl = v.manifest().noetl.clone();
    assert_eq!(
        &fx.manifest,
        v.manifest(),
        "the builder's manifest differs from the CLI's"
    );
    let ours = fx.unsigned();
    assert_eq!(
        String::from_utf8_lossy(&fx.manifest_bytes()),
        String::from_utf8_lossy(&cli[512..512 + fx.manifest_bytes().len()]),
        "manifest serialization differs from the CLI's"
    );
    assert_eq!(ours.len(), cli.len(), "archive length differs");
    assert!(
        ours == cli,
        "the builder's archive is not byte-identical to the CLI's"
    );
}

#[test]
fn the_builder_output_reads_back_and_is_deterministic() {
    let fx = Fixture::demo();
    assert_eq!(fx.unsigned(), Fixture::demo().unsigned());
    let key = Key::test();
    // Deterministic signing (the CLI signs with `sign_deterministic`).
    assert_eq!(fx.signed(&key), fx.signed(&key));
    let v = bundle::verify_bundle(&fx.unsigned(), NS, &open_trust()).expect("unsigned");
    assert_eq!(v.manifest(), &fx.manifest);
    let s = bundle::verify_bundle(&fx.signed(&key), NS, &trusted_trust(&key)).expect("signed");
    assert_eq!(
        s.manifest_digest(),
        v.manifest_digest(),
        "signing does not change the id"
    );
}
