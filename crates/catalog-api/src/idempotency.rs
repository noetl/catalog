//! **The `Idempotency-Key` replay cache of the v2 writes** (roadmap PR 20a).
//!
//! * The header is optional: 1 to [`MAX_KEY_LEN`] characters of `[A-Za-z0-9._:-]`
//!   ([`is_valid_key`]); anything else is a 400 before the body is read.
//! * An entry is keyed by [`EntryKey`]: the caller's auth class, the method, the
//!   **matched route template**, the request's **canonical target** — the decoded
//!   path parameters and the decoded query parameters sorted by name
//!   ([`canonical_target`]) — and the key. So two spellings of one request (a
//!   percent-encoded or reordered query, `%c3%a9` vs `%C3%A9` in a path) share one
//!   entry. The request's [`fingerprint`] (sha256 over the whole key, the body and
//!   the actor) is stored with a completed answer.
//! * **Reserve, then run** ([`begin`]): under the cache mutex, a missing entry is
//!   atomically replaced by an **in-flight** reservation before the handler runs.
//!   * another request with the same entry key while it is in flight: **409
//!     `idempotency_key_in_flight`**, without running it;
//!   * the handler answers 2xx: the reservation becomes a completed entry (status,
//!     content type, bytes, fingerprint);
//!   * it answers anything else, or the request future is dropped (a client abort)
//!     or panics: the reservation is removed by [`Reservation`]'s `Drop`, so a
//!     retry is a new attempt. Error answers are never cached.
//! * A completed entry: same fingerprint → the stored answer replayed exactly
//!   (status, content type, bytes) without calling the handler; another fingerprint
//!   → `422 idempotency_key_reused`.
//! * **Bounded**: at most [`MAX_ENTRIES`] entries, reservations included, and a TTL
//!   of [`TTL`] from the reservation (an expired entry is gone; an expired
//!   reservation is not resurrected by its completion). At capacity the **oldest
//!   completed** entry is evicted; an **in-flight reservation is never evicted**
//!   (that would let a duplicate run), so when every slot is in flight a new keyed
//!   request is refused, **503 `idempotency_cache_full`**, without running it (a
//!   duplicate of an in-flight key is still 409). The insertion-order index holds
//!   exactly one slot per live entry — a released, expired or evicted entry takes
//!   its slot with it — so it is bounded by the same cap, however many keyed
//!   requests fail. The time source is an argument, so the eviction and TTL rules
//!   are tested without sleeping.
//!
//! ⚠ **In memory only: a restart forgets every key.** This is a convenience for
//! retried tag CAS and lifecycle calls (which would otherwise answer 409 on the
//! retry), not the correctness guarantee: that is the store's — publish dedups by
//! canonical digest, import replays by `(path, revision)`, tag moves are CAS, and
//! lineage and pointer registration are replay-idempotent. The key is never logged.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use catalog_model::Digest;

/// Longest accepted key.
pub const MAX_KEY_LEN: usize = 128;
/// Most entries kept, reservations included; the oldest completed one is evicted
/// first, an in-flight one never.
pub const MAX_ENTRIES: usize = 4096;
/// How long an entry is kept.
pub const TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether `key` is an acceptable `Idempotency-Key`.
pub fn is_valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_LEN
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

/// The canonical target of a request: its **decoded** path parameters in route
/// order, then its **decoded** query parameters sorted by name (a stable sort, so
/// repeated names keep their order), as an unambiguous JSON encoding.
pub fn canonical_target(path_params: &[(String, String)], query: &[(String, String)]) -> String {
    let mut query = query.to_vec();
    query.sort_by(|a, b| a.0.cmp(&b.0));
    serde_json::json!({ "path": path_params, "query": query }).to_string()
}

/// sha256 over every part of the entry key (the client key excluded), the body and
/// the actor, each length-prefixed so no two different requests share an encoding.
pub fn fingerprint(key: &EntryKey, body: &[u8], actor: &str) -> String {
    let mut bytes = Vec::with_capacity(body.len() + 256);
    for part in [
        key.auth_class.as_bytes(),
        key.method.as_bytes(),
        key.route.as_bytes(),
        key.target.as_bytes(),
        body,
        actor.as_bytes(),
    ] {
        bytes.extend_from_slice(&(part.len() as u64).to_be_bytes());
        bytes.extend_from_slice(part);
    }
    Digest::sha256(&bytes).hex().to_string()
}

/// What one entry is keyed by (module docs).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EntryKey {
    pub auth_class: &'static str,
    pub method: String,
    /// The matched route template (`/api/catalog/v2/tags/{*path}`).
    pub route: String,
    /// [`canonical_target`].
    pub target: String,
    pub key: String,
}

/// A cached 2xx answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAnswer {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
enum State {
    /// Reserved: a request with this key is running.
    InFlight,
    /// Completed with a 2xx answer.
    Done {
        fingerprint: String,
        answer: StoredAnswer,
    },
}

#[derive(Debug, Clone)]
struct Entry {
    state: State,
    stored_at: Instant,
    /// Insertion number: identifies one reservation, and is its key in the order
    /// index (`in_flight` or `completed`).
    serial: u64,
}

/// What [`IdempotencyCache::begin`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// Nothing was there; a reservation with this serial is now in flight.
    Reserved(u64),
    /// A request with this key is running: 409.
    InFlight,
    /// No entry, and every slot holds an in-flight reservation: nothing reserved,
    /// 503 `idempotency_cache_full`.
    Full,
    /// A completed entry: compare the fingerprint, then replay it or answer 422.
    Done {
        fingerprint: String,
        answer: StoredAnswer,
    },
}

/// The bounded, expiring map (module docs).
///
/// Invariant: every entry's serial is in exactly one of `in_flight` / `completed`
/// (by its state), and nothing else is in them, so
/// `in_flight.len() + completed.len() == entries.len() <= MAX_ENTRIES` at all
/// times — a released, expired or evicted entry takes its order slot with it.
#[derive(Debug, Default)]
pub struct IdempotencyCache {
    entries: HashMap<EntryKey, Entry>,
    /// In-flight reservations by serial (insertion order). Never evicted.
    in_flight: BTreeMap<u64, EntryKey>,
    /// Completed entries by serial (insertion order); the first is evicted first.
    completed: BTreeMap<u64, EntryKey>,
    next_serial: u64,
}

impl IdempotencyCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Live entries, reservations included.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `(entries, order slots)`: the map size and the size of the insertion-order
    /// index. A test hook for the bound (the two are always equal).
    #[doc(hidden)]
    pub fn sizes(&self) -> (usize, usize) {
        (
            self.entries.len(),
            self.in_flight.len() + self.completed.len(),
        )
    }

    /// **Atomically** look `key` up at time `now` and, when there is no live entry,
    /// reserve it (in flight). An expired entry is dropped first. At capacity the
    /// oldest **completed** entry is evicted; when every slot is in flight, nothing
    /// is reserved: [`Found::Full`].
    pub fn begin(&mut self, key: &EntryKey, now: Instant) -> Found {
        self.expire(now);
        match self.entries.get(key) {
            Some(Entry {
                state: State::InFlight,
                ..
            }) => return Found::InFlight,
            Some(Entry {
                state:
                    State::Done {
                        fingerprint,
                        answer,
                    },
                ..
            }) => {
                return Found::Done {
                    fingerprint: fingerprint.clone(),
                    answer: answer.clone(),
                }
            }
            None => {}
        }
        if self.entries.len() >= MAX_ENTRIES {
            // Evict the oldest completed entry; an in-flight reservation never is.
            let Some((_, oldest)) = self.completed.pop_first() else {
                return Found::Full;
            };
            self.entries.remove(&oldest);
        }
        let serial = self.next_serial;
        self.next_serial += 1;
        self.in_flight.insert(serial, key.clone());
        self.entries.insert(
            key.clone(),
            Entry {
                state: State::InFlight,
                stored_at: now,
                serial,
            },
        );
        Found::Reserved(serial)
    }

    /// Complete reservation `serial` of `key`: a 2xx answer is stored (replayed from
    /// now on), anything else removes the reservation. A reservation that is gone
    /// (expired or evicted) is not recreated.
    pub fn complete(
        &mut self,
        key: &EntryKey,
        serial: u64,
        fingerprint: String,
        answer: StoredAnswer,
    ) {
        if !(200..300).contains(&answer.status) {
            self.release(key, serial);
            return;
        }
        if let Some(e) = self.entries.get_mut(key) {
            if e.serial == serial && matches!(e.state, State::InFlight) {
                e.state = State::Done {
                    fingerprint,
                    answer,
                };
                self.in_flight.remove(&serial);
                self.completed.insert(serial, key.clone());
            }
        }
    }

    /// Remove reservation `serial` of `key` (and its order slot) if it is still in
    /// flight.
    pub fn release(&mut self, key: &EntryKey, serial: u64) {
        let ours = self
            .entries
            .get(key)
            .is_some_and(|e| e.serial == serial && matches!(e.state, State::InFlight));
        if ours {
            self.entries.remove(key);
            self.in_flight.remove(&serial);
        }
    }

    /// Drop every entry older than [`TTL`] at `now`. Serials grow with time, so in
    /// each order index the expired ones are at its front.
    fn expire(&mut self, now: Instant) {
        for order in [&mut self.in_flight, &mut self.completed] {
            while let Some(entry) = order.first_entry() {
                let expired = self
                    .entries
                    .get(entry.get())
                    .is_none_or(|e| now.saturating_duration_since(e.stored_at) >= TTL);
                if !expired {
                    break;
                }
                let key = entry.remove();
                self.entries.remove(&key);
            }
        }
    }
}

/// The shared cache, as held by the API state.
pub type SharedCache = Arc<Mutex<IdempotencyCache>>;

/// The cache, even when a panic poisoned its mutex: every cache operation leaves
/// the map consistent, so a poisoned lock is still safe to use (and a reservation
/// must be released even then).
fn lock(cache: &SharedCache) -> MutexGuard<'_, IdempotencyCache> {
    cache.lock().unwrap_or_else(|p| p.into_inner())
}

/// What [`begin`] found.
#[derive(Debug)]
pub enum Begin {
    /// Reserved: run the request, then [`Reservation::finish`] it.
    Reserved(Reservation),
    /// 409 `idempotency_key_in_flight`.
    InFlight,
    /// 503 `idempotency_cache_full` (nothing reserved, nothing run).
    Full,
    /// A completed entry (replay or 422 by fingerprint).
    Done {
        fingerprint: String,
        answer: StoredAnswer,
    },
}

/// [`IdempotencyCache::begin`] on the shared cache, wrapping a reservation in its
/// drop guard.
pub fn begin(cache: &SharedCache, key: EntryKey, now: Instant) -> Begin {
    let found = lock(cache).begin(&key, now);
    match found {
        Found::Reserved(serial) => Begin::Reserved(Reservation {
            cache: cache.clone(),
            key,
            serial,
            armed: true,
        }),
        Found::InFlight => Begin::InFlight,
        Found::Full => Begin::Full,
        Found::Done {
            fingerprint,
            answer,
        } => Begin::Done {
            fingerprint,
            answer,
        },
    }
}

/// **An in-flight reservation, released on drop** unless [`Self::finish`]ed: an
/// error answer, a client abort (the request future dropped) or a panic in the
/// handler all free the key for a retry.
#[derive(Debug)]
pub struct Reservation {
    cache: SharedCache,
    key: EntryKey,
    serial: u64,
    armed: bool,
}

impl Reservation {
    /// The entry key this reservation holds.
    pub fn key(&self) -> &EntryKey {
        &self.key
    }

    /// Complete it with the handler's answer (stored if 2xx, else released).
    pub fn finish(mut self, fingerprint: String, answer: StoredAnswer) {
        self.armed = false;
        lock(&self.cache).complete(&self.key, self.serial, fingerprint, answer);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.armed {
            lock(&self.cache).release(&self.key, self.serial);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: &str) -> EntryKey {
        EntryKey {
            auth_class: "internal",
            method: "POST".into(),
            route: "/api/catalog/v2/publish".into(),
            target: canonical_target(&[], &[]),
            key: k.into(),
        }
    }

    fn ok(body: &str) -> StoredAnswer {
        StoredAnswer {
            status: 201,
            content_type: Some("application/json".into()),
            body: body.as_bytes().to_vec(),
        }
    }

    fn done(f: &str, body: &str) -> Found {
        Found::Done {
            fingerprint: f.into(),
            answer: ok(body),
        }
    }

    /// Reserve and complete `k` with a 2xx answer at `t`.
    fn store(c: &mut IdempotencyCache, k: &EntryKey, f: &str, body: &str, t: Instant) {
        let Found::Reserved(serial) = c.begin(k, t) else {
            panic!("{k:?} not free");
        };
        c.complete(k, serial, f.into(), ok(body));
    }

    #[test]
    fn keys_are_validated() {
        let longest = "k".repeat(MAX_KEY_LEN);
        let too_long = "k".repeat(MAX_KEY_LEN + 1);
        for k in ["a", "A-Z_0.9:x", longest.as_str()] {
            assert!(is_valid_key(k), "{k}");
        }
        for k in ["", " a", "a b", "a/b", "ä", "a\n", too_long.as_str()] {
            assert!(!is_valid_key(k), "{k:?}");
        }
    }

    #[test]
    fn the_canonical_target_sorts_the_query_by_name_only() {
        let q = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        let p = q(&[("path", "ns/app")]);
        assert_eq!(
            canonical_target(&p, &q(&[("tag", "prod"), ("expected", "1")])),
            canonical_target(&p, &q(&[("expected", "1"), ("tag", "prod")]))
        );
        assert_ne!(
            canonical_target(&p, &q(&[("tag", "prod")])),
            canonical_target(&q(&[("path", "ns/other")]), &q(&[("tag", "prod")]))
        );
        // Unambiguous: moving a character between parts changes the target.
        assert_ne!(
            canonical_target(&q(&[("a", "b=c")]), &[]),
            canonical_target(&q(&[("a", "b")]), &q(&[("c", "")]))
        );
    }

    #[test]
    fn fingerprints_separate_every_part() {
        let k = key("k");
        let a = fingerprint(&k, b"{}", "token:internal");
        assert_eq!(a, fingerprint(&k, b"{}", "token:internal"));
        assert_ne!(a, fingerprint(&k, b"{ }", "token:internal"));
        assert_ne!(a, fingerprint(&k, b"{}", "someone"));
        let mut other = k.clone();
        other.method = "PUT".into();
        assert_ne!(a, fingerprint(&other, b"{}", "token:internal"));
        let mut other = k.clone();
        other.target = canonical_target(&[], &[("x".into(), "1".into())]);
        assert_ne!(a, fingerprint(&other, b"{}", "token:internal"));
        let mut other = k.clone();
        other.auth_class = "admin";
        assert_ne!(a, fingerprint(&other, b"{}", "token:internal"));
        // The client key itself is not part of the fingerprint.
        assert_eq!(a, fingerprint(&key("other"), b"{}", "token:internal"));
        // Length prefixes: moving a byte between parts changes the fingerprint.
        assert_ne!(fingerprint(&k, b"ab", ""), fingerprint(&k, b"a", "b"));
    }

    #[test]
    fn a_reservation_is_in_flight_until_completed() {
        let mut c = IdempotencyCache::new();
        let t = Instant::now();
        let Found::Reserved(serial) = c.begin(&key("k"), t) else {
            panic!("free key");
        };
        // A second request with the same key, whatever its body: in flight.
        assert_eq!(c.begin(&key("k"), t), Found::InFlight);
        assert_eq!(c.begin(&key("k"), t), Found::InFlight);
        // Another key is independent.
        assert!(matches!(c.begin(&key("other"), t), Found::Reserved(_)));
        c.complete(&key("k"), serial, "f1".into(), ok("one"));
        assert_eq!(c.begin(&key("k"), t), done("f1", "one"));
    }

    #[test]
    fn an_error_answer_releases_the_reservation() {
        let mut c = IdempotencyCache::new();
        let t = Instant::now();
        let Found::Reserved(serial) = c.begin(&key("e"), t) else {
            panic!("free key");
        };
        let mut err = ok("nope");
        err.status = 409;
        c.complete(&key("e"), serial, "f".into(), err);
        assert!(c.is_empty());
        assert!(matches!(c.begin(&key("e"), t), Found::Reserved(_)));
    }

    #[test]
    fn a_stale_reservation_never_completes_or_releases_a_newer_one() {
        let mut c = IdempotencyCache::new();
        let t0 = Instant::now();
        let Found::Reserved(old) = c.begin(&key("k"), t0) else {
            panic!("free key");
        };
        // The old reservation expires; a new one takes the key.
        let later = t0 + TTL;
        let Found::Reserved(new) = c.begin(&key("k"), later) else {
            panic!("expired key");
        };
        assert_ne!(old, new);
        c.complete(&key("k"), old, "f".into(), ok("stale"));
        c.release(&key("k"), old);
        assert_eq!(c.begin(&key("k"), later), Found::InFlight);
        c.complete(&key("k"), new, "f".into(), ok("fresh"));
        assert_eq!(c.begin(&key("k"), later), done("f", "fresh"));
    }

    #[test]
    fn the_drop_guard_releases_on_drop_and_on_panic() {
        let cache: SharedCache = Arc::new(Mutex::new(IdempotencyCache::new()));
        let t = Instant::now();
        // Dropped without finishing (an error answer, a client abort).
        let Begin::Reserved(r) = begin(&cache, key("k"), t) else {
            panic!("free key");
        };
        assert!(matches!(begin(&cache, key("k"), t), Begin::InFlight));
        drop(r);
        assert!(lock(&cache).is_empty());
        // A panic while it is held.
        let c2 = cache.clone();
        let panicked = std::panic::catch_unwind(move || {
            let Begin::Reserved(_r) = begin(&c2, key("k"), t) else {
                return;
            };
            panic!("the handler panicked");
        });
        assert!(panicked.is_err());
        assert!(lock(&cache).is_empty(), "a panic leaked the reservation");
        // Finished with a 2xx: replayed.
        let Begin::Reserved(r) = begin(&cache, key("k"), t) else {
            panic!("free key");
        };
        r.finish("f".into(), ok("x"));
        let Begin::Done { answer, .. } = begin(&cache, key("k"), t) else {
            panic!("not stored");
        };
        assert_eq!(answer, ok("x"));
    }

    #[test]
    fn entries_expire_after_the_ttl() {
        let mut c = IdempotencyCache::new();
        let t0 = Instant::now();
        store(&mut c, &key("a"), "f", "a", t0);
        store(&mut c, &key("b"), "f", "b", t0 + Duration::from_secs(60));
        let just_before = t0 + TTL - Duration::from_secs(1);
        assert_eq!(c.begin(&key("a"), just_before), done("f", "a"));
        let at_ttl = t0 + TTL;
        assert_eq!(c.begin(&key("b"), at_ttl), done("f", "b"));
        assert_eq!(c.len(), 1);
        // After expiry the key is free again, with any fingerprint.
        store(&mut c, &key("a"), "g", "a2", at_ttl);
        assert_eq!(c.begin(&key("a"), at_ttl), done("g", "a2"));
    }

    #[test]
    fn the_oldest_entry_is_evicted_past_the_cap() {
        let mut c = IdempotencyCache::new();
        let t = Instant::now();
        for i in 0..MAX_ENTRIES {
            store(&mut c, &key(&format!("k{i}")), "f", "x", t);
        }
        assert_eq!(c.len(), MAX_ENTRIES);
        store(&mut c, &key("newest"), "f", "x", t);
        assert_eq!(c.len(), MAX_ENTRIES);
        assert_eq!(c.begin(&key("k1"), t), done("f", "x"));
        assert_eq!(c.begin(&key("newest"), t), done("f", "x"));
        // `k0` was evicted: it is free again (this begin reserves it).
        assert!(matches!(c.begin(&key("k0"), t), Found::Reserved(_)));
    }

    #[test]
    fn an_in_flight_reservation_is_never_evicted() {
        let mut c = IdempotencyCache::new();
        let t = Instant::now();
        let mut serials = Vec::new();
        for i in 0..MAX_ENTRIES {
            let Found::Reserved(s) = c.begin(&key(&format!("k{i}")), t) else {
                panic!("k{i} not free");
            };
            serials.push(s);
        }
        // Every slot in flight: a new key is refused, nothing reserved or evicted.
        assert_eq!(c.begin(&key("one-more"), t), Found::Full);
        assert_eq!(c.sizes(), (MAX_ENTRIES, MAX_ENTRIES));
        // A duplicate of an in-flight key is still in flight (409), not `Full`.
        assert_eq!(c.begin(&key("k0"), t), Found::InFlight);
        assert_eq!(
            c.begin(&key(&format!("k{}", MAX_ENTRIES - 1)), t),
            Found::InFlight
        );
        // One completes: the next new key evicts it, never a reservation.
        c.complete(&key("k7"), serials[7], "f".into(), ok("x"));
        assert!(matches!(c.begin(&key("one-more"), t), Found::Reserved(_)));
        assert_eq!(c.sizes(), (MAX_ENTRIES, MAX_ENTRIES));
        assert!(matches!(c.begin(&key("k7"), t), Found::Full));
        for i in (0..MAX_ENTRIES).filter(|i| *i != 7) {
            assert_eq!(c.begin(&key(&format!("k{i}")), t), Found::InFlight, "k{i}");
        }
        // One is released (an error answer): its slot is free again.
        c.release(&key("k0"), serials[0]);
        assert!(matches!(c.begin(&key("k7"), t), Found::Reserved(_)));
        assert_eq!(c.sizes(), (MAX_ENTRIES, MAX_ENTRIES));
    }

    #[test]
    fn the_order_index_stays_bounded_under_failing_requests() {
        let mut c = IdempotencyCache::new();
        let t = Instant::now();
        // An unexpired completed entry at the front of the order.
        store(&mut c, &key("kept"), "f", "x", t);
        for i in 0..10_000 {
            let k = key(&format!("fail{i}"));
            let Found::Reserved(serial) = c.begin(&k, t) else {
                panic!("fail{i} not free");
            };
            let mut err = ok("bad");
            err.status = 400;
            c.complete(&k, serial, "f".into(), err);
            if i % 2 == 0 {
                // Also released by the drop guard: a no-op the second time.
                c.release(&k, serial);
            }
            assert_eq!(c.sizes(), (1, 1), "after fail{i}");
        }
        assert_eq!(c.begin(&key("kept"), t), done("f", "x"));
    }

    #[test]
    fn the_order_index_matches_the_map_through_expiry_and_eviction() {
        let mut c = IdempotencyCache::new();
        let t0 = Instant::now();
        for i in 0..MAX_ENTRIES + 10 {
            store(&mut c, &key(&format!("k{i}")), "f", "x", t0);
            let (map, order) = c.sizes();
            assert_eq!(map, order);
            assert!(map <= MAX_ENTRIES);
        }
        let Found::Reserved(_) = c.begin(&key("late"), t0 + TTL) else {
            panic!("late not free");
        };
        assert_eq!(c.sizes(), (1, 1));
    }

    #[test]
    fn replacing_an_entry_leaves_no_stale_eviction() {
        let mut c = IdempotencyCache::new();
        let t0 = Instant::now();
        store(&mut c, &key("a"), "f", "old", t0);
        // Expired, then stored again later: the old queue slot must not evict it.
        let later = t0 + TTL + Duration::from_secs(1);
        store(&mut c, &key("a"), "f", "new", later);
        assert_eq!(c.begin(&key("a"), later), done("f", "new"));
        assert_eq!(c.len(), 1);
    }
}
