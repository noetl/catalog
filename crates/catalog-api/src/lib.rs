//! **The catalog's only interface.** `/api/catalog/*` over the EHDB-backed store.
//!
//! # No SQL, of any kind
//!
//! There is no DDL parser, no SQL query interface, no SQL-shaped access layer, and no
//! query language standing in for one. Declaring an object type, writing objects /
//! attributes / relations, and every read — including the reverse lookups and the
//! relation graph — happen through these endpoints. The storage half is enforced
//! mechanically by AC1 (no database driver in any manifest, no SQL literal in any
//! non-test source).
//!
//! # Why writes are serialized behind a mutex
//!
//! Not a shortcut — the honest implementation of a constraint EHDB imposes. The store
//! runs `shard_count = 1` with a **single writer per partition**, because `ehdb-l0` has
//! no authoritative election (spec assumption 5). `append_writer_assigned` also depends
//! on a monotonic `global_sequence`, which two concurrent writers would interleave,
//! violating the ascending-`sort_key` contract that the sparse index, MinMax pruning and
//! merge all rely on. A `Mutex` is what that assumption looks like in code.
//!
//! # Auth
//!
//! Writes and the lifecycle tick require the internal bearer token, mirroring
//! `noetl/server`'s `/api/internal/*` guard exactly: **503** when the token env is unset
//! (no permissive default for a privileged surface), **403** on a missing, malformed or
//! mismatched header. **v1** reads are open, because the catalog's content is the
//! platform's own object inventory rather than tenant data. That currently includes
//! [`handlers::by_attribute`], which has no auth guard even though the *question* it
//! answers (for example `uses_credential.*`) is sensitive. PR 21 plans a `read-sensitive`
//! guard on `by_attribute` for `uses_credential.*` queries only, not on every
//! `by_attribute` call (`design/unified-catalog.md` §6, §7); until then any caller can
//! run them, and `tests/gap_characterization.rs` pins that.
//!
//! ⚠ **Every v2 read (`/api/catalog/v2/*`, [`v2`]) requires the internal token too**
//! (roadmap PR 19, owner sign-off item): a departure from §6 "reads stay open", taken
//! because the v2 reads serve content (`blob`, `locks`) and the scoped tokens that
//! would let a caller read without the write token arrive only in PR 21. It is enforced
//! by a middleware `route_layer` on the v2 routes ([`v2::guard`]), before any extractor
//! runs, so an unauthenticated v2 request is refused without its body being read. It
//! wraps matched v2 routes only: the v1 read routes and the app's 404 for an unknown
//! path (v1 or v2) are unchanged. axum adds the path's `Allow` header to a v2 auth
//! refusal on a method the path does not serve, outside every layer of the app
//! router, so [`router`] serves the finished app as the fallback of an outer,
//! route-less router whose `map_response` layer
//! ([`v2::strip_allow_from_auth_refusals`]) removes `Allow` from guard-marked
//! refusals only, after the app has answered; it changes no other response.

use std::any::Any;
use std::sync::{Arc, Mutex};

use axum::Router;
use catalog_model::CatalogRepository;
use catalog_store::CatalogStore;

pub mod auth;
pub mod handlers;
pub mod v2;

/// The env var carrying the internal API token, named identically to the server's so a
/// deployment sets one value.
pub const TOKEN_ENV: &str = "NOETL_INTERNAL_API_TOKEN";

/// The repository the API serves, behind the single-writer mutex.
///
/// A trait object rather than a type parameter: axum state must be one concrete type,
/// and a generic `ApiState<S>` would thread `S` through the router and every handler for
/// no runtime gain — each request already takes a lock, so one vtable call is noise.
/// `Send` is required because the state crosses tokio worker threads.
pub type SharedRepository = Arc<Mutex<dyn CatalogRepository + Send>>;

/// The **same** single-writer mutex as [`SharedRepository`], typed as the concrete
/// EHDB-backed store, for the v2 reads ([`v2`]) that the storage-neutral
/// [`CatalogRepository`] trait does not carry (revisions, tags, graph, pointers,
/// lineage). Roadmap PR 19 deliberately does not widen that trait.
///
/// ⚠ Not a second lock: [`ApiState::new`] / [`ApiState::with_token`] build one
/// `Arc<Mutex<CatalogStore>>` and hand out two views of it (the trait-object view is
/// an unsizing coercion of the same `Arc`), so a v1 write and a v2 read still
/// serialize on one mutex, and a poisoned lock is poisoned for both.
pub type ConcreteStore = Arc<Mutex<CatalogStore>>;

/// Shared state: the single-writer store, and the expected internal token.
///
/// ⚠ The token lives **in state**, read from the environment once at startup, rather
/// than being read from a process global inside the auth guard. That is not a test
/// convenience — it is the better design, and the workspace's `unsafe_code = "forbid"`
/// lint is what surfaced it: a guard that reads `std::env` per request can only be tested
/// by mutating a process global, which needs `unsafe` and races every other test in the
/// binary. State-carried config is explicit, injectable, and has no hidden global.
///
/// ⚠ **API note (PR 19):** `ApiState` gained the crate-private `concrete` field, so an
/// external crate can no longer build it with a struct literal; build it with
/// [`ApiState::new`] / [`ApiState::with_token`] (nothing in this repository used a
/// literal). `#[non_exhaustive]` states that deliberately; the `pub` fields stay
/// readable.
#[derive(Clone)]
#[non_exhaustive]
pub struct ApiState {
    pub store: SharedRepository,
    /// `None` means **unconfigured**, which refuses every write (and every v2 read) with
    /// 503. It never means "allow" — a privileged surface gets no permissive default.
    pub token: Option<String>,
    /// The concrete view of [`Self::store`] (see [`ConcreteStore`]); `None` when the
    /// repository is not a `catalog_store::CatalogStore`, in which case every v2 read
    /// answers 503 and the v1 routes are unaffected.
    pub(crate) concrete: Option<ConcreteStore>,
}

impl ApiState {
    /// Reads the expected token from [`TOKEN_ENV`]. An unset or blank value is `None`.
    ///
    /// Takes any [`CatalogRepository`]; the binary passes a `catalog_store::CatalogStore`.
    pub fn new<S: CatalogRepository + Send + 'static>(store: S) -> Self {
        let token = std::env::var(TOKEN_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty());
        let (store, concrete) = share(store);
        Self {
            store,
            token,
            concrete,
        }
    }

    /// Explicit token, for tests and for a caller that sources it elsewhere.
    pub fn with_token<S: CatalogRepository + Send + 'static>(
        store: S,
        token: Option<String>,
    ) -> Self {
        let (store, concrete) = share(store);
        Self {
            store,
            token: token.filter(|v| !v.trim().is_empty()),
            concrete,
        }
    }
}

/// Put `store` behind the single mutex, keeping a concrete [`ConcreteStore`] view of
/// that **same** mutex when `S` is a `CatalogStore`.
///
/// A runtime type check (`Any`), so the public constructors keep their generic
/// signature (no caller changes) and the storage-neutral trait is not widened with
/// v2 reads. Any other repository type is wrapped exactly as before.
fn share<S: CatalogRepository + Send + 'static>(
    store: S,
) -> (SharedRepository, Option<ConcreteStore>) {
    let mut slot = Some(store);
    let concrete = (&mut slot as &mut dyn Any)
        .downcast_mut::<Option<CatalogStore>>()
        .and_then(Option::take);
    if let Some(concrete) = concrete {
        let concrete: ConcreteStore = Arc::new(Mutex::new(concrete));
        let shared: SharedRepository = concrete.clone();
        return (shared, Some(concrete));
    }
    match slot {
        Some(other) => (Arc::new(Mutex::new(other)), None),
        // `slot` is emptied only by the downcast branch, which returned above.
        None => unreachable!("the repository is moved out only for a CatalogStore"),
    }
}

/// Every route the catalog exposes. **This list is the catalog's entire surface**
/// ([`routes`]), wrapped once so v2 auth refusals carry no `Allow` header.
///
/// ⚠ **Why the wrapper, and why it is a separate router.** axum adds a path's `Allow`
/// header in the route future of that path's method router, which sits **outside**
/// every layer applied to that method router — including a `Router::layer` on the same
/// router (axum 0.8.9 `routing/mod.rs` `Router::layer` → each `MethodRouter::layer`;
/// `routing/route.rs` `RouteFuture::poll` inserts `Allow` after the layered service
/// answered). A strip layer on the app router itself therefore runs **before** the
/// header exists and removes nothing (round 4's mistake). So the finished app is the
/// `fallback_service` of an outer router with **no routes**: every request reaches
/// the app unchanged (same URI, method, headers and body), the app answers it
/// completely — `Allow` included — and only then does the outer `map_response`
/// ([`v2::strip_allow_from_auth_refusals`]) see the response. The outer router has
/// no method router, so it adds no `Allow` of its own, and its fallback route future
/// changes nothing the app already set (a `Content-Length` already present is kept;
/// a `HEAD` body is already empty). The strip touches only a response the v2 guard
/// marked ([`v2::AuthRefusal`]); every other answer — every v1 route, v1's empty 405
/// with `Allow`, the empty 404, any authenticated v2 answer — passes through
/// unchanged.
pub fn router(state: ApiState) -> Router {
    Router::new()
        .fallback_service(routes(state))
        .layer(axum::middleware::map_response(
            v2::strip_allow_from_auth_refusals,
        ))
}

/// The catalog's routes, without the [`router`] wrapper.
fn routes(state: ApiState) -> Router {
    use axum::routing::{get, post};
    Router::new()
        .route("/api/catalog/health", get(handlers::health))
        // --- object types ---
        .route(
            "/api/catalog/types",
            post(handlers::declare_type).get(handlers::list_types),
        )
        .route("/api/catalog/types/{name}", get(handlers::get_type))
        // --- objects ---
        .route(
            "/api/catalog/objects",
            post(handlers::register_object).get(handlers::list_objects),
        )
        .route(
            "/api/catalog/objects/{*path}",
            get(handlers::get_object).delete(handlers::archive_object),
        )
        // ⚠ NOT `/objects/{*path}/restore`: a catch-all segment swallows everything
        // after it, and axum refuses the pair outright ("Insertion failed due to
        // conflict"). A body-carrying sibling is also the shape the platform's own
        // `POST /api/catalog/restore` already uses.
        .route("/api/catalog/restore", post(handlers::restore_object))
        // --- attributes ---
        .route("/api/catalog/attributes", post(handlers::set_attribute))
        .route(
            "/api/catalog/attributes/{*path}",
            get(handlers::get_attributes).delete(handlers::unset_attribute),
        )
        // The reverse attribute lookup — "which objects carry attribute N".
        .route("/api/catalog/by-attribute", get(handlers::by_attribute))
        // --- relations ---
        .route(
            "/api/catalog/relations",
            post(handlers::assert_relation).delete(handlers::retract_relation),
        )
        .route(
            "/api/catalog/relations/{*path}",
            get(handlers::relations_from),
        )
        // The reverse relation lookup — "what references this object".
        .route(
            "/api/catalog/relations-to/{*path}",
            get(handlers::relations_to),
        )
        // --- bulk ingest: walk a whole source over the API ---
        .route("/api/catalog/ingest", post(handlers::ingest))
        // --- the constraints this catalog enforces, and where ---
        .route("/api/catalog/constraints", get(handlers::constraints))
        // --- lifecycle + observability ---
        .route("/api/catalog/tick", post(handlers::tick))
        .route("/metrics", get(handlers::metrics))
        // --- the v2 read API (roadmap PR 19): reads only, every one behind the token ---
        .merge(v2::routes(&state))
        .with_state(state)
}
