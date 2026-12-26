//! Full-stack tests of the radio endpoints: starting a genre station through
//! the discovery fixture, refusing an invalid or empty seed, keeping a
//! session private to its owner, and Recommended Stations built from plays.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hearthsound_activity::now_millis;
use hearthsound_core::Layer;
use hearthsound_library::{AlbumInput, ArtistCredit, LibraryRepository, TrackInput};
use hearthsound_plugin_host::{InstanceSpec, PluginRepository, PluginSource};
use hearthsound_test_support::{ALBUM_CATALOG, SCROBBLE_FIXTURE, fixture_plugin};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::common::Fixture;
use crate::native::assert_problem;

/// Installs a fixture plugin, returning its plugin id.
async fn install_plugin(fixture: &Fixture, archive: &str) -> String {
    let installed = fixture
        .services
        .plugins()
        .install(&fixture_plugin(archive))
        .await
        .unwrap();
    PluginRepository::new(fixture.services.database())
        .register(&installed, PluginSource::Sideload)
        .await
        .unwrap()
        .id
}

/// Installs the album catalog and scrobble fixture as the catalog and
/// discovery layers, with the given scrobble fixture server configuration.
async fn install_layers(fixture: &Fixture, discovery_config: Value) {
    let catalog_plugin = install_plugin(fixture, ALBUM_CATALOG).await;
    fixture
        .services
        .instances()
        .create(&InstanceSpec {
            slug: "album".to_owned(),
            plugin_id: catalog_plugin,
            display_name: "Album catalog".to_owned(),
            server_config: json!({}),
            host_config: Value::Null,
        })
        .await
        .unwrap();
    let discovery_plugin = install_plugin(fixture, SCROBBLE_FIXTURE).await;
    fixture
        .services
        .instances()
        .create(&InstanceSpec {
            slug: "discovery".to_owned(),
            plugin_id: discovery_plugin,
            display_name: "Discovery fixture".to_owned(),
            server_config: discovery_config,
            host_config: Value::Null,
        })
        .await
        .unwrap();
    fixture
        .services
        .instances()
        .set_layer(Layer::Catalog, &["album".to_owned()])
        .await
        .unwrap();
    fixture
        .services
        .instances()
        .set_layer(Layer::Discovery, &["discovery".to_owned()])
        .await
        .unwrap();
    fixture.services.registry().rebuild().await.unwrap();
}

/// Sends one request with a bearer key.
async fn request(
    fixture: &Fixture,
    key: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> reqwest::Response {
    let mut call = fixture
        .client
        .request(method, format!("{}{path}", fixture.base_url()))
        .header(AUTHORIZATION, format!("Bearer {key}"));
    if let Some(body) = body {
        call = call
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    call.send().await.unwrap()
}

/// Reads one response body as JSON.
async fn read_json(response: reqwest::Response) -> Value {
    serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

/// A discovery configuration whose genre tables suggest one catalog track.
fn genre_config() -> Value {
    json!({
        "endpoint": "http://127.0.0.1:9",
        "genreTracks": [{ "title": "Fixture Song 1", "artists": ["Fixture Artist"] }],
        "genreArtists": [{ "name": "Fixture Artist" }]
    })
}

#[tokio::test]
async fn genre_radio_starts_with_the_genre_title_and_tracks() {
    let fixture = Fixture::new().await;
    install_layers(&fixture, genre_config()).await;

    let response = request(
        &fixture,
        &fixture.api_key,
        Method::POST,
        "/api/v1/radio",
        Some(json!({ "seed": { "kind": "genre", "genre": "Rock" } })),
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["title"], "Rock Radio");
    assert_eq!(body["kind"], "genre");
    assert_eq!(body["genre"], "rock");
    assert!(!body["items"].as_array().unwrap().is_empty(), "{body}");
}

#[tokio::test]
async fn an_unknown_seed_kind_is_an_invalid_request() {
    let fixture = Fixture::new().await;

    let response = request(
        &fixture,
        &fixture.api_key,
        Method::POST,
        "/api/v1/radio",
        Some(json!({ "seed": { "kind": "bogus" } })),
    )
    .await;

    assert_problem(response, StatusCode::BAD_REQUEST, "invalid-request").await;
}

#[tokio::test]
async fn empty_discovery_tables_answer_radio_empty() {
    let fixture = Fixture::new().await;
    install_layers(&fixture, json!({ "endpoint": "http://127.0.0.1:9" })).await;

    let response = request(
        &fixture,
        &fixture.api_key,
        Method::POST,
        "/api/v1/radio",
        Some(json!({ "seed": { "kind": "genre", "genre": "Rock" } })),
    )
    .await;

    let body = assert_problem(response, StatusCode::UNPROCESSABLE_ENTITY, "radio-empty").await;
    assert_eq!(body["detail"], "No similar music was found for this radio.");
}

#[tokio::test]
async fn another_users_session_is_not_found() {
    let fixture = Fixture::new().await;
    install_layers(&fixture, genre_config()).await;
    let started = request(
        &fixture,
        &fixture.api_key,
        Method::POST,
        "/api/v1/radio",
        Some(json!({ "seed": { "kind": "genre", "genre": "Rock" } })),
    )
    .await;
    assert_eq!(started.status(), StatusCode::OK);
    let session = read_json(started).await["id"].as_str().unwrap().to_owned();
    let (_, outsider) = crate::multi_user::create_user(&fixture, "outsider", false).await;

    let response = request(
        &fixture,
        &outsider,
        Method::POST,
        &format!("/api/v1/radio/{session}/tracks"),
        Some(json!({ "count": 1, "exclude": [] })),
    )
    .await;

    assert_problem(response, StatusCode::NOT_FOUND, "not-found").await;
}

#[tokio::test]
async fn recommended_stations_list_an_artist_after_three_plays() {
    let fixture = Fixture::new().await;
    let database = fixture.services.database();
    let library = LibraryRepository::new(database);
    let mut album = AlbumInput::new("Fixture Album");
    album.display_artist = Some("Fixture Artist".to_owned());
    let album_id = library
        .upsert_album(&album, &[ArtistCredit::new("Fixture Artist", "main")])
        .await
        .unwrap();
    let mut input = TrackInput::new("Fixture Song", hearthsound_core::Availability::Remote);
    input.album_id = Some(hearthsound_core::EntityId::from_uuid(
        hearthsound_core::IdPrefix::Album,
        album_id.uuid(),
    ));
    input.track_number = Some(1);
    let track = library
        .insert_track(&input, &[ArtistCredit::new("Fixture Artist", "main")], &[])
        .await
        .unwrap();
    let now = now_millis();
    for offset in 0..3 {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO plays (id, user_id, track_id, client, started_at, listened_ms, \
                                audio_delivered, scrobbled) \
             VALUES (?, ?, ?, 'web', ?, 180000, 1, 1)",
        )
        .bind(id.as_bytes().as_slice())
        .bind(fixture.user_id.as_bytes().as_slice())
        .bind(track.uuid().as_bytes().as_slice())
        .bind(now + offset * 1000)
        .execute(database.writer())
        .await
        .unwrap();
    }

    let response = request(
        &fixture,
        &fixture.api_key,
        Method::GET,
        "/api/v1/radio/stations",
        None,
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    let stations = body["stations"].as_array().unwrap();
    let artist = stations
        .iter()
        .find(|station| station["title"] == "Fixture Artist Radio")
        .unwrap_or_else(|| panic!("no artist station in {body}"));
    assert_eq!(artist["kind"], "artist");
    assert!(artist["id"].as_str().unwrap().starts_with("ar_"));
}

#[tokio::test]
async fn failing_music_sources_answer_radio_unavailable() {
    let fixture = Fixture::new().await;
    install_layers(
        &fixture,
        json!({ "endpoint": "http://127.0.0.1:9", "failDiscovery": true }),
    )
    .await;
    let library = LibraryRepository::new(fixture.services.database());
    let track = library
        .insert_track(
            &TrackInput::new("Seed Song", hearthsound_core::Availability::Remote),
            &[ArtistCredit::new("Seed Artist", "main")],
            &[],
        )
        .await
        .unwrap();
    let track_id =
        hearthsound_core::EntityId::from_uuid(hearthsound_core::IdPrefix::Track, track.uuid())
            .to_string();
    let response = request(
        &fixture,
        &fixture.api_key,
        Method::POST,
        "/api/v1/radio",
        Some(json!({
            "seed": { "kind": "queue", "tracks": [track_id] }
        })),
    )
    .await;
    let body = assert_problem(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "radio-unavailable",
    )
    .await;
    assert_eq!(
        body["detail"],
        "The music sources did not answer. Try again in a moment."
    );
}
