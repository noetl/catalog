//! Property tests for the typed facades (roadmap PR 5): for every valid generated
//! value `x`, `from_parts(to_parts(x)) == x`, and `to_parts` is deterministic.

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
    WasmModule, BUNDLE_FORMAT, WASM_TARGETS,
};
use proptest::prelude::*;

fn ns() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_-]{0,7}"
}
fn name() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9][a-zA-Z0-9_.-]{0,9}".prop_filter("no dot segment", |s| s != "." && s != "..")
}
fn kind() -> impl Strategy<Value = String> {
    "[a-z][a-z0-9_]{0,7}"
}
fn word() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9_./:-]{1,12}"
}
fn path_in(segment: &'static str) -> impl Strategy<Value = CatalogPath> {
    (ns(), name())
        .prop_map(move |(n, x)| CatalogPath::parse(&format!("{n}/{segment}/{x}")).unwrap())
}
fn revision() -> impl Strategy<Value = Revision> {
    (1u32..=u32::MAX).prop_map(|n| Revision::new(n).unwrap())
}
fn digest() -> impl Strategy<Value = Digest> {
    "[0-9a-f]{64}".prop_map(|h| Digest::parse(&format!("sha256:{h}")).unwrap())
}
fn publisher() -> impl Strategy<Value = PublisherId> {
    "[0-9a-f]{32}".prop_map(|h| PublisherId::parse(&format!("np-{h}")).unwrap())
}
fn b64() -> impl Strategy<Value = String> {
    (prop::collection::vec("[A-Za-z0-9+/]{4}", 1..4), 0usize..3).prop_map(|(groups, pad)| {
        let mut s = groups.concat();
        s.truncate(s.len() - pad);
        s.push_str(&"=".repeat(pad));
        s
    })
}
fn version() -> impl Strategy<Value = semver::Version> {
    (0u64..20, 0u64..20, 0u64..20).prop_map(|(a, b, c)| semver::Version::new(a, b, c))
}
fn req() -> impl Strategy<Value = semver::VersionReq> {
    (
        prop::sample::select(vec!["^", "~", "=", ">=", "<"]),
        0u64..9,
        0u64..9,
    )
        .prop_map(|(op, a, b)| semver::VersionReq::parse(&format!("{op}{a}.{b}")).unwrap())
}
fn reference() -> impl Strategy<Value = CatalogRef> {
    (ns(), name(), 1u32..50)
        .prop_map(|(n, x, r)| CatalogRef::parse(&format!("{n}/{x}@{r}")).unwrap())
}
fn lifecycle() -> impl Strategy<Value = Lifecycle> {
    prop_oneof![
        Just(Lifecycle::Draft),
        Just(Lifecycle::Published),
        prop::option::of(reference()).prop_map(|replacement| Lifecycle::Deprecated { replacement }),
        "[a-zA-Z][a-zA-Z0-9 ]{0,12}".prop_map(|reason| Lifecycle::Yanked { reason }),
    ]
}
fn meta(media: &'static str) -> impl Strategy<Value = VersionMeta> {
    (
        digest(),
        prop::option::of(version()),
        prop::option::of(digest()),
        prop::option::of(publisher()),
        prop::option::of(digest()),
        prop::option::of(0i64..i64::MAX),
        prop::option::of(prop_oneof![
            Just("api".to_string()),
            word().prop_map(|w| format!("git:{w}")),
            word().prop_map(|w| format!("bundle:{w}")),
            word().prop_map(|w| format!("synth:{w}")),
        ]),
        prop::option::of(Just("noetl.io/v2".to_string())),
    )
        .prop_map(move |(d, sv, md, p, l, ttl, src, api)| VersionMeta {
            semver: sv,
            canonical_digest: d,
            manifest_digest: md,
            media_type: media.into(),
            api_version: api,
            publisher: p,
            lock: l,
            ttl_until: ttl,
            source: src,
        })
}
fn schema() -> impl Strategy<Value = JsonSchemaRef> {
    prop_oneof![
        digest().prop_map(|digest| JsonSchemaRef {
            digest,
            inline: None
        }),
        prop::collection::btree_map(
            "[a-z]{1,5}",
            prop_oneof![
                any::<i64>().prop_map(serde_json::Value::from),
                "[a-z ]{0,6}".prop_map(serde_json::Value::from),
                any::<bool>().prop_map(serde_json::Value::from),
            ],
            0..4
        )
        .prop_map(|m| JsonSchemaRef::inline(
            serde_json::json!({"type": "object", "properties": m})
        )),
    ]
}
fn alias() -> impl Strategy<Value = CredentialAlias> {
    "[a-zA-Z0-9_.:-]{1,10}".prop_map(|s| CredentialAlias::new(s).unwrap())
}
fn capability() -> impl Strategy<Value = Capability> {
    prop_oneof![
        word().prop_map(Capability::NetHost),
        Just(Capability::EventPublish),
        Just(Capability::ResultPut),
        Just(Capability::ObjectPut),
        alias().prop_map(Capability::Credential),
        word().prop_map(Capability::FsRead),
        word().prop_map(Capability::Env),
    ]
}
fn exposure() -> impl Strategy<Value = Exposure> {
    prop_oneof![
        prop::option::of("[a-z][a-z_]{0,6}").prop_map(|name| Exposure::Mcp { name }),
        prop::option::of("[a-z][a-z_]{0,6}").prop_map(|name| Exposure::Agent { name }),
    ]
}
fn contract() -> impl Strategy<Value = ExecutionContract> {
    prop::collection::btree_set(kind(), 0..5)
        .prop_flat_map(|kinds| {
            let v: Vec<String> = kinds.iter().cloned().collect();
            let n = v.len();
            (
                Just(kinds),
                prop::sample::subsequence(v, 0..=n),
                prop::collection::btree_set(alias(), 0..3),
                any::<bool>(),
                prop::option::of(req()),
                prop::collection::vec(exposure(), 0..3),
            )
        })
        .prop_map(
            |(tool_kinds, gated, credentials, executable, min_server, exposes)| ExecutionContract {
                tool_kinds,
                gated_kinds: gated.into_iter().collect(),
                credentials,
                executable,
                min_server,
                exposes,
            },
        )
}

fn playbook() -> impl Strategy<Value = PlaybookVersion> {
    (
        path_in("playbooks"),
        revision(),
        meta(MEDIA_TYPE_PLAYBOOK),
        lifecycle(),
        prop::option::of(schema()),
        prop::option::of(schema()),
        contract(),
        prop::collection::btree_map("[a-z][a-z0-9_.-]{0,8}", "[ -~]{0,10}", 0..4),
        "[ -~]{0,20}",
        any::<bool>(),
    )
        .prop_map(
            |(
                path,
                revision,
                mut meta,
                lifecycle,
                params,
                outputs,
                contract,
                labels,
                desc,
                with_path,
            )| {
                let mut body =
                    String::from("apiVersion: noetl.io/v2\nkind: Playbook\nmetadata:\n  name: p\n");
                if with_path {
                    body.push_str(&format!(
                        "  path: {}\n",
                        serde_json::to_string(path.as_str()).unwrap()
                    ));
                }
                let labels = labels.into_iter().collect::<BTreeMap<_, _>>();
                if !labels.is_empty() {
                    body.push_str("  labels:\n");
                    for (k, v) in &labels {
                        body.push_str(&format!(
                            "    {}: {}\n",
                            serde_json::to_string(k).unwrap(),
                            serde_json::to_string(v).unwrap()
                        ));
                    }
                }
                body.push_str(&format!(
                    "description: {}\n",
                    serde_json::to_string(&desc).unwrap()
                ));
                meta.canonical_digest = canonical_digest(&body).unwrap();
                PlaybookVersion {
                    path,
                    revision,
                    meta,
                    lifecycle,
                    params,
                    outputs,
                    contract,
                    labels,
                    body,
                }
            },
        )
}

fn runtime() -> impl Strategy<Value = ToolRuntime> {
    prop_oneof![
        Just(ToolRuntime::Builtin),
        Just(ToolRuntime::Http),
        Just(ToolRuntime::Postgres),
        Just(ToolRuntime::DuckDb),
        Just(ToolRuntime::Python),
        reference().prop_map(|server| ToolRuntime::Mcp { server }),
        Just(ToolRuntime::Cli),
        prop::option::of(digest()).prop_map(|image_digest| ToolRuntime::Container { image_digest }),
        reference().prop_map(|module| ToolRuntime::Wasm { module }),
        Just(ToolRuntime::Subprocess),
        Just(ToolRuntime::Agent),
    ]
}

fn tool() -> impl Strategy<Value = ToolDef> {
    (
        (
            ns(),
            kind(),
            revision(),
            prop::option::of(meta(MEDIA_TYPE_TOOL)),
            prop::option::of(lifecycle()),
        ),
        prop_oneof![
            Just(Admission::Enabled),
            "[A-Z][A-Z0-9_]{0,10}".prop_map(|env| Admission::Gated { env }),
            word().prop_map(|since| Admission::Retired { since }),
        ],
        runtime(),
        (
            prop::option::of(schema()),
            prop::option::of(schema()),
            prop::option::of(schema()),
        ),
        prop::collection::vec(capability(), 0..4),
        (
            prop::option::of(req()),
            prop::option::of(req()),
            prop::option::of(req()),
        ),
    )
        .prop_map(
            |(
                (n, kind, revision, meta, lifecycle),
                admission,
                runtime,
                (c, i, o),
                capabilities,
                (s, w, t),
            )| ToolDef {
                path: CatalogPath::parse(&format!("{n}/tools/{kind}")).unwrap(),
                revision,
                meta,
                lifecycle,
                kind,
                admission,
                runtime,
                config_schema: c,
                input_schema: i,
                output_schema: o,
                capabilities,
                compat: Compat {
                    server: s,
                    worker: w,
                    noetl_tools: t,
                },
            },
        )
}

fn wasm() -> impl Strategy<Value = WasmModule> {
    (
        (ns(), name()).prop_map(|(n, x)| CatalogPath::parse(&format!("{n}/{x}")).unwrap()),
        revision(),
        meta(MEDIA_TYPE_WASM),
        prop::option::of(lifecycle()),
        prop::collection::btree_set("[a-z_]{1,8}", 1..4),
        prop::sample::select(WASM_TARGETS.to_vec()),
        word(),
        prop::collection::vec(capability(), 0..4),
        0u64..=(i64::MAX as u64),
        word(),
    )
        .prop_map(
            |(path, revision, meta, lifecycle, eps, target, abi, capabilities, byte_len, loc)| {
                WasmModule {
                    path,
                    revision,
                    meta,
                    lifecycle,
                    entry_points: eps.into_iter().collect(),
                    target: target.into(),
                    abi,
                    capabilities,
                    byte_len,
                    location: ModuleLocation::new(format!("noetl://x/{loc}")).unwrap(),
                }
            },
        )
}

fn bundle() -> impl Strategy<Value = Bundle> {
    (
        path_in("bundles"),
        revision(),
        prop::option::of(meta(MEDIA_TYPE_BUNDLE)),
        prop::option::of(lifecycle()),
        word(),
        version(),
        prop::collection::btree_map(
            path_in("playbooks"),
            (digest(), prop::collection::vec(path_in("playbooks"), 0..3)),
            0..3,
        ),
        (
            prop::collection::btree_set(kind(), 0..3),
            prop::collection::btree_set(word(), 0..3),
        ),
        prop::option::of((publisher(), digest(), b64())),
    )
        .prop_map(
            |(path, revision, mut meta, lifecycle, entry, noetl_min, pbs, (tools, hosts), sig)| {
                let signature = sig.map(|(publisher, over, sig_b64)| {
                    // Keep meta consistent with the signature (Bundle::validate).
                    if let Some(m) = meta.as_mut() {
                        // A signed bundle sets both (§2.3).
                        m.manifest_digest = Some(over.clone());
                        m.publisher = Some(publisher.clone());
                    }
                    SignatureRef {
                        publisher,
                        context: "noetl-bundle/v1".into(),
                        over,
                        sig_b64,
                    }
                });
                Bundle {
                    path,
                    revision,
                    meta,
                    lifecycle,
                    format: BUNDLE_FORMAT.into(),
                    entry,
                    noetl_min,
                    playbooks: pbs
                        .into_iter()
                        .map(|(path, (digest, children))| BundlePlaybook {
                            path,
                            digest,
                            children,
                        })
                        .collect(),
                    capabilities: BundleCaps { tools, hosts },
                    signature,
                }
            },
        )
}

fn key() -> impl Strategy<Value = PublisherKey> {
    (
        ns(),
        prop::collection::vec(any::<u8>(), 0..64),
        revision(),
        "[A-Za-z0-9-]{1,12}",
        b64(),
        prop_oneof![
            Just(KeyStatus::Active),
            (0i64..i64::MAX, "[a-z][a-z ]{0,10}")
                .prop_map(|(at, reason)| KeyStatus::Revoked { at, reason }),
        ],
    )
        .prop_map(|(n, pk, revision, alg, public_key_b64, status)| {
            let id = PublisherId::from_public_key(&pk);
            PublisherKey {
                path: CatalogPath::parse(&format!("{n}/keys/{id}")).unwrap(),
                revision,
                id,
                alg,
                public_key_b64,
                status,
            }
        })
}

fn policy() -> impl Strategy<Value = TrustPolicy> {
    (
        "[A-Za-z0-9_][A-Za-z0-9_.-]{0,7}"
            .prop_filter("not a dot namespace", |s| s != "." && s != ".."),
        revision(),
        prop_oneof![
            Just(TrustMode::Open),
            Just(TrustMode::DenyAll),
            prop::collection::vec(publisher(), 0..5).prop_map(TrustMode::trusted),
        ],
    )
        .prop_map(|(namespace, revision, mode)| TrustPolicy {
            namespace,
            revision,
            mode,
        })
}

macro_rules! round_trip {
    ($name:ident, $strategy:expr, $ty:ty) => {
        proptest! {
            #[test]
            fn $name(x in $strategy) {
                let parts = x.to_parts().map_err(|e| TestCaseError::fail(format!("to_parts: {e}")))?;
                prop_assert_eq!(&parts, &x.to_parts().unwrap(), "to_parts is deterministic");
                let back = <$ty>::from_parts(&parts).map_err(|e| TestCaseError::fail(format!("from_parts: {e}")))?;
                prop_assert_eq!(&back, &x);
                prop_assert_eq!(back.to_parts().unwrap(), parts, "a fixed point");
            }
        }
    };
}

round_trip!(playbook_round_trips, playbook(), PlaybookVersion);
round_trip!(tool_round_trips, tool(), ToolDef);
round_trip!(wasm_round_trips, wasm(), WasmModule);
round_trip!(bundle_round_trips, bundle(), Bundle);
round_trip!(key_round_trips, key(), PublisherKey);
round_trip!(policy_round_trips, policy(), TrustPolicy);

proptest! {
    /// A non-system tool never shadows a builtin; system always may.
    #[test]
    fn shadowing_depends_only_on_namespace_and_membership(t in tool(), extra in prop::collection::btree_set(kind(), 0..4)) {
        let mut builtins: BTreeSet<String> = extra;
        let shadows_without = t.check_not_shadowing(&builtins).is_err();
        prop_assert_eq!(shadows_without, !t.path.is_system() && builtins.contains(&t.kind));
        builtins.insert(t.kind.clone());
        prop_assert_eq!(t.check_not_shadowing(&builtins).is_err(), !t.path.is_system());
    }
}
