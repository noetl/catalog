//! **Characterization tests for known gaps** (`design/unified-catalog.md` §7, roadmap
//! row 2).
//!
//! ⚠ The `gap_*` tests assert **current behavior, which is wrong**. They are deliberately
//! not `#[ignore]`d: each one pins today's answer so that the PR that fixes the gap has to
//! flip it on purpose, in the same diff, rather than change the behavior silently. When
//! one of these fails, read the comment on it before "fixing" the test.
//!
//! Remaining gaps in this file: `gap_cross_type_same_path_is_listed_under_both_types_and_merges`
//! (flipped by PR 10). Flipped so far: the version-overwrite gap, now
//! `immutability_refuses_different_content_at_same_path_and_version` (PR 9).

use catalog_model::Entity;
use catalog_store::{CatalogStore, StoreConfig};

fn store() -> (CatalogStore, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let s = CatalogStore::open(&StoreConfig::new(dir.path())).expect("open");
    (s, dir)
}

fn entity(resource_type: &str, path: &str, version: u32, content: &str) -> Entity {
    Entity {
        resource_type: resource_type.into(),
        path: path.into(),
        version,
        entity_id: 1,
        content: Some(content.into()),
        content_sha256: format!("{:064}", content.len()),
        archived_at: None,
    }
}

/// **Fixed by PR 9 ("Enforce version immutability"); formerly
/// `gap_overwrite_same_path_and_version_replaces_content`.** Re-registering the same
/// `(path, version)` with a different `content_sha256` is refused with `already exists:`,
/// and `path@1` still resolves to the original content.
///
/// Before PR 9 the second registration was accepted, appended a fresh op, and replaced
/// what `path@1` resolved to. The full immutability matrix (same-hash replay, archived
/// versions, reopen, the v1.0.1 fixture) is in `tests/version_immutability.rs`.
#[test]
fn immutability_refuses_different_content_at_same_path_and_version() {
    let (mut s, _d) = store();
    let path = "gap/playbooks/mutable";

    s.register(entity("playbook", path, 1, "original"))
        .expect("first register");
    let err = s
        .register(entity("playbook", path, 1, "replacement content"))
        .expect_err("a different content_sha256 at an existing (path, version) is refused");
    let msg = err.to_string();
    assert!(msg.starts_with("already exists:"), "{msg}");
    assert!(
        msg.contains(path) && msg.contains("version 1"),
        "names path and version: {msg}"
    );
    assert!(
        !msg.contains("replacement content"),
        "never echoes content: {msg}"
    );

    let versions = s.versions(path).expect("versions");
    assert_eq!(versions.len(), 1, "still one version");
    assert_eq!(versions[0].version, 1);
    assert_eq!(
        versions[0].content.as_deref(),
        Some("original"),
        "path@1 still resolves to the first registration's content"
    );
    assert_eq!(
        s.latest(path)
            .expect("latest")
            .and_then(|e| e.content)
            .as_deref(),
        Some("original")
    );
}

/// **Gap: one path can live under several resource types.** The forward key is the
/// path alone, so registering `path@1` as a `playbook` and then `path@2` as a
/// `credential` is accepted: the path is listed under both types, and the two
/// registrations share one version history whose latest is the credential.
///
/// The credential is deliberately a *new* version (`@2`, distinct content), so the only
/// rule this test trips is one-type-per-path; version immutability (PR 9) does not
/// apply and must not flip it.
///
/// FLIPPED BY PR 10 ("One resource type per path"): the second registration must be
/// refused because the path is already recorded under another type.
#[test]
fn gap_cross_type_same_path_is_listed_under_both_types_and_merges() {
    let (mut s, _d) = store();
    let path = "gap/shared/path";

    s.register(entity("playbook", path, 1, "as a playbook"))
        .expect("register as playbook");
    s.register(entity("credential", path, 2, "as a credential"))
        .expect("CURRENT BEHAVIOR: the same path under a second type is accepted");

    // Co-existence: the type indexes list the path under both types.
    assert_eq!(
        s.resources_of_type("playbook").expect("playbooks"),
        vec![path.to_string()],
        "CURRENT BEHAVIOR: still listed as a playbook"
    );
    assert_eq!(
        s.resources_of_type("credential").expect("credentials"),
        vec![path.to_string()],
        "CURRENT BEHAVIOR: also listed as a credential"
    );

    // Merge: the forward history is keyed by path, so both types share one version
    // history: the playbook is @1, the credential is @2.
    let versions = s.versions(path).expect("versions");
    assert_eq!(
        versions.len(),
        2,
        "one merged version history for both types"
    );
    assert_eq!(versions[0].version, 1);
    assert_eq!(versions[0].resource_type, "playbook");
    assert_eq!(versions[1].version, 2);
    assert_eq!(versions[1].resource_type, "credential");

    // CURRENT BEHAVIOR: the path's latest is the credential, a different type from @1.
    let latest = s.latest(path).expect("latest").expect("a latest version");
    assert_eq!(latest.version, 2);
    assert_eq!(latest.resource_type, "credential");
    assert_eq!(latest.content.as_deref(), Some("as a credential"));
}
