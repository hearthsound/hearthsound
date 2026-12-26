//! Full-stack tests of the Recently Played endpoints: recording each kind,
//! reading the cards back oldest last, a private playlist, and a deleted
//! playlist.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hearthsound_core::{Availability, EntityId, IdPrefix};
use hearthsound_library::{AlbumInput, ArtistCredit, ArtistInput, LibraryRepository, TrackInput};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::common::Fixture;
use crate::native::assert_problem;

/// The catalog rows a recent test names: one artist, one album and one track.
struct Library {
    artist: EntityId,
    album: EntityId,
    track: EntityId,
}

/// Inserts one artist, album and track through the library repository.
///
/// # Parameters
///
/// - `fixture`: the running server.
///
/// # Returns
///
/// The client ids of the inserted rows.
async fn insert_library(fixture: &Fixture) -> Library {
    let library = LibraryRepository::new(fixture.services.database());
    let artist = library
        .upsert_artist(&ArtistInput::new("Fixture Artist"))
        .await
        .unwrap();
    let album = library
        .upsert_album(
            &AlbumInput::new("Fixture Album"),
            &[ArtistCredit::new("Fixture Artist", "main")],
        )
        .await
        .unwrap();
    let mut input = TrackInput::new("Fixture Song", Availability::Remote);
    input.album_id = Some(EntityId::from_uuid(IdPrefix::Album, album.uuid()));
    input.track_number = Some(1);
    let track = library
        .insert_track(&input, &[ArtistCredit::new("Fixture Artist", "main")], &[])
        .await
        .unwrap();
    Library {
        artist,
        album,
        track,
    }
}

/// Sends one recently-played request with a bearer key.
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

#[tokio::test]
async fn each_recent_kind_round_trips_through_post_and_get() {
    let fixture = Fixture::new().await;
    let library = insert_library(&fixture).await;
    let playlist = fixture
        .services
        .activity()
        .playlists()
        .create(fixture.user_id, "Road Trip", None, false, &[library.track])
        .await
        .unwrap()
        .id;

    let record = |body: Value| {
        request(
            &fixture,
            &fixture.api_key,
            Method::POST,
            "/api/v1/me/recently-played",
            Some(body),
        )
    };
    let album = library.album.to_string();
    let artist = library.artist.to_string();
    let track = library.track.to_string();
    let playlist_id = playlist.to_string();

    assert_eq!(
        record(json!({ "kind": "album", "id": album }))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        record(json!({ "kind": "artist", "id": artist }))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        record(json!({ "kind": "playlist", "id": playlist_id }))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        record(json!({ "kind": "track", "id": track }))
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        record(json!({
            "kind": "station",
            "seed": { "kind": "track", "id": track }
        }))
        .await
        .status(),
        StatusCode::NO_CONTENT
    );

    let response = request(
        &fixture,
        &fixture.api_key,
        Method::GET,
        "/api/v1/me/recently-played",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 4, "the album is one row: {body}");

    let station = &items[0];
    assert_eq!(station["kind"], "station", "{body}");
    assert_eq!(station["station"]["kind"], "track");
    assert_eq!(station["station"]["id"], track);
    assert_eq!(station["station"]["title"], "Fixture Song Radio");
    assert_eq!(
        station["station"]["covers"],
        json!([library.album.to_string()])
    );

    let album_item = &items[1];
    assert_eq!(album_item["kind"], "album", "{body}");
    assert_eq!(album_item["album"]["id"], library.album.to_string());
    assert_eq!(album_item["album"]["title"], "Fixture Album");
    assert_eq!(album_item["album"]["displayArtist"], "Fixture Artist");
    assert_eq!(album_item["album"]["artistId"], library.artist.to_string());
    assert_eq!(album_item["album"]["score"], 1.0);

    let playlist_item = &items[2];
    assert_eq!(playlist_item["kind"], "playlist", "{body}");
    assert_eq!(playlist_item["playlist"]["id"], playlist.to_string());
    assert_eq!(playlist_item["playlist"]["name"], "Road Trip");
    assert_eq!(playlist_item["playlist"]["songCount"], 1);
    assert_eq!(
        playlist_item["playlist"]["covers"],
        json!([library.album.to_string()])
    );

    let artist_item = &items[3];
    assert_eq!(artist_item["kind"], "artist", "{body}");
    assert_eq!(artist_item["artist"]["id"], library.artist.to_string());
    assert_eq!(artist_item["artist"]["name"], "Fixture Artist");
    assert_eq!(artist_item["artist"]["score"], 1.0);

    // A queue seed has no station card.
    let refused = record(json!({
        "kind": "station",
        "seed": { "kind": "queue", "tracks": [track] }
    }))
    .await;
    assert_problem(refused, StatusCode::BAD_REQUEST, "invalid-request").await;
}

#[tokio::test]
async fn another_users_private_playlist_is_refused_and_hidden() {
    let fixture = Fixture::new().await;
    let library = insert_library(&fixture).await;
    let playlist = fixture
        .services
        .activity()
        .playlists()
        .create(
            fixture.user_id,
            "Private Mix",
            None,
            false,
            &[library.track],
        )
        .await
        .unwrap();
    let (_, outsider) = crate::multi_user::create_user(&fixture, "outsider", false).await;

    let refused = request(
        &fixture,
        &outsider,
        Method::POST,
        "/api/v1/me/recently-played",
        Some(json!({ "kind": "playlist", "id": playlist.id.to_string() })),
    )
    .await;
    assert_problem(refused, StatusCode::NOT_FOUND, "not-found").await;

    let refused_station = request(
        &fixture,
        &outsider,
        Method::POST,
        "/api/v1/me/recently-played",
        Some(json!({
            "kind": "station",
            "seed": { "kind": "playlist", "id": playlist.id.to_string() }
        })),
    )
    .await;
    assert_problem(refused_station, StatusCode::NOT_FOUND, "not-found").await;

    let response = request(
        &fixture,
        &fixture.api_key,
        Method::POST,
        "/api/v1/me/recently-played",
        Some(json!({ "kind": "playlist", "id": playlist.id.to_string() })),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let visible = request(
        &fixture,
        &fixture.api_key,
        Method::GET,
        "/api/v1/me/recently-played",
        None,
    )
    .await;
    let visible = read_json(visible).await;
    assert!(
        visible["items"][0]["playlist"]["id"] == playlist.id.to_string(),
        "{visible}"
    );

    let outsider_list = request(
        &fixture,
        &outsider,
        Method::GET,
        "/api/v1/me/recently-played",
        None,
    )
    .await;
    let outsider_list = read_json(outsider_list).await;
    assert!(
        outsider_list["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["kind"] != "playlist"),
        "a private playlist must not appear to another user: {outsider_list}"
    );

    fixture
        .services
        .activity()
        .playlists()
        .delete(playlist.id, fixture.user_id)
        .await
        .unwrap();
    let after_delete = request(
        &fixture,
        &fixture.api_key,
        Method::GET,
        "/api/v1/me/recently-played",
        None,
    )
    .await;
    let after_delete = read_json(after_delete).await;
    assert!(
        after_delete["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["kind"] != "playlist"),
        "a deleted playlist must disappear: {after_delete}"
    );
}
