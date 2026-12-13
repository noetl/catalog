//! **The `tick()` repair pass on healthy stores** (design §3.4; roadmap PR 12).
//!
//! A healthy store — v1 only, or with publishes whose rows all landed — gets
//! nothing from repair, with the gate on or off, on the first tick (full c1 scan)
//! and every later one (watermark). The crash cases (rows actually missing) are
//! simulated in `src/store.rs`'s unit tests, which can reach the private row
//! builder; see the `a_crash_after_the_forward_row_…` tests there.

use catalog_model::lifecycle::MEDIA_TYPE_PLAYBOOK;
use catalog_model::{Digest, Entity, PublishRequest};
use catalog_store::{CatalogStore, StoreConfig};

fn entity(path: &str, v: u32) -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: path.into(),
        version: v,
        entity_id: 1,
        content: None,
        content_sha256: Digest::sha256(path.as_bytes()).hex().to_string(),
        archived_at: None,
        meta: None,
    }
}

/// The c1 op_seq a fresh v1 register lands at, minus the previous probe's: 2 when
/// nothing but the probe itself was appended in between.
fn c1_gap(s: &mut CatalogStore, n: &mut u32, prev: u64) -> u64 {
    *n += 1;
    s.register(entity(&format!("probe/{n}"), 1)).unwrap() - prev
}

#[test]
fn repair_appends_nothing_on_a_healthy_store_gate_on_or_off_first_tick_and_later() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(true)).unwrap();
        s.register(entity("h/v1", 1)).unwrap();
        for (i, body) in ["a: 1\n", "a: 2\n"].iter().enumerate() {
            let r = PublishRequest::new("playbook", "h/v2", *body, MEDIA_TYPE_PLAYBOOK, "t")
                .unwrap()
                .with_semver(semver::Version::new(1, i as u64, 0));
            s.publish(r).unwrap();
        }
        s.archive("h/v2", 1, 5).unwrap();
    }
    for gate in [true, false, true] {
        let mut s = CatalogStore::open(&StoreConfig::new(dir.path()).with_v2_writes(gate)).unwrap();
        let mut n = 100 + u32::from(gate) * 10;
        let mut prev = s.register(entity(&format!("probe/{n}"), 1)).unwrap();
        for _ in 0..3 {
            let t = s.tick().unwrap();
            assert_eq!((t.repaired, t.repair_pending), (0, 0), "gate {gate}");
            let next = prev + c1_gap(&mut s, &mut n, prev);
            assert_eq!(next - prev, 2, "gate {gate}: tick appended to c1");
            prev = next;
        }
        // Archiving revision 1 left revision 2 live, so the path stays listed.
        assert!(s
            .resources_of_type("playbook")
            .unwrap()
            .contains(&"h/v2".to_string()));
    }
}
