//! **`catalog ingest --source bundle:<file> --namespace <ns>`, the real binary**
//! (roadmap PR 18).
//!
//! * a trusted signed bundle ingests, reading `CATALOG_TRUST_CONFIG` from the
//!   child process's environment (the test process's own environment is never
//!   mutated);
//! * no trust config, a tampered bundle, or a missing `--namespace` exits
//!   **non-zero** and writes nothing — not even the store directory;
//! * `dir:` ingest is unchanged and never consults the trust config.

mod common;

use std::path::Path;
use std::process::{Command, Output};

use catalog_ingest::bundle::TRUST_CONFIG_ENV;
use common::*;

fn catalog(args: &[&str], trust: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_catalog"));
    cmd.args(args).env_remove(TRUST_CONFIG_ENV);
    if let Some(t) = trust {
        cmd.env(TRUST_CONFIG_ENV, t);
    }
    cmd.output().expect("run catalog")
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn a_trusted_signed_bundle_ingests_and_refusals_exit_non_zero() {
    let dir = tempfile::tempdir().expect("td");
    let key = Key::test();
    let fx = Fixture::demo();
    let signed = dir.path().join("demo.noetl");
    std::fs::write(&signed, fx.signed(&key)).expect("write bundle");
    let trust = dir.path().join("trust.json");
    std::fs::write(
        &trust,
        config_json(
            vec![key_entry(NS, &key, active())],
            vec![policy(NS, trusted_mode(&[&key.id]))],
        ),
    )
    .expect("write trust");
    let source = format!("bundle:{}", signed.display());

    // No trust config: refused, non-zero, and the store is never created.
    let refused_store = dir.path().join("refused-store");
    let rs = refused_store.display().to_string();
    let out = catalog(
        &[
            "ingest",
            "--store",
            &rs,
            "--source",
            &source,
            "--namespace",
            NS,
        ],
        None,
    );
    assert!(!out.status.success(), "{}", text(&out));
    assert!(
        text(&out).contains("trust configuration unavailable"),
        "{}",
        text(&out)
    );
    assert!(
        !refused_store.exists(),
        "a refused bundle created the store"
    );

    // Missing --namespace.
    let out = catalog(
        &["ingest", "--store", &rs, "--source", &source],
        Some(&trust),
    );
    assert!(!out.status.success());
    assert!(text(&out).contains("--namespace"), "{}", text(&out));

    // A tampered bundle (one member byte) under the right trust config.
    let mut tampered_fx = fx.clone();
    tampered_fx
        .files
        .get_mut("src/entry.yaml")
        .unwrap()
        .push(b'\n');
    let tampered = dir.path().join("tampered.noetl");
    let m = fx.manifest_bytes();
    std::fs::write(
        &tampered,
        tampered_fx.with_signature(&m, key.sign_manifest(&m)),
    )
    .expect("write tampered");
    let ts = format!("bundle:{}", tampered.display());
    let out = catalog(
        &["ingest", "--store", &rs, "--source", &ts, "--namespace", NS],
        Some(&trust),
    );
    assert!(!out.status.success(), "{}", text(&out));
    assert!(text(&out).contains("digest mismatch"), "{}", text(&out));
    assert!(!refused_store.exists());

    // The trusted signed bundle ingests.
    let store = dir.path().join("store");
    let ss = store.display().to_string();
    let out = catalog(
        &[
            "ingest",
            "--store",
            &ss,
            "--source",
            &source,
            "--namespace",
            NS,
        ],
        Some(&trust),
    );
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    assert!(t.contains("registered=2"), "{t}");
    assert!(t.contains(&format!("publisher={}", key.id)), "{t}");
    assert!(t.contains("lock_persisted=false"), "{t}");
    assert!(t.contains("demo/entry@1"), "{t}");

    let out = catalog(
        &["show", "--store", &ss, "--path", "demo/bundles/demo_entry"],
        None,
    );
    assert!(out.status.success());
    assert!(text(&out).contains("type=bundle"), "{}", text(&out));
}

#[test]
fn dir_ingest_is_unchanged_and_ignores_the_trust_config() {
    let dir = tempfile::tempdir().expect("td");
    let garbage = dir.path().join("garbage.json");
    std::fs::write(&garbage, b"not json").expect("write");
    let input = fixtures_dir().join("cli_input");
    let store = dir.path().join("store");
    let (ss, is) = (store.display().to_string(), input.display().to_string());
    let out = catalog(&["ingest", "--store", &ss, "--source", &is], Some(&garbage));
    let t = text(&out);
    assert!(out.status.success(), "{t}");
    assert!(t.contains("scanned=2 registered=2"), "{t}");
    assert!(
        !t.contains("trust"),
        "dir: ingest must not consult the trust config: {t}"
    );

    // `--namespace` belongs to bundle: sources only.
    let out = catalog(
        &["ingest", "--store", &ss, "--source", &is, "--namespace", NS],
        None,
    );
    assert!(!out.status.success());
}
