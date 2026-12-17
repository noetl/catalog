//! `catalog-server` — serves `/api/catalog/*` over an EHDB-backed store.

use catalog_api::{router, ApiState, AuthClass};
use catalog_store::{CatalogStore, StoreConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::var("CATALOG_STORE_ROOT").unwrap_or_else(|_| "./catalog-store".into());
    let addr = std::env::var("CATALOG_BIND").unwrap_or_else(|_| "127.0.0.1:8091".into());

    let store = CatalogStore::open(&StoreConfig::new(&root))?;
    catalog_store::metrics::init();
    // PR 21: an invalid CATALOG_V2_READS_OPEN, CATALOG_TOKEN_NAMESPACES or
    // CATALOG_INGEST_ROOTS fails startup here (the message names the variable, never
    // its value).
    let state = ApiState::new(store)?;

    println!("catalog-server: store={root} listening on {addr}");
    // ⚠ Said at startup, because the alternative is discovering each as a 503 later.
    // Only variable names and states are printed, never a token, path or namespace.
    if !state.configured(AuthClass::Internal) {
        println!(
            "  ⚠ {} is unset — every WRITE endpoint, ingest, tick and every /api/catalog/v2 \
             route will return 503. v1 reads are open.",
            catalog_api::TOKEN_ENV
        );
    }
    let scoped = [
        (
            AuthClass::ReadSensitive,
            "sensitive reads (credential, secret and sys.* attribute lookups) return 503",
        ),
        (
            AuthClass::Publish,
            "only the internal token can publish, move tags, register pointers or deprecate",
        ),
        (
            AuthClass::Admin,
            "the admin action (POST /api/catalog/v2/lifecycle to `yanked`) returns 503",
        ),
    ];
    for (class, what) in scoped {
        if !state.configured(class) {
            println!(
                "  ⚠ {} is unset (or blank, or equal to another catalog token) — {what}.",
                class.env()
            );
        } else if !state.token_namespaces().has_entry(class) {
            println!(
                "  ⚠ {} is set but {} grants it no namespace — it may touch none.",
                class.env(),
                catalog_api::TOKEN_NAMESPACES_ENV
            );
        }
    }
    // PR 21b: without the "*" grant, a v1 sensitive lookup must name a granted namespace
    // with `ns=`; say so when the read-sensitive token is narrower.
    if state.configured(AuthClass::ReadSensitive)
        && !state.token_namespaces().has_every(AuthClass::ReadSensitive)
    {
        println!(
            "  ⚠ {} is not granted \"*\" in {} — v1 sensitive lookups \
             (GET /api/catalog/by-attribute for a credential, secret or sys.* name) \
             need ns=<granted namespace>; v2 sensitive searches, rdeps and audit are \
             limited to its granted namespaces.",
            AuthClass::ReadSensitive.env(),
            catalog_api::TOKEN_NAMESPACES_ENV
        );
    }
    if state.v2_reads_open() {
        println!(
            "  ⚠ {} is on — the plain /api/catalog/v2 reads need no token (sensitive \
             reads and every write still do).",
            catalog_api::V2_READS_OPEN_ENV
        );
    }
    if state.ingest_roots().is_empty() {
        println!(
            "  ⚠ {} is unset — POST /api/catalog/ingest will return 503.",
            catalog_api::INGEST_ROOTS_ENV
        );
    }
    let app = router(state);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
