//! Metadata-only pointers to datasets, objects and artifacts
//! (design/unified-catalog.md §2.7, ADR-1, §6 "Secret references only").
//!
//! * [`Locator`]: a checked, normalized URI from the scheme allowlist (the
//!   server's `SOURCE_SCHEMES` minus plaintext `http`, plus `r2`, `iceberg` and
//!   `nats`), with userinfo, signed URLs, PEM markers, traversal and
//!   non-public hosts refused.
//! * [`refuse_inline_credentials`]: the shape-based inline-credential check every
//!   reference-like string here passes.
//! * [`CredentialRef`] / [`SecretRef`]: an alias or `provider://path#version`,
//!   never a value.
//! * [`DatasetPointer`], [`SchemaFingerprint`], [`Freshness`], [`PointerScope`]:
//!   the pointer content, with ADR-1's 64 KiB cap checked on its canonical JSON.
//!
//! Not detected here, by design (left to the PR 20 publish-time scan, and
//! pinned by tests): vendor token prefixes (`ghp_…`, `glpat-…`, `AKIA…`, …) in a
//! path or query value, and bare base64 key bodies without a PEM marker,
//! including one split across several pointer fields.
//!
//! `iceberg` is accepted as a parsed scheme and labelled **ASSUMPTION** (§9): it
//! is not behind a feature or an opt-in parse flag. Gating it is an owner
//! decision tracked in design §2.7's PR 7 notes.
//!
//! Pure and in-memory: nothing here dereferences a locator, resolves a
//! credential or writes to the store. Pointer registration, `sys.at_uri.*`,
//! lineage edges and the store-side content cap are the store's
//! (`catalog_store::CatalogStore::register_pointer`, PR 15; DTOs in
//! [`crate::lineage`]); the publish-time secret-material scan is PR 20.
//!
//! **Errors never echo the input**: each says which rule tripped, because the
//! refused input may be the credential itself.
//!
//! # Upstream rules mirrored (pinned commits)
//!
//! * noetl/server@d946ad25 `orchestrate-core/src/catalog.rs`: `SOURCE_SCHEMES`
//!   and the `PlaybookRef::parse` source arm (unknown scheme refused, `@` in the
//!   authority refused, location required); `src/services/catalog_sources.rs`:
//!   `db://` identifier rule and `ehdb://catalog/<id>`.
//! * noetl/tools@740a2c2 `noetl-locator/src/lib.rs`: `noetl://<tenant>/<project>/<kind>/<path>[@<version>]`.
//! * noetl/ehdb@6dbd16d `crates/ehdb-l0/src/secret_ref.rs`: `SecretRef::parse`
//!   (grammar, 512-byte cap, material markers, JWT shape, userinfo).

mod credential;
mod dataset;
mod locator;
mod refuse;

pub use credential::{CredentialRef, SecretRef, MAX_SECRET_REF_BYTES};
pub use dataset::{
    check_content_size, DatasetPointer, Freshness, PointerScope, SchemaFingerprint, SchemaFormat,
    MAX_POINTER_CONTENT_BYTES, MAX_SLA_BYTES, MAX_VERSION_ID_BYTES,
};
pub use locator::{
    Locator, LocatorScheme, CATALOG_ONLY_SCHEMES, LOCATOR_SCHEMES, MAX_LOCATOR_BYTES,
    NOETL_POINTER_KINDS, REFUSED_SERVER_SCHEMES,
};
pub use refuse::{
    refuse_inline_credentials, InlineCredential, CREDENTIAL_KEYS, CREDENTIAL_KEYS_EXACT_EXTRA,
    CREDENTIAL_KEY_SUFFIXES, PEM_MARKERS, QUERY_ONLY_CREDENTIAL_KEYS, SIGNED_QUERY_KEY_PREFIXES,
    SIGNED_URL_MARKERS,
};

pub use crate::typed::CredentialAlias;
