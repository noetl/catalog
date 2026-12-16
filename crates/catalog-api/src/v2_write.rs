//! **The v2 write API** (`/api/catalog/v2/*`; design/unified-catalog.md §4.3, §6;
//! roadmap PR 20a — every v2 write except bundles).
//!
//! | Method | Path | Store method | Answer |
//! |---|---|---|---|
//! | POST | `/publish` | `publish_generic` | 201 / 200 (dedup) [`PublishedView`] |
//! | POST | `/import` | `import_generic` | 201 / 200 (replay), same body; **internal token** |
//! | PUT | `/tags/{*path}` | `move_tag` (CAS) | 200 `{previous,current,changed}` |
//! | DELETE | `/tags/{*path}?tag=&expected=` | `remove_tag` (CAS) | 200, same body |
//! | POST | `/lifecycle` | `transition_lifecycle` | 200 `{path,revision,state}`; yank: **admin** |
//! | POST | `/pointers` | `register_pointer` | 201 / 200 [`PointerView`] (never the `uri`) |
//! | POST | `/lineage/observed` | `record_observed_lineage_batch` | 200 `{count,items}` |
//!
//! **Deferred to PR 20b** (they need PR #51's ML-DSA verifier, strict trust-config
//! parser and base64 crate): `publish/bundle`, `/keys`, `/trust`, `publisher_key` /
//! `trust_policy` persistence and the `CATALOG_TRUST_CONFIG` seed. None is routed:
//! they are the router's empty 404 like any unknown path.
//!
//! # Order of checks (every route)
//!
//! 1. **Auth**, in [`guard`] (a `route_layer`, before any extractor, the body
//!    unread), from the policy table ([`crate::policy::POLICY`]): the internal token
//!    ([`TOKEN_ENV`](crate::TOKEN_ENV)) unset is 503 `unconfigured` on every route;
//!    otherwise **publish, tag moves/removals, pointers and non-yank lifecycle**
//!    accept the internal or (PR 21) the **publish** token
//!    ([`PUBLISH_TOKEN_ENV`](crate::PUBLISH_TOKEN_ENV)); `/import` and
//!    `/lineage/observed` take the internal token only. A refusal is the v2 read
//!    guard's uniform 403 (or 503 `scope_unconfigured` when every accepted scope is
//!    unset), marked [`AuthRefusal`] so no `Allow` header leaks. The **admin** token
//!    ([`ADMIN_TOKEN_ENV`](crate::ADMIN_TOKEN_ENV)) is accepted **only** on
//!    `/lifecycle`, and there a transition to `yanked` **requires** it: 503
//!    `admin_unconfigured` when it is unconfigured, 403 with the uniform auth body for
//!    any other bearer — decided right after the body is parsed, before any other
//!    check and any store work. Every other transition requires the internal or the
//!    publish token (the admin token is refused, 403). Then, for a **scoped** token,
//!    the target path's namespace must be granted
//!    ([`CATALOG_TOKEN_NAMESPACES`](crate::TOKEN_NAMESPACES_ENV)): 403
//!    `namespace_forbidden`, checked right after the path is parsed by
//!    `CatalogPath` and before any store work. Tokens are compared in constant time.
//! 2. **The v2 gate** ([`catalog_store::V2_WRITES_ENV`], default off), in [`guard`]
//!    after auth and before the body is read: **503 `v2_writes_disabled`**, nothing
//!    appended. The store's own gate (a 400-class refusal) stays as the backstop.
//! 3. A percent-escape of an ASCII byte in the raw path: 400 `percent_encoded_path`
//!    (as the reads).
//! 4. `Idempotency-Key` ([`idempotency`]), when present: 400 when malformed. The
//!    entry is keyed by the auth class, the method, the matched route template, the
//!    decoded path parameters, the decoded query parameters sorted by name, and the
//!    key; it is **reserved atomically before the handler runs**, so a concurrent
//!    request with the same entry key is 409 `idempotency_key_in_flight` (not run).
//!    A completed entry is replayed exactly (same fingerprint: the key plus the body
//!    and the actor) or refused, 422 `idempotency_key_reused`. When all
//!    [`idempotency::MAX_ENTRIES`] slots hold in-flight reservations, a new keyed
//!    request is **503 `idempotency_cache_full`** (not run). Reading the body
//!    there is 413 `body_too_large` only over the limit, else 400
//!    `body_unreadable`.
//! 5. The body (`deny_unknown_fields`, ≤ [`MAX_BODY_BYTES`]: 413 / 400), then the
//!    route's own validation, the `X-NoETL-Actor` header, the secret scan, and the
//!    store call under the single-writer mutex.
//!
//! # Refusals
//!
//! * The reserved **`system`** namespace, on every route: 400 `system_namespace`
//!   (checked here first, and enforced again by the store).
//! * **Managed resource types** on publish / import
//!   ([`catalog_store::MANAGED_RESOURCE_TYPES`]: `lock`, `dataset`, `artifact`,
//!   `model`, `credential`, `publisher_key`, `trust_policy`, `bundle`) and managed
//!   media types: 400 `type_not_publishable` (store-enforced too).
//! * **Inline secret material** ([`crate::secret_scan`]) in publish / import content,
//!   the publish `media_type`, the publish / import `semver`, a lifecycle `reason`,
//!   the `X-NoETL-Actor` value and a string-form lineage `execution_id`: 400
//!   `inline_secret`, a fixed message; the match is never echoed or logged.
//! * Publish: `lifecycle` other than `published` (`draft` included: there is no
//!   initial Draft) is 400 `unsupported_lifecycle`; a caller `revision` is an unknown
//!   field (400 `invalid_body`); `expect_digest` that does not match the content is
//!   409 `digest_mismatch`, checked before anything is written. Publish carries no
//!   `source`, so it can never claim `server:` provenance.
//! * Import: `source` must be `server:<catalog_id>` (checked whole here and again in
//!   the store); **any presence** of `archived_at` (`null` included) and a
//!   `lifecycle` other than the string `published` (`null` included) are refused
//!   (400; archive replay is deferred); revision 0 is 400. The import body has **no
//!   `media_type`**, so only `playbook` and `tool` (the two types with a default
//!   media type) can be imported in PR 20a: any other type is 400
//!   `missing_media_type` (an optional `media_type` is a PR 20b candidate).
//!
//! # Errors
//!
//! `{"error":{"code":…,"message":…}}` like the reads, plus `index` (a lineage item)
//! and `expected_revision` (an import gap). Every message is a `&'static str` by
//! type: no request text, no store prose. 400 validation, 403/503 auth, 404 nothing
//! there, 409 a conflict with recorded state (CAS, collision, gap, hole, illegal
//! transition, one type per path, a semver already bound), 413 body, 422 idempotency
//! key reuse, 500 storage (logged server-side, fixed text), 503 gate (and
//! `idempotency_cache_full`). The v1 error handling (`handlers::store_err`) and
//! every PR 19 read answer are unchanged.

use std::sync::MutexGuard;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, FromRequestParts, Path, Query, RawPathParams};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use axum::{Json, Router};
use catalog_model::lifecycle::{MEDIA_TYPE_PLAYBOOK, MEDIA_TYPE_TOOL};
use catalog_model::{
    canonical_digest, CatalogError, CatalogPath, DatasetPointer, Digest, Lifecycle, PublishRequest,
    RelationKind, TypeConflict, VersionMeta, VersionSelector,
};
use catalog_store::store::{MAX_ACTOR_BYTES, MAX_LIFECYCLE_REASON_BYTES};
use catalog_store::{
    is_managed_media_type, is_managed_resource_type, is_system_path, CatalogStore, ImportConflict,
    ObservedLineage, V2WriteError, MAX_LINEAGE_BATCH,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::idempotency::{self, Begin, EntryKey, StoredAnswer};
use crate::policy::{self, INTERNAL, INTERNAL_OR_PUBLISH, LIFECYCLE_EDGE};
use crate::v2::{self, AuthRefusal, V2Error, MAX_BODY_BYTES};
use crate::{b64, secret_scan, ApiState};

/// Who a request authenticated as (moved to [`crate::auth`] in PR 21; re-exported).
pub use crate::auth::AuthClass;

/// Every v2 write route as `(method, path)`. **This list is the v2 write surface**
/// (the reads are [`crate::v2::ROUTES`]); a test checks it against [`routes`].
pub const ROUTES: [(&str, &str); 7] = [
    ("POST", "/api/catalog/v2/publish"),
    ("POST", "/api/catalog/v2/import"),
    ("PUT", "/api/catalog/v2/tags/{*path}"),
    ("DELETE", "/api/catalog/v2/tags/{*path}"),
    ("POST", "/api/catalog/v2/lifecycle"),
    ("POST", "/api/catalog/v2/pointers"),
    ("POST", "/api/catalog/v2/lineage/observed"),
];

/// The one route that accepts the admin token (a transition to `yanked` requires it).
pub const LIFECYCLE_ROUTE: &str = "/api/catalog/v2/lifecycle";

/// The optional idempotency header.
pub const IDEMPOTENCY_KEY_HEADER: &str = "idempotency-key";

/// The optional audit-actor header (§6). Default: `token:<scope>` (`token:internal`,
/// `token:publish`, `token:admin`).
pub const ACTOR_HEADER: &str = "x-noetl-actor";

/// The v2 write routes, each behind [`guard`], the idempotency layer and the v2
/// body cap. Merged into [`crate::router`] **after** [`crate::v2::routes`]
/// (`/pointers` is on both: GET read, POST write; axum merges the method routers of
/// that path, and this router's guarded 405 fallback is the one kept, so an
/// unauthenticated unserved method there is refused with the same bytes as by the
/// read guard).
///
/// ⚠ `route_layer`s only (see [`crate::v2::routes`]): an unknown path stays the
/// router's empty 404. [`guard`] is added last, so it is outermost and runs before
/// the idempotency layer, the body limit and every extractor.
pub fn routes(state: &ApiState) -> Router<ApiState> {
    Router::new()
        .route("/api/catalog/v2/publish", post(publish))
        .route("/api/catalog/v2/import", post(import))
        .route(
            "/api/catalog/v2/tags/{*path}",
            put(move_tag).delete(remove_tag),
        )
        .route("/api/catalog/v2/lifecycle", post(lifecycle))
        .route("/api/catalog/v2/pointers", post(register_pointer))
        .route("/api/catalog/v2/lineage/observed", post(lineage_observed))
        .route_layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            idempotency_layer,
        ))
        .route_layer(middleware::from_fn_with_state(state.clone(), guard))
}

/// Whether `(method, matched route)` is one of [`ROUTES`].
pub fn is_write_route(method: &Method, route: &str) -> bool {
    ROUTES
        .iter()
        .any(|(m, p)| method.as_str() == *m && route == *p)
}

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// A v2 write error. Every text field is fixed by this module (module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: &'static str,
    /// The first refused item of a lineage batch.
    pub index: Option<usize>,
    /// The revision an import must come next (an `import_gap`).
    pub expected_revision: Option<u32>,
}

type WriteResult<T> = Result<T, WriteError>;

#[derive(Serialize)]
struct ErrorBody {
    error: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    code: &'static str,
    message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    expected_revision: Option<u32>,
}

impl IntoResponse for WriteError {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            error: ErrorDetail {
                code: self.code,
                message: self.message,
                index: self.index,
                expected_revision: self.expected_revision,
            },
        };
        (self.status, Json(body)).into_response()
    }
}

impl From<V2Error> for WriteError {
    fn from(e: V2Error) -> Self {
        WriteError {
            status: e.status,
            code: e.code,
            message: e.message,
            index: e.index,
            expected_revision: None,
        }
    }
}

impl WriteError {
    fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        WriteError {
            status,
            code,
            message,
            index: None,
            expected_revision: None,
        }
    }

    fn bad_request(code: &'static str, message: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn conflict(code: &'static str, message: &'static str) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    fn at_index(mut self, index: Option<usize>) -> Self {
        self.index = index;
        self
    }
}

/// The uniform 403, byte-identical to the read guard's.
fn forbidden() -> WriteError {
    v2::forbidden().into()
}

/// 403 `namespace_forbidden` (PR 21): a scoped token outside its granted namespaces.
fn namespace_forbidden() -> WriteError {
    v2::namespace_forbidden().into()
}

/// **The namespace check of a scoped token** (ADR-5, PR 21), on a path already parsed
/// by [`CatalogPath`] (the sole canonicalizer; `namespace()` is compared exactly). The
/// internal token is unrestricted; a scoped token may touch only the namespaces
/// `CATALOG_TOKEN_NAMESPACES` grants it (none without an entry).
fn check_namespace(state: &ApiState, class: AuthClass, path: &CatalogPath) -> WriteResult<()> {
    if state.namespaces.permits(class, path) {
        Ok(())
    } else {
        Err(namespace_forbidden())
    }
}

fn admin_unconfigured() -> WriteError {
    WriteError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "admin_unconfigured",
        "this admin action is not configured: the server has no usable admin token (it \
         is unset, blank, or equal to another configured token)",
    )
}

fn writes_disabled() -> WriteError {
    WriteError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "v2_writes_disabled",
        "v2 writes are disabled on this server (CATALOG_V2_WRITES is not \"on\"); nothing \
         was written",
    )
}

fn system_namespace() -> WriteError {
    WriteError::bad_request(
        "system_namespace",
        "the reserved `system` namespace is written only by internal seeding",
    )
}

fn type_not_publishable() -> WriteError {
    WriteError::bad_request(
        "type_not_publishable",
        "this resource type or media type is managed by its own writer (lock, pointer \
         types, credential, publisher_key, trust_policy, bundle) and is not published or \
         imported generically",
    )
}

fn inline_secret() -> WriteError {
    WriteError::bad_request(
        "inline_secret",
        "the request carries what looks like inline secret material (a key, token, \
         password, signed URL or credentials in a URL); reference secrets through the \
         keychain instead. Nothing was written",
    )
}

fn invalid_path() -> WriteError {
    WriteError::bad_request("invalid_path", "the path is not a canonical catalog path")
}

fn invalid_revision() -> WriteError {
    WriteError::bad_request(
        "invalid_revision",
        "`revision` must be a revision number of at least 1",
    )
}

fn invalid_request() -> WriteError {
    WriteError::bad_request(
        "invalid_request",
        "the catalog refused the request as invalid (an identifier, label, actor or value \
         it does not accept)",
    )
}

fn internal() -> WriteError {
    V2Error::internal().into()
}

/// A store error, by variant (never by message, never echoing it). Route handlers
/// specialise `InvalidState` / `AlreadyExists` before falling back to this.
fn store_failure(e: CatalogError) -> WriteError {
    match e {
        CatalogError::InvalidIdentifier(_) => invalid_request(),
        CatalogError::NotFound(_) => V2Error::not_found().into(),
        CatalogError::AlreadyExists(_) => {
            if TypeConflict::from_error(&e).is_some() {
                WriteError::conflict(
                    "type_conflict",
                    "the path is already recorded under another resource type (one type per \
                     path)",
                )
            } else {
                WriteError::conflict(
                    "already_exists",
                    "the request conflicts with what is recorded (a semver label is already \
                     bound, or the content is already recorded with another label)",
                )
            }
        }
        CatalogError::InvalidState(_) => WriteError::conflict(
            "invalid_state",
            "the request conflicts with the recorded state of the target",
        ),
        CatalogError::Storage(_) => {
            tracing::error!(error = %e, "catalog v2 write failed in storage");
            internal()
        }
    }
}

/// A generic-write error (publish / import / lineage), by variant.
fn generic_failure(e: V2WriteError) -> WriteError {
    match e {
        V2WriteError::SystemNamespace { .. } => system_namespace(),
        V2WriteError::TypeNotPublishable { .. } => type_not_publishable(),
        V2WriteError::Import { conflict, .. } => match conflict {
            ImportConflict::Collision => WriteError::conflict(
                "revision_collision",
                "this revision is already recorded with different content; an import never \
                 overwrites a revision",
            ),
            ImportConflict::Gap { expected } => WriteError {
                expected_revision: Some(expected),
                ..WriteError::conflict(
                    "import_gap",
                    "the revision is past the next expected one; back-fill the missing \
                     revisions in order, starting at `expected_revision`",
                )
            },
            ImportConflict::Hole { .. } => WriteError::conflict(
                "import_hole",
                "the revision was never recorded and lies below the next expected one; an \
                 import never fills a hole",
            ),
            ImportConflict::Orphan => WriteError::conflict(
                "import_refused",
                "the revision carries orphan archive/restore ops, so importing it would \
                 create a revision born archived",
            ),
        },
        V2WriteError::Catalog(e) => store_failure(e),
    }
}

/// A JSON body this route cannot read (413 / 400, fixed text).
fn body_rejected(rejection: JsonRejection) -> WriteError {
    v2::body_rejected(rejection).into()
}

// ---------------------------------------------------------------------------
// auth, gate, idempotency
// ---------------------------------------------------------------------------

/// Authenticate in a handler: the defensive re-check of the scopes the route accepts
/// (the guard already ran the same check from [`policy::POLICY`]). A refusal is
/// exactly the guard's (503 `unconfigured` without the internal token, 503
/// `scope_unconfigured` when every accepted scope is unset, else the uniform 403).
/// **Never** consults `CATALOG_V2_READS_OPEN`: no write is ever open.
fn classify(
    state: &ApiState,
    headers: &HeaderMap,
    accepted: &[AuthClass],
) -> Result<AuthClass, V2Error> {
    policy::check_scopes(state, headers, accepted)
}

fn matched_route(req: &Request) -> String {
    policy::matched_route(req)
}

/// The concrete store, under the one single-writer mutex.
fn store(state: &ApiState) -> WriteResult<MutexGuard<'_, CatalogStore>> {
    let Some(concrete) = state.concrete.as_ref() else {
        return Err(WriteError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the catalog v2 write API needs the catalog's own EHDB-backed store",
        ));
    };
    concrete.lock().map_err(|_| internal())
}

/// The gate: 503 `v2_writes_disabled` unless the store writes v2 records.
fn check_gate(state: &ApiState) -> WriteResult<()> {
    if store(state)?.v2_writes_enabled() {
        Ok(())
    } else {
        Err(writes_disabled())
    }
}

/// **The v2 write guard, before any extraction** (module docs, steps 1–3): auth
/// (marked [`AuthRefusal`] when refused), then — for a served write method only —
/// the gate and the raw-path check. Reads only the headers and the URI; the body is
/// passed on unread. A method the path does not serve is answered with axum's own
/// 405 after auth ([`policy::method_not_served`]; never passed on, no gate).
pub async fn guard(State(state): State<ApiState>, mut req: Request, next: Next) -> Response {
    let route = matched_route(&req);
    match policy::v2_edge(&state, req.method(), &route, req.headers()) {
        Err(e) => {
            let mut res = e.into_response();
            res.extensions_mut().insert(AuthRefusal);
            return res;
        }
        // The class the idempotency layer keys on. A write is never open, so a
        // passing write request always carries one.
        Ok(Some(class)) => {
            req.extensions_mut().insert(class);
        }
        Ok(None) => {}
    }
    if policy::lookup(req.method().as_str(), &route) == policy::Lookup::MethodNotServed {
        // Never passed on: axum's own 405, answered here (`Allow` added by axum).
        return policy::method_not_served();
    }
    if !is_write_route(req.method(), &route) {
        return next.run(req).await;
    }
    if let Err(e) = check_gate(&state) {
        return e.into_response();
    }
    if !v2::raw_path_escapes_are_acceptable(req.uri().path()) {
        return WriteError::bad_request(
            "percent_encoded_path",
            "a v2 path may percent-encode only non-ASCII UTF-8 bytes; send ASCII characters \
             of the canonical path as is",
        )
        .into_response();
    }
    next.run(req).await
}

/// **The `Idempotency-Key` layer** (module docs, step 4; [`idempotency`]). Runs after
/// [`guard`], so only for an authenticated write with the gate on. Without the
/// header it does nothing (the body is left to the handler's extractor).
pub async fn idempotency_layer(
    State(state): State<ApiState>,
    req: Request,
    next: Next,
) -> Response {
    let Some(raw) = req.headers().get(IDEMPOTENCY_KEY_HEADER) else {
        return next.run(req).await;
    };
    let route = matched_route(&req);
    if !is_write_route(req.method(), &route) {
        return next.run(req).await;
    }
    let key = match raw.to_str() {
        Ok(k) if idempotency::is_valid_key(k) => k.to_string(),
        _ => {
            return WriteError::bad_request(
                "invalid_idempotency_key",
                "`Idempotency-Key` must be 1 to 128 characters of [A-Za-z0-9._:-]",
            )
            .into_response()
        }
    };
    // The class the guard resolved (PR 21): entries are keyed by it, so one scope's
    // token can never replay another's answer. Absent only if the guard did not run,
    // which fails closed.
    let Some(class) = req.extensions().get::<AuthClass>().copied() else {
        return forbidden().into_response();
    };
    let actor = req
        .headers()
        .get(ACTOR_HEADER)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default();
    let method = req.method().as_str().to_string();
    let (mut parts, body) = req.into_parts();
    // The canonical target: decoded path parameters and decoded, name-sorted query
    // parameters. A request whose path or query does not even parse is left
    // uncached: its handler refuses it (an error, which is never cached anyway).
    let path_params = match RawPathParams::from_request_parts(&mut parts, &()).await {
        Ok(params) => params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<Vec<_>>(),
        Err(_) => return next.run(Request::from_parts(parts, body)).await,
    };
    let query = match Query::<Vec<(String, String)>>::try_from_uri(&parts.uri) {
        Ok(Query(q)) => q,
        Err(_) => return next.run(Request::from_parts(parts, body)).await,
    };
    let entry = EntryKey {
        auth_class: class.label(),
        method,
        route,
        target: idempotency::canonical_target(&path_params, &query),
        key,
    };
    // Reserve (or find) the entry **before** anything runs: a second request with
    // the same entry key while this one is in flight is 409, never run.
    let reservation = match idempotency::begin(&state.idempotency, entry.clone(), Instant::now()) {
        Begin::InFlight => {
            return WriteError::new(
                StatusCode::CONFLICT,
                "idempotency_key_in_flight",
                "a request with this Idempotency-Key is still being processed; retry it \
                 once that one has answered",
            )
            .into_response()
        }
        Begin::Full => {
            return WriteError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "idempotency_cache_full",
                "every Idempotency-Key slot is held by a request still in flight; retry \
                 later, or send the request without an Idempotency-Key",
            )
            .into_response()
        }
        Begin::Done {
            fingerprint,
            answer,
        } => {
            let bytes = match read_body_capped(body).await {
                Ok(b) => b,
                Err(e) => return e.into_response(),
            };
            return if idempotency::fingerprint(&entry, &bytes, &actor) == fingerprint {
                replay(answer)
            } else {
                key_reused().into_response()
            };
        }
        Begin::Reserved(r) => r,
    };
    // From here on, any early return, error answer, client abort (this future
    // dropped) or handler panic drops `reservation`, which releases the key.
    let bytes = match read_body_capped(body).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let fingerprint = idempotency::fingerprint(reservation.key(), &bytes, &actor);
    let res = next
        .run(Request::from_parts(parts, Body::from(bytes)))
        .await;
    if !res.status().is_success() {
        return res;
    }
    let (parts, body) = res.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        tracing::error!("catalog v2 write: a successful answer could not be buffered");
        return internal().into_response();
    };
    let answer = StoredAnswer {
        status: parts.status.as_u16(),
        content_type: parts
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        body: bytes.to_vec(),
    };
    reservation.finish(fingerprint, answer);
    Response::from_parts(parts, Body::from(bytes))
}

fn key_reused() -> WriteError {
    WriteError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "idempotency_key_reused",
        "this Idempotency-Key was already used for a different request",
    )
}

/// Buffer a request body of at most [`MAX_BODY_BYTES`]: **413** `body_too_large`
/// only when it is over the limit; any other read failure (a client abort, a
/// transport error) is **400** `body_unreadable`.
async fn read_body_capped(body: Body) -> WriteResult<axum::body::Bytes> {
    use axum::body::HttpBody;
    let mut body = std::pin::pin!(body);
    let mut buf: Vec<u8> = Vec::new();
    while let Some(frame) = std::future::poll_fn(|cx| body.as_mut().poll_frame(cx)).await {
        let Ok(frame) = frame else {
            return Err(WriteError::bad_request(
                "body_unreadable",
                "the request body could not be read",
            ));
        };
        if let Ok(data) = frame.into_data() {
            if buf.len().saturating_add(data.len()) > MAX_BODY_BYTES {
                return Err(WriteError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "body_too_large",
                    "the request body is larger than the 1 MiB v2 limit",
                ));
            }
            buf.extend_from_slice(&data);
        }
    }
    Ok(buf.into())
}

/// A stored answer, replayed: its status, content type and bytes.
fn replay(answer: StoredAnswer) -> Response {
    let mut res = Response::new(Body::from(answer.body));
    *res.status_mut() = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::OK);
    if let Some(ct) = answer
        .content_type
        .and_then(|c| HeaderValue::from_str(&c).ok())
    {
        res.headers_mut().insert(header::CONTENT_TYPE, ct);
    }
    res
}

// ---------------------------------------------------------------------------
// shared request steps
// ---------------------------------------------------------------------------

/// The audit actor: the `X-NoETL-Actor` header, else the auth class's default. The
/// structural checks come first (trimmed, non-empty, at most 256 bytes, no control
/// characters, not the store-reserved `system:` prefix: 400 `invalid_actor`), and
/// only a well-formed value is then scanned for secret material (400
/// `inline_secret`), so an over-long value is reported as such.
fn actor_of(headers: &HeaderMap, class: AuthClass) -> WriteResult<String> {
    let Some(value) = headers.get(ACTOR_HEADER) else {
        return Ok(class.default_actor().to_string());
    };
    let invalid = || {
        WriteError::bad_request(
            "invalid_actor",
            "`X-NoETL-Actor` must be 1 to 256 bytes of visible text, not starting with \
             `system:`",
        )
    };
    let text = value.to_str().map_err(|_| invalid())?;
    let t = text.trim();
    let reserved = t
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("system:"));
    let malformed = t.is_empty() || t.len() > MAX_ACTOR_BYTES || t.chars().any(char::is_control);
    if malformed || reserved {
        return Err(invalid());
    }
    if secret_scan::scan_text(text).is_err() {
        return Err(inline_secret());
    }
    Ok(t.to_string())
}

/// A canonical catalog path outside the `system` namespace.
fn writable_path(path: &str) -> WriteResult<CatalogPath> {
    let p = CatalogPath::parse(path).map_err(|_| invalid_path())?;
    if p.is_system() || is_system_path(path) {
        return Err(system_namespace());
    }
    Ok(p)
}

fn path_param(path: Result<Path<String>, PathRejection>) -> WriteResult<CatalogPath> {
    let Path(path) = path.map_err(|_| invalid_path())?;
    writable_path(&path)
}

/// The media type of a generic publish / import: as given, else the default of the
/// two types that have one (`playbook`, `tool`).
fn media_type_of(resource_type: &str, given: Option<String>) -> WriteResult<String> {
    if let Some(m) = given {
        return Ok(m);
    }
    match resource_type {
        "playbook" => Ok(MEDIA_TYPE_PLAYBOOK.to_string()),
        "tool" => Ok(MEDIA_TYPE_TOOL.to_string()),
        _ => Err(WriteError::bad_request(
            "missing_media_type",
            "`media_type` is required for a resource type other than playbook or tool",
        )),
    }
}

/// Scan the free-form labels a publish / import stores verbatim (`media_type`,
/// `semver`) with the string detectors: a hit is 400 `inline_secret` (a semver
/// pre-release or build part can carry an `AKIA…` shape).
fn scan_labels(labels: &[Option<&str>]) -> WriteResult<()> {
    for label in labels.iter().flatten() {
        if secret_scan::scan_str(label).is_err() {
            return Err(inline_secret());
        }
    }
    Ok(())
}

/// Set `meta.semver` from an exact semver label, parsed through the reference
/// grammar (`VersionSelector::Semver`), so this crate needs no `semver` dependency
/// and accepts exactly what `<path>@<label>` resolves.
fn apply_semver(meta: &mut VersionMeta, label: Option<&str>) -> WriteResult<()> {
    let Some(label) = label else {
        return Ok(());
    };
    match VersionSelector::parse(label.trim()) {
        Ok(VersionSelector::Semver(v)) => {
            meta.semver = Some(v);
            Ok(())
        }
        _ => Err(WriteError::bad_request(
            "invalid_semver",
            "`semver` must be an exact semantic version such as 1.4.2",
        )),
    }
}

/// Decode `content_b64` (strict standard base64), require UTF-8, refuse inline
/// secrets, and compute the canonical digest. Returns `(content, digest)`.
fn decoded_content(content_b64: &str) -> WriteResult<(String, Digest)> {
    let bytes = b64::decode_strict(content_b64).map_err(|_| {
        WriteError::bad_request(
            "invalid_content_b64",
            "`content_b64` must be strict standard base64 (RFC 4648: padded, no whitespace, \
             no URL-safe alphabet)",
        )
    })?;
    let content = String::from_utf8(bytes).map_err(|_| {
        WriteError::bad_request("invalid_content", "the decoded content is not UTF-8 text")
    })?;
    if secret_scan::scan_content(&content).is_err() {
        return Err(inline_secret());
    }
    let digest = canonical_digest(&content).map_err(|_| {
        WriteError::bad_request(
            "invalid_content",
            "the content is not a single YAML/JSON document, so it has no canonical digest \
             and cannot be published",
        )
    })?;
    Ok((content, digest))
}

/// The entity id of a generic publish / import: the first 60 bits of
/// `sha256(path NUL digest)`, deterministic so a replay is byte-identical (as the
/// store derives pointer and lock ids). The API has no snowflake of its own.
fn entity_id_of(path: &str, digest: &Digest) -> i64 {
    let mut bytes = path.as_bytes().to_vec();
    bytes.push(0);
    bytes.extend_from_slice(digest.to_string().as_bytes());
    i64::from_str_radix(&Digest::sha256(&bytes).hex()[..15], 16).unwrap_or(0)
}

/// Epoch microseconds from the server clock (the store has none).
fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Refuse a managed resource type or media type (400 `type_not_publishable`).
fn check_publishable(resource_type: &str, media_type: &str) -> WriteResult<()> {
    if is_managed_resource_type(resource_type) || is_managed_media_type(media_type) {
        return Err(type_not_publishable());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// publish / import
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublishBody {
    pub resource_type: String,
    pub path: String,
    pub content_b64: String,
    #[serde(default)]
    pub semver: Option<String>,
    /// Only `published` (the default) is accepted.
    #[serde(default)]
    pub lifecycle: Option<String>,
    #[serde(default)]
    pub expect_digest: Option<String>,
    #[serde(default)]
    pub media_type: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportBody {
    pub resource_type: String,
    pub path: String,
    pub revision: u32,
    pub content_b64: String,
    #[serde(default)]
    pub semver: Option<String>,
    /// `server:<catalog_id>`, required.
    pub source: String,
    /// **Presence-tracked**: `Some` whenever the field is in the body, `null`
    /// included (`Some(Value::Null)`), and every presence is refused (archive replay
    /// is deferred; owner sign-off).
    #[serde(default, deserialize_with = "present")]
    pub archived_at: Option<Value>,
    /// **Presence-tracked** like `archived_at`: absent, or exactly the string
    /// `published`; anything else (`null` and `draft` included) is refused.
    #[serde(default, deserialize_with = "present")]
    pub lifecycle: Option<Value>,
}

/// Deserialize a field that is **present** as `Some`, whatever its value (`null`
/// becomes `Some(Value::Null)`); `#[serde(default)]` makes an absent field `None`.
fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

/// The publish / import answer.
#[derive(Debug, Serialize)]
pub struct PublishedView {
    pub path: String,
    pub revision: u32,
    pub digest: String,
    pub deduplicated: bool,
}

fn unsupported_lifecycle() -> WriteError {
    WriteError::bad_request(
        "unsupported_lifecycle",
        "a new revision always starts `published`: an initial `draft` (or any other \
         state) is not supported",
    )
}

fn check_published_only(lifecycle: Option<&str>) -> WriteResult<()> {
    match lifecycle.map(str::trim) {
        None | Some("published") => Ok(()),
        Some(_) => Err(unsupported_lifecycle()),
    }
}

/// An import's presence-tracked `lifecycle`: absent, or the string `published`.
fn check_import_lifecycle(lifecycle: Option<&Value>) -> WriteResult<()> {
    match lifecycle {
        None => Ok(()),
        Some(Value::String(s)) => check_published_only(Some(s)),
        Some(_) => Err(unsupported_lifecycle()),
    }
}

fn published_answer(path: &CatalogPath, p: catalog_model::Published) -> Response {
    let status = if p.deduplicated {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    let view = PublishedView {
        path: path.to_string(),
        revision: p.revision,
        digest: p.canonical_digest.to_string(),
        deduplicated: p.deduplicated,
    };
    (status, Json(view)).into_response()
}

/// `POST /api/catalog/v2/publish` — the store allocates the revision (module docs).
pub async fn publish(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<PublishBody>, JsonRejection>,
) -> WriteResult<Response> {
    let class = classify(&state, &headers, INTERNAL_OR_PUBLISH)?;
    let Json(req) = body.map_err(body_rejected)?;
    check_published_only(req.lifecycle.as_deref())?;
    let path = writable_path(&req.path)?;
    check_namespace(&state, class, &path)?;
    // Managed first, so a managed type is refused as such even without a media type
    // (the playbook / tool defaults are never managed).
    let given_media = req.media_type.as_deref().unwrap_or_default();
    check_publishable(&req.resource_type, given_media)?;
    let media_type = media_type_of(&req.resource_type, req.media_type)?;
    let expect = match req.expect_digest.as_deref() {
        None => None,
        Some(d) => Some(Digest::parse(d.trim()).map_err(|_| {
            WriteError::bad_request(
                "invalid_digest",
                "`expect_digest` is not of the form sha256:<64 lowercase hex digits>",
            )
        })?),
    };
    let actor = actor_of(&headers, class)?;
    scan_labels(&[Some(media_type.as_str()), req.semver.as_deref()])?;
    let (content, digest) = decoded_content(&req.content_b64)?;
    if expect.is_some_and(|e| e != digest) {
        return Err(WriteError::conflict(
            "digest_mismatch",
            "the content's canonical digest is not `expect_digest`; nothing was written",
        ));
    }
    let mut meta = VersionMeta::new(digest.clone(), media_type);
    apply_semver(&mut meta, req.semver.as_deref())?;
    let publish = PublishRequest {
        resource_type: req.resource_type,
        path: path.to_string(),
        content,
        entity_id: entity_id_of(path.as_str(), &digest),
        meta,
        actor,
    };
    let mut s = store(&state)?;
    if !s.v2_writes_enabled() {
        return Err(writes_disabled());
    }
    let published = s.publish_generic(publish).map_err(generic_failure)?;
    drop(s);
    Ok(published_answer(&path, published))
}

/// `POST /api/catalog/v2/import` — a caller-supplied revision, **internal token
/// only** (module docs).
pub async fn import(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<ImportBody>, JsonRejection>,
) -> WriteResult<Response> {
    let class = classify(&state, &headers, INTERNAL)?;
    let Json(req) = body.map_err(body_rejected)?;
    // Any presence of `archived_at`, `null` included.
    if req.archived_at.is_some() {
        return Err(WriteError::bad_request(
            "archived_import_not_supported",
            "importing an archived revision (`archived_at`) is not supported yet",
        ));
    }
    check_import_lifecycle(req.lifecycle.as_ref())?;
    if req.revision == 0 {
        return Err(invalid_revision());
    }
    let source = req.source.trim().to_string();
    let valid_source =
        source.starts_with("server:") && catalog_model::lifecycle::is_valid_source(&source);
    if !valid_source {
        return Err(WriteError::bad_request(
            "invalid_source",
            "`source` must be server:<catalog_id> (a positive decimal id)",
        ));
    }
    let path = writable_path(&req.path)?;
    check_publishable(&req.resource_type, "")?;
    let media_type = media_type_of(&req.resource_type, None)?;
    let actor = actor_of(&headers, class)?;
    scan_labels(&[req.semver.as_deref()])?;
    let (content, digest) = decoded_content(&req.content_b64)?;
    let mut meta = VersionMeta::new(digest.clone(), media_type);
    apply_semver(&mut meta, req.semver.as_deref())?;
    meta.source = Some(source);
    let import = PublishRequest {
        resource_type: req.resource_type,
        path: path.to_string(),
        content,
        entity_id: entity_id_of(path.as_str(), &digest),
        meta,
        actor,
    };
    let mut s = store(&state)?;
    if !s.v2_writes_enabled() {
        return Err(writes_disabled());
    }
    let published = s
        .import_generic(import, req.revision)
        .map_err(generic_failure)?;
    drop(s);
    Ok(published_answer(&path, published))
}

// ---------------------------------------------------------------------------
// tags
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveTagBody {
    pub tag: String,
    pub revision: u32,
    /// **Required**: `null` = "the tag must be absent" (create-only), a number = "it
    /// must currently name that revision". A missing field is refused (400), so an
    /// unconditional move is never the default.
    pub expected: Value,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveTagQuery {
    #[serde(default)]
    pub tag: Option<String>,
    /// **Required**: `none` (the tag must be absent) or a revision number.
    #[serde(default)]
    pub expected: Option<String>,
}

/// The tag answer.
#[derive(Debug, Serialize)]
pub struct TagView {
    pub previous: Option<u32>,
    pub current: Option<u32>,
    pub changed: bool,
}

fn invalid_expected() -> WriteError {
    WriteError::bad_request(
        "invalid_expected",
        "`expected` is required: null / `none` (the tag must be absent) or the revision \
         number the tag must currently name",
    )
}

fn expected_of_json(v: &Value) -> WriteResult<Option<u32>> {
    match v {
        Value::Null => Ok(None),
        Value::Number(n) => match n.as_u64().and_then(|n| u32::try_from(n).ok()) {
            Some(r) if r > 0 => Ok(Some(r)),
            _ => Err(invalid_expected()),
        },
        _ => Err(invalid_expected()),
    }
}

fn expected_of_query(v: Option<&str>) -> WriteResult<Option<u32>> {
    match v {
        Some("none") => Ok(None),
        Some(t) if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) => {
            match t.parse::<u32>() {
                Ok(r) if r > 0 && !t.starts_with('0') => Ok(Some(r)),
                _ => Err(invalid_expected()),
            }
        }
        _ => Err(invalid_expected()),
    }
}

fn tag_conflict() -> WriteError {
    WriteError::conflict(
        "tag_conflict",
        "the tag's current state is not `expected` (compare-and-swap); re-read the tag and \
         retry",
    )
}

/// `PUT /api/catalog/v2/tags/{*path}` — `{tag, revision, expected}`: a
/// compare-and-swap move (or create, with `expected: null`).
pub async fn move_tag(
    State(state): State<ApiState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Result<Json<MoveTagBody>, JsonRejection>,
) -> WriteResult<Json<TagView>> {
    let class = classify(&state, &headers, INTERNAL_OR_PUBLISH)?;
    let path = path_param(path)?;
    check_namespace(&state, class, &path)?;
    let Json(req) = body.map_err(body_rejected)?;
    let expected = expected_of_json(&req.expected)?;
    if req.revision == 0 {
        return Err(invalid_revision());
    }
    let actor = actor_of(&headers, class)?;
    let mut s = store(&state)?;
    if !s.v2_writes_enabled() {
        return Err(writes_disabled());
    }
    match s.move_tag(path.as_str(), &req.tag, req.revision, expected, &actor) {
        Ok(c) => Ok(Json(TagView {
            previous: c.previous,
            current: c.current,
            changed: c.changed,
        })),
        Err(CatalogError::InvalidState(_)) => {
            // Which conflict, decided by a read under the same hold of the mutex
            // (never by the message): a real move onto an archived or yanked
            // revision is refused before the compare-and-swap.
            let view = s
                .revision(path.as_str(), req.revision)
                .map_err(store_failure)?;
            if view.is_some_and(|v| v.archived || v.lifecycle.is_terminal()) {
                Err(WriteError::conflict(
                    "invalid_target",
                    "a tag may not be moved onto an archived or yanked revision",
                ))
            } else {
                Err(tag_conflict())
            }
        }
        Err(e) => Err(store_failure(e)),
    }
}

/// `DELETE /api/catalog/v2/tags/{*path}?tag=&expected=` — a compare-and-swap removal
/// (`expected=none`: an idempotent success when the tag is already absent).
pub async fn remove_tag(
    State(state): State<ApiState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    q: Result<Query<RemoveTagQuery>, QueryRejection>,
) -> WriteResult<Json<TagView>> {
    let class = classify(&state, &headers, INTERNAL_OR_PUBLISH)?;
    let path = path_param(path)?;
    check_namespace(&state, class, &path)?;
    let Query(q) = q.map_err(|_| {
        WriteError::bad_request(
            "invalid_query",
            "the query string has an unknown parameter or a malformed value",
        )
    })?;
    let Some(tag) = q.tag.filter(|t| !t.is_empty()) else {
        return Err(WriteError::bad_request("missing_tag", "`tag` is required"));
    };
    let expected = expected_of_query(q.expected.as_deref())?;
    let actor = actor_of(&headers, class)?;
    let mut s = store(&state)?;
    if !s.v2_writes_enabled() {
        return Err(writes_disabled());
    }
    match s.remove_tag(path.as_str(), &tag, expected, &actor) {
        Ok(c) => Ok(Json(TagView {
            previous: c.previous,
            current: c.current,
            changed: c.changed,
        })),
        Err(CatalogError::InvalidState(_)) => Err(tag_conflict()),
        Err(e) => Err(store_failure(e)),
    }
}

// ---------------------------------------------------------------------------
// lifecycle
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LifecycleBody {
    pub path: String,
    pub revision: u32,
    /// `published`, `deprecated` or `yanked` (`draft` is refused).
    pub to: String,
    /// Required for `yanked`; free text, scanned for secret material.
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct LifecycleView {
    pub path: String,
    pub revision: u32,
    /// The new state's name. The reason is never echoed.
    pub state: &'static str,
}

/// `POST /api/catalog/v2/lifecycle` — one lifecycle transition, stamped `at` from
/// the server clock. A transition to `yanked` is the one **admin** action (module
/// docs); every other one takes the internal or (PR 21) the publish token. A scoped
/// token must be granted the path's namespace.
pub async fn lifecycle(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<LifecycleBody>, JsonRejection>,
) -> WriteResult<Json<LifecycleView>> {
    let class = classify(&state, &headers, LIFECYCLE_EDGE)?;
    let Json(req) = body.map_err(body_rejected)?;
    let to = req.to.trim();
    let state_name: &'static str = match to {
        "published" => "published",
        "deprecated" => "deprecated",
        "yanked" => "yanked",
        "draft" => {
            return Err(WriteError::bad_request(
                "unsupported_lifecycle",
                "`draft` is not a transition target (there is no way back to draft)",
            ))
        }
        _ => {
            return Err(WriteError::bad_request(
                "invalid_lifecycle",
                "`to` is `published`, `deprecated` or `yanked`",
            ))
        }
    };
    // Auth by action, before any other check and any store work.
    if state_name == "yanked" {
        if !state.configured(AuthClass::Admin) {
            return Err(admin_unconfigured());
        }
        if class != AuthClass::Admin {
            return Err(forbidden());
        }
    } else if !matches!(class, AuthClass::Internal | AuthClass::Publish) {
        return Err(forbidden());
    }
    let path = writable_path(&req.path)?;
    check_namespace(&state, class, &path)?;
    if req.revision == 0 {
        return Err(invalid_revision());
    }
    let reason = match req.reason {
        None => None,
        Some(r) => {
            if secret_scan::scan_text(&r).is_err() {
                return Err(inline_secret());
            }
            if r.trim().is_empty() || r.len() > MAX_LIFECYCLE_REASON_BYTES {
                return Err(WriteError::bad_request(
                    "invalid_reason",
                    "`reason`, when given, is non-blank and at most 1024 bytes",
                ));
            }
            Some(r)
        }
    };
    let target = match state_name {
        "published" => Lifecycle::Published,
        "deprecated" => Lifecycle::Deprecated { replacement: None },
        _ => match &reason {
            Some(r) => Lifecycle::Yanked { reason: r.clone() },
            None => {
                return Err(WriteError::bad_request(
                    "missing_reason",
                    "a yank needs a `reason`",
                ))
            }
        },
    };
    let actor = actor_of(&headers, class)?;
    let mut s = store(&state)?;
    if !s.v2_writes_enabled() {
        return Err(writes_disabled());
    }
    let at = now_micros();
    match s.transition_lifecycle(path.as_str(), req.revision, target, reason, actor, at) {
        Ok(_) => Ok(Json(LifecycleView {
            path: path.to_string(),
            revision: req.revision,
            state: state_name,
        })),
        Err(CatalogError::InvalidState(_)) => Err(WriteError::conflict(
            "illegal_transition",
            "the transition is not allowed from the revision's current state (yanked is \
             terminal; a state never transitions to itself)",
        )),
        Err(e) => Err(store_failure(e)),
    }
}

// ---------------------------------------------------------------------------
// pointers
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointerBody {
    /// `dataset`, `artifact` or `model`.
    pub resource_type: String,
    pub path: String,
    /// A `DatasetPointer` (validated on decode: inline credentials refused).
    pub pointer: Value,
}

/// The pointer answer. ⚠ No `uri`: the locator is never echoed (`uri_hash` is the
/// index key).
#[derive(Debug, Serialize)]
pub struct PointerView {
    pub path: String,
    pub revision: u32,
    pub digest: String,
    pub deduplicated: bool,
    pub uri_hash: String,
}

fn invalid_pointer() -> WriteError {
    WriteError::bad_request(
        "invalid_pointer",
        "the pointer, its type or its path is not accepted (closed fields, no inline \
         credentials, no file:// locator, <namespace>/<datasets|artifacts|models>/<name>)",
    )
}

/// `POST /api/catalog/v2/pointers` — register a metadata-only pointer.
pub async fn register_pointer(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<PointerBody>, JsonRejection>,
) -> WriteResult<Response> {
    let class = classify(&state, &headers, INTERNAL_OR_PUBLISH)?;
    let Json(req) = body.map_err(body_rejected)?;
    // The pointer's one catalog path (its locator is a URI, not a catalog path).
    let path = writable_path(&req.path)?;
    check_namespace(&state, class, &path)?;
    let pointer: DatasetPointer =
        serde_json::from_value(req.pointer).map_err(|_| invalid_pointer())?;
    let actor = actor_of(&headers, class)?;
    let mut s = store(&state)?;
    if !s.v2_writes_enabled() {
        return Err(writes_disabled());
    }
    let registered = s
        .register_pointer(&req.resource_type, path.as_str(), &pointer, &actor)
        .map_err(|e| match e {
            CatalogError::InvalidIdentifier(_) => invalid_pointer(),
            other => store_failure(other),
        })?;
    drop(s);
    let status = if registered.deduplicated {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    let view = PointerView {
        path: registered.path,
        revision: registered.revision,
        digest: registered.digest.to_string(),
        deduplicated: registered.deduplicated,
        uri_hash: registered.uri_hash,
    };
    Ok((status, Json(view)).into_response())
}

// ---------------------------------------------------------------------------
// lineage
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PinBody {
    pub path: String,
    pub revision: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineageItemBody {
    /// A positive integer, as a JSON number or a decimal string.
    pub execution_id: Value,
    pub playbook: PinBody,
    pub pointer: PinBody,
    /// `produces` or `consumes`.
    pub kind: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineageBody {
    pub items: Vec<LineageItemBody>,
}

#[derive(Debug, Serialize)]
pub struct LineageItemView {
    pub changed: bool,
    pub reverse_repaired: bool,
}

#[derive(Debug, Serialize)]
pub struct LineageView {
    pub count: usize,
    /// In request order.
    pub items: Vec<LineageItemView>,
}

fn invalid_execution_id() -> WriteError {
    WriteError::bad_request(
        "invalid_execution_id",
        "`execution_id` must be a positive integer (a JSON number or a decimal string)",
    )
}

fn execution_id_of(v: &Value) -> WriteResult<i64> {
    let id = match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => {
            if secret_scan::scan_text(s).is_err() {
                return Err(inline_secret());
            }
            let canonical =
                !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0');
            if canonical {
                s.parse::<i64>().ok()
            } else {
                None
            }
        }
        _ => None,
    };
    id.filter(|n| *n > 0).ok_or_else(invalid_execution_id)
}

/// One item, validated here (shape, kinds, the `system` namespace); the store
/// checks the rest in its preflight.
fn lineage_item(item: LineageItemBody) -> WriteResult<ObservedLineage> {
    let execution_id = execution_id_of(&item.execution_id)?;
    let kind = match item.kind.trim() {
        "produces" => RelationKind::Produces,
        "consumes" => RelationKind::Consumes,
        _ => {
            return Err(WriteError::bad_request(
                "invalid_kind",
                "`kind` is `produces` or `consumes`",
            ))
        }
    };
    let playbook = writable_path(&item.playbook.path)?;
    let pointer = writable_path(&item.pointer.path)?;
    if item.playbook.revision == 0 || item.pointer.revision == 0 {
        return Err(invalid_revision());
    }
    Ok(ObservedLineage {
        execution_id,
        playbook: (playbook.to_string(), item.playbook.revision),
        pointer: (pointer.to_string(), item.pointer.revision),
        kind,
    })
}

/// `POST /api/catalog/v2/lineage/observed` — 1 to 100 observed lineage edges.
/// **All-or-nothing validation**: every item is checked (here, then by the store's
/// preflight under the single writer) before any is appended; the first refused
/// item's `index` is returned. A replay is idempotent (`changed: false`).
pub async fn lineage_observed(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<LineageBody>, JsonRejection>,
) -> WriteResult<Json<LineageView>> {
    let class = classify(&state, &headers, INTERNAL)?;
    let Json(req) = body.map_err(body_rejected)?;
    if req.items.is_empty() {
        return Err(WriteError::bad_request(
            "empty_batch",
            "`items` must hold at least one lineage edge",
        ));
    }
    if req.items.len() > MAX_LINEAGE_BATCH {
        return Err(WriteError::bad_request(
            "batch_too_large",
            "`items` holds more than the 100 edges a batch takes",
        ));
    }
    let actor = actor_of(&headers, class)?;
    let mut items = Vec::with_capacity(req.items.len());
    for (i, item) in req.items.into_iter().enumerate() {
        items.push(lineage_item(item).map_err(|e| e.at_index(Some(i)))?);
    }
    let mut s = store(&state)?;
    if !s.v2_writes_enabled() {
        return Err(writes_disabled());
    }
    let recorded = s
        .record_observed_lineage_batch(&items, &actor)
        .map_err(|e| {
            let index = e.index;
            let mapped = match e.error {
                V2WriteError::Catalog(CatalogError::InvalidIdentifier(_)) => {
                    WriteError::bad_request(
                        "invalid_lineage",
                        "a lineage item is not accepted (the source must be a playbook \
                         revision and the target a registered pointer revision)",
                    )
                }
                other => generic_failure(other),
            };
            mapped.at_index(index)
        })?;
    drop(s);
    Ok(Json(LineageView {
        count: recorded.len(),
        items: recorded
            .into_iter()
            .map(|r| LineageItemView {
                changed: r.changed,
                reverse_repaired: r.reverse_repaired,
            })
            .collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_route_is_a_write_under_v2() {
        for (method, path) in ROUTES {
            assert!(path.starts_with("/api/catalog/v2/"), "{path}");
            assert!(
                ["POST", "PUT", "DELETE"].contains(&method),
                "{method} {path} is not a write method"
            );
        }
        // No bundle, key or trust route in PR 20a.
        for (_, path) in ROUTES {
            for deferred in ["bundle", "keys", "trust"] {
                assert!(!path.contains(deferred), "{path} is PR 20b");
            }
        }
    }

    #[test]
    fn write_routes_are_recognised_by_method_and_template() {
        assert!(is_write_route(&Method::POST, "/api/catalog/v2/publish"));
        assert!(is_write_route(
            &Method::DELETE,
            "/api/catalog/v2/tags/{*path}"
        ));
        assert!(!is_write_route(&Method::GET, "/api/catalog/v2/pointers"));
        assert!(!is_write_route(&Method::GET, "/api/catalog/v2/publish"));
        assert!(!is_write_route(&Method::POST, "/api/catalog/v2/resolve"));
    }

    #[test]
    fn expected_values_are_strict() {
        assert_eq!(expected_of_json(&Value::Null), Ok(None));
        assert_eq!(expected_of_json(&serde_json::json!(3)), Ok(Some(3)));
        for bad in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("3"),
            serde_json::json!(u64::from(u32::MAX) + 1),
        ] {
            assert!(expected_of_json(&bad).is_err(), "{bad}");
        }
        assert_eq!(expected_of_query(Some("none")), Ok(None));
        assert_eq!(expected_of_query(Some("7")), Ok(Some(7)));
        for bad in [
            None,
            Some(""),
            Some("0"),
            Some("07"),
            Some("-1"),
            Some("x"),
            Some("None"),
        ] {
            assert!(expected_of_query(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn execution_ids_are_positive_integers() {
        assert_eq!(execution_id_of(&serde_json::json!(42)), Ok(42));
        assert_eq!(execution_id_of(&serde_json::json!("42")), Ok(42));
        for bad in [
            serde_json::json!(0),
            serde_json::json!(-3),
            serde_json::json!("042"),
            serde_json::json!("4 2"),
            serde_json::json!(""),
            serde_json::json!(null),
            serde_json::json!(1.5),
        ] {
            assert!(execution_id_of(&bad).is_err(), "{bad}");
        }
        let secret = serde_json::json!("ghp_0123456789abcdefghijABCDEFGHIJ0123");
        assert_eq!(execution_id_of(&secret).unwrap_err().code, "inline_secret");
    }

    #[test]
    fn error_bodies_carry_only_fixed_text() {
        let e = generic_failure(V2WriteError::Import {
            conflict: ImportConflict::Gap { expected: 4 },
            error: CatalogError::InvalidState("import gap: \"ns/secret-path\"".into()),
        });
        assert_eq!((e.status, e.code), (StatusCode::CONFLICT, "import_gap"));
        assert_eq!(e.expected_revision, Some(4));
        assert!(!e.message.contains("secret-path"));
        let body = serde_json::to_value(ErrorBody {
            error: ErrorDetail {
                code: e.code,
                message: e.message,
                index: None,
                expected_revision: e.expected_revision,
            },
        })
        .expect("serializes");
        assert_eq!(body["error"]["expected_revision"], 4);
        assert!(body["error"].get("index").is_none());
        let e = store_failure(CatalogError::Storage("disk /secret/path".into()));
        assert_eq!(e.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(!e.message.contains("/secret/path"));
    }

    const TOKEN: &str = "v2-write-unit-token";

    /// A gate-on state over a fresh store, and the dir that holds it.
    fn state() -> (ApiState, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = catalog_store::StoreConfig::new(dir.path()).with_v2_writes(true);
        let s = CatalogStore::open(&cfg).expect("open store");
        (ApiState::with_token(s, Some(TOKEN.into())), dir)
    }

    fn keyed_publish(path: &str, key: &str, lifecycle: &str) -> Request {
        let body = serde_json::json!({
            "resource_type": "playbook",
            "path": path,
            "content_b64": "YTogMQo=", // "a: 1\n"
            "lifecycle": lifecycle,
        });
        axum::http::Request::builder()
            .method("POST")
            .uri("/api/catalog/v2/publish")
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .header(IDEMPOTENCY_KEY_HEADER, key)
            .body(Body::from(body.to_string()))
            .expect("request")
    }

    async fn send(app: &Router, req: Request) -> (StatusCode, Value) {
        use tower::ServiceExt;
        let res = app.clone().oneshot(req).await.expect("infallible");
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn sizes(state: &ApiState) -> (usize, usize) {
        state.idempotency.lock().expect("cache").sizes()
    }

    /// Every slot held by an in-flight reservation: a new keyed write is **503
    /// `idempotency_cache_full`** and does not run; a duplicate of an in-flight key
    /// is still 409; an unkeyed write is unaffected.
    #[tokio::test]
    async fn a_full_cache_of_in_flight_reservations_refuses_new_keys_with_503() {
        let (state, _dir) = state();
        let app = crate::router(state.clone());
        let held = |k: &str| EntryKey {
            auth_class: AuthClass::Internal.label(),
            method: "POST".into(),
            route: "/api/catalog/v2/publish".into(),
            target: idempotency::canonical_target(&[], &[]),
            key: k.into(),
        };
        {
            let mut c = state.idempotency.lock().expect("cache");
            for i in 0..idempotency::MAX_ENTRIES {
                let found = c.begin(&held(&format!("h{i}")), Instant::now());
                assert!(matches!(found, idempotency::Found::Reserved(_)));
            }
        }
        let (status, body) = send(&app, keyed_publish("ns/full", "new-key", "published")).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["error"]["code"], "idempotency_cache_full");
        assert!(!body.to_string().contains("new-key"));
        let (status, body) = send(&app, keyed_publish("ns/full", "h0", "published")).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "idempotency_key_in_flight");
        assert_eq!(
            sizes(&state),
            (idempotency::MAX_ENTRIES, idempotency::MAX_ENTRIES)
        );
        {
            let s = state.concrete.as_ref().expect("concrete");
            let s = s.lock().expect("store");
            let ran = matches!(s.versions("ns/full"), Ok(v) if !v.is_empty());
            assert!(!ran, "a refused request ran");
        }
        // Without a key the write runs as usual.
        let mut req = keyed_publish("ns/full", "x", "published");
        req.headers_mut().remove(IDEMPOTENCY_KEY_HEADER);
        let (status, body) = send(&app, req).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    /// 10k keyed requests that fail (400) leave nothing behind: the map and its
    /// order index stay at the one completed entry.
    #[tokio::test]
    async fn failing_keyed_requests_leave_the_cache_bounded() {
        let (state, _dir) = state();
        let app = crate::router(state.clone());
        let (status, body) = send(&app, keyed_publish("ns/kept", "kept", "published")).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(sizes(&state), (1, 1));
        for i in 0..10_000 {
            let req = keyed_publish("ns/kept", &format!("fail-{i}"), "draft");
            let (status, body) = send(&app, req).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"]["code"], "unsupported_lifecycle");
        }
        assert_eq!(sizes(&state), (1, 1));
    }

    #[test]
    fn the_entity_id_is_deterministic_and_non_negative() {
        let d = Digest::sha256(b"x");
        assert_eq!(entity_id_of("ns/a", &d), entity_id_of("ns/a", &d));
        assert_ne!(entity_id_of("ns/a", &d), entity_id_of("ns/b", &d));
        assert!(entity_id_of("ns/a", &d) >= 0);
    }
}
