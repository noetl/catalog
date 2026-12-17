//! **The v2 read API** (`/api/catalog/v2/*`; design/unified-catalog.md §4.3, §6; roadmap
//! PR 19). Reads only: no route here writes, appends or calls `tick`. The v2
//! **writes** (PR 20a) are [`crate::v2_write`], merged into the same app router.
//!
//! | Method | Path | Answer |
//! |---|---|---|
//! | POST | `/resolve` | `{ref}` → `{pin,lifecycle,reason}` (pin: type/path/rev/digest) |
//! | POST | `/resolve/batch` | `{refs}` (≤ [`MAX_BATCH_REFS`]) → `{count,complete,items}` |
//! | GET | `/versions/{*path}` | every revision's metadata and the path's tags (never content) |
//! | GET | `/blob/{digest}` | raw bytes of an allow-listed type ([`SERVABLE_BLOB_TYPES`]) |
//! | GET | `/deps/{*path}?rev=&depth=&mode=&lock_digest=` | the `DependencyClosure` |
//! | GET | `/locks/{digest}` | the validated lock document (canonical JSON) |
//! | GET | `/pointers?uri=` | `PointersAtUri` minus `uri` (metadata only, never echoed) |
//! | GET | `/lineage/{*path}?rev=&direction=up\|down` | one hop of observed lineage |
//! | GET | `/search?type=&attr=&tag=&q=` | AND of the filters, ≤ [`MAX_SEARCH_RESULTS`] |
//! | GET | `/rdeps/{*path}?rev=&depth=&role=` | `ReverseDependencies` (PR 21b, read-sensitive) |
//! | GET | `/audit/{*path}` | the path's history as §3.2 events (PR 21b, read-sensitive) |
//!
//! `search`'s `q` only narrows another filter; it is never a filter on its own.
//! `rdeps` and `audit` are [`crate::v2_sensitive`]: the **read-sensitive token only**
//! (the internal token is not accepted there, and `CATALOG_V2_READS_OPEN` does not
//! open them), namespace-checked, behind the same [`guard`].
//!
//! # Auth (owner sign-off item; scoped since PR 21)
//!
//! **Every plain PR 19 read requires the internal token by default** (503 when it is
//! unconfigured, 403 when missing or wrong); `rdeps` and `audit` are read-sensitive
//! **only** (the internal token is refused there; see above). PR 21 ([`crate::policy`]): with
//! `CATALOG_V2_READS_OPEN=on` the plain reads need no token (the internal token unset
//! is still 503 everywhere); `search` with a **sensitive** `attr=`
//! ([`crate::policy::is_sensitive_attribute`]) needs the **read-sensitive** token
//! instead — 503 `scope_unconfigured` when that scope is unset, the uniform 403 for
//! any other bearer (the internal token included), and 403 `namespace_forbidden`
//! unless the token holds `"*"` or `q` names a namespace it is granted. PR 19 refused
//! those searches with 400 `attribute_refused`. It is enforced by a **middleware
//! `route_layer` on the v2 routes** ([`guard`], the outermost layer of each route in
//! [`routes`]), so it runs before any `Path`/`Query`/`Json` extractor. What it covers,
//! exactly (axum 0.8: `Router::route_layer` → `MethodRouter::layer`, which wraps every
//! method endpoint **and the path's method-not-allowed fallback**):
//!
//! * a **matched v2 path, any method**: the guard runs first. Unauthenticated, a
//!   method the path does not serve is 403/503 like any other (not the 405), with
//!   the guard's JSON body; with a valid token it is the router's empty 405.
//!   `HEAD` on a `GET` route is axum's implicit `HEAD` (the `GET` handler, body
//!   stripped): 403/503 without a token, the `GET` status with an empty body with
//!   one;
//! * an **unknown path** (v1 or v2): untouched, the router's empty 404.
//!
//! ⚠ **No `Allow` before auth.** axum adds the path's `Allow` header (`GET,HEAD` or
//! `POST`) to whatever the method-not-allowed fallback answers, in the method
//! router's route future (axum 0.8.9 `routing/route.rs` `RouteFuture::poll`,
//! `routing/method_routing.rs` `call_with_state`). That is **outside every layer of
//! the router the path is on** — this `route_layer` and a `Router::layer` on the same
//! app router alike (`routing/mod.rs` `Router::layer` layers each method router from
//! the inside) — so neither the guard nor an app-level layer can remove it, and an
//! unauthenticated wrong-method request would learn which methods the path serves.
//! So the guard marks each auth refusal (403/503) with the private [`AuthRefusal`]
//! response extension, and [`crate::router`] serves the **finished** app as the
//! `fallback_service` of an outer router with no routes, whose `map_response` layer
//! is [`strip_allow_from_auth_refusals`]: it runs after the app (and axum's `Allow`
//! step) has answered, and removes `Allow` from every response so marked. The outer
//! router has no method router, so it adds no `Allow` itself. An unauthenticated
//! answer is therefore byte-identical (status, headers, body) whatever the method —
//! served or not, `HEAD` included. The strip touches nothing else: an unmarked
//! response (every v1 answer, v1's own 405 + `Allow`, the empty 404, and every answer
//! to a request **with** a valid token) is passed through unchanged, so with a valid
//! token a wrong method is axum's own empty 405 **with** its `Allow` header (the token
//! holder may know the routing table, which is the public [`ROUTES`] list anyway).
//!
//! An unauthenticated request is answered 503/403
//! without its path or query being parsed and **without its body being read or
//! buffered** (the 1 MiB cap is enforced later, by the `Json` extractor, only for an
//! authenticated request). Each handler also re-checks the token (a cheap defensive
//! check, never reached by an unauthenticated request). A departure from §6 "reads stay
//! open" unless `CATALOG_V2_READS_OPEN=on`; the v1 read routes are unchanged and still
//! open (except a sensitive v1 `by-attribute`, PR 21).
//!
//! # Canonical path parameters
//!
//! After the token check, [`guard`] inspects every percent-escape in the raw request
//! path ([`raw_path_escapes_are_acceptable`]). axum percent-decodes `Path` parameters,
//! so `n%73/app` would otherwise reach [`CatalogPath::parse`] as `ns/app` and bypass
//! the model's "no percent-encoding" rule: **an escape that decodes to an ASCII byte**
//! (`< 0x80`), a malformed escape, or escapes that do not decode to valid UTF-8 are a
//! fixed 400 `percent_encoded_path`. **An escape of a non-ASCII byte is accepted**:
//! `CatalogPath` allows non-ASCII text after the namespace (catalog-model `ids.rs`,
//! `CatalogPath` docs: "non-ASCII text is allowed after the namespace"), and an HTTP
//! client must percent-encode those bytes, so refusing them would make valid paths
//! unreachable. Such an escape can only spell non-ASCII text, never `/`, `%`, `@`,
//! `#`, `.` or any other ASCII syntax, and the decoded path is still checked by
//! `CatalogPath::parse`. (A path whose segment holds an ASCII character that HTTP
//! requires escaped, e.g. an inner space, is therefore unreachable over v2.) Query
//! strings are unaffected (`pointers?uri=` is percent-encoded by design).
//!
//! # Errors
//!
//! v2-only, typed JSON `{"error":{"code":…,"message":…}}` (plus `index` for a batch)
//! with 400/403/404/409/413/500/503. ⚠ The message is a `&'static str` **by type**
//! ([`V2Error`]), so no request-derived text (a reference, a URI, a path, a body, a
//! store message naming any of those) can reach a response: refs, signed URLs,
//! userinfo URLs and PEM blocks are never echoed. A store failure is logged server-side
//! and answered with a fixed 500. The v1 error handling is untouched.
//!
//! # Stored free text in answers
//!
//! Three kinds of answer can carry stored **free text**, and each is handled with the
//! same predicate, [`is_credential_bearing`] (a value
//! [`catalog_model::refuse_inline_credentials`] refuses, or with `://` and an `@` in
//! its authority, raw or percent-decoded):
//!
//! * **a lifecycle** — in `resolve`, `resolve/batch` (`items[].lifecycle`),
//!   `versions` (`items[].lifecycle`) and `pointers` (`items[].lifecycle`): a
//!   `yanked` revision's `reason` is free text whoever yanked it wrote, so a
//!   credential-bearing reason is **redacted** to [`REDACTED`] in the response
//!   ([`redact_lifecycle`]), exactly as `deps` redacts; the state is kept and the
//!   persisted reason is not touched. A `deprecated` replacement is a parsed
//!   reference (no free text) and is shown as is.
//! * **`deps`** (an unresolved leaf's `target` as written, its `location` (`via`),
//!   its `detail`, and a `tag` constraint string; a malformed `invokes` target can be
//!   any string, a userinfo or signed URL included): a JSON projection, so every such
//!   field is **redacted** ([`redact_closure`] → [`REDACTED`]). Entries are never
//!   dropped, so `count`/`complete` stay exact.
//! * **a lock document** — `GET /locks/{digest}` and `GET /blob/{digest}` of a `lock`
//!   revision: digest-addressed bytes, which must not be altered (the bytes are what
//!   the digest names). A lock carries free text (`unresolvable[].constraint` — the
//!   reference as written — and `unresolvable[].location`, the `via`), so these routes
//!   **fail closed** instead: if any string in the lock document (every JSON string
//!   value and key, [`json_has_credential_bearing_text`]) is credential-bearing, the
//!   answer is the **uniform 404**, exactly as if no such lock existed; otherwise the
//!   bytes are served unchanged. A lock body that is not JSON is refused the same way.
//!
//! Everything else in the answers is identifiers (canonical paths, digests,
//! revisions, validated tag and semver labels, type names, lineage kinds), no free
//! text. A
//! `playbook` or `bundle` blob is the published source itself and is served as
//! published (PR 20's publish-time scan is where its content is checked, §6).
//!
//! # Limits
//!
//! Request bodies ≤ [`MAX_BODY_BYTES`]; a batch ≤ [`MAX_BATCH_REFS`] refs (more is 400,
//! all-or-nothing); `deps` depth ≤ 32 (more is 400, never clamped) and the
//! `MAX_GRAPH_NODES` cap reported as `truncated`/`complete`; lineage one hop only;
//! blobs ≤ [`MAX_BLOB_BYTES`] (413); search ≤ [`MAX_SEARCH_RESULTS`] with
//! `complete:false` + `truncated_at` past it. No pagination, no cursors (deferred).
//! A prefix-only search (`q` alone) is refused (400 `prefix_needs_filter`): the store
//! has no complete enumeration of every path (a path published under an undeclared
//! type is in no listing `q` could start from), so it could not promise `complete`.
//!
//! **Not here:** `as_of`, multi-hop lineage, and every write (those are
//! [`crate::v2_write`]). `rdeps` and `audit` (PR 21b) are [`crate::v2_sensitive`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::MutexGuard;

use axum::body::Body;
use axum::extract::rejection::{JsonRejection, PathRejection, QueryRejection};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use catalog_model::graph::MAX_GRAPH_DEPTH;
use catalog_model::lineage::is_pointer_resource_type;
use catalog_model::{
    Candidate, CatalogError, CatalogPath, CatalogRef, Constraint, DependencyClosure, Digest,
    GraphMode, Lifecycle, LineageEdge, PointerAtUri, RevisionView, SelectError, VersionSelector,
};
use catalog_store::{CatalogStore, DigestScan};
use serde::{Deserialize, Serialize};

use crate::auth::{bearer_class, AuthClass};
use crate::{namespaces, policy, v2_sensitive, ApiState};

/// Largest request body a v2 route reads (1 MiB); larger is 413.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;
/// Most references in one `resolve/batch`; more is 400.
pub const MAX_BATCH_REFS: usize = 100;
/// Largest blob `GET /blob/{digest}` serves (4 MiB); larger is 413, checked before the
/// response body is built.
pub const MAX_BLOB_BYTES: usize = 4 * 1024 * 1024;
/// Most paths one `search` returns; past it the answer is `complete: false` with
/// `truncated_at`, never silently short.
pub const MAX_SEARCH_RESULTS: usize = 500;

/// The resource types whose content `GET /blob/{digest}` serves — an **allow-list**.
///
/// A playbook, a lock document and a bundle are the content the server and workers
/// fetch by digest (§4.3) and hold no secret material by construction (§6: secret
/// references only; PR 20's publish scan). Everything else is a uniform 404:
/// `credential` (§6.5 says its content is never registered, but the type is still
/// declared `catalogued`), the pointer types `dataset`/`artifact`/`model` (their content
/// carries a `CredentialRef`), `publisher_key`, `trust_policy`, and any type not
/// declared here, including types a later release adds. Widening it is a reviewed
/// change, never a default.
pub const SERVABLE_BLOB_TYPES: [&str; 3] = ["playbook", "lock", "bundle"];

/// `Cache-Control` of a digest-addressed body (`blob`, `locks`): content behind a
/// token, so `private`; addressed by its digest, so `immutable`.
pub const IMMUTABLE_CACHE_CONTROL: &str = "private, max-age=31536000, immutable";

/// Every v2 **read** route as `(method, path)`. **This list is the v2 read surface**,
/// and it has no write: the two POSTs are reads whose input does not fit a query
/// string. The v2 writes (PR 20a) are [`crate::v2_write::ROUTES`].
///
/// PR 21b added the two **read-sensitive** reads, `rdeps` and `audit`
/// ([`crate::v2_sensitive`]): the read-sensitive token only (`policy::POLICY`).
pub const ROUTES: [(&str, &str); 11] = [
    ("POST", "/api/catalog/v2/resolve"),
    ("POST", "/api/catalog/v2/resolve/batch"),
    ("GET", "/api/catalog/v2/versions/{*path}"),
    ("GET", "/api/catalog/v2/blob/{digest}"),
    ("GET", "/api/catalog/v2/deps/{*path}"),
    ("GET", "/api/catalog/v2/locks/{digest}"),
    ("GET", "/api/catalog/v2/pointers"),
    ("GET", "/api/catalog/v2/lineage/{*path}"),
    ("GET", "/api/catalog/v2/search"),
    ("GET", "/api/catalog/v2/rdeps/{*path}"),
    ("GET", "/api/catalog/v2/audit/{*path}"),
];

/// The v2 routes, each behind the token, with the v2 body cap. Merged into
/// [`crate::router`]; both layers cover these routes only.
///
/// ⚠ Both layers are **`route_layer`s**, never `Router::layer`: `layer` would also wrap
/// this router's (default) fallback, and once merged that fallback is the whole app's,
/// so every unknown path — v1 or v2 — would get the v2 guard (a 403/503 JSON body
/// instead of the empty 404). A `route_layer` wraps only what a **matched** v2 path
/// dispatches to: an unknown path is answered exactly as before (empty 404), without
/// the guard. ⚠ That includes the matched path's method-not-allowed fallback (axum
/// 0.8: `route_layer` → `MethodRouter::layer`, which layers the fallback too), so a
/// method the path does not serve is 403/503 without a valid token (the guard's JSON,
/// not the 405; axum still adds `Allow` to it outside this router, and
/// [`crate::router`]'s outer wrapper strips it: see [`strip_allow_from_auth_refusals`]) and the
/// router's empty 405 (with axum's `Allow`) with one; implicit `HEAD` on a `GET` route
/// is guarded the same way.
///
/// ⚠ Layer order: [`guard`] is added **last**, so it is the outermost layer of each
/// matched route and runs first, before the body-limit layer and before any handler
/// extractor (a `route_layer` wraps the route's handler service, extractors included).
/// The body limit only records the cap; the body is read by the `Json` extractor,
/// which an unauthenticated request never reaches.
pub fn routes(state: &ApiState) -> Router<ApiState> {
    Router::new()
        .route("/api/catalog/v2/resolve", post(resolve))
        .route("/api/catalog/v2/resolve/batch", post(resolve_batch))
        .route("/api/catalog/v2/versions/{*path}", get(versions))
        .route("/api/catalog/v2/blob/{digest}", get(blob))
        .route("/api/catalog/v2/deps/{*path}", get(deps))
        .route("/api/catalog/v2/locks/{digest}", get(lock_document))
        .route("/api/catalog/v2/pointers", get(pointers))
        .route("/api/catalog/v2/lineage/{*path}", get(lineage))
        .route("/api/catalog/v2/search", get(search))
        .route("/api/catalog/v2/rdeps/{*path}", get(v2_sensitive::rdeps))
        .route("/api/catalog/v2/audit/{*path}", get(v2_sensitive::audit))
        .route_layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .route_layer(middleware::from_fn_with_state(state.clone(), guard))
}

/// **The v2 gate, before any extraction.** 1. the route's scopes
/// ([`policy::v2_edge`]: 503/403; the authenticated [`AuthClass`] goes into the
/// request's extensions); 2. only non-ASCII percent-escapes in the raw request path (400
/// `percent_encoded_path`, see the module docs and
/// [`raw_path_escapes_are_acceptable`]). Reads only the headers and the URI: never
/// the body, which is passed on unread.
pub async fn guard(State(state): State<ApiState>, mut req: Request, next: Next) -> Response {
    let route = policy::matched_route(&req);
    match policy::v2_edge(&state, req.method(), &route, req.headers()) {
        Err(e) => {
            let mut res = e.into_response();
            // Marked so `crate::router`'s outer wrapper strips the `Allow` axum adds
            // after this guard (and every layer of the app router) has answered.
            res.extensions_mut().insert(AuthRefusal);
            return res;
        }
        Ok(Some(class)) => {
            req.extensions_mut().insert(class);
        }
        Ok(None) => {}
    }
    // The raw path as received (never decoded). Merged, not nested, so it is the full
    // request path; a nested router would still see every path parameter here.
    if !raw_path_escapes_are_acceptable(req.uri().path()) {
        return V2Error::bad_request(
            "percent_encoded_path",
            "a v2 path may percent-encode only non-ASCII UTF-8 bytes; send ASCII \
             characters of the canonical path or digest as is",
        )
        .into_response();
    }
    // A method the path does not serve (authorized for the internal token only) never
    // reaches an inner service: axum's own 405, answered here (`Allow` is added by
    // axum outside this layer).
    if policy::lookup(req.method().as_str(), &route) == policy::Lookup::MethodNotServed {
        return policy::method_not_served();
    }
    next.run(req).await
}

/// The marker [`guard`] puts on every auth refusal (403/503) it answers. A response
/// extension: never serialized, never sent.
#[derive(Debug, Clone, Copy)]
pub struct AuthRefusal;

/// **Removes `Allow` from every [`AuthRefusal`]-marked response** (module docs, "No
/// `Allow` before auth"). Installed by [`crate::router`] as the `map_response` layer
/// of an **outer, route-less router** whose fallback service is the finished app, so
/// it runs after axum's per-path `Allow` step. (A `Router::layer` on the app router
/// itself would not do: axum wraps each method router's layers *inside* that step,
/// so the header would not exist yet.) Every other response passes through unchanged
/// (v1 answers, the empty 404, and anything answered to a request with a valid
/// token, axum's 405 + `Allow` included).
pub async fn strip_allow_from_auth_refusals(mut res: Response) -> Response {
    if res.extensions().get::<AuthRefusal>().is_some() {
        res.headers_mut().remove(header::ALLOW);
    }
    res
}

/// Whether every percent-escape in a raw (undecoded) request path is acceptable:
/// each `%` starts a well-formed `%XX` escape of a byte `>= 0x80`, and the path with
/// those escapes decoded is valid UTF-8. An escape of an ASCII byte (`%2F`, `%25`,
/// `%40`, `%73` …) could spell an alias of a canonical path or digest, so it is
/// refused; an escape of a non-ASCII byte can only spell non-ASCII text, which a
/// client has to escape and `CatalogPath` allows after the namespace.
pub fn raw_path_escapes_are_acceptable(raw: &str) -> bool {
    let b = raw.as_bytes();
    if !b.contains(&b'%') {
        return true;
    }
    let hex = |c: Option<&u8>| c.and_then(|c| char::from(*c).to_digit(16));
    let mut decoded = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'%' {
            decoded.push(b[i]);
            i += 1;
            continue;
        }
        let (Some(h), Some(l)) = (hex(b.get(i + 1)), hex(b.get(i + 2))) else {
            return false;
        };
        let byte = (h * 16 + l) as u8;
        if byte < 0x80 {
            return false;
        }
        decoded.push(byte);
        i += 3;
    }
    std::str::from_utf8(&decoded).is_ok()
}

// ---------------------------------------------------------------------------
// redaction of stored free text
// ---------------------------------------------------------------------------

/// What a credential-bearing free-text value is replaced with.
pub const REDACTED: &str = "<redacted>";

/// Whether a stored free-text value looks like it carries a credential:
/// [`catalog_model::refuse_inline_credentials`] refuses it, or it (or a
/// percent-decoding of it, up to three rounds) has `://` with an `@` in the
/// authority. The second rule is a belt-and-braces restatement of the first's
/// userinfo rule, kept here so this output filter does not depend on that rule's
/// details.
pub fn is_credential_bearing(s: &str) -> bool {
    if catalog_model::refuse_inline_credentials(s).is_err() {
        return true;
    }
    let mut view = s.to_string();
    for _ in 0..4 {
        if authority_has_userinfo(&view) {
            return true;
        }
        let next = percent_decode_lossy(&view);
        if next == view {
            break;
        }
        view = next;
    }
    false
}

/// `…://<authority>` with an `@` in the authority (up to the first `/`, `?`, `#`).
fn authority_has_userinfo(s: &str) -> bool {
    s.match_indices("://").any(|(i, _)| {
        let after = &s[i + 3..];
        let end = after.find(['/', '?', '#']).unwrap_or(after.len());
        after[..end].contains('@')
    })
}

/// Decode every well-formed `%XX`; anything else is copied (lossy UTF-8).
fn percent_decode_lossy(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |c: Option<&u8>| c.and_then(|c| char::from(*c).to_digit(16));
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            if let (Some(h), Some(l)) = (hex(b.get(i + 1)), hex(b.get(i + 2))) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `s`, or [`REDACTED`] when it [`is_credential_bearing`].
pub fn redact_free_text(s: String) -> String {
    if is_credential_bearing(&s) {
        REDACTED.to_string()
    } else {
        s
    }
}

/// Whether any string in a JSON document — every string **value** and every object
/// **key**, at any depth — [`is_credential_bearing`]; text that is not JSON counts as
/// credential-bearing (fail closed). The lock check of `locks` and `blob` (module
/// docs, "Stored free text in answers"): it covers `unresolvable[].constraint` and
/// `.location` and every other string a lock holds, so a field added to the lock
/// format later is checked without a change here.
pub fn json_has_credential_bearing_text(text: &str) -> bool {
    use serde_json::Value;
    fn walk(v: &Value) -> bool {
        match v {
            Value::String(s) => is_credential_bearing(s),
            Value::Array(items) => items.iter().any(walk),
            Value::Object(map) => map.iter().any(|(k, v)| is_credential_bearing(k) || walk(v)),
            Value::Null | Value::Bool(_) | Value::Number(_) => false,
        }
    }
    match serde_json::from_str::<Value>(text) {
        Ok(v) => walk(&v),
        Err(_) => true,
    }
}

/// A revision's lifecycle as a v2 answer shows it: a `yanked` reason (the one free
/// text a [`Lifecycle`] holds, written by whoever yanked) passed through
/// [`redact_free_text`], so a credential-bearing reason is shown as [`REDACTED`];
/// every other state is returned as is (a `deprecated` replacement is a parsed
/// [`CatalogRef`]: canonical path and validated selector, no free text). The state
/// is never changed, and nothing persisted is touched: this is the response
/// projection only. Used by every v2 answer that carries a lifecycle (`resolve`,
/// `resolve/batch`, `versions`, `pointers`).
pub fn redact_lifecycle(l: Lifecycle) -> Lifecycle {
    match l {
        Lifecycle::Yanked { reason } => Lifecycle::Yanked {
            reason: redact_free_text(reason),
        },
        other => other,
    }
}

/// A constraint as a v2 answer shows it: a `tag` constraint is stored as written (free
/// text), so it goes through [`redact_free_text`]; every other constraint is parsed
/// (a revision, a semver range, a digest, `any`) and shown as is. Shared by `deps`,
/// `rdeps` and `audit` (PR 21b).
pub fn redact_constraint(c: Constraint) -> Constraint {
    match c {
        Constraint::Tag(t) => Constraint::Tag(redact_free_text(t)),
        other => other,
    }
}

/// The `deps` answer with every stored free-text field passed through
/// [`redact_free_text`]: each unresolved leaf's `target`, `location`, `detail` and a
/// `tag` constraint, and each edge's `tag` constraint. Structure is kept: no entry is
/// dropped, so `count`, `edge_count`, `truncated` and `complete` are unchanged.
/// Node ids are resolved canonical paths (`CatalogPath`), never free text.
pub fn redact_closure(mut c: DependencyClosure) -> DependencyClosure {
    for u in &mut c.unresolved {
        u.target = redact_free_text(std::mem::take(&mut u.target));
        u.location = u.location.take().map(redact_free_text);
        u.detail = u.detail.take().map(redact_free_text);
        u.constraint = u.constraint.take().map(redact_constraint);
    }
    for e in &mut c.edges {
        e.constraint = e.constraint.take().map(redact_constraint);
    }
    c
}

// ---------------------------------------------------------------------------
// errors
// ---------------------------------------------------------------------------

/// A v2 error. Every field is fixed text chosen by this module (see the module docs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Error {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: &'static str,
    /// For `resolve/batch`: the index of the first failing reference.
    pub index: Option<usize>,
}

pub type V2Result<T> = Result<T, V2Error>;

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
}

impl IntoResponse for V2Error {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            error: ErrorDetail {
                code: self.code,
                message: self.message,
                index: self.index,
            },
        };
        (self.status, Json(body)).into_response()
    }
}

impl V2Error {
    pub(crate) fn new(status: StatusCode, code: &'static str, message: &'static str) -> Self {
        V2Error {
            status,
            code,
            message,
            index: None,
        }
    }

    pub(crate) fn bad_request(code: &'static str, message: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn conflict(code: &'static str, message: &'static str) -> Self {
        Self::new(StatusCode::CONFLICT, code, message)
    }

    /// The uniform 404: the same body whether nothing exists or something exists that
    /// this route does not serve.
    pub(crate) fn not_found() -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "nothing this route serves matches the request",
        )
    }

    pub(crate) fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "the catalog store failed to answer; the server log has the detail",
        )
    }

    fn at_index(mut self, index: usize) -> Self {
        self.index = Some(index);
        self
    }
}

pub(crate) fn invalid_path() -> V2Error {
    V2Error::bad_request("invalid_path", "the path is not a canonical catalog path")
}

fn invalid_digest() -> V2Error {
    V2Error::bad_request(
        "invalid_digest",
        "the digest is not of the form sha256:<64 lowercase hex digits>",
    )
}

pub(crate) fn invalid_query() -> V2Error {
    V2Error::bad_request(
        "invalid_query",
        "the query string has an unknown parameter or a malformed value",
    )
}

pub(crate) fn invalid_revision() -> V2Error {
    V2Error::bad_request(
        "invalid_revision",
        "`rev` must be a revision number of at least 1",
    )
}

/// A JSON body this route cannot read: over [`MAX_BODY_BYTES`] is 413; anything else
/// (not JSON, wrong content type, an unknown field such as `as_of`) is 400.
pub(crate) fn body_rejected(rejection: JsonRejection) -> V2Error {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        V2Error::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "body_too_large",
            "the request body is larger than the 1 MiB v2 limit",
        )
    } else {
        V2Error::bad_request(
            "invalid_body",
            "the request body is not the JSON object this route takes (unknown fields, \
             `as_of` included, are refused)",
        )
    }
}

/// A store error, by variant (never by message, and never echoing it).
pub(crate) fn store_failure(e: CatalogError) -> V2Error {
    match e {
        CatalogError::InvalidIdentifier(_) => V2Error::bad_request(
            "invalid_request",
            "the request names an invalid catalog identifier or parameter",
        ),
        CatalogError::NotFound(_) => V2Error::not_found(),
        // `InvalidState`, `AlreadyExists`, `Storage`: the store, not the request.
        other => {
            tracing::error!(error = %other, "catalog v2 read failed");
            V2Error::internal()
        }
    }
}

/// A selection outcome of `resolve_ref`, by variant.
fn select_failure(e: SelectError) -> V2Error {
    match e {
        SelectError::NotFound { .. } => V2Error::not_found(),
        SelectError::NoMatch { .. } => V2Error::new(
            StatusCode::NOT_FOUND,
            "no_match",
            "revisions exist but none is selectable by the reference (latest and ranges never \
             select draft or yanked revisions; archived revisions are never selectable)",
        ),
        SelectError::InvalidTag { .. } => V2Error::bad_request(
            "invalid_tag",
            "the reference's tag is not a valid tag name ([a-z][a-z0-9._-]*)",
        ),
        SelectError::AmbiguousDigest { .. } => V2Error::conflict(
            "ambiguous_digest",
            "the bare digest matches more than one path; qualify it as <path>@<digest>",
        ),
        SelectError::ExpectMismatch { .. } => V2Error::conflict(
            "digest_mismatch",
            "the selected revision's digest is not the one the reference expects",
        ),
        other @ SelectError::InvalidCandidate { .. } => {
            tracing::error!(error = %other, "catalog v2 resolve found inconsistent candidates");
            V2Error::internal()
        }
    }
}

// ---------------------------------------------------------------------------
// shared steps
// ---------------------------------------------------------------------------

/// 503 `unconfigured`: the internal token is unset, so every v2 route is refused
/// (settled). Byte-identical to PR 19/20a.
pub(crate) fn unconfigured() -> V2Error {
    V2Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "unconfigured",
        "the catalog v2 API is not configured: the internal API token is unset on the \
         server",
    )
}

/// The uniform 403 of every v2 auth refusal (missing, malformed or wrong bearer, or
/// another scope's token). Byte-identical to PR 19/20a; it names no scope.
pub(crate) fn forbidden() -> V2Error {
    V2Error::new(
        StatusCode::FORBIDDEN,
        "forbidden",
        "the catalog v2 API requires a valid internal API bearer token",
    )
}

/// 503 `scope_unconfigured` (PR 21): every scope the route accepts is unconfigured.
pub(crate) fn scope_unconfigured() -> V2Error {
    V2Error::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "scope_unconfigured",
        "this route is not configured: no token it accepts is set on the server",
    )
}

/// 403 `namespace_forbidden` (PR 21): the scoped token is not granted the namespace
/// the request targets (`CATALOG_TOKEN_NAMESPACES`). Names neither.
pub(crate) fn namespace_forbidden() -> V2Error {
    V2Error::new(
        StatusCode::FORBIDDEN,
        "namespace_forbidden",
        "this token is not authorized for the namespace the request targets",
    )
}

/// The plain-read check. Enforced for every v2 request by [`guard`] before extraction
/// ([`policy::v2_edge`]), and repeated first in every read handler as a cheap
/// defensive check (should the layer ever be dropped from [`routes`]): 503 without the
/// internal token; with [`crate::V2_READS_OPEN_ENV`] on, no token is needed; otherwise
/// only the internal token is accepted.
pub(crate) fn authorize(state: &ApiState, headers: &HeaderMap) -> V2Result<()> {
    if state.token.is_none() {
        return Err(unconfigured());
    }
    if state.v2_reads_open || bearer_class(state, headers) == Some(AuthClass::Internal) {
        return Ok(());
    }
    Err(policy::refusal(state, policy::INTERNAL))
}

/// `search`'s check, once the query is parsed (PR 21). A **sensitive** `attr=`
/// ([`policy::is_sensitive_attribute`]) needs the read-sensitive token and nothing
/// else (the internal token is refused, and open reads do not open it): 503
/// `scope_unconfigured` when that scope is unset, the uniform 403 for any other
/// bearer, and 403 `namespace_forbidden` unless the scope holds `"*"` or `q` names a
/// namespace it is granted ([`namespaces::namespace_of_prefix`]: the prefix is parsed
/// by `CatalogPath`, never compared as a string; [`search`] passes the original
/// decoded `q`, untrimmed, and filters on that same string). Anything else is a plain read
/// ([`authorize`]).
fn authorize_search(
    state: &ApiState,
    headers: &HeaderMap,
    sensitive: bool,
    prefix: Option<&str>,
) -> V2Result<()> {
    if !sensitive {
        return authorize(state, headers);
    }
    if state.token.is_none() {
        return Err(unconfigured());
    }
    if bearer_class(state, headers) != Some(AuthClass::ReadSensitive) {
        return Err(policy::refusal(state, policy::READ_SENSITIVE));
    }
    let grants = &state.namespaces;
    if grants.has_every(AuthClass::ReadSensitive) {
        return Ok(());
    }
    let granted = prefix
        .and_then(namespaces::namespace_of_prefix)
        .is_some_and(|ns| grants.allows(AuthClass::ReadSensitive, &ns));
    if granted {
        Ok(())
    } else {
        Err(namespace_forbidden())
    }
}

/// The concrete store, under the one single-writer mutex (see `crate::ConcreteStore`).
pub(crate) fn store(state: &ApiState) -> V2Result<MutexGuard<'_, CatalogStore>> {
    let Some(concrete) = state.concrete.as_ref() else {
        return Err(V2Error::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the catalog v2 read API needs the catalog's own EHDB-backed store",
        ));
    };
    // A poisoned mutex: a previous writer panicked mid-append (see `handlers::lock`).
    concrete.lock().map_err(|_| V2Error::internal())
}

pub(crate) fn catalog_path(path: Result<Path<String>, PathRejection>) -> V2Result<CatalogPath> {
    let Path(path) = path.map_err(|_| invalid_path())?;
    CatalogPath::parse(&path).map_err(|_| invalid_path())
}

fn digest_param(digest: Result<Path<String>, PathRejection>) -> V2Result<Digest> {
    let Path(digest) = digest.map_err(|_| invalid_digest())?;
    Digest::parse(&digest).map_err(|_| invalid_digest())
}

fn query<T>(q: Result<Query<T>, QueryRejection>) -> V2Result<T> {
    q.map(|Query(t)| t).map_err(|_| invalid_query())
}

/// A digest-addressed body with its `ETag` and immutable cache headers.
fn digest_addressed(body: String, digest: &Digest, ctype: &'static str) -> Response {
    let mut res = Response::new(Body::from(body));
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(ctype));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(IMMUTABLE_CACHE_CONTROL),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    // A digest is `sha256:` + 64 lowercase hex, always a valid header value.
    if let Ok(etag) = HeaderValue::from_str(&format!("\"{digest}\"")) {
        h.insert(header::ETAG, etag);
    }
    res
}

// ---------------------------------------------------------------------------
// resolve
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveRequest {
    #[serde(rename = "ref")]
    pub reference: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveBatchRequest {
    pub refs: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PinView {
    pub resource_type: String,
    pub path: String,
    pub revision: u32,
    pub digest: String,
}

#[derive(Debug, Serialize)]
pub struct Resolved {
    pub pin: PinView,
    pub lifecycle: Lifecycle,
    /// The selector class that chose the pin: `latest`, `revision`, `semver`, `range`,
    /// `tag` or `digest`.
    pub reason: &'static str,
}

#[derive(Debug, Serialize)]
pub struct ResolvedBatch {
    pub count: usize,
    /// Always `true`: a batch is all-or-nothing.
    pub complete: bool,
    /// In request order.
    pub items: Vec<Resolved>,
}

/// One reference, parsed. Never echoes `text`.
fn parse_ref(text: &str) -> V2Result<CatalogRef> {
    CatalogRef::parse(text).map_err(|_| {
        V2Error::bad_request(
            "invalid_ref",
            "the reference is not a valid catalog reference (source URIs are not accepted)",
        )
    })
}

/// The digest of a **bare** digest reference (`sha256:…` with no path), the one kind
/// whose resolution scans the c1 forward log.
fn bare_digest(r: &CatalogRef) -> Option<&Digest> {
    match (&r.path, &r.selector) {
        (None, VersionSelector::Digest(d)) => Some(d),
        _ => None,
    }
}

/// One parsed reference, resolved. `scan` is a batch's shared forward scan
/// ([`CatalogStore::scan_digest_candidates`]); `None` lets the store scan for a bare
/// digest itself.
fn resolve_parsed(
    s: &CatalogStore,
    r: &CatalogRef,
    scan: Option<&DigestScan>,
) -> V2Result<Resolved> {
    let reason = r.selector.kind();
    let resolution = match scan {
        Some(scan) => s.resolve_ref_with(r, scan),
        None => s.resolve_ref(r),
    };
    let picked: Candidate = resolution.map_err(store_failure)?.map_err(select_failure)?;
    Ok(Resolved {
        pin: PinView {
            resource_type: picked.resource_type,
            path: picked.path.to_string(),
            revision: picked.revision.get(),
            digest: picked.digest.to_string(),
        },
        lifecycle: redact_lifecycle(picked.lifecycle),
        reason,
    })
}

/// `POST /api/catalog/v2/resolve` — `{ref}` → one pin. `as_of` (no point-in-time
/// support anywhere yet) and every other unknown field are refused with 400.
pub async fn resolve(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<ResolveRequest>, JsonRejection>,
) -> V2Result<Json<Resolved>> {
    authorize(&state, &headers)?;
    let Json(req) = body.map_err(body_rejected)?;
    let s = store(&state)?;
    let r = parse_ref(&req.reference)?;
    resolve_parsed(&s, &r, None).map(Json)
}

/// `POST /api/catalog/v2/resolve/batch` — `{refs}` → pins in request order, under one
/// hold of the mutex (one consistent view). **All-or-nothing:** the first failing
/// reference's error is returned with its `index` (the reference is never echoed).
///
/// ⚠ **One forward scan per batch, not per reference:** a bare digest is resolved
/// through a full c1 scan ([`CatalogStore::digest_candidate_paths`]). The scan is
/// computed **lazily, once**: at the first bare digest, for every bare digest of the
/// batch at once ([`CatalogStore::scan_digest_candidates`]), and shared by the rest.
/// A batch with no bare digest scans nothing; one with 100 scans once.
pub async fn resolve_batch(
    State(state): State<ApiState>,
    headers: HeaderMap,
    body: Result<Json<ResolveBatchRequest>, JsonRejection>,
) -> V2Result<Json<ResolvedBatch>> {
    authorize(&state, &headers)?;
    let Json(req) = body.map_err(body_rejected)?;
    if req.refs.is_empty() {
        return Err(V2Error::bad_request(
            "empty_batch",
            "`refs` must hold at least one catalog reference",
        ));
    }
    if req.refs.len() > MAX_BATCH_REFS {
        return Err(V2Error::bad_request(
            "batch_too_large",
            "`refs` holds more than the 100 references a batch takes",
        ));
    }
    let s = store(&state)?;
    let mut items = Vec::with_capacity(req.refs.len());
    let mut scan: Option<DigestScan> = None;
    for (i, text) in req.refs.iter().enumerate() {
        let r = parse_ref(text).map_err(|e| e.at_index(i))?;
        if bare_digest(&r).is_some() && scan.is_none() {
            // Every bare digest of the batch (later unparsable references are
            // skipped here and refused in turn), scanned in one pass.
            let digests: BTreeSet<Digest> = req
                .refs
                .iter()
                .filter_map(|t| CatalogRef::parse(t).ok())
                .filter_map(|r| bare_digest(&r).cloned())
                .collect();
            let found = s.scan_digest_candidates(&digests);
            scan = Some(found.map_err(|e| store_failure(e).at_index(i))?);
        }
        let resolved = resolve_parsed(&s, &r, scan.as_ref());
        items.push(resolved.map_err(|e| e.at_index(i))?);
    }
    Ok(Json(ResolvedBatch {
        count: items.len(),
        complete: true,
        items,
    }))
}

// ---------------------------------------------------------------------------
// versions
// ---------------------------------------------------------------------------

/// One revision's metadata. ⚠ No `content`, by construction: this type has no field
/// that could carry it.
#[derive(Debug, Serialize)]
pub struct VersionItem {
    pub resource_type: String,
    pub path: String,
    pub revision: u32,
    pub digest: Option<String>,
    pub digest_status: &'static str,
    pub semver: Option<String>,
    pub lifecycle: Lifecycle,
    pub archived: bool,
    pub archived_at: Option<i64>,
    /// The tags currently on this revision, sorted.
    pub tags: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct Versions {
    pub path: String,
    pub count: usize,
    /// Always `true`: every revision, never a page.
    pub complete: bool,
    pub items: Vec<VersionItem>,
    /// Every tag on the path → the revision it names.
    pub tags: BTreeMap<String, u32>,
}

fn version_item(view: RevisionView, tags: Vec<String>) -> VersionItem {
    let semver = view
        .entity
        .meta
        .as_ref()
        .and_then(|m| m.semver.as_ref())
        .map(ToString::to_string);
    VersionItem {
        resource_type: view.entity.resource_type,
        path: view.entity.path,
        revision: view.entity.version,
        digest: view.canonical_digest.as_ref().map(ToString::to_string),
        digest_status: view.digest_status.as_str(),
        semver,
        lifecycle: redact_lifecycle(view.lifecycle),
        archived: view.archived,
        archived_at: view.archived_at,
        tags,
    }
}

/// `GET /api/catalog/v2/versions/{*path}` — every revision (archived included, with
/// its flag) and the path's tags. Never content. 404 when nothing is registered.
pub async fn versions(
    State(state): State<ApiState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> V2Result<Json<Versions>> {
    authorize(&state, &headers)?;
    let path = catalog_path(path)?;
    let (views, tags) = {
        let s = store(&state)?;
        let views = s.revisions(path.as_str()).map_err(store_failure)?;
        let tags = s.tags_of(path.as_str()).map_err(store_failure)?;
        (views, tags)
    };
    if views.is_empty() {
        return Err(V2Error::not_found());
    }
    let mut by_revision: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for (tag, rev) in &tags {
        by_revision.entry(*rev).or_default().push(tag.clone());
    }
    let items: Vec<VersionItem> = views
        .into_iter()
        .map(|v| {
            let on_it = by_revision.remove(&v.entity.version).unwrap_or_default();
            version_item(v, on_it)
        })
        .collect();
    Ok(Json(Versions {
        path: path.to_string(),
        count: items.len(),
        complete: true,
        items,
        tags,
    }))
}

// ---------------------------------------------------------------------------
// blob
// ---------------------------------------------------------------------------

/// Whether `resource_type` is on the [`SERVABLE_BLOB_TYPES`] allow-list.
pub fn is_servable_blob_type(resource_type: &str) -> bool {
    let t = resource_type.to_lowercase();
    SERVABLE_BLOB_TYPES.contains(&t.as_str())
}

fn not_servable(view: &RevisionView) -> bool {
    !is_servable_blob_type(&view.entity.resource_type)
}

/// The one body `GET /blob/{digest}` may serve for these revisions, in this order:
///
/// 1. nothing live with the digest → 404;
/// 2. **any** matching revision of a type off the allow-list → the same 404 (never
///    serve bytes whose canonical form is a credential's, a pointer's, a key's …, and
///    never reveal that such a revision exists);
/// 3. matches of more than one resource type → 409 `ambiguous_digest`;
/// 4. any candidate body over [`MAX_BLOB_BYTES`] → 413, before any body is parsed or
///    any response body is built;
/// 5. ⚠ **integrity, fail closed:** the recorded `meta.canonical_digest` is **not
///    trusted** (a raw gate-on `register` stores meta unverified, so a revision can
///    claim a digest its body does not have). Every candidate body's canonical digest
///    is recomputed ([`catalog_model::canonical_digest`]) and must equal `digest`, and
///    its raw sha256 must equal the recorded `content_sha256`; any mismatch (or a body
///    with no canonical digest) → 409 `integrity_mismatch`, no body served;
/// 6. matches whose **raw** bytes differ (the canonical digest ignores formatting and
///    comments) → 409 `raw_bodies_differ`, never one picked arbitrarily; no body → 404;
/// 7. ⚠ **a `lock` body with credential-bearing free text** (any string of the
///    document, [`json_has_credential_bearing_text`]; a non-JSON lock body too) → the
///    uniform 404, never the bytes and never altered bytes (module docs, "Stored free
///    text in answers"). `GET /locks/{digest}` applies the same rule.
pub fn select_blob<'a>(digest: &Digest, views: &'a [RevisionView]) -> V2Result<&'a str> {
    if views.is_empty() || views.iter().any(not_servable) {
        return Err(V2Error::not_found());
    }
    let types: BTreeSet<String> = views
        .iter()
        .map(|v| v.entity.resource_type.to_lowercase())
        .collect();
    if types.len() > 1 {
        return Err(V2Error::conflict(
            "ambiguous_digest",
            "the digest names content of more than one resource type",
        ));
    }
    let candidates: Vec<(&RevisionView, &str)> = views
        .iter()
        .filter_map(|v| v.entity.content.as_deref().map(|b| (v, b)))
        .collect();
    if candidates.iter().any(|(_, b)| b.len() > MAX_BLOB_BYTES) {
        return Err(V2Error::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "blob_too_large",
            "the content is larger than the 4 MiB v2 blob limit",
        ));
    }
    for (view, body) in &candidates {
        let canonical_ok = catalog_model::canonical_digest(body).is_ok_and(|d| d == *digest);
        let raw_ok = Digest::sha256(body.as_bytes()).hex() == view.entity.content_sha256;
        if !(canonical_ok && raw_ok) {
            tracing::error!(
                path = %view.entity.path,
                revision = view.entity.version,
                "catalog v2 blob: a stored body does not match its recorded digest; refused"
            );
            return Err(V2Error::conflict(
                "integrity_mismatch",
                "a stored body does not hash to the digest recorded for it, so no body is \
                 served for this digest",
            ));
        }
    }
    let bodies: BTreeSet<&str> = candidates.iter().map(|(_, b)| *b).collect();
    if bodies.len() > 1 {
        return Err(V2Error::conflict(
            "raw_bodies_differ",
            "revisions sharing this canonical digest hold different raw bytes, so the digest \
             does not name one body",
        ));
    }
    let Some(body) = bodies.into_iter().next() else {
        return Err(V2Error::not_found());
    };
    // One type by now (step 3). A lock fails closed on credential-shaped free text.
    if types.contains(LOCK_TYPE) && json_has_credential_bearing_text(body) {
        return Err(V2Error::not_found());
    }
    Ok(body)
}

/// The `lock` resource type, as [`SERVABLE_BLOB_TYPES`] spells it.
const LOCK_TYPE: &str = "lock";

/// `GET /api/catalog/v2/blob/{digest}` — raw bytes by canonical digest, with an `ETag`
/// and private immutable caching. See [`select_blob`] for every refusal.
pub async fn blob(
    State(state): State<ApiState>,
    headers: HeaderMap,
    digest: Result<Path<String>, PathRejection>,
) -> V2Result<Response> {
    authorize(&state, &headers)?;
    let digest = digest_param(digest)?;
    let body = {
        let s = store(&state)?;
        let views = s.live_revisions_with_digest(&digest);
        select_blob(&digest, &views.map_err(store_failure)?)?.to_owned()
    };
    Ok(digest_addressed(body, &digest, "application/octet-stream"))
}

// ---------------------------------------------------------------------------
// deps
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DepsQuery {
    #[serde(default)]
    pub rev: Option<u32>,
    #[serde(default)]
    pub depth: Option<u32>,
    /// `declared` (default) or `locked`.
    #[serde(default)]
    pub mode: Option<String>,
    /// Required with `mode=locked`, refused otherwise (no "latest lock" selection).
    #[serde(default)]
    pub lock_digest: Option<String>,
}

/// `GET /api/catalog/v2/deps/{*path}?rev=&depth=&mode=declared|locked&lock_digest=` —
/// the store's `DependencyClosure` (`truncated`/`complete` included), with stored free
/// text redacted ([`redact_closure`]). `rev` is required; `depth` defaults to 32 and
/// more is refused (400), never clamped.
pub async fn deps(
    State(state): State<ApiState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    q: Result<Query<DepsQuery>, QueryRejection>,
) -> V2Result<Json<DependencyClosure>> {
    authorize(&state, &headers)?;
    let path = catalog_path(path)?;
    let q = query(q)?;
    let rev = q.rev.ok_or_else(|| {
        V2Error::bad_request("missing_revision", "`rev` (the root revision) is required")
    })?;
    if rev == 0 {
        return Err(invalid_revision());
    }
    if q.depth.is_some_and(|d| d > MAX_GRAPH_DEPTH) {
        return Err(V2Error::bad_request(
            "depth_too_large",
            "`depth` is more than 32; a larger depth is refused, never clamped",
        ));
    }
    let mode = match (q.mode.as_deref(), q.lock_digest.as_deref()) {
        (None | Some("declared"), None) => GraphMode::Declared,
        (None | Some("declared"), Some(_)) => {
            return Err(V2Error::bad_request(
                "unexpected_lock_digest",
                "`lock_digest` is taken only with mode=locked",
            ))
        }
        (Some("locked"), Some(d)) => GraphMode::Locked {
            lock_digest: Digest::parse(d).map_err(|_| invalid_digest())?,
        },
        (Some("locked"), None) => {
            return Err(V2Error::bad_request(
                "missing_lock_digest",
                "mode=locked requires `lock_digest` (there is no latest-lock selection)",
            ))
        }
        (Some(_), _) => {
            return Err(V2Error::bad_request(
                "invalid_mode",
                "`mode` is `declared` (the default) or `locked`",
            ))
        }
    };
    let s = store(&state)?;
    s.closure(path.as_str(), rev, mode, q.depth)
        .map(|c| Json(redact_closure(c)))
        .map_err(store_failure)
}

// ---------------------------------------------------------------------------
// locks
// ---------------------------------------------------------------------------

/// `GET /api/catalog/v2/locks/{digest}` — the lock document with that digest, as its
/// canonical JSON (exactly the bytes whose sha256 is the digest), type `lock` only.
/// ⚠ **Fails closed:** a lock any of whose strings is credential-bearing
/// (`unresolvable[].constraint` / `.location` are free text;
/// [`json_has_credential_bearing_text`]) is the uniform 404, never served and never
/// served altered.
pub async fn lock_document(
    State(state): State<ApiState>,
    headers: HeaderMap,
    digest: Result<Path<String>, PathRejection>,
) -> V2Result<Response> {
    authorize(&state, &headers)?;
    let digest = digest_param(digest)?;
    let lock = {
        let s = store(&state)?;
        s.lock_by_digest(&digest).map_err(store_failure)?
    };
    let Some(lock) = lock else {
        return Err(V2Error::not_found());
    };
    let body = lock.to_canonical_json().map_err(|e| {
        tracing::error!(error = %e, "a stored lock no longer encodes");
        V2Error::internal()
    })?;
    if json_has_credential_bearing_text(&body) {
        return Err(V2Error::not_found());
    }
    Ok(digest_addressed(body, &digest, "application/json"))
}

// ---------------------------------------------------------------------------
// pointers
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PointersQuery {
    #[serde(default)]
    pub uri: Option<String>,
}

/// The store's `PointersAtUri` **without its `uri`**: the normalized locator is never
/// echoed (the caller has the one it sent). `uri_hash` is the index key, not the URI.
#[derive(Debug, Serialize)]
pub struct Pointers {
    pub uri_hash: String,
    pub count: usize,
    /// Always `true`: every pointer at the URI, never a page.
    pub complete: bool,
    pub items: Vec<PointerAtUri>,
}

/// `GET /api/catalog/v2/pointers?uri=` — every pointer registered at the (normalized)
/// URI: metadata only (`path`, `revision`, `resource_type`, `archived`, `lifecycle`),
/// never pointer content, its credential reference or the URI itself. An invalid URI
/// is a fixed 400 that never echoes it.
pub async fn pointers(
    State(state): State<ApiState>,
    headers: HeaderMap,
    q: Result<Query<PointersQuery>, QueryRejection>,
) -> V2Result<Json<Pointers>> {
    authorize(&state, &headers)?;
    let q = query(q)?;
    let uri = q
        .uri
        .filter(|u| !u.trim().is_empty())
        .ok_or_else(|| V2Error::bad_request("missing_uri", "`uri` is required"))?;
    let s = store(&state)?;
    match s.pointers_at_uri(&uri) {
        Ok(found) => Ok(Json(Pointers {
            uri_hash: found.uri_hash,
            count: found.count,
            complete: found.complete,
            items: found
                .items
                .into_iter()
                .map(|p| PointerAtUri {
                    lifecycle: redact_lifecycle(p.lifecycle),
                    ..p
                })
                .collect(),
        })),
        Err(CatalogError::InvalidIdentifier(_)) => Err(V2Error::bad_request(
            "invalid_uri",
            "the uri is not an accepted locator (inline credentials, signed URLs and \
             unknown schemes are refused)",
        )),
        Err(other) => Err(store_failure(other)),
    }
}

// ---------------------------------------------------------------------------
// lineage
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LineageQuery {
    #[serde(default)]
    pub rev: Option<u32>,
    /// `up` or `down`.
    #[serde(default)]
    pub direction: Option<String>,
    /// Only `1` is accepted (one hop); anything else is 400.
    #[serde(default)]
    pub depth: Option<u32>,
}

#[derive(Debug, Serialize)]
pub struct Lineage {
    pub path: String,
    pub revision: Option<u32>,
    pub direction: &'static str,
    /// Always 1: one hop.
    pub depth: u32,
    pub count: usize,
    /// Always `true`: the one hop is the full set.
    pub complete: bool,
    pub items: Vec<LineageEdge>,
}

/// `GET /api/catalog/v2/lineage/{*path}?rev=&direction=up|down` — **one hop** of
/// observed lineage. A pointer path (`dataset`/`artifact`/`model`): `up` = who produced
/// it, `down` = who consumed it (`rev` optional). A playbook revision (`rev`
/// required): `up` = what it consumed, `down` = what it produced. A path of any other
/// type is the uniform 404 (as if it did not exist, so its existence is not
/// revealed); `depth` other than 1 is 400 (multi-hop is deferred).
pub async fn lineage(
    State(state): State<ApiState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    q: Result<Query<LineageQuery>, QueryRejection>,
) -> V2Result<Json<Lineage>> {
    authorize(&state, &headers)?;
    let path = catalog_path(path)?;
    let q = query(q)?;
    if q.depth.is_some_and(|d| d != 1) {
        return Err(V2Error::bad_request(
            "depth_not_supported",
            "lineage is one hop only: `depth` must be 1 or omitted",
        ));
    }
    let up = match q.direction.as_deref() {
        Some("up") => true,
        Some("down") => false,
        _ => {
            return Err(V2Error::bad_request(
                "invalid_direction",
                "`direction` is required: `up` or `down`",
            ))
        }
    };
    if q.rev == Some(0) {
        return Err(invalid_revision());
    }
    let s = store(&state)?;
    let views = s.revisions(path.as_str()).map_err(store_failure)?;
    let view = match q.rev {
        Some(r) => views.iter().find(|v| v.entity.version == r),
        None => views.last(),
    };
    let Some(view) = view else {
        return Err(V2Error::not_found());
    };
    let resource_type = view.entity.resource_type.to_lowercase();
    let p = path.as_str();
    let answer = if is_pointer_resource_type(&resource_type) {
        if up {
            s.produced_by(p, q.rev)
        } else {
            s.consumed_by(p, q.rev)
        }
    } else if resource_type == "playbook" {
        let Some(rev) = q.rev else {
            return Err(V2Error::bad_request(
                "missing_revision",
                "lineage of a playbook is per revision: `rev` is required",
            ));
        };
        if up {
            s.inputs_of(p, rev)
        } else {
            s.outputs_of(p, rev)
        }
    } else {
        // The uniform 404, never a type-specific 400: a path of another type (a
        // credential, a key …) must answer exactly like a path that does not exist.
        return Err(V2Error::not_found());
    };
    drop(s);
    let edges = answer.map_err(store_failure)?;
    Ok(Json(Lineage {
        path: path.to_string(),
        revision: q.rev,
        direction: if up { "up" } else { "down" },
        depth: 1,
        count: edges.count,
        complete: edges.complete,
        items: edges.items,
    }))
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchQuery {
    #[serde(default, rename = "type")]
    pub resource_type: Option<String>,
    #[serde(default)]
    pub attr: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    /// A path prefix, matched at a segment boundary (`a/b` matches `a/b` and `a/b/c`,
    /// never `a/bc`). It only **narrows** a `type`, `attr` or `tag` filter; alone it is
    /// refused (see [`search`]).
    #[serde(default)]
    pub q: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SearchItem {
    pub path: String,
    /// The path's recorded type (lowercase), any type, declared or not. `None` only
    /// when the path has no live revision to read it from (e.g. an attribute or tag
    /// left on a path whose every revision is archived).
    pub resource_type: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SearchResult {
    pub count: usize,
    /// `false` when more than [`MAX_SEARCH_RESULTS`] paths matched.
    pub complete: bool,
    /// The cap the answer was cut at, when `complete` is `false`; else `None`.
    pub truncated_at: Option<usize>,
    /// Sorted by path.
    pub items: Vec<SearchItem>,
}

/// Whether `search?attr=` treats this attribute name as **sensitive** — PR 19 refused
/// these outright (400); since PR 21 they need the read-sensitive token
/// ([`authorize_search`]). The predicate is the one shared with v1 `by-attribute`,
/// [`policy::is_sensitive_attribute`] (a superset of PR 19's rule).
pub fn is_refused_search_attribute(name: &str) -> bool {
    policy::is_sensitive_attribute(name)
}

fn invalid_tag_filter() -> V2Error {
    V2Error::bad_request(
        "invalid_tag",
        "`tag` is not a valid tag name ([a-z][a-z0-9._-]*, at most 128 bytes)",
    )
}

/// `None` for an absent or blank filter.
fn filter_value(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn narrow(acc: &mut Option<BTreeSet<String>>, paths: impl IntoIterator<Item = String>) {
    let next: BTreeSet<String> = paths.into_iter().collect();
    *acc = Some(match acc.take() {
        None => next,
        Some(cur) => cur.intersection(&next).cloned().collect(),
    });
}

/// `GET /api/catalog/v2/search?type=&attr=&tag=&q=` — the paths matching **every**
/// given filter (exact type, live attribute name, current tag, path prefix). At least
/// one of `type`, `attr`, `tag` is required; `q` narrows them and is **refused alone**
/// (400 `prefix_needs_filter`): the store has no complete enumeration of every path —
/// `publish` accepts types that are declared nowhere, and EHDB reads one index key at
/// a time — so a prefix-only answer could silently miss paths while claiming
/// `complete: true`.
///
/// # Completeness of each filter set
///
/// `complete` claims every matching path was considered, so each filter set must not
/// depend on a secondary index alone (a forward-first write can crash before its
/// index row, and a registration replay does not re-write it):
///
/// * `type=` — [`CatalogStore::live_paths_of_type`]: the type index **unioned with a
///   read-only scan of the whole c1 forward log**; a path matches when the type of
///   its **latest live** (unarchived) revision, folded from the forward log, is the
///   type (lowercase). A path missing its type-index row is found; a stale row is
///   dropped.
/// * `attr=` — [`CatalogStore::live_paths_with_attribute`]: the reverse index
///   **unioned with a scan of the whole c3 log**; a path matches when its forward
///   rows, folded per language (latest wins), hold a live value of the attribute in
///   some language (as [`CatalogStore::attributes_all_langs`] reads it). A path
///   missing its reverse row is found.
/// * `tag=` — [`CatalogStore::paths_with_tag`], already complete (reverse rows
///   unioned with the in-memory c3 tag scan, each confirmed against the forward
///   rows; PR 13).
///
/// So `complete` and `truncated_at` are exact. Past [`MAX_SEARCH_RESULTS`] the first
/// that many (by path) are returned with `complete: false` and `truncated_at`; no
/// pagination.
///
/// # Cost
///
/// ⚠ `type=` is **O(c1 forward log)** and `attr=` **O(c3 log)** per request (bounded
/// batches, nothing cached or written, under the API mutex; ~1,600 revisions
/// expected); `tag=` reads only what was appended since its last scan. Types are
/// read only for the paths returned (one path read each, ≤ [`MAX_SEARCH_RESULTS`]),
/// or not at all when `type=` is given.
pub async fn search(
    State(state): State<ApiState>,
    headers: HeaderMap,
    q: Result<Query<SearchQuery>, QueryRejection>,
) -> V2Result<Json<SearchResult>> {
    // Which scope is needed depends on `attr=`, so the full check runs right after
    // the query is parsed (and before any store access); only the unconfigured
    // deployment is refused before that.
    if state.token.is_none() {
        return Err(unconfigured());
    }
    let q = query(q)?;
    let resource_type = filter_value(q.resource_type).map(|t| t.to_lowercase());
    let attr = filter_value(q.attr);
    let tag = filter_value(q.tag);
    let raw_q = q.q;
    let prefix = match filter_value(raw_q.clone()) {
        None => None,
        Some(p) => {
            let p = p.trim_end_matches('/').to_string();
            if p.is_empty() || p.chars().any(char::is_control) {
                return Err(V2Error::bad_request(
                    "invalid_prefix",
                    "`q` must be a path prefix such as `ns` or `ns/playbooks`",
                ));
            }
            Some(p)
        }
    };
    let sensitive = attr.as_deref().is_some_and(policy::is_sensitive_attribute);
    // ⚠ A namespace-restricted sensitive search authorizes the **original** decoded
    // `q`, never the trimmed form above: a non-canonical spelling (`muno/x/`,
    // ` muno`, `muno//x`, `./muno`, …) is not a `CatalogPath` prefix, so it names no
    // granted namespace and is the 403 `namespace_forbidden` before any store access.
    // The search then filters on exactly that authorized string.
    let prefix = if sensitive && !state.namespaces.has_every(AuthClass::ReadSensitive) {
        raw_q.filter(|p| !p.is_empty())
    } else {
        prefix
    };
    authorize_search(&state, &headers, sensitive, prefix.as_deref())?;
    if resource_type.is_none() && attr.is_none() && tag.is_none() {
        return Err(if prefix.is_some() {
            V2Error::bad_request(
                "prefix_needs_filter",
                "`q` only narrows a `type`, `attr` or `tag` filter: the store cannot \
                 enumerate every path completely, so a prefix-only search is refused",
            )
        } else {
            V2Error::bad_request(
                "no_filter",
                "give at least one of `type`, `attr` or `tag` (`q` narrows them)",
            )
        });
    }
    let s = store(&state)?;
    // At least one of the three complete filter sets is given (checked above), so the
    // intersection is never built from a partial universe.
    let mut acc: Option<BTreeSet<String>> = None;
    if let Some(t) = &resource_type {
        let paths = s.live_paths_of_type(t).map_err(store_failure)?;
        narrow(&mut acc, paths);
    }
    if let Some(a) = &attr {
        let paths = s.live_paths_with_attribute(a).map_err(store_failure)?;
        narrow(&mut acc, paths);
    }
    if let Some(t) = &tag {
        let tagged = match s.paths_with_tag(t) {
            Ok(tagged) => tagged,
            Err(CatalogError::InvalidIdentifier(_)) => return Err(invalid_tag_filter()),
            Err(other) => return Err(store_failure(other)),
        };
        narrow(&mut acc, tagged.items.into_iter().map(|i| i.path));
    }
    let mut matched = acc.unwrap_or_default();
    if let Some(p) = &prefix {
        let under = format!("{p}/");
        matched.retain(|path| path == p || path.starts_with(&under));
    }
    let complete = matched.len() <= MAX_SEARCH_RESULTS;
    let mut items: Vec<SearchItem> = Vec::with_capacity(matched.len().min(MAX_SEARCH_RESULTS));
    for path in matched.into_iter().take(MAX_SEARCH_RESULTS) {
        // `type=` given: every match has that type. Otherwise read the type of this
        // returned path only (one type per path, §7 row 10), never of the whole store.
        // The live type is the one `type=` matches on (highest unarchived revision, the
        // `RevisionView` fold), so an `attr=`/`tag=` match reports what `type=` would
        // find it under, and `null` only when the path has no live revision.
        let resource_type = match &resource_type {
            Some(t) => Some(t.clone()),
            None => s.latest_live_type_of(&path).map_err(store_failure)?,
        };
        items.push(SearchItem {
            path,
            resource_type,
        });
    }
    drop(s);
    Ok(Json(SearchResult {
        count: items.len(),
        complete,
        truncated_at: (!complete).then_some(MAX_SEARCH_RESULTS),
        items,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_blob_allow_list_is_closed() {
        for t in ["playbook", "lock", "bundle", "Playbook"] {
            assert!(is_servable_blob_type(t), "{t}");
        }
        for t in [
            "credential",
            "dataset",
            "artifact",
            "model",
            "publisher_key",
            "trust_policy",
            "memory",
            "some_future_type",
            "",
        ] {
            assert!(!is_servable_blob_type(t), "{t} must not be servable");
        }
    }

    #[test]
    fn credential_revealing_attributes_are_refused() {
        for a in [
            "uses_credential",
            "uses_credential.pg_main",
            "USES_CREDENTIAL.x",
            "labels.credential_owner",
            "spec.secret_name",
            "sys.at_uri.abc",
            "sys.tag.prod",
        ] {
            assert!(is_refused_search_attribute(a), "{a}");
        }
        for a in ["uses_tool.postgres", "labels.team", "spec.kind"] {
            assert!(!is_refused_search_attribute(a), "{a}");
        }
    }

    #[test]
    fn only_non_ascii_utf8_percent_escapes_are_accepted() {
        for ok in [
            "/api/catalog/v2/versions/ns/app",
            // "café" and "データ", escaped as a client must.
            "/api/catalog/v2/versions/ns/caf%C3%A9",
            "/api/catalog/v2/versions/ns/caf%c3%a9",
            "/api/catalog/v2/versions/ns/%E3%83%87%E3%83%BC%E3%82%BF/x",
        ] {
            assert!(raw_path_escapes_are_acceptable(ok), "{ok}");
        }
        // ASCII escapes ('s', '/', '@', '%' double-encoded, ' ', NUL, DEL), malformed
        // escapes, a lone lead byte, a lone continuation byte, an overlong '/', and a
        // UTF-16 surrogate.
        for bad in [
            "/api/catalog/v2/versions/n%73/app",
            "/api/catalog/v2/versions/ns%2Fapp",
            "/api/catalog/v2/versions/ns/a%40b",
            "/api/catalog/v2/versions/ns/a%2525",
            "/api/catalog/v2/versions/ns/a%20b",
            "/api/catalog/v2/versions/ns/a%00b",
            "/api/catalog/v2/versions/ns/a%7F",
            "/api/catalog/v2/versions/ns/a%",
            "/api/catalog/v2/versions/ns/a%C",
            "/api/catalog/v2/versions/ns/a%G1",
            "/api/catalog/v2/versions/ns/a%C3",
            "/api/catalog/v2/versions/ns/a%A9",
            "/api/catalog/v2/versions/ns/a%C0%AF",
            "/api/catalog/v2/versions/ns/a%ED%A0%80",
        ] {
            assert!(!raw_path_escapes_are_acceptable(bad), "{bad}");
        }
    }

    #[test]
    fn credential_bearing_free_text_is_redacted() {
        for bad in [
            "https://user:pw@host/x",
            "https://user@host/x",
            "https://user%3Apw%40host/x",
            "https%3A%2F%2Fuser%3Apw%40host%2Fx",
            "https://host/x?token=abc",
            "https://host/x?X-Amz-Signature=abc",
            "s3://b/k@latest?sig=abc",
            "-----BEGIN PRIVATE KEY-----",
            "u:p@h",
        ] {
            assert!(is_credential_bearing(bad), "{bad}");
            assert_eq!(redact_free_text(bad.to_string()), REDACTED, "{bad}");
        }
        for ok in [
            "ns/dep",
            "ns/dep@^1.2",
            "noetl://peer/ns/x",
            "{{ workload.target }}",
            "<empty>",
            "workflow step \"s\", tool \"t1\"",
            "no revision of ns/dep is selectable",
        ] {
            assert!(!is_credential_bearing(ok), "{ok}");
            assert_eq!(redact_free_text(ok.to_string()), ok, "{ok}");
        }
        assert_eq!(
            redact_constraint(Constraint::Tag("https://u:p@h/x".into())),
            Constraint::Tag(REDACTED.into())
        );
        assert_eq!(
            redact_constraint(Constraint::Tag("prod".into())),
            Constraint::Tag("prod".into())
        );
    }

    #[test]
    fn lock_text_with_a_credential_anywhere_fails_closed() {
        for bad in [
            r#"{"unresolvable":[{"constraint":"https://u:hunter2@h/x","location":"s"}]}"#,
            r#"{"unresolvable":[{"constraint":"ns/x","location":"https://h/x?token=abc"}]}"#,
            r#"{"a":{"b":["ok","https%3A%2F%2Fu%3Ap%40h%2Fx"]}}"#,
            r#"{"https://u:p@h/x":1}"#,
            "not json",
            "",
        ] {
            assert!(json_has_credential_bearing_text(bad), "{bad}");
        }
        for ok in [
            concat!(
                r#"{"format":"noetl-lock/1","unresolvable":[{"constraint":"{{ ctx.p }}","#,
                r#""location":"workflow step \"s\", tool \"t1\""}]}"#,
            ),
            r#"{"constraint":"noetl://peer/ns/x","digest":"sha256:00","path":"ns/dep@^1.2"}"#,
            r#"{"entries":[{"constraint":{"revision":1}},{"constraint":"any"}],"n":null}"#,
        ] {
            assert!(!json_has_credential_bearing_text(ok), "{ok}");
        }
    }

    #[test]
    fn a_credential_bearing_yank_reason_is_redacted_and_the_state_kept() {
        for bad in ["https://u:hunter2@h/x", "https://h/x?X-Amz-Signature=abc"] {
            let yanked = Lifecycle::Yanked { reason: bad.into() };
            let shown = Lifecycle::Yanked {
                reason: REDACTED.into(),
            };
            assert_eq!(redact_lifecycle(yanked), shown, "{bad}");
        }
        let fine = Lifecycle::yanked("superseded by 1.2.1").expect("valid");
        assert_eq!(redact_lifecycle(fine.clone()), fine);
        for other in [Lifecycle::Draft, Lifecycle::Published] {
            assert_eq!(redact_lifecycle(other.clone()), other);
        }
    }

    /// ⚠ **A unit check of the function only** (Claude round-5 P3): it proves the strip
    /// touches marked responses and nothing else, **not** that the router installs it
    /// where axum's `Allow` already exists — round 4's layer passed this test while
    /// the router still sent `Allow`. The router-level behaviour is proven by the
    /// integration tests in `tests/v2_read_api.rs`
    /// (`no_auth_refusal_carries_an_allow_header`,
    /// `routes_const_is_exactly_what_the_router_serves`).
    #[tokio::test]
    async fn allow_is_stripped_only_from_marked_auth_refusals() {
        let allow = HeaderValue::from_static("GET,HEAD");
        let mut marked = V2Error::not_found().into_response();
        marked.headers_mut().insert(header::ALLOW, allow.clone());
        marked.extensions_mut().insert(AuthRefusal);
        let out = strip_allow_from_auth_refusals(marked).await;
        assert!(out.headers().get(header::ALLOW).is_none());
        let mut unmarked = Response::new(Body::empty());
        *unmarked.status_mut() = StatusCode::METHOD_NOT_ALLOWED;
        unmarked.headers_mut().insert(header::ALLOW, allow.clone());
        let out = strip_allow_from_auth_refusals(unmarked).await;
        assert_eq!(out.headers().get(header::ALLOW), Some(&allow));
    }

    #[test]
    fn every_route_is_a_read() {
        for (method, path) in ROUTES {
            assert!(path.starts_with("/api/catalog/v2/"), "{path}");
            match method {
                "GET" => {}
                "POST" => assert!(path.contains("/resolve"), "{path} is a POST read"),
                other => panic!("{other} {path} is not a read method"),
            }
        }
    }

    #[test]
    fn error_bodies_are_typed_json() {
        let e = V2Error::not_found().at_index(3);
        let body = serde_json::to_value(ErrorBody {
            error: ErrorDetail {
                code: e.code,
                message: e.message,
                index: e.index,
            },
        })
        .expect("serializes");
        assert_eq!(body["error"]["code"], "not_found");
        assert_eq!(body["error"]["index"], 3);
    }
}
