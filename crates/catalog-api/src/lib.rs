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
//! # Auth (roadmap PR 21: scoped tokens)
//!
//! Every route's access rule is one row of [`policy::POLICY`] (method + route template
//! → the scopes it accepts), checked by middleware before any extractor runs; a route
//! missing from the table is denied. Four bearer tokens, compared in constant time
//! against every configured one ([`auth::bearer_class`]), with **no implication between
//! scopes** — the internal token keeps exactly the capabilities it had before PR 21:
//!
//! * [`TOKEN_ENV`] (internal): every v1 write, ingest and tick (503 unset, 403
//!   otherwise, mirroring `noetl/server`'s `/api/internal/*` guard byte for byte), and
//!   every v2 route except the yank, a sensitive search, `rdeps` and `audit`;
//! * [`READ_SENSITIVE_TOKEN_ENV`]: **only** sensitive reads — v1 `by-attribute` and v2
//!   `search?attr=` for a sensitive name ([`policy::is_sensitive_attribute`]), and
//!   (PR 21b, [`v2_sensitive`]) v2 `rdeps` and `audit`; the internal token is not
//!   accepted there, and [`V2_READS_OPEN_ENV`] does not open them. A namespace-scoped
//!   grant reads a sensitive v1 `by-attribute` only with `ns=<granted namespace>`;
//! * [`PUBLISH_TOKEN_ENV`]: v2 publish, tag moves/removals, pointer registration and
//!   non-yank lifecycle transitions (alongside the internal token);
//! * [`ADMIN_TOKEN_ENV`]: the yank only.
//!
//! Scoped tokens default unset with no fallback; one that is blank, equal to the
//! internal token or equal to another scoped token is unconfigured. A scoped token
//! may touch only the namespaces [`TOKEN_NAMESPACES_ENV`] grants it ([`namespaces`]);
//! the internal token is unrestricted. **v1** reads other than a sensitive
//! `by-attribute` stay open; v2 reads need the internal token unless
//! [`V2_READS_OPEN_ENV`] is `on`. API ingest reads only under
//! [`INGEST_ROOTS_ENV`] ([`ingest_roots`]; unset denies it).
//!
//! ⚠ **Every v2 read (`/api/catalog/v2/*`, [`v2`]) requires the internal token by
//! default** (roadmap PR 19, owner sign-off item): a departure from §6 "reads stay
//! open", taken because the v2 reads serve content (`blob`, `locks`). PR 21 keeps it
//! as the default and adds the explicit opt-in [`V2_READS_OPEN_ENV`]. It is enforced
//! by a middleware `route_layer` on the v2 routes ([`v2::guard`]), before any extractor
//! runs, so an unauthenticated v2 request is refused without its body being read. It
//! wraps matched v2 routes only: the v1 read routes and the app's 404 for an unknown
//! path (v1 or v2) are unchanged. axum adds the path's `Allow` header to a v2 auth
//! refusal on a method the path does not serve, outside every layer of the app
//! router, so [`router`] serves the finished app as the fallback of an outer,
//! route-less router whose `map_response` layer
//! ([`v2::strip_allow_from_auth_refusals`]) removes `Allow` from guard-marked
//! refusals only, after the app has answered; it changes no other response.
//!
//! **v2 writes** ([`v2_write`], roadmap PR 20a) use the same guard shape and the same
//! refusal bytes, checked before any extractor and marked for the `Allow` strip: the
//! internal token or (PR 21) the publish token where [`policy::POLICY`] lists it. The
//! one **admin** action — `POST /api/catalog/v2/lifecycle` with `to: "yanked"` —
//! requires [`ADMIN_TOKEN_ENV`] instead: 503 when that is unconfigured, 403 for any
//! other bearer. **Deliberately, an unconfigured deployment refuses everything:** while
//! [`TOKEN_ENV`] is unset, every v2 route answers 503 `unconfigured`, whatever scoped
//! token is configured (settled; no scoped-only fallback). Behind auth, every v2 write
//! is also gated by `CATALOG_V2_WRITES` (default off): 503 `v2_writes_disabled` before
//! the body is read.

use std::any::Any;
use std::sync::{Arc, Mutex};

use axum::Router;
use catalog_model::CatalogRepository;
use catalog_store::CatalogStore;

pub mod auth;
pub mod b64;
pub mod handlers;
pub mod idempotency;
pub mod ingest_roots;
pub mod namespaces;
pub mod policy;
pub mod secret_scan;
pub mod v2;
pub mod v2_sensitive;
pub mod v2_write;

pub use auth::AuthClass;
pub use ingest_roots::IngestRoots;
pub use namespaces::NamespaceGrants;

/// The env var carrying the internal API token, named identically to the server's so a
/// deployment sets one value.
pub const TOKEN_ENV: &str = "NOETL_INTERNAL_API_TOKEN";

/// The env var carrying the **admin** token (design §6 `CATALOG_TOKEN_ADMIN`; PR 20a).
/// **Default unset**, and unset (or blank, or equal to [`TOKEN_ENV`]'s value or to
/// another scoped token) means every admin route answers 503 — there is no fallback
/// to the internal token (owner sign-off). The only admin action is a lifecycle
/// transition to `yanked`.
pub const ADMIN_TOKEN_ENV: &str = "CATALOG_TOKEN_ADMIN";

/// The env var carrying the **read-sensitive** token (§6; PR 21): sensitive reads
/// only. Default unset (no fallback); normalised like [`ADMIN_TOKEN_ENV`].
pub const READ_SENSITIVE_TOKEN_ENV: &str = "CATALOG_TOKEN_READ_SENSITIVE";

/// The env var carrying the **publish** token (§6; PR 21). Default unset (no
/// fallback); normalised like [`ADMIN_TOKEN_ENV`].
pub const PUBLISH_TOKEN_ENV: &str = "CATALOG_TOKEN_PUBLISH";

/// `on` opens the plain v2 reads to callers without a token (PR 21). Strict: `on` or
/// `off` (default off); any other value fails startup. Never opens a sensitive read
/// or a write, and has no effect on v1.
pub const V2_READS_OPEN_ENV: &str = "CATALOG_V2_READS_OPEN";

/// The namespaces each scoped token may touch (ADR-5; PR 21; [`namespaces`]).
pub const TOKEN_NAMESPACES_ENV: &str = "CATALOG_TOKEN_NAMESPACES";

/// The directories API ingest may read (PR 21; [`ingest_roots`]). Unset denies it.
pub const INGEST_ROOTS_ENV: &str = "CATALOG_INGEST_ROOTS";

/// A configuration value refused at startup. Names the variable (and, for a list,
/// the 1-based entry), **never the value**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupError {
    pub variable: &'static str,
    pub message: &'static str,
    pub entry: Option<usize>,
}

impl StartupError {
    pub(crate) fn new(variable: &'static str, message: &'static str) -> Self {
        StartupError {
            variable,
            message,
            entry: None,
        }
    }

    pub(crate) fn at_entry(mut self, entry: usize) -> Self {
        self.entry = Some(entry);
        self
    }
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.entry {
            Some(n) => write!(f, "{} (entry {n}): {}", self.variable, self.message),
            None => write!(f, "{}: {}", self.variable, self.message),
        }
    }
}

impl std::error::Error for StartupError {}

/// **A PR 21 text variable, strictly** (`CATALOG_V2_READS_OPEN`,
/// `CATALOG_TOKEN_NAMESPACES` and the three scoped tokens): unset is `None`, a
/// value is `Some`, and a value that is **not valid UTF-8** is a [`StartupError`]
/// naming the variable (never its value) — not silently "unset".
/// `CATALOG_INGEST_ROOTS` is read as an `OsString` (paths need not be UTF-8) and does
/// not go through this.
pub fn env_text(
    variable: &'static str,
    raw: Option<std::ffi::OsString>,
) -> Result<Option<String>, StartupError> {
    match raw {
        None => Ok(None),
        Some(value) => value
            .into_string()
            .map(Some)
            .map_err(|_| StartupError::new(variable, "is not valid UTF-8")),
    }
}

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
///
/// ⚠ **API note (PR 21):** [`ApiState::new`] reads every PR 21 variable and is now
/// **fallible** ([`StartupError`]: an invalid [`V2_READS_OPEN_ENV`],
/// [`TOKEN_NAMESPACES_ENV`] or [`INGEST_ROOTS_ENV`] fails startup). The admin token
/// moved into the crate-private scoped-token set; use [`ApiState::configured`].
#[derive(Clone)]
#[non_exhaustive]
pub struct ApiState {
    pub store: SharedRepository,
    /// `None` means **unconfigured**, which refuses every write (and every v2 route) with
    /// 503. It never means "allow" — a privileged surface gets no permissive default.
    pub token: Option<String>,
    /// The concrete view of [`Self::store`] (see [`ConcreteStore`]); `None` when the
    /// repository is not a `catalog_store::CatalogStore`, in which case every v2 read
    /// answers 503 and the v1 routes are unaffected.
    pub(crate) concrete: Option<ConcreteStore>,
    /// The **scoped** tokens (read-sensitive, publish, admin), normalised: `None` when
    /// unset, blank, equal to the internal token or equal to another scoped token — all
    /// mean "unconfigured", so a route that accepts only that scope answers 503. Never
    /// a fallback to the internal token (owner sign-off: a deviation from §6's
    /// "defaults to the internal token").
    pub(crate) scoped: auth::ScopedTokens,
    /// [`V2_READS_OPEN_ENV`]: the plain v2 reads need no token. Default off.
    pub(crate) v2_reads_open: bool,
    /// [`TOKEN_NAMESPACES_ENV`]: what each scoped token may touch. Default: nothing.
    pub(crate) namespaces: NamespaceGrants,
    /// [`INGEST_ROOTS_ENV`]: where API ingest may read. Default: nowhere (503).
    pub(crate) ingest_roots: IngestRoots,
    /// The v2 writes' `Idempotency-Key` replay cache ([`idempotency`]). In memory,
    /// shared by every clone of this state, lost on restart.
    pub(crate) idempotency: Arc<Mutex<idempotency::IdempotencyCache>>,
}

impl ApiState {
    /// **The binary's constructor**: reads every variable once — [`TOKEN_ENV`], the
    /// three scoped tokens ([`READ_SENSITIVE_TOKEN_ENV`], [`PUBLISH_TOKEN_ENV`],
    /// [`ADMIN_TOKEN_ENV`]), [`V2_READS_OPEN_ENV`], [`TOKEN_NAMESPACES_ENV`] and
    /// [`INGEST_ROOTS_ENV`]. An unset or blank token is `None`; a scoped token equal to
    /// another configured token is `None` too (a warning names the variable once,
    /// never the value). An invalid flag, namespace map or ingest root — or a PR 21
    /// text variable that is not valid UTF-8 ([`env_text`]) — is a [`StartupError`].
    ///
    /// Takes any [`CatalogRepository`]; the binary passes a `catalog_store::CatalogStore`.
    pub fn new<S: CatalogRepository + Send + 'static>(store: S) -> Result<Self, StartupError> {
        // The internal token keeps its pre-PR 21 reading: unset or unreadable is `None`
        // (every write and every v2 route 503s). Every PR 21 variable is strict.
        let token = std::env::var(TOKEN_ENV)
            .ok()
            .filter(|v| !v.trim().is_empty());
        let var = |name: &'static str| env_text(name, std::env::var_os(name));
        let reads_open = policy::v2_reads_open_from_env_value(var(V2_READS_OPEN_ENV)?.as_deref())?;
        let grants = NamespaceGrants::from_env_value(var(TOKEN_NAMESPACES_ENV)?.as_deref())?;
        let roots = IngestRoots::from_env_value(std::env::var_os(INGEST_ROOTS_ENV).as_deref())?;
        let mut state = Self::build(store, token)
            .with_read_sensitive_token(var(READ_SENSITIVE_TOKEN_ENV)?)
            .with_publish_token(var(PUBLISH_TOKEN_ENV)?)
            .with_admin_token(var(ADMIN_TOKEN_ENV)?)
            .with_v2_reads_open(reads_open)
            .with_token_namespaces(grants);
        state.ingest_roots = roots;
        Ok(state)
    }

    /// Explicit token, for tests and for a caller that sources it elsewhere. Every
    /// scoped token starts unconfigured, v2 reads closed, no namespace granted and no
    /// ingest root; set them with the `with_*` builders.
    pub fn with_token<S: CatalogRepository + Send + 'static>(
        store: S,
        token: Option<String>,
    ) -> Self {
        Self::build(store, token.filter(|v| !v.trim().is_empty()))
    }

    fn with_scoped(mut self, class: AuthClass, value: Option<String>) -> Self {
        let internal = self.token.clone();
        self.scoped.set(class, value, internal.as_deref());
        self
    }

    /// Set the admin token (PR 20a). Unset, blank, or equal to the internal token or
    /// another scoped token leaves admin routes **unconfigured** (503; a warning names
    /// the variable once per process, never the value).
    pub fn with_admin_token(self, admin: Option<String>) -> Self {
        self.with_scoped(AuthClass::Admin, admin)
    }

    /// Set the read-sensitive token (PR 21); normalised like [`Self::with_admin_token`].
    pub fn with_read_sensitive_token(self, token: Option<String>) -> Self {
        self.with_scoped(AuthClass::ReadSensitive, token)
    }

    /// Set the publish token (PR 21); normalised like [`Self::with_admin_token`].
    pub fn with_publish_token(self, token: Option<String>) -> Self {
        self.with_scoped(AuthClass::Publish, token)
    }

    /// Open (or close) the plain v2 reads to callers without a token
    /// ([`V2_READS_OPEN_ENV`]). Never opens a sensitive read or a write.
    pub fn with_v2_reads_open(mut self, open: bool) -> Self {
        self.v2_reads_open = open;
        self
    }

    /// Set the namespace grants of the scoped tokens ([`TOKEN_NAMESPACES_ENV`]).
    pub fn with_token_namespaces(mut self, grants: NamespaceGrants) -> Self {
        self.namespaces = grants;
        self
    }

    /// Set the ingest roots ([`INGEST_ROOTS_ENV`]): every entry is validated and
    /// canonicalized exactly as at startup ([`IngestRoots::new`]).
    pub fn with_ingest_roots<I, P>(mut self, roots: I) -> Result<Self, StartupError>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<std::path::Path>,
    {
        self.ingest_roots = IngestRoots::new(roots)?;
        Ok(self)
    }

    /// Whether the token of `class` is configured (after normalisation).
    pub fn configured(&self, class: AuthClass) -> bool {
        self.expected(class).is_some()
    }

    /// Whether the plain v2 reads are open ([`V2_READS_OPEN_ENV`]).
    pub fn v2_reads_open(&self) -> bool {
        self.v2_reads_open
    }

    /// The namespace grants ([`TOKEN_NAMESPACES_ENV`]).
    pub fn token_namespaces(&self) -> &NamespaceGrants {
        &self.namespaces
    }

    /// The ingest roots ([`INGEST_ROOTS_ENV`]).
    pub fn ingest_roots(&self) -> &IngestRoots {
        &self.ingest_roots
    }

    /// The effective token of `class`, if configured.
    pub(crate) fn expected(&self, class: AuthClass) -> Option<&str> {
        match class {
            AuthClass::Internal => self.token.as_deref(),
            other => self.scoped.get(other),
        }
    }

    fn build<S: CatalogRepository + Send + 'static>(store: S, token: Option<String>) -> Self {
        let (store, concrete) = share(store);
        Self {
            store,
            token,
            concrete,
            scoped: auth::ScopedTokens::default(),
            v2_reads_open: false,
            namespaces: NamespaceGrants::none(),
            ingest_roots: IngestRoots::none(),
            idempotency: Arc::new(Mutex::new(idempotency::IdempotencyCache::new())),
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
/// ([`routes`]; its access rules are [`policy::POLICY`], one row per method and
/// route), wrapped once so auth refusals carry no `Allow` header.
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
        // --- PR 21: every v1 route is checked against the policy table before any
        // extractor runs: a v1 write's internal-token check (byte-identical v1
        // refusal) happens here, before its body is read; an unserved method is
        // axum's own 405; a route missing from the table is denied. Added here,
        // before the v2 merges, so it wraps the v1 routes only. ---
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            policy::v1_guard,
        ))
        // --- the v2 read API (roadmap PR 19): reads only, every one behind the token ---
        .merge(v2::routes(&state))
        // --- the v2 write API (roadmap PR 20a), behind the token and the v2 gate ---
        // Merged after the reads: `/api/catalog/v2/pointers` is on both (GET read,
        // POST write), and axum merges the two method routers of that one path.
        .merge(v2_write::routes(&state))
        .with_state(state)
}
