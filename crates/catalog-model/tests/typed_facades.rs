//! Typed facades ⇄ parts (design/unified-catalog.md §2.1, roadmap PR 5): the
//! round-trip law on hand-written values, byte-stable `to_parts`, and every
//! `from_parts` refusal.

mod common;

use std::collections::BTreeSet;

use catalog_model::ids::{canonical_json, Digest};
use catalog_model::lifecycle::{Lifecycle, VersionMeta, MEDIA_TYPE_BUNDLE};
use catalog_model::typed::{
    content_sha256, Admission, Bundle, ModelError, Parts, PlaybookVersion, PublisherKey, ToolDef,
    TrustMode, TrustPolicy, WasmModule,
};
use catalog_model::{Attribute, AttributeValue};
use common::*;

type From = fn(&Parts) -> Result<(), ModelError>;
/// A named mutation of a facade, for the refusal tables.
type Case<T> = (&'static str, fn(&mut T));

fn all() -> Vec<(&'static str, Parts, From)> {
    vec![
        ("playbook", playbook().to_parts().unwrap(), |p| {
            PlaybookVersion::from_parts(p).map(drop)
        }),
        ("tool", tool().to_parts().unwrap(), |p| {
            ToolDef::from_parts(p).map(drop)
        }),
        ("wasm_module", wasm().to_parts().unwrap(), |p| {
            WasmModule::from_parts(p).map(drop)
        }),
        ("bundle", bundle().to_parts().unwrap(), |p| {
            Bundle::from_parts(p).map(drop)
        }),
        ("publisher_key", key().to_parts().unwrap(), |p| {
            PublisherKey::from_parts(p).map(drop)
        }),
        ("trust_policy", policy().to_parts().unwrap(), |p| {
            TrustPolicy::from_parts(p).map(drop)
        }),
    ]
}

fn set_content(p: &mut Parts, c: &str) {
    p.entity.content = Some(c.to_string());
    p.entity.content_sha256 = content_sha256(c);
}

// ---------------------------------------------------------------------------
// The round-trip law and the shape of the parts
// ---------------------------------------------------------------------------

#[test]
fn every_facade_round_trips() {
    assert_eq!(
        PlaybookVersion::from_parts(&playbook().to_parts().unwrap()).unwrap(),
        playbook()
    );
    assert_eq!(
        ToolDef::from_parts(&tool().to_parts().unwrap()).unwrap(),
        tool()
    );
    assert_eq!(
        WasmModule::from_parts(&wasm().to_parts().unwrap()).unwrap(),
        wasm()
    );
    assert_eq!(
        Bundle::from_parts(&bundle().to_parts().unwrap()).unwrap(),
        bundle()
    );
    assert_eq!(
        PublisherKey::from_parts(&key().to_parts().unwrap()).unwrap(),
        key()
    );
    assert_eq!(
        TrustPolicy::from_parts(&policy().to_parts().unwrap()).unwrap(),
        policy()
    );
}

#[test]
fn parts_carry_the_right_type_identity_and_sha() {
    let all = all();
    assert_eq!(all.len(), 6, "six facades");
    for (rt, parts, _) in &all {
        let e = &parts.entity;
        assert_eq!(&e.resource_type, rt);
        assert!(catalog_model::is_known_noetl_type(rt), "{rt} is declared");
        let c = e.content.as_deref().expect("content set");
        assert_eq!(e.content_sha256, content_sha256(c), "{rt}");
        assert_eq!(e.content_sha256.len(), 64);
        assert!(e.version > 0 && e.archived_at.is_none());
        assert!(
            parts.relations.is_empty(),
            "facades emit no relations in PR 5"
        );
        assert!(!parts.attributes.is_empty(), "{rt} derives facts");
        for a in &parts.attributes {
            assert!(a.lang.is_none());
            assert!(
                a.name.starts_with("sys."),
                "{rt}: {} outside the reserved namespace",
                a.name
            );
        }
        let names: BTreeSet<&str> = parts.attributes.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(
            names.len(),
            parts.attributes.len(),
            "{rt}: unique attribute names"
        );
    }
    let pb = playbook().to_parts().unwrap();
    assert_eq!(
        pb.entity.content.as_deref(),
        Some(playbook().body.as_str()),
        "a playbook stores its YAML"
    );
    assert!(pb.meta.is_some() && pb.lifecycle.is_some());
    let k = key().to_parts().unwrap();
    assert_eq!(k.entity.path, format!("muno/keys/{}", key().id));
    assert_eq!(
        policy().to_parts().unwrap().entity.path,
        "muno/trust/policy"
    );
}

#[test]
fn json_content_excludes_identity_and_is_canonical() {
    for (rt, parts, _) in all().into_iter().filter(|(rt, ..)| *rt != "playbook") {
        let c = parts.entity.content.unwrap();
        let v: serde_json::Value = serde_json::from_str(&c).unwrap();
        assert_eq!(canonical_json(&v), c, "{rt}: canonical");
        for k in ["path", "revision", "meta", "lifecycle", "namespace"] {
            assert!(
                v.get(k).is_none(),
                "{rt}: identity '{k}' must not be in the content"
            );
        }
    }
}

#[test]
fn to_parts_is_byte_stable() {
    for _ in 0..3 {
        for ((rt, a, _), (_, b, _)) in all().into_iter().zip(all()) {
            assert_eq!(a, b, "{rt}");
            assert_eq!(a.entity.content, b.entity.content, "{rt}");
        }
    }
    // A pinned value so a change of field order or naming is a visible diff.
    let c = policy().to_parts().unwrap().entity.content.unwrap();
    let mut ids = [publisher("a").to_string(), publisher("b").to_string()];
    ids.sort();
    assert_eq!(
        c,
        format!(
            r#"{{"mode":{{"mode":"trusted","publishers":["{}","{}"]}}}}"#,
            ids[0], ids[1]
        )
    );
}

#[test]
fn derived_facts_are_queryable_where_it_matters() {
    let pb = playbook().to_parts().unwrap();
    let get = |p: &Parts, n: &str| {
        p.attributes
            .iter()
            .find(|a| a.name == n)
            .map(|a| a.value.clone())
    };
    assert_eq!(
        get(&pb, "sys.contract.tool_kind.http"),
        Some(AttributeValue::Flag(true))
    );
    assert_eq!(
        get(&pb, "sys.contract.gated_kind.mcp_call"),
        Some(AttributeValue::Flag(true))
    );
    assert_eq!(
        get(&pb, "sys.contract.credential.pg.prod"),
        Some(AttributeValue::Flag(true))
    );
    assert_eq!(
        get(&pb, "sys.contract.executable"),
        Some(AttributeValue::Flag(true))
    );
    assert_eq!(
        get(&pb, "sys.contract.min_server"),
        Some(AttributeValue::Text("^2.3".into()))
    );
    assert_eq!(
        get(&pb, "labels.team"),
        None,
        "labels.* belongs to catalog-extract"
    );
    let t = tool().to_parts().unwrap();
    assert_eq!(
        get(&t, "sys.tool.admission"),
        Some(AttributeValue::Text("gated".into()))
    );
    let w = wasm().to_parts().unwrap();
    assert_eq!(
        get(&w, "sys.wasm.byte_len"),
        Some(AttributeValue::Integer(1_234_567))
    );
    assert_eq!(
        get(&w, "sys.wasm.entry_point.run_state"),
        Some(AttributeValue::Flag(true))
    );
    let b = bundle().to_parts().unwrap();
    assert_eq!(
        get(&b, "sys.bundle.signed"),
        Some(AttributeValue::Flag(true))
    );
}

// ---------------------------------------------------------------------------
// Refusals shared by every facade
// ---------------------------------------------------------------------------

#[test]
fn every_facade_refuses_generic_corruption() {
    for (rt, good, from) in all() {
        from(&good).unwrap_or_else(|e| panic!("{rt}: the control must pass: {e}"));

        let mut p = good.clone();
        p.entity.resource_type = "dashboard".into();
        assert!(
            matches!(from(&p), Err(ModelError::WrongResourceType { .. })),
            "{rt}: type"
        );

        let mut p = good.clone();
        p.entity.content = None;
        assert!(
            matches!(from(&p), Err(ModelError::MissingContent { .. })),
            "{rt}: no content"
        );

        let mut p = good.clone();
        p.entity.content_sha256 = "0".repeat(64);
        assert!(
            matches!(from(&p), Err(ModelError::ShaMismatch { .. })),
            "{rt}: sha"
        );

        let mut p = good.clone();
        p.entity.version = 0;
        assert!(
            matches!(from(&p), Err(ModelError::Id(_))),
            "{rt}: revision 0"
        );

        let mut p = good.clone();
        p.entity.path = "single".into();
        assert!(matches!(from(&p), Err(ModelError::Id(_))), "{rt}: bad path");

        let mut p = good.clone();
        p.attributes.pop();
        assert!(
            matches!(from(&p), Err(ModelError::DerivedAttribute { .. })),
            "{rt}: a missing derived attribute: {:?}",
            from(&p)
        );

        let mut p = good.clone();
        let last = p.attributes.len() - 1;
        p.attributes[last].value = AttributeValue::Text("tampered".into());
        assert!(
            matches!(from(&p), Err(ModelError::DerivedAttribute { .. })),
            "{rt}: tampered"
        );

        let mut p = good.clone();
        let mut extra = p.attributes[0].clone();
        extra.lang = Some("en".into());
        p.attributes[0] = extra;
        assert!(
            matches!(from(&p), Err(ModelError::DerivedAttribute { .. })),
            "{rt}: localized"
        );

        let mut p = good.clone();
        let dup = p.attributes[0].clone();
        p.attributes.push(dup);
        assert!(
            matches!(from(&p), Err(ModelError::DerivedAttribute { .. })),
            "{rt}: duplicate"
        );

        let mut p = good.clone();
        p.attributes[0].entity_id = 99;
        assert!(
            matches!(from(&p), Err(ModelError::DerivedAttribute { .. })),
            "{rt}: foreign attr"
        );

        let mut p = good.clone();
        let prefix = match rt {
            "playbook" => "sys.contract.",
            "tool" => "sys.tool.",
            "wasm_module" => "sys.wasm.",
            "bundle" => "sys.bundle.",
            "publisher_key" => "sys.trust.key.",
            _ => "sys.trust.policy.",
        };
        p.attributes.push(Attribute::new(
            0,
            format!("{prefix}bogus"),
            AttributeValue::Flag(true),
        ));
        assert!(
            matches!(from(&p), Err(ModelError::DerivedAttribute { .. })),
            "{rt}: unexpected"
        );

        let mut p = good.clone();
        p.lifecycle = Some(Lifecycle::Yanked { reason: " ".into() });
        assert!(from(&p).is_err(), "{rt}: invalid lifecycle");

        // Not owned by the facade: ignored, so stored entities with extraction facts
        // and store-owned tags still read.
        let mut p = good.clone();
        p.attributes.push(Attribute::new(
            0,
            "uses_tool.http",
            AttributeValue::Flag(true),
        ));
        p.attributes.push(Attribute::new(
            0,
            "sys.tag.prod",
            AttributeValue::Flag(true),
        ));
        from(&p).unwrap_or_else(|e| panic!("{rt}: foreign facts are not the facade's: {e}"));
    }
}

#[test]
fn json_facades_refuse_non_canonical_identity_bearing_or_unknown_content() {
    for (rt, good, from) in all().into_iter().filter(|(rt, ..)| *rt != "playbook") {
        let c = good.entity.content.clone().unwrap();
        let mut v: serde_json::Value = serde_json::from_str(&c).unwrap();

        let mut p = good.clone();
        set_content(&mut p, &serde_json::to_string_pretty(&v).unwrap());
        assert!(
            matches!(from(&p), Err(ModelError::Content(_))),
            "{rt}: pretty JSON"
        );

        let mut p = good.clone();
        set_content(&mut p, "[1]");
        assert!(
            matches!(from(&p), Err(ModelError::Content(_))),
            "{rt}: not an object"
        );

        let mut p = good.clone();
        set_content(&mut p, "{not json");
        assert!(
            matches!(from(&p), Err(ModelError::Content(_))),
            "{rt}: not JSON"
        );

        let identity = if rt == "trust_policy" {
            "namespace"
        } else {
            "path"
        };
        let mut with_id = v.clone();
        with_id[identity] = serde_json::json!(good.entity.path);
        let mut p = good.clone();
        set_content(&mut p, &canonical_json(&with_id));
        assert!(
            matches!(from(&p), Err(ModelError::Content(_))),
            "{rt}: identity in content"
        );

        v["zz_unknown"] = serde_json::json!(1);
        let mut p = good.clone();
        set_content(&mut p, &canonical_json(&v));
        assert!(
            matches!(from(&p), Err(ModelError::Content(_))),
            "{rt}: unknown field"
        );
    }
}

// ---------------------------------------------------------------------------
// PlaybookVersion
// ---------------------------------------------------------------------------

#[test]
fn playbook_refusals() {
    let good = playbook().to_parts().unwrap();

    let mut p = good.clone();
    p.meta = None;
    assert_eq!(
        PlaybookVersion::from_parts(&p),
        Err(ModelError::Missing("meta"))
    );
    let mut p = good.clone();
    p.lifecycle = None;
    assert_eq!(
        PlaybookVersion::from_parts(&p),
        Err(ModelError::Missing("lifecycle"))
    );

    // The YAML no longer hashes to meta.canonical_digest.
    let mut p = good.clone();
    let body = playbook().body.replace("hello\n", "bye\n");
    set_content(&mut p, &body);
    assert!(matches!(
        PlaybookVersion::from_parts(&p),
        Err(ModelError::Content(_))
    ));

    // The YAML names another path.
    let mut x = playbook();
    x.body = playbook_yaml("muno/playbooks/other");
    x.meta.canonical_digest = catalog_model::canonical_digest(&x.body).unwrap();
    assert!(matches!(x.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "path"));

    // gated ⊄ tool_kinds.
    let mut x = playbook();
    x.contract.gated_kinds.insert("agentic".into());
    assert!(
        matches!(x.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "contract.gated_kinds")
    );

    let mut x = playbook();
    x.meta.media_type = "application/json".into();
    assert!(
        matches!(x.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "meta.media_type")
    );

    let mut x = playbook();
    x.contract.tool_kinds.insert("Http".into());
    assert!(
        x.to_parts().is_err(),
        "a tool kind is a snake_case spelling"
    );

    let mut x = playbook();
    x.params = Some(catalog_model::typed::JsonSchemaRef {
        digest: digest("not the schema"),
        inline: Some(serde_json::json!({"type": "string"})),
    });
    assert!(matches!(x.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "params"));

    // A non-canonical encoding of a contract fact.
    let mut p = good.clone();
    p.attributes.push(Attribute::new(
        0,
        "sys.contract.tool_kind.cli",
        AttributeValue::Flag(false),
    ));
    assert!(matches!(
        PlaybookVersion::from_parts(&p),
        Err(ModelError::DerivedAttribute { .. })
    ));
    let mut p = good.clone();
    p.attributes.retain(|a| a.name != "sys.contract.executable");
    assert!(matches!(
        PlaybookVersion::from_parts(&p),
        Err(ModelError::DerivedAttribute { .. })
    ));
    let mut p = good;
    p.attributes.retain(|a| a.name != "sys.contract.exposes");
    p.attributes.push(Attribute::new(
        0,
        "sys.contract.exposes",
        AttributeValue::Json(serde_json::json!([])),
    ));
    assert!(matches!(
        PlaybookVersion::from_parts(&p),
        Err(ModelError::DerivedAttribute { .. })
    ));
}

#[test]
fn a_minimal_playbook_round_trips() {
    let mut x = playbook();
    x.params = None;
    x.outputs = None;
    x.contract = Default::default();
    x.labels.clear();
    x.body = x.body.replace("  labels:\n    team: muno\n", "");
    x.meta.canonical_digest = catalog_model::canonical_digest(&x.body).unwrap();
    x.lifecycle = Lifecycle::Draft;
    let p = x.to_parts().unwrap();
    assert_eq!(
        p.attributes.len(),
        2,
        "only sys.contract.executable and .digest"
    );
    assert_eq!(PlaybookVersion::from_parts(&p).unwrap(), x);
}

// ---------------------------------------------------------------------------
// ToolDef
// ---------------------------------------------------------------------------

#[test]
fn tool_path_kind_and_shadowing() {
    let mut t = tool();
    t.path = path("acme/tools/other");
    assert!(matches!(t.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "path"));
    let mut t = tool();
    t.path = path("acme/tool/geocode");
    assert!(t.to_parts().is_err(), "the type segment is 'tools'");
    let mut t = tool();
    t.path = path("acme/x/tools/geocode");
    assert!(t.to_parts().is_err(), "exactly <ns>/tools/<kind>");
    let mut t = tool();
    t.admission = Admission::Gated {
        env: "lower".into(),
    };
    assert!(t.to_parts().is_err());
    let mut t = tool();
    t.admission = Admission::Retired { since: "".into() };
    assert!(t.to_parts().is_err());
    let mut t = tool();
    t.meta.as_mut().unwrap().media_type = "application/vnd.noetl.wasm".into();
    assert!(t.to_parts().is_err());

    let builtins: BTreeSet<String> = ["http", "postgres"].map(String::from).into();
    let mut t = tool();
    t.kind = "http".into();
    t.path = path("acme/tools/http");
    assert!(
        t.check_not_shadowing(&builtins).is_err(),
        "acme may not shadow a builtin"
    );
    t.path = path("system/tools/http");
    assert!(
        t.check_not_shadowing(&builtins).is_ok(),
        "system defines builtins"
    );
    assert!(
        tool().check_not_shadowing(&builtins).is_ok(),
        "geocode is not a builtin"
    );
    assert!(tool().check_not_shadowing(&BTreeSet::new()).is_ok());
}

#[test]
fn every_tool_runtime_round_trips() {
    use catalog_model::ids::CatalogRef;
    use catalog_model::typed::ToolRuntime as R;
    let runtimes = vec![
        R::Builtin,
        R::Http,
        R::Postgres,
        R::DuckDb,
        R::Python,
        R::Mcp {
            server: CatalogRef::parse("a/mcp/s").unwrap(),
        },
        R::Cli,
        R::Container { image_digest: None },
        R::Container {
            image_digest: Some(digest("img")),
        },
        R::Wasm {
            module: CatalogRef::parse("system/orchestrate@3").unwrap(),
        },
        R::Subprocess,
        R::Agent,
    ];
    for r in runtimes {
        let mut t = tool();
        t.runtime = r;
        t.admission = Admission::Enabled;
        t.meta = None;
        t.lifecycle = None;
        assert_eq!(ToolDef::from_parts(&t.to_parts().unwrap()).unwrap(), t);
    }
}

// ---------------------------------------------------------------------------
// WasmModule
// ---------------------------------------------------------------------------

#[test]
fn wasm_refusals() {
    let mut p = wasm().to_parts().unwrap();
    p.meta = None;
    assert!(
        matches!(WasmModule::from_parts(&p), Err(ModelError::Missing(m)) if m.contains("canonical digest")),
        "a wasm_module without the digest of its bytes is refused"
    );
    let cases: Vec<Case<WasmModule>> = vec![
        ("target", |w| w.target = "x86_64".into()),
        ("entry_points", |w| w.entry_points.clear()),
        ("entry_points", |w| w.entry_points.push("run".into())),
        ("entry_points", |w| w.entry_points.push("has space".into())),
        ("abi", |w| w.abi = "".into()),
        ("byte_len", |w| w.byte_len = u64::MAX),
        ("meta.media_type", |w| {
            w.meta.media_type = "application/vnd.noetl.tool+json".into()
        }),
    ];
    for (field, f) in cases {
        let mut w = wasm();
        f(&mut w);
        assert!(
            matches!(w.to_parts(), Err(ModelError::Invalid { field: ref got, .. }) if got == field),
            "{field}: {:?}",
            w.to_parts()
        );
    }
    assert!(catalog_model::typed::ModuleLocation::new("").is_err());
    assert!(catalog_model::typed::ModuleLocation::new("a b").is_err());
    let mut w = wasm();
    w.target = "wasm32-unknown-unknown".into();
    assert_eq!(WasmModule::from_parts(&w.to_parts().unwrap()).unwrap(), w);
}

// ---------------------------------------------------------------------------
// Bundle
// ---------------------------------------------------------------------------

#[test]
fn bundle_refusals() {
    let cases: Vec<Case<Bundle>> = vec![
        ("format", |b| b.format = "noetl-bundle/2".into()),
        ("path", |b| b.path = path("muno/playbooks/travel")),
        ("entry", |b| b.entry = " ".into()),
        ("playbooks", |b| {
            let dup = b.playbooks[0].clone();
            b.playbooks.push(dup)
        }),
        ("signature.over", |b| {
            b.signature.as_mut().unwrap().over = digest("other")
        }),
        ("signature.publisher", |b| {
            b.signature.as_mut().unwrap().publisher = publisher("x")
        }),
        ("signature.sig_b64", |b| {
            b.signature.as_mut().unwrap().sig_b64 = "not base64!".into()
        }),
        ("signature.context", |b| {
            b.signature.as_mut().unwrap().context = "".into()
        }),
        ("meta.media_type", |b| {
            b.meta.as_mut().unwrap().media_type = "application/json".into()
        }),
    ];
    for (field, f) in cases {
        let mut b = bundle();
        f(&mut b);
        assert!(
            matches!(b.to_parts(), Err(ModelError::Invalid { field: ref got, .. }) if got == field),
            "{field}: {:?}",
            b.to_parts()
        );
    }
    // Unsigned, no meta: still a valid bundle.
    let mut b = bundle();
    b.signature = None;
    b.meta = None;
    b.lifecycle = None;
    let p = b.to_parts().unwrap();
    assert!(p
        .attributes
        .iter()
        .any(|a| a.name == "sys.bundle.signed" && a.value == AttributeValue::Flag(false)));
    assert_eq!(Bundle::from_parts(&p).unwrap(), b);
}

// ---------------------------------------------------------------------------
// PublisherKey and TrustPolicy
// ---------------------------------------------------------------------------

#[test]
fn key_refusals() {
    let cases: Vec<Case<PublisherKey>> = vec![
        ("path", |k| k.id = publisher("other")),
        ("path", |k| k.path = path("muno/key/x")),
        ("alg", |k| k.alg = "".into()),
        ("public_key_b64", |k| k.public_key_b64 = "abc".into()),
        ("status.reason", |k| {
            k.status = catalog_model::typed::KeyStatus::Revoked {
                at: 1,
                reason: "".into(),
            }
        }),
        ("status.at", |k| {
            k.status = catalog_model::typed::KeyStatus::Revoked {
                at: -1,
                reason: "r".into(),
            }
        }),
    ];
    for (field, f) in cases {
        let mut k = key();
        f(&mut k);
        assert!(
            matches!(k.to_parts(), Err(ModelError::Invalid { field: ref got, .. }) if got == field),
            "{field}: {:?}",
            k.to_parts()
        );
    }
    let mut p = key().to_parts().unwrap();
    p.meta = Some(VersionMeta::new(digest("k"), MEDIA_TYPE_BUNDLE));
    assert!(
        PublisherKey::from_parts(&p).is_err(),
        "a key carries no meta"
    );
    let mut p = key().to_parts().unwrap();
    p.lifecycle = Some(Lifecycle::Published);
    assert!(
        PublisherKey::from_parts(&p).is_err(),
        "a key carries no lifecycle"
    );

    let mut k = key();
    k.status = catalog_model::typed::KeyStatus::Active;
    assert_eq!(PublisherKey::from_parts(&k.to_parts().unwrap()).unwrap(), k);
}

#[test]
fn trust_policy_canonical_admission_and_refusals() {
    let p = policy();
    assert!(p.admits(&publisher("a")) && p.admits(&publisher("b")));
    assert!(!p.admits(&publisher("c")));
    let TrustMode::Trusted(ids) = &p.mode else {
        panic!()
    };
    assert_eq!(ids.len(), 2, "deduplicated");

    let mut open = policy();
    open.mode = TrustMode::Open;
    assert!(open.admits(&publisher("c")));
    assert_eq!(
        TrustPolicy::from_parts(&open.to_parts().unwrap()).unwrap(),
        open
    );
    let mut deny = policy();
    deny.mode = TrustMode::DenyAll;
    assert!(!deny.admits(&publisher("a")));
    assert_eq!(
        TrustPolicy::from_parts(&deny.to_parts().unwrap()).unwrap(),
        deny
    );
    let mut empty = policy();
    empty.mode = TrustMode::trusted([]);
    assert!(!empty.admits(&publisher("a")));
    assert_eq!(
        TrustPolicy::from_parts(&empty.to_parts().unwrap()).unwrap(),
        empty
    );

    let mut x = policy();
    x.mode = TrustMode::Trusted(vec![publisher("a"), publisher("a")]);
    assert!(x.to_parts().is_err(), "a non-canonical list is refused");
    let mut x = policy();
    x.namespace = "a/b".into();
    assert!(x.to_parts().is_err());
    let mut x = policy();
    x.namespace = "".into();
    assert!(x.to_parts().is_err());

    let mut parts = policy().to_parts().unwrap();
    parts.entity.path = "muno/trust/other".into();
    assert!(TrustPolicy::from_parts(&parts).is_err());
}

#[test]
fn digest_helpers_used_by_fixtures_are_sane() {
    assert!(Digest::is_digest(&digest("x").to_string()));
}

// ---------------------------------------------------------------------------
// Review fixes: labels ownership, canonical encodings, signed bundles
// ---------------------------------------------------------------------------

fn with_body(x: &mut PlaybookVersion, body: String) {
    x.meta.canonical_digest = catalog_model::canonical_digest(&body).unwrap();
    x.body = body;
}

#[test]
fn playbook_labels_come_from_the_body() {
    // The fixture's YAML carries metadata.labels.team: muno.
    assert_eq!(
        playbook().labels.get("team").map(String::as_str),
        Some("muno")
    );

    // A facade whose labels differ from the body is refused.
    let mut x = playbook();
    x.labels.insert("extra".into(), "1".into());
    assert!(matches!(x.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "labels"));
    let mut x = playbook();
    x.labels.clear();
    assert!(matches!(x.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "labels"));

    // Typed YAML labels are stringified the way catalog-extract reads the scalars.
    let mut x = playbook();
    let body = x.body.replace(
        "    team: muno\n",
        "    team: muno\n    tier: 1\n    enabled: true\n    ratio: 1.5\n",
    );
    with_body(&mut x, body);
    x.labels.insert("tier".into(), "1".into());
    x.labels.insert("enabled".into(), "true".into());
    x.labels.insert("ratio".into(), "1.5".into());
    let mut p = x.to_parts().unwrap();
    assert!(p.attributes.iter().all(|a| !a.name.starts_with("labels.")));

    // What catalog_extract::find_attributes writes for that body (simulated:
    // catalog-extract depends on catalog-model, so it cannot be a dev-dep here).
    p.attributes.extend([
        Attribute::new(0, "labels.team", AttributeValue::Text("muno".into())),
        Attribute::new(0, "labels.tier", AttributeValue::Integer(1)),
        Attribute::new(0, "labels.enabled", AttributeValue::Flag(true)),
        Attribute::new(0, "labels.ratio", AttributeValue::Measure(1.5)),
    ]);
    assert_eq!(PlaybookVersion::from_parts(&p).unwrap(), x);

    // Even labels.* that disagree with the body are ignored: they are not ours.
    p.attributes.push(Attribute::new(
        0,
        "labels.other",
        AttributeValue::Flag(false),
    ));
    assert_eq!(PlaybookVersion::from_parts(&p).unwrap(), x);
}

#[test]
fn playbook_body_kind_must_be_playbook() {
    let mut x = playbook();
    let body = x.body.replace("kind: Playbook", "kind: Subscription");
    with_body(&mut x, body);
    assert!(matches!(x.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "body"));

    // Case-insensitive, as catalog-extract reads it.
    let mut x = playbook();
    let body = x.body.replace("kind: Playbook", "kind: playbook");
    with_body(&mut x, body);
    assert_eq!(
        PlaybookVersion::from_parts(&x.to_parts().unwrap()).unwrap(),
        x
    );
}

/// Insert `key: value` into the object at `pointer` of the parts' JSON content,
/// keeping the content canonical JSON.
fn with_extra(p: &Parts, pointer: &str, key: &str, value: serde_json::Value) -> Parts {
    let mut v: serde_json::Value =
        serde_json::from_str(p.entity.content.as_deref().unwrap()).unwrap();
    v.pointer_mut(pointer)
        .unwrap_or_else(|| panic!("{pointer}"))
        .as_object_mut()
        .unwrap()
        .insert(key.into(), value);
    let mut out = p.clone();
    set_content(&mut out, &canonical_json(&v));
    out
}

fn non_canonical(r: Result<(), ModelError>) -> bool {
    matches!(r, Err(ModelError::Content(m)) if m == "non-canonical encoding")
}

#[test]
fn extra_keys_that_serde_lets_through_are_refused() {
    // Admission::Enabled is a unit variant: serde ignores extra keys on it.
    let mut t = tool();
    t.admission = Admission::Enabled;
    let p = t.to_parts().unwrap();
    assert_eq!(ToolDef::from_parts(&p).unwrap(), t);
    let bad = with_extra(&p, "/admission", "extra", 1.into());
    assert!(non_canonical(ToolDef::from_parts(&bad).map(drop)));

    // Capability is adjacently tagged: no deny_unknown_fields.
    let p = tool().to_parts().unwrap();
    let bad = with_extra(&p, "/capabilities/2", "x", 1.into());
    assert!(non_canonical(ToolDef::from_parts(&bad).map(drop)));
    let p = wasm().to_parts().unwrap();
    let bad = with_extra(&p, "/capabilities/0", "x", 1.into());
    assert!(non_canonical(WasmModule::from_parts(&bad).map(drop)));

    // TrustMode::Open with a stray `publishers: null`.
    let mut pol = policy();
    pol.mode = TrustMode::Open;
    let p = pol.to_parts().unwrap();
    assert_eq!(TrustPolicy::from_parts(&p).unwrap(), pol);
    let bad = with_extra(&p, "/mode", "publishers", serde_json::Value::Null);
    assert!(non_canonical(TrustPolicy::from_parts(&bad).map(drop)));

    // The same gap on Lifecycle itself, which the facades close by re-encoding.
    let l: Lifecycle = serde_json::from_str(r#"{"state":"draft","x":1}"#).unwrap();
    assert_eq!(
        l,
        Lifecycle::Draft,
        "serde limitation, documented on Lifecycle"
    );
    assert_eq!(serde_json::to_string(&l).unwrap(), r#"{"state":"draft"}"#);
}

#[test]
fn a_signed_bundle_needs_publisher_and_manifest_digest() {
    let mut b = bundle();
    b.meta.as_mut().unwrap().publisher = None;
    assert!(
        matches!(b.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "meta.publisher")
    );
    let mut b = bundle();
    b.meta.as_mut().unwrap().manifest_digest = None;
    assert!(
        matches!(b.to_parts(), Err(ModelError::Invalid { field, .. }) if field == "meta.manifest_digest")
    );
}

#[test]
fn duckdb_is_spelled_like_the_server_tool_kind() {
    use catalog_model::typed::ToolRuntime;
    assert_eq!(
        serde_json::to_string(&ToolRuntime::DuckDb).unwrap(),
        r#"{"type":"duckdb"}"#
    );
    let mut t = tool();
    t.runtime = ToolRuntime::DuckDb;
    assert_eq!(
        t.to_parts()
            .unwrap()
            .attributes
            .into_iter()
            .find(|a| a.name == "sys.tool.runtime")
            .map(|a| a.value),
        Some(AttributeValue::Text("duckdb".into()))
    );
}

#[test]
fn admits_does_not_rely_on_sorted_publishers() {
    let pol = TrustPolicy {
        namespace: "muno".into(),
        revision: rev(1),
        mode: TrustMode::Trusted(vec![publisher("z"), publisher("a"), publisher("m")]),
    };
    for s in ["z", "a", "m"] {
        assert!(pol.admits(&publisher(s)), "{s}");
    }
    assert!(!pol.admits(&publisher("q")));
}
