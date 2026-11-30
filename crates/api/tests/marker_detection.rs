//! Intro and credits detection on the official API: its settings, the server's and a library's
//! own, and `detectMarkers`, which asks for an item to be looked at again while they allow it.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;

use klapz_api::{build_schema, ApiContext, ApiSchema, GlobalId};
use klapz_core::access::{LibraryAccess, LibraryRole};
use klapz_core::detection::DetectionKind;
use klapz_core::metadata::{ItemKind, MetadataItem};
use klapz_core::testing::{InMemoryLibrary, InMemoryMetadata, InMemorySettings, RecordedScans};
use klapz_core::{LibrarySection, Principal, RatingKey, SectionId, SectionKind, UserId};
use serde_json::{json, Value};

const FILMS: i64 = 27;
const SERIES: i64 = 28;
const FILM: i64 = 100;
const SEASON: i64 = 201;
const EPISODE: i64 = 202;

fn section(id: i64, kind: SectionKind) -> LibrarySection {
    LibrarySection {
        id: SectionId::new(id),
        kind,
        title: format!("library {id}"),
        title_sort: None,
        language: klapz_core::language::LanguageTag::parse("fr-FR").unwrap(),
        uuid: format!("uuid-{id}"),
        created_at: 0,
        updated_at: 0,
        scanned_at: None,
        content_changed_at: 0,
        hidden: false,
    }
}

fn item(id: i64, section: i64, kind: ItemKind, parent: Option<i64>) -> MetadataItem {
    MetadataItem {
        id: RatingKey::new(id),
        section_id: SectionId::new(section),
        parent_id: parent.map(RatingKey::new),
        kind,
        guid: format!("tv.plex.agents.none://{id}"),
        title: Some(format!("item {id}")),
        title_sort: None,
        original_title: None,
        summary: None,
        tagline: None,
        studio: None,
        content_rating: None,
        content_rating_age: None,
        position: None,
        year: None,
        released_on: None,
        duration_ms: Some(1_000),
        rating: None,
        audience_rating: None,
        added_at: 0,
        updated_at: 0,
        refreshed_at: None,
        chapter_source: None,
    }
}

fn schema(scans: Arc<RecordedScans>) -> ApiSchema {
    build_schema(ApiContext {
        capabilities: klapz_core::ServerCapabilities::new(
            klapz_core::ServerIdentity::new("0000000000000000000000000000000000000000", "0.1.0"),
            0,
        ),
        library: Arc::new(InMemoryLibrary::new(vec![
            section(FILMS, SectionKind::Movie),
            section(SERIES, SectionKind::Show),
        ])),
        metadata: Arc::new(InMemoryMetadata::new(vec![
            item(FILM, FILMS, ItemKind::Movie, None),
            item(200, SERIES, ItemKind::Show, None),
            item(SEASON, SERIES, ItemKind::Season, Some(200)),
            item(EPISODE, SERIES, ItemKind::Episode, Some(SEASON)),
        ])),
        playback: Arc::new(klapz_core::testing::InMemoryPlayback::default()),
        play_queues: Arc::new(klapz_core::testing::InMemoryPlayQueues::default()),
        playlists: Arc::new(klapz_core::testing::InMemoryPlaylists::new(Vec::new())),
        collections: Arc::new(klapz_core::testing::InMemoryCollections::default()),
        access: Arc::new(klapz_core::testing::InMemoryAccess::default()),
        directory: Arc::new(klapz_core::testing::StubDirectory::default()),
        watch: Arc::new(klapz_core::testing::InMemoryWatch::default()),
        streams: Arc::new(klapz_core::testing::StubStreams::default()),
        session_locks: Arc::default(),
        scans,
        settings: Arc::new(InMemorySettings::default()),
        settings_cipher: None,
        translator: None,
        matching: None,
    })
}

/// A user holding these roles on the two libraries.
fn user(roles: &[(i64, LibraryRole)]) -> Principal {
    Principal {
        name: "someone".to_owned(),
        role: klapz_core::ServerRole::User,
        libraries: LibraryAccess::Only(
            roles
                .iter()
                .map(|(section, role)| (SectionId::new(*section), *role))
                .collect::<HashMap<_, _>>(),
        ),
        user: UserId::new(5),
        server_identifier: None,
    }
}

fn admin() -> Principal {
    user(&[(FILMS, LibraryRole::Admin), (SERIES, LibraryRole::Admin)])
}

fn owner() -> Principal {
    Principal {
        role: klapz_core::ServerRole::Owner,
        libraries: LibraryAccess::All,
        ..user(&[])
    }
}

fn viewer() -> Principal {
    user(&[(FILMS, LibraryRole::Viewer), (SERIES, LibraryRole::Viewer)])
}

async fn run(schema: &ApiSchema, caller: Principal, query: &str, variables: Value) -> Value {
    let request = async_graphql::Request::new(query)
        .variables(async_graphql::Variables::from_json(variables))
        .data(caller);
    let response = schema.execute(request).await;
    assert!(response.errors.is_empty(), "{:?}", response.errors);
    response.data.into_json().unwrap()
}

fn library(id: i64) -> String {
    GlobalId::encode("Library", id)
}

fn node(id: i64) -> String {
    GlobalId::encode("Item", id)
}

const SETTINGS: &str = r#"
query Settings($id: ID!) {
  node(id: $id) {
    ... on Library { settings(namespace: "markers") { nodes { key value isInherited } } }
  }
}"#;

const UPDATE: &str = r"
mutation Update($input: UpdateLibrarySettingsInput!) {
  updateLibrarySettings(input: $input) {
    library { id }
    settings { key value isInherited }
    userErrors { field code }
  }
}";

const DETECT: &str = r"
mutation Detect($input: DetectMarkersInput!) {
  detectMarkers(input: $input) { queued userErrors { field code } }
}";

async fn update(schema: &ApiSchema, caller: Principal, key: &str, value: Value) -> Value {
    run(
        schema,
        caller,
        UPDATE,
        json!({ "input": {
            "libraryId": library(SERIES),
            "settings": [{ "key": key, "value": value }],
        }}),
    )
    .await["updateLibrarySettings"]
        .clone()
}

#[tokio::test]
async fn a_library_follows_the_servers_detection_settings_until_an_owner_gives_it_its_own() {
    let schema = schema(Arc::default());
    let listed = |data: Value| data["node"]["settings"]["nodes"].clone();
    let read = run(&schema, owner(), SETTINGS, json!({ "id": library(SERIES) })).await;
    assert_eq!(
        listed(read),
        json!([
            { "key": "markers.credits.enabled", "value": "true", "isInherited": true },
            { "key": "markers.intros.enabled", "value": "true", "isInherited": true },
        ])
    );
    for caller in [admin(), viewer()] {
        let read = run(&schema, caller, SETTINGS, json!({ "id": library(SERIES) })).await;
        assert_eq!(listed(read), json!([]));
    }

    let changed = update(&schema, owner(), "markers.intros.enabled", json!("false")).await;
    assert_eq!(changed["userErrors"], json!([]));
    assert_eq!(
        changed["settings"],
        json!([{ "key": "markers.intros.enabled", "value": "false", "isInherited": false }])
    );
    // The other library keeps following the server.
    let read = run(&schema, owner(), SETTINGS, json!({ "id": library(FILMS) })).await;
    assert_eq!(listed(read)[1]["value"], "true");

    let refused = update(
        &schema,
        owner(),
        "markers.detection.concurrency",
        json!("2"),
    )
    .await;
    assert_eq!(refused["userErrors"][0]["code"], "SERVER_ONLY");
    let refused = update(&schema, owner(), "markers.intros.enabled", json!("yes")).await;
    assert_eq!(refused["userErrors"][0]["code"], "INVALID_VALUE");
}

#[tokio::test]
async fn an_admin_asks_for_a_season_or_a_film_to_be_looked_at_again() {
    let scans = Arc::new(RecordedScans::default());
    let schema = schema(Arc::clone(&scans));
    let detect = |caller: Principal, id: i64, kinds: Value| {
        let schema = schema.clone();
        async move {
            run(
                &schema,
                caller,
                DETECT,
                json!({ "input": { "itemId": node(id), "kinds": kinds, "force": true } }),
            )
            .await["detectMarkers"]
                .clone()
        }
    };

    let asked = detect(admin(), SEASON, Value::Null).await;
    assert_eq!(asked, json!({ "queued": true, "userErrors": [] }));
    let asked = detect(admin(), FILM, json!(["CREDITS"])).await;
    assert_eq!(asked["queued"], true);
    assert_eq!(
        *scans.detections.lock().unwrap(),
        [
            (
                RatingKey::new(SEASON),
                vec![DetectionKind::Intros, DetectionKind::Credits],
                true
            ),
            (RatingKey::new(FILM), vec![DetectionKind::Credits], true),
        ]
    );

    for (id, kinds) in [(FILM, json!(["INTRO"])), (EPISODE, json!(["BOOKMARK"]))] {
        let refused = detect(admin(), id, kinds).await;
        assert_eq!(
            refused,
            json!({ "queued": false, "userErrors": [
                { "field": ["input", "kinds"], "code": "NOT_DETECTED" }
            ] })
        );
    }
    let refused = detect(viewer(), EPISODE, Value::Null).await;
    assert_eq!(refused["userErrors"][0]["code"], "ITEM_NOT_FOUND");

    update(&schema, owner(), "markers.intros.enabled", json!("false")).await;
    let refused = detect(admin(), EPISODE, json!(["INTRO"])).await;
    assert_eq!(refused["userErrors"][0]["code"], "DETECTION_DISABLED");
    let asked = detect(admin(), EPISODE, json!(["CREDITS"])).await;
    assert_eq!(asked["queued"], true);
    assert_eq!(scans.detections.lock().unwrap().len(), 3);

    // A library's own value replaces the server's, whichever way.
    update(&schema, owner(), "markers.intros.enabled", Value::Null).await;
    let off = run(
        &schema,
        owner(),
        r"mutation($input: UpdateServerSettingsInput!) {
            updateServerSettings(input: $input) { userErrors { code } }
        }",
        json!({ "input": { "settings": [{ "key": "markers.intros.enabled", "value": "false" }] } }),
    )
    .await;
    assert_eq!(off["updateServerSettings"]["userErrors"], json!([]));
    let refused = detect(admin(), SEASON, json!(["INTRO"])).await;
    assert_eq!(refused["userErrors"][0]["code"], "DETECTION_DISABLED");
    update(&schema, owner(), "markers.intros.enabled", json!("true")).await;
    let asked = detect(admin(), SEASON, json!(["INTRO"])).await;
    assert_eq!(asked["queued"], true);
}
