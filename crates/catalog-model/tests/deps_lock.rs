//! The `Lock` document (design/unified-catalog.md §2.6): golden canonical bytes
//! and digest, serde round trips, validated deserialization, the lock path and
//! the `LockVersion` facade.

use catalog_model::deps::{
    lock_path, Constraint, Lock, LockEntry, Pinned, UnresolvedDep, UnresolvedReason, LOCK_FORMAT,
    MAX_LOCK_CONTENT_BYTES,
};
use catalog_model::ids::{canonical_digest, CatalogPath, Digest, Revision};
use catalog_model::lifecycle::{Lifecycle, VersionMeta, MEDIA_TYPE_LOCK, MEDIA_TYPE_PLAYBOOK};
use catalog_model::typed::{content_sha256, LockVersion, ModelError};
use catalog_model::{Attribute, AttributeValue};
use serde_json::{json, Value};

fn p(s: &str) -> CatalogPath {
    CatalogPath::parse(s).unwrap()
}

fn pin(path: &str, n: u32, seed: &str) -> Pinned {
    Pinned {
        resource_type: "playbook".into(),
        path: p(path),
        revision: Revision::new(n).unwrap(),
        digest: Digest::sha256(seed.as_bytes()),
    }
}

/// The fixed fixture: root `muno/flows/main@3` depends on `muno/flows/child@1`
/// (by revision) and `system/tools/http@2` (by range), with one templated
/// dependency it cannot lock.
fn fixture() -> Lock {
    let root = pin("muno/flows/main", 3, "main");
    Lock {
        format: LOCK_FORMAT.into(),
        root: root.clone(),
        entries: vec![
            LockEntry {
                pin: pin("muno/flows/child", 1, "child"),
                required_by: vec![p("muno/flows/main")],
                constraint: Constraint::Revision(1),
            },
            LockEntry {
                pin: Pinned {
                    resource_type: "tool".into(),
                    ..pin("system/tools/http", 2, "http")
                },
                required_by: vec![p("muno/flows/main")],
                constraint: Constraint::Semver("^1.4".parse().unwrap()),
            },
            LockEntry {
                pin: root.clone(),
                required_by: vec![],
                constraint: Constraint::Any,
            },
        ],
        unresolvable: vec![UnresolvedDep {
            required_by: root,
            constraint: "{{ ctx.selected_playbook }}".into(),
            location: "workflow step \"s\", tool \"t1\"".into(),
            reason: UnresolvedReason::Templated,
        }],
        resolved_at: 1_700_000_000_000_000,
        resolver: "1.4.0".into(),
    }
}

const GOLDEN: &str = concat!(
    r#"{"entries":["#,
    r#"{"constraint":{"revision":1},"pin":{"digest":"sha256:CHILD","path":"muno/flows/child","resource_type":"playbook","revision":1},"required_by":["muno/flows/main"]},"#,
    r#"{"constraint":{"semver":"^1.4"},"pin":{"digest":"sha256:HTTP","path":"system/tools/http","resource_type":"tool","revision":2},"required_by":["muno/flows/main"]},"#,
    r#"{"constraint":"any","pin":{"digest":"sha256:MAIN","path":"muno/flows/main","resource_type":"playbook","revision":3},"required_by":[]}"#,
    r#"],"format":"noetl-lock/1","resolved_at":1700000000000000,"resolver":"1.4.0","#,
    r#""root":{"digest":"sha256:MAIN","path":"muno/flows/main","resource_type":"playbook","revision":3},"#,
    r#""unresolvable":[{"constraint":"{{ ctx.selected_playbook }}","location":"workflow step \"s\", tool \"t1\"","reason":"templated","required_by":{"digest":"sha256:MAIN","path":"muno/flows/main","resource_type":"playbook","revision":3}}]}"#
);

/// GOLDEN with the fixture's real digests filled in.
fn golden() -> String {
    GOLDEN
        .replace("sha256:CHILD", &Digest::sha256(b"child").to_string())
        .replace("sha256:HTTP", &Digest::sha256(b"http").to_string())
        .replace("sha256:MAIN", &Digest::sha256(b"main").to_string())
}

/// The digest of the golden bytes. ⚠ If this changes, every persisted lock's
/// identity changes: that is a format break, not a test update.
const GOLDEN_DIGEST: &str =
    "sha256:4bf7040ad61348b79c47eb3ea632ff9e34c672c8fecf33cbbd00c22b0a21db69";

#[test]
fn golden_canonical_bytes_and_digest() {
    let l = fixture();
    l.validate().unwrap();
    let bytes = l.to_canonical_json().unwrap();
    assert_eq!(bytes, golden());
    let digest = l.digest().unwrap();
    assert_eq!(digest, Digest::sha256(golden().as_bytes()));
    assert_eq!(digest.to_string(), GOLDEN_DIGEST);
    // Stable across calls and clones.
    assert_eq!(l.clone().digest().unwrap(), digest);
}

#[test]
fn canonical_json_round_trips_and_equals_serde() {
    let l = fixture();
    let bytes = l.to_canonical_json().unwrap();
    assert_eq!(Lock::from_canonical_json(&bytes).unwrap(), l);
    // Plain serde: both directions agree with the canonical form.
    let via_serde: Lock = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
    assert_eq!(via_serde, l);
    let pretty = serde_json::to_string_pretty(&l).unwrap();
    assert_eq!(serde_json::from_str::<Lock>(&pretty).unwrap(), l);
    // ... but the content decoder insists on canonical bytes.
    assert!(matches!(
        Lock::from_canonical_json(&pretty),
        Err(ModelError::Content(_))
    ));
}

#[test]
fn the_lock_digest_is_also_the_server_canonical_digest_of_its_content() {
    let l = fixture();
    let bytes = l.to_canonical_json().unwrap();
    assert_eq!(canonical_digest(&bytes).unwrap(), l.digest().unwrap());
}

#[test]
fn the_enum_wire_forms_are_pinned() {
    for (r, w) in [
        (UnresolvedReason::Templated, "\"templated\""),
        (UnresolvedReason::OptionalMissing, "\"optional_missing\""),
        (UnresolvedReason::RemotePeer, "\"remote_peer\""),
    ] {
        assert_eq!(serde_json::to_string(&r).unwrap(), w);
        assert_eq!(serde_json::from_str::<UnresolvedReason>(w).unwrap(), r);
    }
    assert!(serde_json::from_str::<UnresolvedReason>("\"Templated\"").is_err());
}

// ---------------------------------------------------------------------------
// Validated deserialization: every invariant refused on the way in
// ---------------------------------------------------------------------------

fn value() -> Value {
    serde_json::to_value(fixture()).unwrap()
}

fn refuses(v: Value, want: &str) {
    let e = serde_json::from_value::<Lock>(v.clone())
        .expect_err(&format!("must refuse ({want}): {v}"))
        .to_string();
    assert!(e.contains(want), "want '{want}', got: {e}");
}

#[test]
fn deserialization_accepts_the_fixture() {
    assert_eq!(serde_json::from_value::<Lock>(value()).unwrap(), fixture());
}

#[test]
fn deserialization_refuses_a_bad_format_resolver_or_timestamp() {
    let mut v = value();
    v["format"] = json!("noetl-lock/2");
    refuses(v, "is not 'noetl-lock/1'");
    let mut v = value();
    v["resolver"] = json!("latest");
    refuses(v, "resolver");
    let mut v = value();
    v["resolved_at"] = json!(-1);
    refuses(v, "negative");
}

#[test]
fn deserialization_refuses_unknown_and_missing_fields_at_every_level() {
    let mut v = value();
    v["extra"] = json!(1);
    refuses(v, "unknown field");
    let mut v = value();
    v["root"]["extra"] = json!(1);
    refuses(v, "unknown field");
    let mut v = value();
    v["entries"][0]["extra"] = json!(1);
    refuses(v, "unknown field");
    let mut v = value();
    v["entries"][0]["pin"]["extra"] = json!(1);
    refuses(v, "unknown field");
    let mut v = value();
    v["unresolvable"][0]["extra"] = json!(1);
    refuses(v, "unknown field");
    let mut v = value();
    v.as_object_mut().unwrap().remove("unresolvable");
    refuses(v, "missing field");
    let mut v = value();
    v["unresolvable"][0]["reason"] = json!("lost");
    refuses(v, "unknown variant");
}

#[test]
fn deserialization_refuses_ordering_violations() {
    // Root not last.
    let mut v = value();
    v["entries"].as_array_mut().unwrap().rotate_right(1);
    refuses(v, "the last entry pins");
    // Two dependencies swapped (ties are by path: child < system/…).
    let mut v = value();
    v["entries"].as_array_mut().unwrap().swap(0, 1);
    refuses(v, "canonical topological order");
    // required_by unsorted / duplicated.
    let mut v = value();
    v["entries"][0]["required_by"] = json!(["muno/flows/main", "muno/flows/main"]);
    refuses(v, "sorted and deduplicated");
    // unresolvable out of order.
    let mut v = value();
    let u = v["unresolvable"][0].clone();
    let mut u2 = u.clone();
    u2["location"] = json!("a earlier location");
    v["unresolvable"] = json!([u, u2]);
    refuses(v, "not sorted");
    // unresolvable duplicated.
    let mut v = value();
    let u = v["unresolvable"][0].clone();
    v["unresolvable"] = json!([u.clone(), u]);
    refuses(v, "not sorted");
}

#[test]
fn deserialization_refuses_structural_violations() {
    // Duplicate entry (same path and constraint).
    let mut v = value();
    let e0 = v["entries"][0].clone();
    v["entries"].as_array_mut().unwrap().insert(0, e0);
    refuses(v, "appears twice");
    // Two revisions of one path.
    let mut v = value();
    let mut e = v["entries"][0].clone();
    e["pin"]["revision"] = json!(2);
    e["constraint"] = json!("any");
    v["entries"].as_array_mut().unwrap().insert(1, e);
    refuses(v, "one revision per path");
    // A non-root entry nobody requires.
    let mut v = value();
    v["entries"][0]["required_by"] = json!([]);
    refuses(v, "nothing requires it");
    // required_by naming a path outside the lock.
    let mut v = value();
    v["entries"][0]["required_by"] = json!(["muno/flows/elsewhere"]);
    refuses(v, "not in the lock");
    // An entry requiring itself.
    let mut v = value();
    v["entries"][0]["required_by"] = json!(["muno/flows/child", "muno/flows/main"]);
    refuses(v, "requires itself");
    // A cycle in required_by.
    let mut v = value();
    v["entries"][0]["required_by"] = json!(["muno/flows/main", "system/tools/http"]);
    v["entries"][1]["required_by"] = json!(["muno/flows/child", "muno/flows/main"]);
    refuses(v, "required_by edges form a cycle");
    // The root entry has dependents.
    let mut v = value();
    v["entries"][2]["required_by"] = json!(["muno/flows/child"]);
    refuses(v, "root entry has a non-empty required_by");
    // Root and last entry disagree.
    let mut v = value();
    v["root"]["revision"] = json!(4);
    refuses(v, "the last entry pins");
    // Empty entries.
    let mut v = value();
    v["entries"] = json!([]);
    refuses(v, "at least its root entry");
    // unresolvable required_by not pinned by the lock.
    let mut v = value();
    v["unresolvable"][0]["required_by"]["revision"] = json!(9);
    refuses(v, "not a version pinned by this lock");
    let mut v = value();
    v["unresolvable"][0]["constraint"] = json!("");
    refuses(v, "has no text");
}

#[test]
fn deserialization_refuses_pins_and_constraints_that_disagree() {
    let mut v = value();
    v["entries"][0]["pin"]["revision"] = json!(0);
    refuses(v, "not a positive number");
    let mut v = value();
    v["entries"][0]["constraint"] = json!({"revision": 2});
    refuses(v, "cannot have selected");
    let mut v = value();
    v["entries"][0]["constraint"] = json!({"digest": Digest::sha256(b"other").to_string()});
    refuses(v, "cannot have selected");
    let mut v = value();
    v["entries"][0]["constraint"] = json!({"tag": "Bad Tag"});
    refuses(v, "invalid tag name");
    let mut v = value();
    v["entries"][0]["pin"]["resource_type"] = json!("Playbook");
    refuses(v, "resource type");
    let mut v = value();
    v["root"]["digest"] = json!("sha256:XYZ");
    refuses(v, "invalid digest");
}

#[test]
fn oversized_content_is_refused_before_parsing() {
    let big = "x".repeat(MAX_LOCK_CONTENT_BYTES + 1);
    let e = Lock::from_canonical_json(&big).unwrap_err().to_string();
    assert!(e.contains("the cap is"), "{e}");
}

#[test]
fn encoders_refuse_an_invalid_lock() {
    let mut l = fixture();
    l.entries.swap(0, 1);
    assert!(l.to_canonical_json().is_err());
    assert!(l.digest().is_err());
}

// ---------------------------------------------------------------------------
// build, path
// ---------------------------------------------------------------------------

#[test]
fn build_canonicalizes_order_and_merges_duplicates() {
    let f = fixture();
    let mut entries = f.entries.clone();
    entries.reverse();
    // Split one entry's required_by across a duplicate.
    let mut dup = entries[2].clone();
    dup.required_by = vec![p("muno/flows/main")];
    entries.push(dup);
    let mut unresolvable = f.unresolvable.clone();
    unresolvable.push(unresolvable[0].clone());
    let l = Lock::build(f.root.clone(), entries, unresolvable, f.resolved_at).unwrap();
    assert_eq!(l.entries, f.entries);
    assert_eq!(l.unresolvable, f.unresolvable);
    assert_eq!(l.resolver, catalog_model::MODEL_VERSION);
    // Two pins under one (path, constraint) cannot be merged.
    let mut entries = f.entries.clone();
    let mut other = entries[0].clone();
    other.pin.revision = Revision::new(2).unwrap();
    other.constraint = Constraint::Revision(1);
    entries.push(other);
    assert!(Lock::build(f.root.clone(), entries, vec![], 0).is_err());
}

#[test]
fn the_lock_path_is_the_root_path_under_the_locks_segment() {
    assert_eq!(
        lock_path(&p("muno/flows/a")).unwrap(),
        p("muno/locks/flows/a")
    );
    assert_eq!(
        lock_path(&p("system/orchestrate")).unwrap(),
        p("system/locks/orchestrate")
    );
    assert_eq!(fixture().path().unwrap(), p("muno/locks/flows/main"));
    // A root path near the limit has no lock path.
    let long = format!("ns/{}", "a".repeat(catalog_model::ids::MAX_PATH_BYTES - 3));
    assert!(lock_path(&p(&long)).is_err());
}

// ---------------------------------------------------------------------------
// LockVersion facade
// ---------------------------------------------------------------------------

fn version() -> LockVersion {
    let lock = fixture();
    let meta = VersionMeta::new(lock.digest().unwrap(), MEDIA_TYPE_LOCK);
    LockVersion {
        revision: Revision::new(1).unwrap(),
        meta: Some(meta),
        lifecycle: Some(Lifecycle::Published),
        lock,
    }
}

#[test]
fn facade_round_trips_and_its_sha_is_the_lock_digest() {
    let v = version();
    let parts = v.to_parts().unwrap();
    assert_eq!(parts.entity.resource_type, "lock");
    assert_eq!(parts.entity.path, "muno/locks/flows/main");
    assert_eq!(parts.entity.content.as_deref(), Some(golden().as_str()));
    assert_eq!(
        parts.entity.content_sha256,
        v.lock.digest().unwrap().hex().to_string()
    );
    assert_eq!(parts.entity.content_sha256, content_sha256(&golden()));
    assert!(parts.relations.is_empty());
    let names: Vec<&str> = parts.attributes.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "sys.lock.root",
            "sys.lock.root_digest",
            "sys.lock.entries",
            "sys.lock.unresolvable",
            "sys.lock.complete"
        ]
    );
    assert_eq!(LockVersion::from_parts(&parts).unwrap(), v);
    // No meta/lifecycle is fine too.
    let bare = LockVersion {
        meta: None,
        lifecycle: None,
        ..v
    };
    assert_eq!(
        LockVersion::from_parts(&bare.to_parts().unwrap()).unwrap(),
        bare
    );
}

#[test]
fn facade_refuses_inconsistent_parts() {
    let v = version();
    // Wrong path.
    let mut parts = v.to_parts().unwrap();
    parts.entity.path = "muno/locks/other".into();
    assert!(LockVersion::from_parts(&parts).is_err());
    // Wrong resource type.
    let mut parts = v.to_parts().unwrap();
    parts.entity.resource_type = "bundle".into();
    assert!(matches!(
        LockVersion::from_parts(&parts),
        Err(ModelError::WrongResourceType { .. })
    ));
    // A tampered derived attribute.
    let mut parts = v.to_parts().unwrap();
    parts.attributes[2] = Attribute::new(0, "sys.lock.entries", AttributeValue::Integer(9));
    assert!(matches!(
        LockVersion::from_parts(&parts),
        Err(ModelError::DerivedAttribute { .. })
    ));
    // Non-canonical content (sha updated to match, so only the encoding is wrong).
    let mut parts = v.to_parts().unwrap();
    let pretty = serde_json::to_string_pretty(&v.lock).unwrap();
    parts.entity.content_sha256 = content_sha256(&pretty);
    parts.entity.content = Some(pretty);
    assert!(LockVersion::from_parts(&parts).is_err());
    // meta with the wrong media type or digest.
    let mut bad = version();
    bad.meta.as_mut().unwrap().media_type = MEDIA_TYPE_PLAYBOOK.into();
    assert!(bad.to_parts().is_err());
    let mut bad = version();
    bad.meta.as_mut().unwrap().canonical_digest = Digest::sha256(b"other");
    assert!(bad.to_parts().is_err());
}
