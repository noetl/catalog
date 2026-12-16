//! Every `SkipReason` arm must have a pinned metric label, and every pinned label must
//! be reachable from a real skip.
//!
//! # Why this guard exists
//!
//! `metrics::SKIP_REASONS` is a hand-written array that mirrors the `SkipReason` enum.
//! Two copies of one list drift — that is the defect that broke both planner harnesses
//! in `noetl/travel` (eight bindings added to a playbook, never added to the harnesses,
//! `NameError` on every run, nothing watching). `record_skip` **drops** an unrecognised
//! reason rather than creating an unpinned series, which is the safe direction but a
//! silent one: a new arm would simply never be counted.
//!
//! So this asserts both directions, and counts what it checked.

use catalog_ingest::{ingest, SkipReason, Source};
use catalog_store::{metrics, CatalogStore, StoreConfig};

/// The label `record_skip` is called with for each arm — mirrors `lib.rs`.
fn label_of(r: &SkipReason) -> &'static str {
    match r {
        SkipReason::Unparseable(_) => "unparseable",
        SkipReason::NoKind => "no_kind",
        SkipReason::NoMetadataPath => "no_metadata_path",
        SkipReason::TypeConflict { .. } => "type_conflict",
        SkipReason::DuplicatePath { .. } => "duplicate_path",
    }
}

/// ⚠⚠ The metrics registry is a **process global**, and `cargo test` does **not**
/// serialise tests. Any test that increments it perturbs any test that measures it, so
/// every test in this file that touches the counters takes this lock.
///
/// This is not hypothetical and not foresight — it is a failure that reached CI. The
/// delta-measuring test read `scanned=+6` for a run that scanned **3**, because the
/// reachability test below ingests concurrently. It passed locally and failed in CI,
/// which is the ordinary way a race announces itself: local timing hid it.
///
/// ⚠ The hazard was already documented in `metrics_pinned_and_moving.rs` — and then
/// violated by the very next test added, in a different file. A warning in one file does
/// not protect another.
static COUNTERS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn write(root: &std::path::Path, rel: &str, body: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).expect("mkdir");
    std::fs::write(p, body).expect("write");
}

#[test]
fn every_skip_reason_arm_is_pinned_and_every_pin_is_reachable() {
    // One instance of every arm. If a new arm is added to `SkipReason`, `label_of`
    // above stops compiling — the match is exhaustive — which is the loudest possible
    // reminder, and better than a runtime check that can be skipped.
    let all = [
        SkipReason::Unparseable("x".into()),
        SkipReason::NoKind,
        SkipReason::NoMetadataPath,
        SkipReason::TypeConflict {
            path: "a/b".into(),
            requested: "credential".into(),
            recorded: vec!["playbook".into()],
            origin: "x.yaml".into(),
        },
        SkipReason::DuplicatePath {
            path: "a/b".into(),
            first: "a.yaml".into(),
            origin: "b.yaml".into(),
        },
    ];
    println!(
        "SkipReason arms: {}   pinned labels: {}",
        all.len(),
        metrics::SKIP_REASONS.len()
    );
    assert_eq!(
        all.len(),
        metrics::SKIP_REASONS.len(),
        "the enum and the pinned label list have different lengths — one has drifted"
    );

    // Direction 1: every arm's label is pinned.
    for r in &all {
        let l = label_of(r);
        assert!(
            metrics::SKIP_REASONS.contains(&l),
            "SkipReason arm {r:?} maps to label {l:?}, which is NOT in SKIP_REASONS, so \
             record_skip will silently drop it and the reason will never be counted"
        );
    }

    // Direction 2: every pinned label is produced by some arm.
    let produced: Vec<&str> = all.iter().map(label_of).collect();
    for l in metrics::SKIP_REASONS {
        assert!(
            produced.contains(&l),
            "pinned label {l:?} is produced by no SkipReason arm — it would read 0 forever"
        );
    }
}

/// ⚠⚠ Direction 2 above checks the arm EXISTS, not that `ingest` can PRODUCE it — which
/// is existence-vs-reachability inside my own guard. It passed while
/// `SkipReason::UnknownKind` had become unconstructible after the allowlist was removed:
/// a hand-built list of arms proves nothing about the code path.
///
/// This drives a real ingestion that triggers every reason, so a reason no document can
/// cause fails here.
#[test]
fn every_pinned_reason_is_reachable_from_a_real_ingestion() {
    // Held because this ingests, which increments the shared registry.
    let _guard = COUNTERS.lock().expect("counter lock");
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    // One document per skip reason, and nothing else.
    write(
        &src,
        "pb/unparseable.yaml",
        "kind: Playbook\n  bad: [unclosed\n",
    );
    write(&src, "pb/no_kind.yaml", "metadata:\n  path: a/b\n");
    write(
        &src,
        "pb/no_path.yaml",
        "kind: Playbook\nmetadata:\n  name: x\n",
    );

    // `type_conflict` (PR 10) needs recorded state: register `conflict/pb` as a
    // playbook once, then declare the same path under another kind. (A changed file at
    // an unchanged `metadata.version` is no longer a skip — PR 16 removed
    // `version_conflict` — it is the path's next revision.)
    write(
        &src,
        "pb/conflict.yaml",
        "kind: Playbook\nmetadata:\n  path: conflict/pb\n",
    );
    let mut store = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    let seed = ingest(&mut store, &Source::Dir(src.clone()), "pb", 1).expect("seed ingest");
    assert_eq!(seed.registered, 1, "{}", seed.summary());
    std::fs::remove_file(src.join("pb/conflict.yaml")).expect("rm");
    write(
        &src,
        "pb/type_conflict.yaml",
        "kind: Credential\nmetadata:\n  path: conflict/pb\n  version: 2\n",
    );
    // `duplicate_path` (PR 16): two files of one kind declaring one path in a single
    // run. The first in scan order registers; the second is the skip.
    write(
        &src,
        "pb/dup_a.yaml",
        "kind: Playbook\nmetadata:\n  path: dup/pb\n",
    );
    write(
        &src,
        "pb/dup_b.yaml",
        "kind: Playbook\nmetadata:\n  path: dup/pb\n  name: other\n",
    );
    let res = ingest(&mut store, &Source::Dir(src), "pb", 2).expect("ingest");
    println!("{}", res.summary());
    assert!(res.accounts_for_every_file());
    assert_eq!(res.registered, 1, "only dup_a registers");

    let produced: std::collections::BTreeSet<&str> =
        res.skipped.iter().map(|(_, r)| label_of(r)).collect();
    println!("reasons a real ingestion produced: {produced:?}");
    assert_eq!(
        res.scanned, 6,
        "the fixture must contain exactly one skipped document per reason, plus dup_a"
    );
    for l in metrics::SKIP_REASONS {
        assert!(
            produced.contains(&l),
            "pinned reason {l:?} cannot be produced by ANY document — it is an inert \
             series that will read 0 forever"
        );
    }
    assert_eq!(produced.len(), metrics::SKIP_REASONS.len());
}

/// An end-to-end check that a real ingestion moves the real counters, so the wiring
/// between `ingest` and `record_*` is exercised rather than assumed.
#[test]
fn a_real_ingestion_moves_the_counters() {
    // Held because this MEASURES deltas on the shared registry.
    let _guard = COUNTERS.lock().expect("counter lock");
    metrics::init();
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src");
    write(
        &src,
        "pb/ok.yaml",
        "kind: Playbook\nmetadata:\n  path: a/b\n",
    );
    write(&src, "pb/broken.yaml", "kind: Playbook\n  bad: [unclosed\n");
    write(&src, "pb/nokind.yaml", "metadata:\n  path: c/d\n");

    let mut store = CatalogStore::open(&StoreConfig::new(dir.path().join("store"))).expect("open");
    let before = metrics::render();
    let res = ingest(&mut store, &Source::Dir(src), "pb", 1).expect("ingest");
    let after = metrics::render();

    println!("{}", res.summary());
    assert_eq!(res.scanned, 3);
    assert_eq!(res.registered, 1);
    assert_eq!(res.skipped.len(), 2);

    // ⚠ Compare before/after rather than asserting an absolute, because the registry is
    // a process global and another test in this binary may have already incremented it.
    // An absolute assertion here would pass or fail on test ORDER.
    let val = |text: &str, series: &str| -> u64 {
        text.lines()
            .find(|l| l.starts_with(series))
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
            .unwrap_or(0)
    };
    let d = |s: &str| val(&after, s) - val(&before, s);
    println!(
        "deltas: scanned=+{} registered=+{} skipped=+{}",
        d("catalog_ingest_total{outcome=\"scanned\"}"),
        d("catalog_ingest_total{outcome=\"registered\"}"),
        d("catalog_ingest_total{outcome=\"skipped\"}")
    );
    assert_eq!(d("catalog_ingest_total{outcome=\"scanned\"}"), 3);
    assert_eq!(d("catalog_ingest_total{outcome=\"registered\"}"), 1);
    assert_eq!(d("catalog_ingest_total{outcome=\"skipped\"}"), 2);
    assert_eq!(d("catalog_ingest_skipped_total{reason=\"unparseable\"}"), 1);
    assert_eq!(d("catalog_ingest_skipped_total{reason=\"no_kind\"}"), 1);
}
