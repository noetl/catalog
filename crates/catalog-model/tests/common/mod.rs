//! Valid sample facades shared by the typed-facade tests.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};

use catalog_model::ids::{canonical_digest, CatalogPath, CatalogRef, Digest, Revision};
use catalog_model::lifecycle::{
    Lifecycle, VersionMeta, MEDIA_TYPE_BUNDLE, MEDIA_TYPE_PLAYBOOK, MEDIA_TYPE_TOOL,
    MEDIA_TYPE_WASM,
};
use catalog_model::typed::{
    Admission, Bundle, BundleCaps, BundlePlaybook, Capability, Compat, CredentialAlias,
    ExecutionContract, Exposure, JsonSchemaRef, KeyStatus, ModuleLocation, PlaybookVersion,
    PublisherId, PublisherKey, SignatureRef, ToolDef, ToolRuntime, TrustMode, TrustPolicy,
    WasmModule, BUNDLE_FORMAT, BUNDLE_SIGNATURE_CONTEXT, ML_DSA_87,
};

pub fn path(s: &str) -> CatalogPath {
    CatalogPath::parse(s).unwrap()
}

pub fn rev(n: u32) -> Revision {
    Revision::new(n).unwrap()
}

pub fn digest(seed: &str) -> Digest {
    Digest::sha256(seed.as_bytes())
}

pub fn publisher(seed: &str) -> PublisherId {
    PublisherId::from_public_key(seed.as_bytes())
}

pub fn playbook_yaml(p: &str) -> String {
    format!(
        "apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: hello\n  labels:\n    team: muno\n  path: {}\nworkflow:\n  - step: start\n",
        serde_json::to_string(p).unwrap()
    )
}

pub fn playbook() -> PlaybookVersion {
    let p = "muno/playbooks/hello";
    let body = playbook_yaml(p);
    let mut meta = VersionMeta::new(canonical_digest(&body).unwrap(), MEDIA_TYPE_PLAYBOOK);
    meta.semver = Some(semver::Version::parse("1.4.2").unwrap());
    meta.api_version = Some("noetl.io/v2".into());
    meta.source = Some("git:noetl/travel@abc123:playbooks/hello.yaml".into());
    PlaybookVersion {
        path: path(p),
        revision: rev(3),
        meta,
        lifecycle: Lifecycle::Published,
        params: Some(JsonSchemaRef::inline(serde_json::json!({
            "type": "object",
            "properties": {"city": {"type": "string"}}
        }))),
        outputs: Some(JsonSchemaRef {
            digest: digest("outputs"),
            inline: None,
        }),
        contract: ExecutionContract {
            tool_kinds: ["http", "postgres", "mcp_call"].map(String::from).into(),
            gated_kinds: BTreeSet::from(["mcp_call".to_string()]),
            credentials: BTreeSet::from([CredentialAlias::new("pg.prod").unwrap()]),
            executable: true,
            min_server: Some(semver::VersionReq::parse("^2.3").unwrap()),
            exposes: vec![
                Exposure::Mcp {
                    name: Some("hello".into()),
                },
                Exposure::Agent { name: None },
            ],
        },
        labels: BTreeMap::from([("team".to_string(), "muno".to_string())]),
        body,
    }
}

pub fn tool() -> ToolDef {
    ToolDef {
        path: path("acme/tools/geocode"),
        revision: rev(1),
        meta: Some(VersionMeta::new(digest("tool"), MEDIA_TYPE_TOOL)),
        lifecycle: Some(Lifecycle::Draft),
        kind: "geocode".into(),
        admission: Admission::Gated {
            env: "NOETL_TOOL_KIND_GEOCODE".into(),
        },
        runtime: ToolRuntime::Mcp {
            server: CatalogRef::parse("acme/mcp/geo@2").unwrap(),
        },
        config_schema: Some(JsonSchemaRef::inline(serde_json::json!({"type": "object"}))),
        input_schema: None,
        output_schema: None,
        capabilities: vec![
            Capability::NetHost("api.geo.example".into()),
            Capability::Credential(CredentialAlias::new("geo_key").unwrap()),
            Capability::EventPublish,
        ],
        compat: Compat {
            server: Some(semver::VersionReq::parse(">=2.0.0").unwrap()),
            worker: None,
            noetl_tools: None,
        },
    }
}

pub fn wasm() -> WasmModule {
    let mut meta = VersionMeta::new(digest("module bytes"), MEDIA_TYPE_WASM);
    meta.source = Some("api".into());
    WasmModule {
        path: path("system/orchestrate"),
        revision: rev(7),
        meta,
        lifecycle: Some(Lifecycle::Published),
        entry_points: vec!["run".into(), "run_state".into()],
        target: "wasm32-wasip1".into(),
        abi: "noetl-core-abi/1".into(),
        capabilities: vec![Capability::ResultPut, Capability::ObjectPut],
        byte_len: 1_234_567,
        location: ModuleLocation::new("noetl://prod/plugins/system/orchestrate@7").unwrap(),
    }
}

pub fn bundle() -> Bundle {
    let manifest = digest("manifest");
    let signer = publisher("pk-1");
    let mut meta = VersionMeta::new(digest("bundle"), MEDIA_TYPE_BUNDLE);
    meta.manifest_digest = Some(manifest.clone());
    meta.publisher = Some(signer.clone());
    meta.source = Some(format!("bundle:{}", manifest.hex()));
    Bundle {
        path: path("muno/bundles/travel"),
        revision: rev(2),
        meta: Some(meta),
        lifecycle: Some(Lifecycle::Deprecated {
            replacement: Some(CatalogRef::parse("muno/bundles/travel@3").unwrap()),
        }),
        format: BUNDLE_FORMAT.into(),
        entry: "muno/playbooks/plan".into(),
        noetl_min: semver::Version::parse("2.1.0").unwrap(),
        playbooks: vec![
            BundlePlaybook {
                path: path("muno/playbooks/plan"),
                digest: digest("plan"),
                children: vec![path("muno/playbooks/book")],
            },
            BundlePlaybook {
                path: path("muno/playbooks/book"),
                digest: digest("book"),
                children: vec![],
            },
        ],
        capabilities: BundleCaps {
            tools: BTreeSet::from(["http".to_string()]),
            hosts: BTreeSet::from(["api.duffel.com".to_string()]),
        },
        signature: Some(SignatureRef {
            publisher: signer,
            context: BUNDLE_SIGNATURE_CONTEXT.into(),
            over: manifest,
            sig_b64: "c2lnbmF0dXJl".into(),
        }),
    }
}

pub fn key() -> PublisherKey {
    let id = publisher("pk-1");
    PublisherKey {
        path: path(&format!("muno/keys/{id}")),
        revision: rev(1),
        id,
        alg: ML_DSA_87.into(),
        public_key_b64: "cGstMQ==".into(),
        status: KeyStatus::Revoked {
            at: 1_760_000_000_000_000,
            reason: "rotated".into(),
        },
    }
}

pub fn policy() -> TrustPolicy {
    TrustPolicy {
        namespace: "muno".into(),
        revision: rev(4),
        mode: TrustMode::trusted([publisher("b"), publisher("a"), publisher("b")]),
    }
}
