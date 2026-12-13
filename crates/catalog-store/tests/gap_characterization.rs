//! **Characterization tests for known gaps** (`design/unified-catalog.md` §7, roadmap
//! row 2).
//!
//! ⚠ The `gap_*` tests assert **current behavior, which is wrong**. They are deliberately
//! not `#[ignore]`d: each one pins today's answer so that the PR that fixes the gap has to
//! flip it on purpose, in the same diff, rather than change the behavior silently. When
//! one of these fails, read the comment on it before "fixing" the test.
//!
//! No store gaps remain in this file. Flipped so far: the version-overwrite gap, now
//! `immutability_refuses_different_content_at_same_path_and_version` (PR 9), and the
//! cross-type gap (`gap_cross_type_same_path_is_listed_under_both_types_and_merges`), now
//! `one_type_per_path_refuses_a_second_type_on_the_same_path` (PR 10). The remaining
//! `gap_*` tests live in `catalog-api` and `catalog-extract`.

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
        meta: None,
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

/// **Fixed by PR 10 ("One resource type per path"); formerly
/// `gap_cross_type_same_path_is_listed_under_both_types_and_merges`.** Registering
/// `path@1` as a `playbook` and then `path@2` as a `credential` is refused with
/// `already exists:` naming the path and both types: the path stays listed only as a
/// playbook, and its version history holds only the playbook `@1`.
///
/// Before PR 10 the second registration was accepted: the path was listed under both
/// types and the two shared one version history whose latest was the credential. The
/// credential is deliberately a *new* version (`@2`, distinct content), so the rule this
/// trips is one-type-per-path, not version immutability. The full matrix (archived
/// paths, reopen, `register_from_source`, the v1.0.1 fixture, legacy mixed paths) is in
/// `tests/one_type_per_path.rs`.
#[test]
fn one_type_per_path_refuses_a_second_type_on_the_same_path() {
    let (mut s, _d) = store();
    let path = "gap/shared/path";

    s.register(entity("playbook", path, 1, "as a playbook"))
        .expect("register as playbook");
    let err = s
        .register(entity("credential", path, 2, "as a credential"))
        .expect_err("the same path under a second type is refused");
    let msg = err.to_string();
    assert!(msg.starts_with("already exists:"), "{msg}");
    assert!(
        msg.contains(path) && msg.contains("playbook") && msg.contains("credential"),
        "names the path, the recorded and the requested type: {msg}"
    );
    assert!(
        !msg.contains("as a credential"),
        "never echoes content: {msg}"
    );

    assert_eq!(
        s.resources_of_type("playbook").expect("playbooks"),
        vec![path.to_string()],
        "still listed as a playbook"
    );
    assert!(
        s.resources_of_type("credential")
            .expect("credentials")
            .is_empty(),
        "never listed as a credential"
    );

    let versions = s.versions(path).expect("versions");
    assert_eq!(versions.len(), 1, "only the playbook version is recorded");
    assert_eq!(versions[0].version, 1);
    assert_eq!(versions[0].resource_type, "playbook");

    let latest = s.latest(path).expect("latest").expect("a latest version");
    assert_eq!(latest.version, 1);
    assert_eq!(latest.resource_type, "playbook");
    assert_eq!(latest.content.as_deref(), Some("as a playbook"));
}
