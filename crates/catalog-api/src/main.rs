//! `catalog-server` — serves `/api/catalog/*` over an EHDB-backed store.

use catalog_api::{router, ApiState};
use catalog_store::{CatalogStore, StoreConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::var("CATALOG_STORE_ROOT").unwrap_or_else(|_| "./catalog-store".into());
    let addr = std::env::var("CATALOG_BIND").unwrap_or_else(|_| "127.0.0.1:8091".into());

    let store = CatalogStore::open(&StoreConfig::new(&root))?;
    catalog_store::metrics::init();
    let app = router(ApiState::new(store));

    println!("catalog-server: store={root} listening on {addr}");
    if std::env::var(catalog_api::TOKEN_ENV).is_err() {
        // ⚠ Said at startup, because the alternative is discovering it as a 503 on the
        // first write. v1 reads work without it by design; v2 reads (PR 19) need it.
        println!(
            "  ⚠ {} is unset — every WRITE endpoint and every /api/catalog/v2 read will \
             return 503. v1 reads are open.",
            catalog_api::TOKEN_ENV
        );
    }
    if std::env::var(catalog_api::ADMIN_TOKEN_ENV).is_err() {
        // PR 20a: no fallback to the internal token, so say it once here.
        println!(
            "  ⚠ {} is unset — the admin action (POST /api/catalog/v2/lifecycle to \
             `yanked`) will return 503.",
            catalog_api::ADMIN_TOKEN_ENV
        );
    }
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
