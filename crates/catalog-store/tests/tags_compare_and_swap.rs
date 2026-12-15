//! **Tags with compare-and-swap** (design/unified-catalog.md §2.1, §2.2, §3.2, §3.3,
//! §3.4; roadmap PR 13): the CAS matrix, full-set reverse lookup (set equality),
//! history, target validation, tag-name and actor refusals, the v2 gate, the reserved
//! `sys.` namespace, reopen durability, `tick()` non-interference and the v1.0.1
//! fixture.
//!
//! Forged actor-less rows and the crash between a tag's forward and reverse rows are
//! simulated in `src/store.rs`'s unit tests (they need the private c3 append point).

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{
    Attribute, AttributeValue, CatalogError, Entity, EntityRef, Lifecycle, Provenance,
    PublishRequest, Relation, RelationKind, ResourceType, TagChange, TagHistoryEntry, TaggedPath,
};
use catalog_store::{CatalogStore, StoreConfig};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const ACTOR: &str = "token:publish";

fn open(root: &Path, v2: Option<bool>) -> CatalogStore {
    let cfg = StoreConfig::new(root);
    let cfg = match v2 {
        Some(on) => cfg.with_v2_writes(on),
        None => cfg,
    };
    CatalogStore::open(&cfg).expect("open")
}

fn entity(path: &str, version: u32) -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: path.into(),
        version,
        entity_id: 100 + i64::from(version),
        content: None,
        content_sha256: format!("{version:064}"),
        archived_at: None,
        meta: None,
    }
}

fn register(s: &mut CatalogStore, path: &str, revisions: u32) {
    for v in 1..=revisions {
        s.register(entity(path, v)).expect("register");
    }
}

/// One probe write per dataset; returns each probe's first sequence.
#[derive(Debug, Clone, Copy)]
struct Seqs([u64; 4]);

fn probes(s: &mut CatalogStore, n: &mut u32) -> Seqs {
    *n += 1;
    let p = format!("probe/{n}");
    Seqs([
        s.register(entity(&p, 1)).expect("c1"),
        s.assert_relation(Relation::new(
            EntityRef::pinned("playbook", &p, 1),
            EntityRef::latest("playbook", "probe/target"),
            RelationKind::Invokes,
            Provenance::Declared,
        ))
        .expect("c2"),
        s.set_attribute(
            &p,
            Attribute::new(1, "labels.probe", AttributeValue::Text("p".into())),
        )
        .expect("c3"),
        s.declare_type(ResourceType::new(format!("probe{n}"), false, true))
            .expect("c4"),
    ])
}

/// Every dataset advanced by exactly one probe's width (2): nothing else appended.
fn assert_nothing_appended(before: Seqs, after: Seqs, what: &str) {
    for (i, ds) in ["c1", "c2", "c3", "c4"].iter().enumerate() {
        assert_eq!(
            after.0[i] - before.0[i],
            2,
            "{what}: {ds} must have no row appended"
        );
    }
}

/// c3 advanced by exactly `rows` beyond one probe; c1, c2 and c4 by nothing else.
fn assert_c3_appended(before: Seqs, after: Seqs, rows: u64, what: &str) {
    for (i, ds) in ["c1", "c2", "c3", "c4"].iter().enumerate() {
        let want = if i == 2 { 2 + rows } else { 2 };
        assert_eq!(after.0[i] - before.0[i], want, "{what}: {ds}");
    }
}

fn conflict(e: CatalogError, expected: &str, found: &str) {
    assert!(matches!(e, CatalogError::InvalidState(_)), "{e:?}");
    let msg = e.to_string();
    assert!(
        msg.starts_with(&format!(
            "invalid state: tag compare-and-swap conflict: expected {expected}, found {found}"
        )),
        "{msg}"
    );
}

fn tags(items: &[(&str, u32)]) -> BTreeMap<String, u32> {
    items.iter().map(|(t, r)| (t.to_string(), *r)).collect()
}

#[test]
fn compare_and_swap_matrix() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    register(&mut s, "ns/a", 3);
    let mut n = 0;

    // Create with None.
    let before = probes(&mut s, &mut n);
    let c = s.move_tag("ns/a", "prod", 1, None, ACTOR).expect("create");
    assert_c3_appended(before, probes(&mut s, &mut n), 2, "create: Set + Reverse");
    assert_eq!(
        c,
        TagChange {
            op_seq: c.op_seq,
            changed: true,
            previous: None,
            current: Some(1),
            reverse_repaired: false,
        }
    );
    assert!(c.op_seq.is_some());
    assert_eq!(s.tags_of("ns/a").unwrap(), tags(&[("prod", 1)]));

    // The rows a move writes: one Set (pinned Ref, lang None, the target's entity_id)
    // and one Reverse, both with the envelope actor — read back through the v1 views.
    let attrs = s.attributes("ns/a").unwrap();
    let a = &attrs["sys.tag.prod"];
    assert_eq!(a.entity_id, 101, "the target revision's entity_id");
    assert_eq!(a.lang, None);
    assert_eq!(
        a.value,
        AttributeValue::Ref(EntityRef::pinned("playbook", "ns/a", 1))
    );
    assert_eq!(
        s.resources_with_attribute("sys.tag.prod").unwrap(),
        vec!["ns/a"]
    );
    assert_eq!(
        s.tag_history("ns/a", "prod").unwrap(),
        vec![TagHistoryEntry {
            op_seq: c.op_seq.unwrap(),
            from: None,
            to: Some(1),
            actor: ACTOR.into(),
        }]
    );

    // Every conflict appends nothing anywhere.
    let before = probes(&mut s, &mut n);
    conflict(
        s.move_tag("ns/a", "prod", 2, None, ACTOR).unwrap_err(),
        "absent",
        "revision 1",
    );
    conflict(
        s.move_tag("ns/a", "prod", 2, Some(3), ACTOR).unwrap_err(),
        "revision 3",
        "revision 1",
    );
    conflict(
        s.move_tag("ns/a", "staging", 2, Some(1), ACTOR)
            .unwrap_err(),
        "revision 1",
        "absent",
    );
    conflict(
        s.remove_tag("ns/a", "prod", Some(2), ACTOR).unwrap_err(),
        "revision 2",
        "revision 1",
    );
    conflict(
        s.remove_tag("ns/a", "prod", None, ACTOR).unwrap_err(),
        "absent",
        "revision 1",
    );
    conflict(
        s.remove_tag("ns/a", "staging", Some(1), ACTOR).unwrap_err(),
        "revision 1",
        "absent",
    );
    assert_nothing_appended(before, probes(&mut s, &mut n), "conflicts");
    assert_eq!(s.tags_of("ns/a").unwrap(), tags(&[("prod", 1)]));

    // A matching move appends exactly one Set + one Reverse.
    let before = probes(&mut s, &mut n);
    let m = s
        .move_tag("ns/a", "prod", 2, Some(1), "  token:ops ")
        .expect("move");
    assert_c3_appended(before, probes(&mut s, &mut n), 2, "move");
    assert!(m.changed && m.previous == Some(1) && m.current == Some(2));
    assert_eq!(s.tags_of("ns/a").unwrap(), tags(&[("prod", 2)]));
    assert_eq!(
        s.tag_history("ns/a", "prod").unwrap().last().unwrap().actor,
        "token:ops",
        "the actor is stored trimmed"
    );

    // Moving to the revision it already names appends nothing.
    let before = probes(&mut s, &mut n);
    let same = s
        .move_tag("ns/a", "prod", 2, Some(2), ACTOR)
        .expect("no-op");
    assert_nothing_appended(before, probes(&mut s, &mut n), "same-target move");
    assert_eq!(
        same,
        TagChange {
            op_seq: m.op_seq,
            changed: false,
            previous: Some(2),
            current: Some(2),
            reverse_repaired: false,
        }
    );

    // Remove (matching): one Unset + one tombstone.
    let before = probes(&mut s, &mut n);
    let r = s
        .remove_tag("ns/a", "prod", Some(2), ACTOR)
        .expect("remove");
    assert_c3_appended(before, probes(&mut s, &mut n), 2, "remove");
    assert!(r.changed && r.previous == Some(2) && r.current.is_none());
    assert!(s.tags_of("ns/a").unwrap().is_empty());
    assert!(s
        .resources_with_attribute("sys.tag.prod")
        .unwrap()
        .is_empty());
    assert!(!s.attributes("ns/a").unwrap().contains_key("sys.tag.prod"));

    // Remove when absent with None: idempotent, nothing appended.
    let before = probes(&mut s, &mut n);
    for tag in ["prod", "never"] {
        let r = s.remove_tag("ns/a", tag, None, ACTOR).expect("idempotent");
        assert!(
            !r.changed && !r.reverse_repaired && r.current.is_none(),
            "{r:?}"
        );
    }
    assert_nothing_appended(before, probes(&mut s, &mut n), "absent removal");
}

#[test]
fn every_refusal_comes_in_order_and_appends_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    register(&mut s, "ns/t", 6);
    s.move_tag("ns/t", "prod", 1, None, ACTOR).unwrap();
    let mut n = 0;
    let before = probes(&mut s, &mut n);
    let ident = |e: CatalogError, needle: &str| {
        assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
        let msg = e.to_string();
        assert!(msg.contains(needle), "{needle:?} not in {msg}");
    };

    // Tag names (§2.2): anything that reads as another selector, bad shapes, length.
    let long = format!("a{}", "b".repeat(128));
    let sha = format!("sha256:{}", "a".repeat(64));
    for bad in [
        "latest", "3", "007", "1.2.3", "1.2", "v1", "V2", "v1.2.3", "^1", "~1.2", "*", ">=1", &sha,
        "Prod", "PROD", "", "-x", "a b", "a/b", "a@b", "a#b", "é", &long,
    ] {
        ident(s.move_tag("ns/t", bad, 2, None, ACTOR).unwrap_err(), "tag");
        ident(s.remove_tag("ns/t", bad, None, ACTOR).unwrap_err(), "tag");
    }
    // Exactly 128 bytes is fine.
    let at_cap = format!("a{}", "b".repeat(127));
    assert_eq!(at_cap.len(), 128);
    // Actors.
    for bad in ["", "   ", "tok\u{7}en", &"x".repeat(257)] {
        ident(
            s.move_tag("ns/t", "canary", 2, None, bad).unwrap_err(),
            "actor",
        );
        ident(
            s.remove_tag("ns/t", "prod", Some(1), bad).unwrap_err(),
            "actor",
        );
    }
    // Paths: non-canonical or a synthetic key.
    for bad in [
        "single",
        "a//b",
        "a/b/",
        "/a/b",
        "a/./b",
        "\u{1}attr/x",
        "a/b@3",
        "a b/c",
    ] {
        ident(s.move_tag(bad, "canary", 1, None, ACTOR).unwrap_err(), "");
        ident(s.remove_tag(bad, "canary", None, ACTOR).unwrap_err(), "");
    }
    // Revision 0, expected 0.
    ident(
        s.move_tag("ns/t", "canary", 0, None, ACTOR).unwrap_err(),
        "revision 0",
    );
    ident(
        s.move_tag("ns/t", "prod", 2, Some(0), ACTOR).unwrap_err(),
        "revision 0",
    );
    ident(
        s.remove_tag("ns/t", "prod", Some(0), ACTOR).unwrap_err(),
        "revision 0",
    );
    // A path over the 512-byte limit is refused as a path. (A canonical path is at
    // most 512 bytes and a tag at most 128, so `<path>@<tag>` always fits the
    // 2048-byte reference limit: the parse-back check is a backstop. The largest
    // path with the largest tag is accepted at the end of this test.)
    let long_path = format!("ns/{}", "p".repeat(510));
    assert_eq!(long_path.len(), 513);
    ident(
        s.move_tag(&long_path, "canary", 1, None, ACTOR)
            .unwrap_err(),
        "512-byte",
    );
    // Existence.
    for (path, rev) in [("ns/t", 9), ("ns/none", 1)] {
        let e = s.move_tag(path, "canary", rev, None, ACTOR).unwrap_err();
        assert!(matches!(e, CatalogError::NotFound(_)), "{e:?}");
        assert!(e.to_string().starts_with("not found:"), "{e}");
    }
    let e = s.remove_tag("ns/none", "canary", None, ACTOR).unwrap_err();
    assert!(e.to_string().starts_with("not found:"), "{e}");

    // Order: an invalid actor is reported before an invalid tag, a bad tag before a
    // missing revision, a missing revision before a conflict.
    ident(s.move_tag("ns/t", "3", 1, None, "").unwrap_err(), "actor");
    ident(
        s.move_tag("ns/t", "3", 99, Some(7), ACTOR).unwrap_err(),
        "tag",
    );
    let e = s.move_tag("ns/t", "prod", 99, Some(7), ACTOR).unwrap_err();
    assert!(matches!(e, CatalogError::NotFound(_)), "{e:?}");

    assert_nothing_appended(before, probes(&mut s, &mut n), "refusals");
    assert_eq!(s.tags_of("ns/t").unwrap(), tags(&[("prod", 1)]));
    // The 128-byte tag itself is accepted, also on a 512-byte path.
    s.move_tag("ns/t", &at_cap, 1, None, ACTOR)
        .expect("128 bytes");
    let max_path = format!("ns/{}", "p".repeat(509));
    assert_eq!(max_path.len(), 512);
    s.register(entity(&max_path, 1)).unwrap();
    s.move_tag(&max_path, &at_cap, 1, None, ACTOR)
        .expect("max path + max tag");
    assert_eq!(s.paths_with_tag(&at_cap).unwrap().count, 2);
}

#[test]
fn target_validation_and_a_tag_surviving_a_later_archive_or_yank() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    register(&mut s, "ns/v", 5);
    let mut n = 0;
    let state = |e: CatalogError, needle: &str| {
        assert!(matches!(e, CatalogError::InvalidState(_)), "{e:?}");
        assert!(e.to_string().contains(needle), "{e}");
    };

    // 1: archived (refused); then restored (allowed).
    s.archive("ns/v", 1, 1).unwrap();
    // 2: yanked (refused).
    s.transition_lifecycle(
        "ns/v",
        2,
        Lifecycle::yanked("cve").unwrap(),
        None,
        ACTOR.into(),
        1,
    )
    .unwrap();
    // 3: deprecated (allowed).
    s.transition_lifecycle(
        "ns/v",
        3,
        Lifecycle::Deprecated { replacement: None },
        None,
        ACTOR.into(),
        1,
    )
    .unwrap();
    let before = probes(&mut s, &mut n);
    state(
        s.move_tag("ns/v", "a", 1, None, ACTOR).unwrap_err(),
        "archived",
    );
    state(
        s.move_tag("ns/v", "a", 2, None, ACTOR).unwrap_err(),
        "yanked",
    );
    assert_nothing_appended(before, probes(&mut s, &mut n), "target refusals");
    // An archived AND yanked revision: refused too.
    s.archive("ns/v", 2, 2).unwrap();
    let before = probes(&mut s, &mut n);
    assert!(s.move_tag("ns/v", "a", 2, None, ACTOR).is_err());
    assert_nothing_appended(before, probes(&mut s, &mut n), "archived and yanked");

    s.restore("ns/v", 1).unwrap();
    s.move_tag("ns/v", "restored", 1, None, ACTOR)
        .expect("restored ok");
    s.move_tag("ns/v", "deprecated", 3, None, ACTOR)
        .expect("deprecated ok");
    s.move_tag("ns/v", "published", 4, None, ACTOR)
        .expect("published ok");
    s.move_tag("ns/v", "doomed", 5, None, ACTOR)
        .expect("published ok");
    s.move_tag("ns/v", "shelved", 4, None, ACTOR)
        .expect("published ok");
    let want = tags(&[
        ("deprecated", 3),
        ("doomed", 5),
        ("published", 4),
        ("restored", 1),
        ("shelved", 4),
    ]);
    assert_eq!(s.tags_of("ns/v").unwrap(), want);

    // ASSUMPTION (design §3.4 As built PR 13): a later archive or yank of a tagged
    // revision neither removes nor moves the tag.
    s.transition_lifecycle(
        "ns/v",
        5,
        Lifecycle::yanked("bad").unwrap(),
        None,
        ACTOR.into(),
        2,
    )
    .unwrap();
    s.archive("ns/v", 4, 3).unwrap();
    assert_eq!(
        s.tags_of("ns/v").unwrap(),
        want,
        "tags survive archive and yank"
    );
    // But the tag can no longer be moved onto them, while a removal still works.
    let before = probes(&mut s, &mut n);
    state(
        s.move_tag("ns/v", "x", 5, None, ACTOR).unwrap_err(),
        "yanked",
    );
    state(
        s.move_tag("ns/v", "x", 4, None, ACTOR).unwrap_err(),
        "archived",
    );
    // A real move of an existing tag onto them is refused too (target state is
    // checked before the compare-and-swap, so a stale `expected` still reads as the
    // target refusal).
    state(
        s.move_tag("ns/v", "restored", 4, Some(1), ACTOR)
            .unwrap_err(),
        "archived",
    );
    state(
        s.move_tag("ns/v", "deprecated", 5, Some(3), ACTOR)
            .unwrap_err(),
        "yanked",
    );
    state(
        s.move_tag("ns/v", "published", 4, Some(3), ACTOR)
            .unwrap_err(),
        "archived",
    );
    assert_nothing_appended(before, probes(&mut s, &mut n), "real moves refused");
    // The no-op (the tag already names the archived/yanked revision, `expected`
    // matches) moves nothing, so it is not refused: it confirms, appends nothing.
    let before = probes(&mut s, &mut n);
    for (tag, rev) in [("doomed", 5), ("published", 4), ("shelved", 4)] {
        let c = s
            .move_tag("ns/v", tag, rev, Some(rev), ACTOR)
            .unwrap_or_else(|e| panic!("no-op {tag}: {e}"));
        assert!(!c.changed && !c.reverse_repaired, "{tag}: {c:?}");
        assert_eq!((c.previous, c.current), (Some(rev), Some(rev)), "{tag}");
    }
    assert_nothing_appended(before, probes(&mut s, &mut n), "no-op on archived/yanked");
    assert_eq!(s.tags_of("ns/v").unwrap(), want);
    s.remove_tag("ns/v", "doomed", Some(5), ACTOR)
        .expect("remove from yanked");
    s.move_tag("ns/v", "shelved", 3, Some(4), ACTOR)
        .expect("move off an archived revision");
}

/// Full-set reverse lookup with **set equality** (never containment or a count):
/// 60 paths across 4 namespaces, 4 tags, creates, moves and removes; then the same
/// after a reopen with the gate off.
#[test]
fn full_set_tag_reverse_lookup_is_exact() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("s");
    let mut s = open(&root, Some(true));
    let namespaces = ["alpha", "beta", "gamma", "delta"];
    let tag_names = ["prod", "staging", "canary", "lts.1-x"];
    let mut paths = Vec::new();
    for (i, ns) in namespaces.iter().enumerate() {
        for j in 0..15 {
            let p = format!("{ns}/svc/p{j:02}");
            register(&mut s, &p, 1 + ((i + j) % 4) as u32);
            paths.push(p);
        }
    }
    // Untagged noise under the same names on other paths' v1 attributes.
    s.set_attribute(
        &paths[0],
        Attribute::new(1, "labels.prod", AttributeValue::Text("x".into())),
    )
    .unwrap();

    let mut model: BTreeMap<(String, String), u32> = BTreeMap::new();
    let revs = |s: &CatalogStore, p: &str| s.versions(p).unwrap().len() as u32;
    // Deterministic pseudo-random walk over (path, tag) operations.
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..400 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let p = &paths[(x % paths.len() as u64) as usize];
        let t = tag_names[((x >> 8) % tag_names.len() as u64) as usize];
        let key = (p.clone(), t.to_string());
        let cur = model.get(&key).copied();
        let max = revs(&s, p);
        let target = 1 + ((x >> 16) % u64::from(max)) as u32;
        if (x >> 24).is_multiple_of(5) {
            let c = s.remove_tag(p, t, cur, ACTOR).expect("remove");
            assert_eq!(c.changed, cur.is_some());
            model.remove(&key);
        } else {
            let c = s.move_tag(p, t, target, cur, ACTOR).expect("move");
            assert_eq!(c.changed, cur != Some(target));
            model.insert(key, target);
        }
    }

    let check = |s: &CatalogStore| {
        let mut total = 0;
        for t in tag_names {
            let want: BTreeSet<TaggedPath> = model
                .iter()
                .filter(|((_, tt), _)| tt == t)
                .map(|((p, _), r)| TaggedPath {
                    path: p.clone(),
                    revision: *r,
                })
                .collect();
            let got = s.paths_with_tag(t).expect("paths_with_tag");
            assert!(got.complete);
            assert_eq!(got.tag, t);
            assert_eq!(got.count, got.items.len());
            let got_set: BTreeSet<TaggedPath> = got.items.iter().cloned().collect();
            assert_eq!(got_set.len(), got.items.len(), "no duplicates");
            let sorted: Vec<&String> = got.items.iter().map(|i| &i.path).collect();
            assert!(sorted.windows(2).all(|w| w[0] < w[1]), "sorted by path");
            assert_eq!(
                got_set, want,
                "paths_with_tag({t}) must equal the model exactly"
            );
            // The v1 reverse read agrees on the path set.
            let v1: BTreeSet<String> = s
                .resources_with_attribute(&format!("sys.tag.{t}"))
                .unwrap()
                .into_iter()
                .collect();
            let want_paths: BTreeSet<String> = want.iter().map(|i| i.path.clone()).collect();
            assert_eq!(v1, want_paths, "v1 reverse read for {t}");
            total += want.len();
        }
        for p in &paths {
            let want: BTreeMap<String, u32> = model
                .iter()
                .filter(|((pp, _), _)| pp == p)
                .map(|((_, t), r)| (t.clone(), *r))
                .collect();
            assert_eq!(s.tags_of(p).unwrap(), want, "tags_of({p})");
        }
        total
    };
    let total = check(&s);
    assert!(
        total >= 40,
        "the walk must leave a real population: {total}"
    );
    println!("{total} live (path, tag) pairs over {} paths", paths.len());
    assert!(s.paths_with_tag("unused").unwrap().items.is_empty());
    drop(s);
    let s = open(&root, Some(false));
    assert_eq!(
        check(&s),
        total,
        "identical after a reopen with the gate off"
    );
}

#[test]
fn history_is_the_c3_log_in_op_seq_order() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    register(&mut s, "ns/h", 3);
    register(&mut s, "ns/other", 1);
    let steps: Vec<(Option<u32>, &str)> = vec![
        (Some(1), "token:a"),
        (Some(2), "token:b"),
        (Some(3), "token:c"),
        (None, "token:d"),
        (Some(1), "token:e"),
    ];
    let mut cur = None;
    let mut want = Vec::new();
    for (to, actor) in &steps {
        let c = match to {
            Some(r) => s.move_tag("ns/h", "prod", *r, cur, actor).unwrap(),
            None => s.remove_tag("ns/h", "prod", cur, actor).unwrap(),
        };
        // Interleave noise: another tag, another path, a v1 attribute.
        s.move_tag(
            "ns/h",
            "staging",
            1,
            if cur.is_none() && want.is_empty() {
                None
            } else {
                Some(1)
            },
            "token:z",
        )
        .unwrap();
        s.move_tag(
            "ns/other",
            "prod",
            1,
            if want.is_empty() { None } else { Some(1) },
            "token:z",
        )
        .unwrap();
        s.set_attribute(
            "ns/h",
            Attribute::new(1, "labels.n", AttributeValue::Integer(want.len() as i64)),
        )
        .unwrap();
        want.push(TagHistoryEntry {
            op_seq: c.op_seq.unwrap(),
            from: cur,
            to: *to,
            actor: actor.to_string(),
        });
        cur = *to;
    }
    let got = s.tag_history("ns/h", "prod").unwrap();
    assert_eq!(got, want);
    assert!(got.windows(2).all(|w| w[0].op_seq < w[1].op_seq));
    assert_eq!(s.tag_history("ns/h", "staging").unwrap().len(), 1);
    assert!(s.tag_history("ns/h", "never").unwrap().is_empty());
    assert!(s.tag_history("ns/h", "Bad").is_err(), "invalid tag name");
    assert!(s.paths_with_tag("Bad").is_err(), "invalid tag name");
}

/// The v2 gate (§3.5): with writes off (env unset — this binary never sets it — and
/// explicitly off), both writes are refused FIRST, even with invalid input, and append
/// nothing; the reads work.
#[test]
fn with_v2_writes_off_tag_writes_are_refused_first_and_reads_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("s");
    {
        let mut s = open(&root, Some(true));
        register(&mut s, "ns/g", 2);
        s.move_tag("ns/g", "prod", 1, None, ACTOR).unwrap();
    }
    for gate in [None, Some(false)] {
        let mut s = open(&root, gate);
        assert!(!s.v2_writes_enabled());
        let mut n = 0;
        let before = probes(&mut s, &mut n);
        let gated = |e: CatalogError, what: &str| {
            assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
            let msg = e.to_string();
            assert!(
                msg.starts_with(&format!("invalid identifier: v2 write refused: {what}"))
                    && msg.contains("CATALOG_V2_WRITES"),
                "{msg}"
            );
        };
        gated(
            s.move_tag("ns/g", "prod", 2, Some(1), ACTOR).unwrap_err(),
            "a tag move",
        );
        gated(
            s.move_tag("bad", "3", 0, Some(0), "").unwrap_err(),
            "a tag move",
        );
        gated(
            s.remove_tag("ns/g", "prod", Some(1), ACTOR).unwrap_err(),
            "a tag removal",
        );
        gated(
            s.remove_tag("bad", "latest", Some(0), "").unwrap_err(),
            "a tag removal",
        );
        assert_nothing_appended(before, probes(&mut s, &mut n), "gate off");
        assert_eq!(s.tags_of("ns/g").unwrap(), tags(&[("prod", 1)]));
        assert_eq!(s.paths_with_tag("prod").unwrap().count, 1);
        assert_eq!(s.tag_history("ns/g", "prod").unwrap().len(), 1);
    }
}

/// §2.1: the generic attribute writes refuse every `sys.*` name whatever the gate,
/// appending nothing; extraction cannot produce one; v1 reads keep showing real tags.
#[test]
fn the_reserved_sys_namespace_is_refused_by_generic_writes_whatever_the_gate() {
    let dir = tempfile::tempdir().unwrap();
    for gate in [false, true] {
        let mut s = open(&dir.path().join(gate.to_string()), Some(gate));
        register(&mut s, "ns/r", 1);
        let mut n = 0;
        let before = probes(&mut s, &mut n);
        for name in [
            "sys.tag.prod",
            "sys.semver.1.0.0",
            "sys.at_uri.x",
            "sys.",
            "sys.contract.x",
        ] {
            for e in [
                s.set_attribute(
                    "ns/r",
                    Attribute::new(
                        1,
                        name,
                        AttributeValue::Ref(EntityRef::pinned("playbook", "ns/r", 1)),
                    ),
                )
                .unwrap_err(),
                s.set_attribute(
                    "ns/r",
                    Attribute::localized(1, name, AttributeValue::Text("x".into()), "de"),
                )
                .unwrap_err(),
                s.unset_attribute("ns/r", name).unwrap_err(),
                s.unset_localized_attribute("ns/r", name, "de").unwrap_err(),
            ] {
                assert!(matches!(e, CatalogError::InvalidIdentifier(_)), "{e:?}");
                assert!(e.to_string().contains("reserved `sys.` namespace"), "{e}");
            }
        }
        assert_nothing_appended(before, probes(&mut s, &mut n), "reserved");
        // Not reserved: case-sensitive prefix, and `sys` elsewhere in the name.
        for ok in ["SYS.tag.prod", "labels.sys.tag.prod", "system.x"] {
            s.set_attribute("ns/r", Attribute::new(1, ok, AttributeValue::Flag(true)))
                .expect(ok);
        }

        // A document label named like a tag does not become a tag: today's extractor
        // prefixes every label with `labels.`, so this never reaches the `sys.*`
        // filter (that filter is unit-tested in store.rs,
        // `drop_reserved_extracted_attributes`). This only checks the end-to-end
        // outcome: no `sys.*` row, no tag.
        let src = "kind: Playbook\nmetadata:\n  path: ns/src\n  labels:\n    sys.tag.prod: x\n";
        let mut e = entity("ns/src", 1);
        e.content = Some(src.into());
        s.register_from_source(e, src, 1)
            .expect("register_from_source");
        let attrs = s.attributes("ns/src").unwrap();
        assert!(attrs.keys().all(|k| !k.starts_with("sys.")), "{attrs:?}");
        assert!(s.tags_of("ns/src").unwrap().is_empty());
    }
}

/// `tick()` after tag operations appends nothing for tags (non-interference: the
/// repair pass is the c1 publish-index repair and never touches c3).
#[test]
fn tick_after_tag_operations_appends_nothing_for_tags() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path(), Some(true));
    register(&mut s, "ns/k", 2);
    s.publish(
        PublishRequest::new(
            "playbook",
            "ns/pub",
            "kind: Playbook\nname: a\n",
            MEDIA_TYPE_PLAYBOOK,
            ACTOR,
        )
        .unwrap(),
    )
    .unwrap();
    s.move_tag("ns/k", "prod", 1, None, ACTOR).unwrap();
    s.move_tag("ns/pub", "prod", 1, None, ACTOR).unwrap();
    s.move_tag("ns/k", "prod", 2, Some(1), ACTOR).unwrap();
    s.remove_tag("ns/pub", "prod", Some(1), ACTOR).unwrap();
    let mut n = 0;
    let before = probes(&mut s, &mut n);
    for _ in 0..2 {
        let t = s.tick().unwrap();
        assert_eq!((t.repaired, t.repair_pending), (0, 0), "{t:?}");
    }
    // Only the second probe's own rows in between (the c1 probe is a v1 row, which
    // the repair never touches).
    assert_nothing_appended(before, probes(&mut s, &mut n), "tick");
    assert_eq!(s.tags_of("ns/k").unwrap(), tags(&[("prod", 2)]));
    assert_eq!(
        s.paths_with_tag("prod").unwrap().items,
        vec![TaggedPath {
            path: "ns/k".into(),
            revision: 2
        }]
    );
}

fn tag_snapshot(s: &CatalogStore, paths: &[&str], tag_names: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    for p in paths {
        let hist: BTreeMap<&str, Vec<TagHistoryEntry>> = tag_names
            .iter()
            .map(|t| (*t, s.tag_history(p, t).unwrap()))
            .collect();
        out.insert(
            (*p).to_string(),
            json!({"tags": s.tags_of(p).unwrap(), "history": hist}),
        );
    }
    let with: BTreeMap<&str, Value> = tag_names
        .iter()
        .map(|t| (*t, json!(s.paths_with_tag(t).unwrap())))
        .collect();
    json!({"paths": out, "paths_with_tag": with})
}

#[test]
fn tags_survive_a_reopen_with_the_gate_on_or_off() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("s");
    let paths = ["ns/a", "ns/b", "other/c"];
    let names = ["prod", "staging"];
    let want = {
        let mut s = open(&root, Some(true));
        for p in paths {
            register(&mut s, p, 3);
        }
        s.move_tag("ns/a", "prod", 1, None, ACTOR).unwrap();
        s.move_tag("ns/a", "prod", 3, Some(1), ACTOR).unwrap();
        s.move_tag("ns/b", "prod", 2, None, ACTOR).unwrap();
        s.move_tag("ns/b", "staging", 2, None, ACTOR).unwrap();
        s.remove_tag("ns/b", "prod", Some(2), ACTOR).unwrap();
        s.move_tag("other/c", "staging", 1, None, ACTOR).unwrap();
        tag_snapshot(&s, &paths, &names)
    };
    for gate in [Some(true), Some(false), None] {
        let s = open(&root, gate);
        assert_eq!(tag_snapshot(&s, &paths, &names), want, "gate {gate:?}");
    }
    assert_eq!(want["paths"]["ns/a"]["tags"], json!({"prod": 3}));
    assert_eq!(want["paths"]["ns/b"]["tags"], json!({"staging": 2}));
}

// ---------------------------------------------------------------------------
// The v1.0.1 fixture
// ---------------------------------------------------------------------------

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1_0_1_store")
}

fn copy_dir(from: &Path, to: &Path) -> usize {
    std::fs::create_dir_all(to).expect("mkdir");
    let mut n = 0;
    for e in std::fs::read_dir(from).expect("read_dir") {
        let e = e.expect("entry");
        let dst = to.join(e.file_name());
        if e.file_type().expect("file_type").is_dir() {
            n += copy_dir(&e.path(), &dst);
        } else {
            std::fs::copy(e.path(), &dst).expect("copy");
            n += 1;
        }
    }
    n
}

/// Every v1 fold of the fixture's registered paths, compared against the v1.0.1
/// golden file. `live_tag` names a `(path, attribute)` whose live `sys.tag.*` row is
/// expected in that path's v1 attribute fold (v1 reads show it) and is checked, then
/// dropped before comparing.
fn assert_v1_folds_are_v1_0_1(s: &CatalogStore, live_tag: Option<(&str, &str)>) {
    let want: Value =
        serde_json::from_str(include_str!("fixtures/v1_0_1_expected_fold.json")).unwrap();
    for (p, w) in want["paths"].as_object().unwrap() {
        assert_eq!(
            json!(s.versions(p).unwrap()),
            w["versions"],
            "versions({p})"
        );
        assert_eq!(json!(s.latest(p).unwrap()), w["latest"], "latest({p})");
        assert_eq!(
            json!(s.relations_from(p).unwrap()),
            w["relations_from"],
            "relations_from({p})"
        );
        let mut attrs = s.attributes(p).unwrap();
        if let Some((tp, name)) = live_tag {
            if tp == p {
                assert!(
                    attrs.remove(name).is_some(),
                    "the tag row shows in v1 reads"
                );
            }
        }
        assert_eq!(json!(attrs), w["attributes"], "attributes({p})");
        assert_eq!(
            json!(s.languages_of(p).unwrap()),
            w["languages_of"],
            "languages_of({p})"
        );
    }
    for (t, w) in want["resources_of_type"].as_object().unwrap() {
        assert_eq!(json!(s.resources_of_type(t).unwrap()), *w, "type {t}");
    }
    for (a, w) in want["resources_with_attribute"].as_object().unwrap() {
        assert_eq!(
            json!(s.resources_with_attribute(a).unwrap()),
            *w,
            "attr {a}"
        );
    }
}

#[test]
fn tags_on_a_copy_of_the_v1_0_1_fixture() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    assert!(
        copy_dir(&fixture_dir(), &root) >= 8,
        "wrong fixture directory?"
    );
    {
        let mut s = open(&root, Some(true));
        assert_v1_folds_are_v1_0_1(&s, None);
        // fixtures/parent has v1 and v2 (entity_id 1002 at v2); fixtures/multi v1 is
        // a legacy archive.
        let c = s
            .move_tag("fixtures/parent", "prod", 1, None, ACTOR)
            .expect("tag a v1.0.1 revision");
        assert!(c.changed);
        let e = s
            .move_tag("fixtures/multi", "prod", 1, None, ACTOR)
            .unwrap_err();
        assert!(e.to_string().contains("archived"), "{e}");
        s.move_tag("fixtures/parent", "prod", 2, Some(1), ACTOR)
            .expect("move");
        let a = &s.attributes("fixtures/parent").unwrap()["sys.tag.prod"];
        assert_eq!(a.entity_id, 1002);
        assert_eq!(
            a.value,
            AttributeValue::Ref(EntityRef::pinned("playbook", "fixtures/parent", 2))
        );
        assert_v1_folds_are_v1_0_1(&s, Some(("fixtures/parent", "sys.tag.prod")));
    }
    {
        let mut s = open(&root, Some(true));
        assert_eq!(s.tags_of("fixtures/parent").unwrap(), tags(&[("prod", 2)]));
        assert_eq!(s.tag_history("fixtures/parent", "prod").unwrap().len(), 2);
        s.remove_tag("fixtures/parent", "prod", Some(2), ACTOR)
            .expect("remove");
    }
    for gate in [false, true] {
        let s = open(&root, Some(gate));
        assert!(s.tags_of("fixtures/parent").unwrap().is_empty());
        assert_eq!(s.paths_with_tag("prod").unwrap().count, 0);
        let h = s.tag_history("fixtures/parent", "prod").unwrap();
        assert_eq!(
            h.iter().map(|e| (e.from, e.to)).collect::<Vec<_>>(),
            vec![(None, Some(1)), (Some(1), Some(2)), (Some(2), None)]
        );
        // With the tag removed, every v1 fold is exactly v1.0.1's again.
        assert_v1_folds_are_v1_0_1(&s, None);
    }
    // The v1 reverse read agrees: the tombstone took the path out.
    let s = open(&root, Some(false));
    assert!(s
        .resources_with_attribute("sys.tag.prod")
        .unwrap()
        .is_empty());
}
