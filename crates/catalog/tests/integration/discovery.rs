//! Discovery resolution and per-source caching.
//!
//! Resolution hedges across the catalog layer and accepts only hits that name
//! the suggested song; similar-track answers are cached per source, artist and
//! stripped title.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;

use hearthsound_catalog::{DiscoveryService, EntityResolver, NoUserContexts};
use hearthsound_core::Layer;
use hearthsound_core::providers::{SuggestedTrack, TrackSeed};
use hearthsound_plugin_host::InstanceSpec;
use hearthsound_test_support::{ALBUM_CATALOG, HTTP_CATALOG, SCROBBLE_FIXTURE};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::{self, ALBUM_CATALOG_ID, Env, HTTP_CATALOG_ID, SCROBBLE_ID};

/// Builds the discovery service over a test environment.
fn discovery(env: &Env) -> DiscoveryService {
    DiscoveryService::new(
        Arc::clone(&env.registry),
        Arc::clone(&env.database),
        Arc::new(NoUserContexts),
        EntityResolver::new(env.artwork_dir()),
    )
}

/// Builds a suggested track.
fn suggestion(title: &str, artist: &str, duration_ms: Option<u32>) -> SuggestedTrack {
    SuggestedTrack {
        title: title.to_owned(),
        artists: vec![artist.to_owned()],
        album: None,
        duration_ms,
        ids: Vec::new(),
        score: None,
    }
}

/// Builds a discovery seed track.
fn seed(title: &str, artist: &str) -> TrackSeed {
    TrackSeed {
        title: title.to_owned(),
        artists: vec![artist.to_owned()],
        ids: Vec::new(),
    }
}

/// Builds the server configuration of the scrobble fixture with one similar
/// track list.
fn scrobble_config(similar_tracks: serde_json::Value, fail_discovery: bool) -> serde_json::Value {
    json!({
        "endpoint": "http://localhost:9",
        "similarTracks": similar_tracks,
        "failDiscovery": fail_discovery,
    })
}

/// Updates the scrobble fixture instance and rebuilds the provider registry.
async fn update_scrobble(env: &Env, config: serde_json::Value) {
    env.instances()
        .update(
            "scrobble",
            &InstanceSpec {
                slug: "scrobble".to_owned(),
                plugin_id: SCROBBLE_ID.to_owned(),
                display_name: "scrobble display".to_owned(),
                server_config: config,
                host_config: serde_json::Value::Null,
            },
        )
        .await
        .unwrap();
    env.registry.rebuild().await.unwrap();
}

/// A catalog instance answering 503 must not stop the next catalog instance
/// from resolving the suggestion.
#[tokio::test]
async fn a_busy_first_catalog_falls_through_to_the_next() {
    let env = Env::new().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    env.instance(
        "busy",
        HTTP_CATALOG,
        HTTP_CATALOG_ID,
        common::http_config(&server.uri()),
    )
    .await;
    env.instance(
        "album",
        ALBUM_CATALOG,
        ALBUM_CATALOG_ID,
        json!({ "searchResults": [{ "text": "Fixture Song 2", "track": 2 }] }),
    )
    .await;
    env.assign(Layer::Catalog, &["busy", "album"]).await;

    let service = discovery(&env);
    let resolved = service
        .resolve_track(&suggestion(
            "Fixture Song 2",
            "Fixture Artist",
            Some(180_000),
        ))
        .await
        .unwrap();

    let resolved = resolved.expect("the second catalog instance resolves the suggestion");
    let title: String = sqlx::query_scalar("SELECT title FROM tracks WHERE id = ?")
        .bind(resolved.uuid().as_bytes().as_slice())
        .fetch_one(env.database.writer())
        .await
        .unwrap();
    assert_eq!(title, "Fixture Song 2");
    assert!(
        !server.received_requests().await.unwrap().is_empty(),
        "the busy first instance was tried before the second one answered"
    );
}

/// A search hit naming another song is not accepted as the suggestion.
#[tokio::test]
async fn a_wrong_first_hit_is_not_accepted() {
    let env = Env::new().await;
    env.instance("album", ALBUM_CATALOG, ALBUM_CATALOG_ID, json!({}))
        .await;
    env.assign(Layer::Catalog, &["album"]).await;

    let service = discovery(&env);
    let resolved = service
        .resolve_track(&suggestion("Fixture Song 2", "Fixture Artist", None))
        .await
        .unwrap();

    assert!(
        resolved.is_none(),
        "the fixture answers Fixture Song 1 for every search"
    );
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
        .fetch_one(env.database.writer())
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

/// Every catalog instance failing is an error, not a suggestion with no match.
#[tokio::test]
async fn every_catalog_failing_is_an_error() {
    let env = Env::new().await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    env.instance(
        "busy",
        HTTP_CATALOG,
        HTTP_CATALOG_ID,
        common::http_config(&server.uri()),
    )
    .await;
    env.assign(Layer::Catalog, &["busy"]).await;

    let service = discovery(&env);
    let result = service
        .resolve_track(&suggestion("Fixture Song 2", "Fixture Artist", None))
        .await;

    assert!(
        result.is_err(),
        "a catalog failure must surface as an error"
    );
}

/// Two songs with the same title but different artists never share a cached
/// similar-tracks answer.
#[tokio::test]
async fn same_title_by_two_artists_is_cached_apart() {
    let env = Env::new().await;
    env.instance(
        "scrobble",
        SCROBBLE_FIXTURE,
        SCROBBLE_ID,
        scrobble_config(
            json!([{ "title": "List One", "artists": ["Artist A"] }]),
            false,
        ),
    )
    .await;
    env.assign(Layer::Discovery, &["scrobble"]).await;
    let service = discovery(&env);

    let first = service
        .similar_tracks("scrobble", &seed("Maps", "Yeah Yeah Yeahs"), 10)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].title, "List One");

    update_scrobble(
        &env,
        scrobble_config(
            json!([{ "title": "List Two", "artists": ["Artist B"] }]),
            false,
        ),
    )
    .await;
    let second = service
        .similar_tracks("scrobble", &seed("Maps", "Linkin Park"), 10)
        .await
        .unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].title, "List Two");

    let cached: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM answer_cache")
        .fetch_one(env.database.writer())
        .await
        .unwrap();
    assert_eq!(cached, 2, "each artist has its own cached answer");
}

/// A failing discovery source surfaces its error, while an unknown slug answers
/// an empty list, and the source list names every discovery instance.
#[tokio::test]
async fn a_failing_source_surfaces_an_error() {
    let env = Env::new().await;
    env.instance(
        "scrobble",
        SCROBBLE_FIXTURE,
        SCROBBLE_ID,
        scrobble_config(json!([]), true),
    )
    .await;
    env.assign(Layer::Discovery, &["scrobble"]).await;
    let service = discovery(&env);

    assert_eq!(service.similar_track_sources(), vec!["scrobble".to_owned()]);
    let failed = service
        .similar_tracks("scrobble", &seed("Maps", "Yeah Yeah Yeahs"), 10)
        .await;
    assert!(failed.is_err(), "a source failure is an error");
    let unknown = service
        .similar_tracks("missing", &seed("Maps", "Yeah Yeah Yeahs"), 10)
        .await
        .unwrap();
    assert!(unknown.is_empty());
}
