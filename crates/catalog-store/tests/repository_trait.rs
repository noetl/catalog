//! `CatalogStore` driven **only** through `CatalogRepository`.
//!
//! The consumers (`catalog-api`, `catalog-ingest`) no longer see `CatalogStore`'s
//! inherent methods, so the trait impl is now the path every request takes. A
//! delegation that forwarded to the wrong method, or dropped an argument, would compile
//! and be invisible to every test that calls the inherent methods directly. These tests
//! exercise the whole surface generically — both statically dispatched and through
//! `dyn`, which is how the API holds it — against a real store in a tempdir.

use catalog_model::{
    Attribute, AttributeValue, CatalogError, CatalogRepository, Entity, EntityRef, Provenance,
    Relation, RelationKind, ResourceType,
};
use catalog_store::{CatalogStore, StoreConfig};

fn entity(path: &str, version: u32) -> Entity {
    Entity {
        resource_type: "playbook".into(),
        path: path.into(),
        version,
        entity_id: 0,
        content: None,
        content_sha256: "0".repeat(64),
        archived_at: None,
        meta: None,
    }
}

/// Every write and read the API and ingest use, written against the trait alone.
fn exercise<R: CatalogRepository + ?Sized>(repo: &mut R) {
    // --- types ---
    repo.declare_type(ResourceType::new("playbook", true, true))
        .expect("declare");
    repo.declare_type(ResourceType::new("widget", false, true))
        .expect("declare custom");
    let names: Vec<String> = repo
        .resource_types()
        .expect("types")
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(names, vec!["playbook".to_string(), "widget".to_string()]);
    assert!(repo.resource_type("widget").expect("get").is_some());
    assert!(repo.resource_type("nope").expect("get").is_none());

    // --- entities, versions, archive/restore ---
    repo.register(entity("a/parent", 1)).expect("reg v1");
    repo.register(entity("a/parent", 2)).expect("reg v2");
    repo.register(entity("a/child", 1)).expect("reg child");
    assert_eq!(repo.versions("a/parent").expect("versions").len(), 2);
    assert_eq!(
        repo.latest("a/parent").expect("latest").map(|e| e.version),
        Some(2)
    );
    assert_eq!(
        repo.resources_of_type("playbook").expect("list"),
        vec!["a/child".to_string(), "a/parent".to_string()]
    );

    repo.archive("a/child", 1, 1_700_000_000).expect("archive");
    assert!(repo.latest("a/child").expect("latest").is_none());
    assert_eq!(
        repo.resources_of_type("playbook").expect("list"),
        vec!["a/parent".to_string()],
        "archiving the only version must drop the path from the listing"
    );
    repo.restore("a/child", 1).expect("restore");
    assert!(repo.latest("a/child").expect("latest").is_some());

    // --- attributes, incl. localized ---
    repo.set_attribute(
        "a/parent",
        Attribute::new(0, "labels.team", AttributeValue::Text("core".into())),
    )
    .expect("set");
    repo.set_attribute(
        "a/parent",
        Attribute::localized(0, "title", AttributeValue::Text("Hello".into()), "en"),
    )
    .expect("set en");
    repo.set_attribute(
        "a/parent",
        Attribute::localized(0, "title", AttributeValue::Text("Hallo".into()), "de"),
    )
    .expect("set de");
    assert_eq!(repo.attributes("a/parent").expect("attrs").len(), 1);
    assert_eq!(repo.attributes_all_langs("a/parent").expect("all").len(), 3);
    assert_eq!(
        repo.languages_of("a/parent").expect("langs"),
        vec!["de".to_string(), "en".to_string()]
    );
    let de = repo.attributes_in("a/parent", "DE").expect("in de");
    assert_eq!(de["title"].value, AttributeValue::Text("Hallo".into()));
    assert!(
        de.contains_key("labels.team"),
        "neutral value must fall back"
    );
    assert_eq!(
        repo.resources_with_attribute("labels.team").expect("rev"),
        vec!["a/parent".to_string()]
    );

    repo.unset_localized_attribute("a/parent", "title", "de")
        .expect("unset de");
    assert_eq!(
        repo.languages_of("a/parent").expect("langs"),
        vec!["en".to_string()]
    );
    repo.unset_attribute("a/parent", "labels.team")
        .expect("unset");
    assert!(repo
        .resources_with_attribute("labels.team")
        .expect("rev")
        .is_empty());

    // --- relations ---
    repo.assert_relation(Relation::new(
        EntityRef::latest("playbook", "a/parent"),
        EntityRef::latest("playbook", "a/child"),
        RelationKind::Invokes,
        Provenance::Declared,
    ))
    .expect("assert");
    assert_eq!(repo.relations_from("a/parent").expect("from").len(), 1);
    assert_eq!(
        repo.relations_to("a/child").expect("to"),
        vec![("a/parent".to_string(), "invokes".to_string())]
    );
    repo.retract_relation(
        "a/parent",
        EntityRef::latest("playbook", "a/child"),
        "invokes",
    )
    .expect("retract");
    assert!(repo.relations_from("a/parent").expect("from").is_empty());
    assert!(repo.relations_to("a/child").expect("to").is_empty());

    // --- register_from_source ---
    let src = "kind: Playbook\nmetadata:\n  path: a/src\nworkflow:\n  - step: s\n    tool:\n      kind: playbook\n      path: a/child\n";
    let reg = repo
        .register_from_source(entity("a/src", 1), src, 1_700_000_000)
        .expect("register_from_source");
    assert!(repo.latest("a/src").expect("latest").is_some());
    assert_eq!(
        repo.relations_from("a/src").expect("from").len(),
        reg.relations,
        "the reported relation count must match what was recorded"
    );

    // --- lifecycle ---
    repo.tick().expect("tick");
    let _ = repo.part_counts().total();
}

#[test]
fn the_whole_surface_works_through_the_trait_statically() {
    let dir = tempfile::tempdir().expect("td");
    let mut store = CatalogStore::open(&StoreConfig::new(dir.path())).expect("open");
    exercise(&mut store);
}

#[test]
fn the_whole_surface_works_through_a_trait_object() {
    let dir = tempfile::tempdir().expect("td");
    let store = CatalogStore::open(&StoreConfig::new(dir.path())).expect("open");
    // The shape `catalog-api` holds.
    let mut boxed: Box<dyn CatalogRepository + Send> = Box::new(store);
    exercise(boxed.as_mut());
}

/// The error boundary: refusals arrive as `CatalogError::InvalidIdentifier`, rendering
/// the `invalid identifier: ` prefix `catalog-api` classifies as a 400.
#[test]
fn refusals_cross_the_trait_as_invalid_identifier() {
    let dir = tempfile::tempdir().expect("td");
    let store = CatalogStore::open(&StoreConfig::new(dir.path())).expect("open");
    let mut repo: Box<dyn CatalogRepository + Send> = Box::new(store);

    let err = repo
        .retract_relation("a", EntityRef::latest("playbook", "b"), "Invokes")
        .expect_err("an unknown kind label must be refused");
    assert!(matches!(err, CatalogError::InvalidIdentifier(_)), "{err:?}");
    assert!(err
        .to_string()
        .starts_with("invalid identifier: unknown relation kind"));

    let err = repo
        .set_attribute(
            &catalog_store::datasets::reverse_key("x"),
            Attribute::new(0, "n", AttributeValue::Flag(true)),
        )
        .expect_err("a path in the reverse key space must be refused");
    assert!(matches!(err, CatalogError::InvalidIdentifier(_)), "{err:?}");
    assert!(err.to_string().starts_with("invalid identifier: "));
}
