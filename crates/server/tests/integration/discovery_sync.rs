//! Full-stack tests of the generated-playlist sync.
//!
//! The server is built by the composition root, the discovery fixture is
//! installed and assigned to the discovery layer, and the catalog fixture
//! resolves the fixture's suggestions into catalog tracks. A listener links the
//! discovery instance through the native API, which enqueues the sync; the
//! running job runner claims it, so these tests assert the rows the whole
//! pipeline writes rather than calling the handler by hand for the first sync.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use hearthsound_core::Layer;
use hearthsound_library::{AlbumInput, ArtistCredit, LibraryRepository, TrackInput};
use hearthsound_plugin_host::{InstanceSpec, PluginRepository, PluginSource};
use hearthsound_test_support::{ALBUM_CATALOG, HTTP_CATALOG, SCROBBLE_FIXTURE, fixture_plugin};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};
use uuid::Uuid;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::common::Fixture;

/// How long a test waits for the running job to write its playlist.
const SYNC_TIMEOUT: Duration = Duration::from_secs(30);

/// Returns the instance id of the `discovery` fixture instance.
fn discovery_id(fixture: &Fixture) -> Uuid {
    fixture
        .services
        .registry()
        .instance("discovery")
        .unwrap()
        .id()
}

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

/// Installs the catalog and discovery fixtures and assigns both layers.
///
/// The catalog maps the two suggestions the discovery fixture makes onto the
/// two tracks of its album, so both resolve.
async fn install_layers(fixture: &Fixture) {
    install_layers_with_playlists(
        fixture,
        json!([{
            "reference": "weekly-jams",
            "name": "Weekly Jams",
            "description": "A week of listening",
            "tracks": [
                { "title": "Fixture Song 1", "artists": ["Fixture Artist"] },
                { "title": "Fixture Song 2", "artists": ["Fixture Artist"] }
            ]
        }]),
    )
    .await;
}

/// Installs both fixtures with the given discovery playlists.
///
/// # Parameters
///
/// - `fixture`: the running server.
/// - `playlists`: the `playlists` table the discovery fixture answers with.
async fn install_layers_with_playlists(fixture: &Fixture, playlists: Value) {
    let catalog_plugin = install_plugin(fixture, ALBUM_CATALOG).await;
    fixture
        .services
        .instances()
        .create(&InstanceSpec {
            slug: "album".to_owned(),
            plugin_id: catalog_plugin,
            display_name: "Album catalog".to_owned(),
            server_config: json!({
                "searchResults": [
                    { "text": "song 1", "track": 1 },
                    { "text": "song 2", "track": 2 }
                ]
            }),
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
            display_name: "Weekly Jams Service".to_owned(),
            server_config: json!({
                "endpoint": "http://127.0.0.1:9",
                "playlists": playlists
            }),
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

/// Sends one authenticated request.
async fn send(
    fixture: &Fixture,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> reqwest::Response {
    let mut request = fixture
        .client
        .request(method, format!("{}{path}", fixture.base_url()))
        .header(AUTHORIZATION, format!("Bearer {}", fixture.api_key));
    if let Some(body) = body {
        request = request
            .header(CONTENT_TYPE, "application/json")
            .body(body.to_string());
    }
    request.send().await.unwrap()
}

/// Links the fixture account to the discovery instance through the native API.
async fn link(fixture: &Fixture) {
    let response = send(
        fixture,
        reqwest::Method::PUT,
        "/api/v1/me/providers/discovery/config",
        Some(json!({ "config": { "token": "good" } })),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
}

/// One stored generated playlist.
struct GeneratedPlaylist {
    /// The playlist id bytes.
    id: Vec<u8>,
    /// The playlist name.
    name: String,
    /// Whether it is temporary.
    is_temporary: i64,
    /// The service reference.
    source_ref: Option<String>,
    /// The expiry, in unix milliseconds.
    expires_at: Option<i64>,
    /// How many entries it holds.
    tracks: i64,
}

/// Reads the generated playlist of one listener, when there is one.
async fn generated_playlist(fixture: &Fixture, user: Uuid) -> Option<GeneratedPlaylist> {
    let row = sqlx::query(
        "SELECT p.id, p.name, p.is_temporary, p.source_ref, p.expires_at, \
                (SELECT COUNT(*) FROM playlist_tracks pt WHERE pt.playlist_id = p.id) AS tracks \
         FROM playlists p WHERE p.owner_user_id = ? AND p.source_instance_id IS NOT NULL",
    )
    .bind(user.as_bytes().as_slice())
    .fetch_optional(fixture.services.database().readers())
    .await
    .unwrap()?;
    use sqlx::Row;
    Some(GeneratedPlaylist {
        id: row.get("id"),
        name: row.get("name"),
        is_temporary: row.get("is_temporary"),
        source_ref: row.get("source_ref"),
        expires_at: row.get("expires_at"),
        tracks: row.get("tracks"),
    })
}

/// Waits until one generated playlist exists for the listener.
async fn wait_for_playlist(fixture: &Fixture, user: Uuid) -> GeneratedPlaylist {
    let deadline = tokio::time::Instant::now() + SYNC_TIMEOUT;
    loop {
        if let Some(playlist) = generated_playlist(fixture, user).await {
            return playlist;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the discovery sync wrote no playlist in time"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Linking a discovery service stores its generated playlist, and a second
/// sync keeps the playlist and replaces its tracks.
#[tokio::test]
async fn linking_a_discovery_service_syncs_its_playlists() {
    let fixture = Fixture::new().await;
    install_layers(&fixture).await;
    link(&fixture).await;

    let written = wait_for_playlist(&fixture, fixture.user_id).await;
    assert_eq!(written.name, "Weekly Jams");
    assert_eq!(written.is_temporary, 1);
    assert_eq!(written.source_ref.as_deref(), Some("weekly-jams"));
    assert_eq!(written.tracks, 2);
    assert!(
        written.expires_at.is_some_and(|expires_at| expires_at > 0),
        "a generated playlist carries a default expiry"
    );

    let refreshed = fixture
        .services
        .discovery_sync()
        .sync_link(fixture.user_id, discovery_id(&fixture))
        .await
        .unwrap();
    assert_eq!(refreshed, 1);
    let after = generated_playlist(&fixture, fixture.user_id)
        .await
        .expect("the playlist is still stored");
    assert_eq!(after.id, written.id, "the refresh keeps the playlist id");
    assert_eq!(after.tracks, 2, "the refresh rewrote the entries");
}

/// A generated playlist the service already retired is skipped, and the copy an
/// earlier sync stored is left to the expiry job.
///
/// A service keeps listing a playlist it retired for a while. Writing it again
/// would store a playlist the expiry job deletes on its next pass, so every
/// sync would recreate and delete it.
#[tokio::test]
async fn an_expired_generated_playlist_is_not_stored() {
    let fixture = Fixture::new().await;
    install_layers_with_playlists(
        &fixture,
        json!([{
            "reference": "weekly-jams",
            "name": "Weekly Jams",
            "expiresAt": 1,
            "tracks": [
                { "title": "Fixture Song 1", "artists": ["Fixture Artist"] }
            ]
        }]),
    )
    .await;
    let instance = fixture.services.instances().get("discovery").await.unwrap();
    let earlier = fixture
        .services
        .activity()
        .playlists()
        .upsert_generated(
            &hearthsound_activity::SyncedPlaylist {
                owner_user_id: fixture.user_id,
                source_instance_id: instance.id,
                source_ref: "weekly-jams",
                name: "Earlier Sync",
                comment: None,
                expires_at: i64::MAX,
                tracks: &[],
            },
            i64::MAX / 2,
        )
        .await
        .unwrap()
        .expect("the slot is written");

    link(&fixture).await;
    let written = fixture
        .services
        .discovery_sync()
        .sync_link(fixture.user_id, discovery_id(&fixture))
        .await
        .unwrap();

    assert_eq!(written, 0, "an expired playlist is not written");
    let after = generated_playlist(&fixture, fixture.user_id)
        .await
        .expect("the copy an earlier sync stored is still there");
    assert_eq!(
        after.id,
        earlier.id.uuid().as_bytes().to_vec(),
        "the slot kept its id"
    );
    assert_eq!(
        after.name, "Earlier Sync",
        "the sync left the stored copy to the expiry job"
    );
    assert_eq!(after.tracks, 0, "the sync wrote no entries into the slot");
}

/// A due schedule syncs only its own link, and advances its fire time once.
#[tokio::test]
async fn a_due_schedule_syncs_only_its_link() {
    let fixture = Fixture::new().await;
    install_layers(&fixture).await;
    link(&fixture).await;
    wait_for_playlist(&fixture, fixture.user_id).await;
    let other = hearthsound_auth::Users::new(fixture.services.database())
        .create(
            &fixture.services.settings().current(),
            &hearthsound_auth::NewUser::new("other", "Other", "hunter22", false),
        )
        .await
        .unwrap();

    let now = hearthsound_activity::now_millis();
    let schedules = fixture.services.playlist_schedules();
    schedules.reconcile(now).await.unwrap();
    sqlx::query("DELETE FROM playlists WHERE owner_user_id = ?")
        .bind(fixture.user_id.as_bytes().as_slice())
        .execute(fixture.services.database().writer())
        .await
        .unwrap();
    sqlx::query("UPDATE playlist_schedules SET next_run_at = ? WHERE user_id = ?")
        .bind(now - 1000)
        .bind(fixture.user_id.as_bytes().as_slice())
        .execute(fixture.services.database().writer())
        .await
        .unwrap();

    schedules.fire_due(now).await.unwrap();
    wait_for_playlist(&fixture, fixture.user_id).await;
    assert_eq!(schedules.fire_due(now).await.unwrap(), 0);

    use sqlx::Row;
    let row =
        sqlx::query("SELECT next_run_at, last_run_at FROM playlist_schedules WHERE user_id = ?")
            .bind(fixture.user_id.as_bytes().as_slice())
            .fetch_one(fixture.services.database().readers())
            .await
            .unwrap();
    let next_run_at: i64 = row.get("next_run_at");
    let last_run_at: i64 = row.get("last_run_at");
    assert!(
        next_run_at > now,
        "the schedule advanced to a future fire time"
    );
    assert_eq!(last_run_at, now - 1000);
    let other_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playlist_schedules WHERE user_id = ?")
            .bind(other.id.as_bytes().as_slice())
            .fetch_one(fixture.services.database().readers())
            .await
            .unwrap();
    assert_eq!(other_rows, 0, "an unlinked account has no schedule row");
    assert!(
        generated_playlist(&fixture, other.id).await.is_none(),
        "an unlinked account gets no generated playlist"
    );
}

/// The minute tick job is registered and the old daily sync schedule is gone.
#[tokio::test]
async fn the_playlist_schedule_tick_is_registered() {
    let fixture = Fixture::new().await;

    let cron: String = sqlx::query_scalar(
        "SELECT cron FROM schedules WHERE kind = 'discovery.schedule' AND owner_user_id IS NULL",
    )
    .fetch_one(fixture.services.database().readers())
    .await
    .unwrap();
    assert_eq!(cron, "* * * * *");

    let old: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM schedules WHERE kind = 'discovery.sync' AND owner_user_id IS NULL",
    )
    .fetch_one(fixture.services.database().readers())
    .await
    .unwrap();
    assert_eq!(old, 0, "the old system discovery sync schedule is gone");
}

/// Inserts one stored track and returns its client id.
///
/// # Parameters
///
/// - `fixture`: the running server.
async fn seed_track(fixture: &Fixture) -> hearthsound_core::EntityId {
    let library = LibraryRepository::new(fixture.services.database());
    let album = library
        .upsert_album(
            &AlbumInput::new("Sync Album"),
            &[ArtistCredit::new("Sync Artist", "main")],
        )
        .await
        .unwrap();
    let mut input = TrackInput::new("Sync Song", hearthsound_core::Availability::Local);
    input.album_id = Some(album);
    input.display_artist = Some("Sync Artist".to_owned());
    input.duration_ms = Some(180_000);
    library
        .insert_track(&input, &[ArtistCredit::new("Sync Artist", "main")], &[])
        .await
        .unwrap()
}

/// A catalog that cannot answer leaves a generated playlist as it was.
///
/// The sync replaces every entry of the slot it writes, so a search that fails
/// must skip the write: writing the shorter list would delete the tracks the
/// failure merely hid until the next pass.
#[tokio::test]
async fn a_catalog_error_keeps_the_previous_entries() {
    let fixture = Fixture::new().await;
    // A catalog whose every search fails, the way a throttled or unreachable
    // provider answers.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let catalog_plugin = install_plugin(&fixture, HTTP_CATALOG).await;
    fixture
        .services
        .instances()
        .create(&InstanceSpec {
            slug: "broken".to_owned(),
            plugin_id: catalog_plugin,
            display_name: "Broken catalog".to_owned(),
            server_config: json!({ "url": format!("{}/search", server.uri()) }),
            host_config: Value::Null,
        })
        .await
        .unwrap();
    let discovery_plugin = install_plugin(&fixture, SCROBBLE_FIXTURE).await;
    fixture
        .services
        .instances()
        .create(&InstanceSpec {
            slug: "discovery".to_owned(),
            plugin_id: discovery_plugin,
            display_name: "Weekly Jams Service".to_owned(),
            server_config: json!({
                "endpoint": "http://127.0.0.1:9",
                "playlists": [{
                    "reference": "weekly-jams",
                    "name": "Weekly Jams",
                    "description": "A week of listening",
                    "tracks": [
                        { "title": "Missing Song", "artists": ["Sync Artist"] }
                    ]
                }]
            }),
            host_config: Value::Null,
        })
        .await
        .unwrap();
    fixture
        .services
        .instances()
        .set_layer(Layer::Catalog, &["broken".to_owned()])
        .await
        .unwrap();
    fixture
        .services
        .instances()
        .set_layer(Layer::Discovery, &["discovery".to_owned()])
        .await
        .unwrap();
    fixture.services.registry().rebuild().await.unwrap();

    // The playlist an earlier, successful sync stored.
    let instance = fixture.services.instances().get("discovery").await.unwrap();
    let track = seed_track(&fixture).await;
    let earlier = fixture
        .services
        .activity()
        .playlists()
        .upsert_generated(
            &hearthsound_activity::SyncedPlaylist {
                owner_user_id: fixture.user_id,
                source_instance_id: instance.id,
                source_ref: "weekly-jams",
                name: "Earlier Sync",
                comment: None,
                expires_at: i64::MAX,
                tracks: &[track],
            },
            i64::MAX / 2,
        )
        .await
        .unwrap()
        .expect("the slot is written");
    let events_before = fixture.services.events().latest_id();

    link(&fixture).await;
    let written = fixture
        .services
        .discovery_sync()
        .sync_link(fixture.user_id, discovery_id(&fixture))
        .await
        .unwrap();

    assert_eq!(
        written, 0,
        "a playlist that cannot be resolved is not written"
    );
    let after = generated_playlist(&fixture, fixture.user_id)
        .await
        .expect("the playlist an earlier sync stored is still there");
    assert_eq!(after.id, earlier.id.uuid().as_bytes().to_vec());
    assert_eq!(after.name, "Earlier Sync", "the name was left alone");
    assert_eq!(after.tracks, 1, "the entries the failure hid were kept");
    assert_eq!(
        fixture.services.events().latest_id(),
        events_before,
        "a skipped playlist publishes nothing"
    );
}

/// A playlist that cannot be written does not stop the rest of that link's
/// playlists.
#[tokio::test]
async fn a_failing_playlist_does_not_block_the_rest() {
    let fixture = Fixture::new().await;
    let working_plugin = install_plugin(&fixture, SCROBBLE_FIXTURE).await;
    fixture
        .services
        .instances()
        .create(&InstanceSpec {
            slug: "working".to_owned(),
            plugin_id: working_plugin,
            display_name: "Working Service".to_owned(),
            server_config: json!({
                "endpoint": "http://127.0.0.1:9",
                "playlists": [
                    {
                        "reference": "weekly-jams",
                        "name": "Weekly Jams",
                        "tracks": [{ "title": "Fixture Song 1", "artists": ["Fixture Artist"] }]
                    },
                    // A name the repository refuses, so writing this playlist fails.
                    {
                        "reference": "broken",
                        "name": "x".repeat(400),
                        "tracks": [{ "title": "Fixture Song 1", "artists": ["Fixture Artist"] }]
                    }
                ]
            }),
            host_config: Value::Null,
        })
        .await
        .unwrap();
    let catalog_plugin = install_plugin(&fixture, ALBUM_CATALOG).await;
    fixture
        .services
        .instances()
        .create(&InstanceSpec {
            slug: "album".to_owned(),
            plugin_id: catalog_plugin,
            display_name: "Album catalog".to_owned(),
            server_config: json!({
                "searchResults": [
                    { "text": "song 1", "track": 1 },
                    { "text": "song 2", "track": 2 }
                ]
            }),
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
        .set_layer(Layer::Discovery, &["working".to_owned()])
        .await
        .unwrap();
    fixture.services.registry().rebuild().await.unwrap();

    // Both listeners link the instance; each listener's link holds the good
    // playlist and the refused one.
    let (blocked_id, key) = create_listener(&fixture, "blocked").await;
    let (healthy_id, other_key) = create_listener(&fixture, "healthy").await;
    for account in [&key, &other_key] {
        link_with(&fixture, account, "working").await;
    }

    let working_id = fixture
        .services
        .registry()
        .instance("working")
        .unwrap()
        .id();
    for account_id in [blocked_id, healthy_id] {
        let written = fixture
            .services
            .discovery_sync()
            .sync_link(account_id, working_id)
            .await
            .unwrap();
        assert_eq!(written, 1, "the writable playlist was written");
    }

    let rows: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM playlists WHERE name = 'Weekly Jams' AND source_ref = 'weekly-jams'",
    )
    .fetch_one(fixture.services.database().readers())
    .await
    .unwrap();
    assert_eq!(rows, 2, "both listeners hold the working playlist");
    let refused: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playlists WHERE source_ref = 'broken'")
            .fetch_one(fixture.services.database().readers())
            .await
            .unwrap();
    assert_eq!(refused, 0, "the refused playlist was not stored");
}

/// Reads one entry out of an archive.
fn read_entry(archive: &Path, name: &str) -> Vec<u8> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(archive).unwrap()).unwrap();
    let mut buffer = Vec::new();
    zip.by_name(name).unwrap().read_to_end(&mut buffer).unwrap();
    buffer
}

/// Repacks the scrobble fixture after editing its manifest.
///
/// The component is copied unchanged, so only the manifest differs.
fn repack_scrobble(dir: &Path, edit: impl FnOnce(&mut Value)) -> PathBuf {
    let source = fixture_plugin(SCROBBLE_FIXTURE);
    let mut manifest: Value =
        serde_json::from_slice(&read_entry(&source, "manifest.json")).unwrap();
    edit(&mut manifest);
    let wasm = read_entry(&source, "plugin.wasm");
    let label = manifest["version"]
        .as_str()
        .unwrap_or("repacked")
        .to_owned();
    let target = dir.join(format!("scrobble-{label}.hsplugin"));
    let file = std::fs::File::create(&target).unwrap();
    let mut writer = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer.start_file("manifest.json", options).unwrap();
    writer
        .write_all(&serde_json::to_vec(&manifest).unwrap())
        .unwrap();
    writer.start_file("plugin.wasm", options).unwrap();
    writer.write_all(&wasm).unwrap();
    writer.finish().unwrap();
    target
}

/// Installs a repacked scrobble fixture as the `discovery` instance.
///
/// # Parameters
///
/// - `fixture`: the running server.
/// - `archive`: the repacked archive.
async fn install_discovery_archive(fixture: &Fixture, archive: &Path) {
    let registration = fixture
        .services
        .admin()
        .install_archive(archive, None, PluginSource::Sideload, None)
        .await
        .unwrap();
    fixture
        .services
        .instances()
        .create(&InstanceSpec {
            slug: "discovery".to_owned(),
            plugin_id: registration.id,
            display_name: "Weekly Jams Service".to_owned(),
            server_config: json!({
                "endpoint": "http://127.0.0.1:9",
                "playlists": [{
                    "reference": "weekly-jams",
                    "name": "Weekly Jams",
                    "tracks": [{ "title": "Fixture Song 1", "artists": ["Fixture Artist"] }]
                }]
            }),
            host_config: Value::Null,
        })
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

/// A discovery plugin without the generatedPlaylists section is never asked for
/// playlists, gets no schedule, and reconcile creates no row.
#[tokio::test]
async fn a_discovery_plugin_without_the_section_is_never_asked() {
    let fixture = Fixture::new().await;
    let scratch = tempfile::tempdir().unwrap();
    let archive = repack_scrobble(scratch.path(), |manifest| {
        manifest
            .as_object_mut()
            .unwrap()
            .remove("generatedPlaylists");
    });
    install_discovery_archive(&fixture, &archive).await;
    link(&fixture).await;

    let written = fixture
        .services
        .discovery_sync()
        .sync_link(fixture.user_id, discovery_id(&fixture))
        .await
        .unwrap();
    assert_eq!(written, 0, "a plugin without the section is never asked");
    assert!(
        generated_playlist(&fixture, fixture.user_id)
            .await
            .is_none()
    );

    let response = send(&fixture, reqwest::Method::GET, "/api/v1/me/providers", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    let service = body["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["slug"] == "discovery")
        .expect("the discovery service is listed");
    assert!(
        service.get("playlistSchedule").is_none(),
        "a service without the section has no playlistSchedule"
    );

    fixture
        .services
        .playlist_schedules()
        .reconcile(hearthsound_activity::now_millis())
        .await
        .unwrap();
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playlist_schedules")
        .fetch_one(fixture.services.database().readers())
        .await
        .unwrap();
    assert_eq!(
        rows, 0,
        "reconcile creates no row for a plugin without the section"
    );
}

/// A plugin upgrade that drops the chosen frequency moves the schedule to the
/// plugin's default, keeping its hour.
#[tokio::test]
async fn an_upgrade_that_drops_a_frequency_moves_to_the_default() {
    let fixture = Fixture::new().await;
    install_layers(&fixture).await;
    link(&fixture).await;
    wait_for_playlist(&fixture, fixture.user_id).await;

    let response = send(
        &fixture,
        reqwest::Method::PUT,
        "/api/v1/me/providers/discovery/playlist-schedule",
        Some(json!({ "frequency": "hourly" })),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);

    let scratch = tempfile::tempdir().unwrap();
    let archive = repack_scrobble(scratch.path(), |manifest| {
        manifest["version"] = json!("0.2.0");
        manifest["generatedPlaylists"] = json!({
            "frequencies": ["daily", "weekly"],
            "default": "daily",
            "timePrecision": "hour"
        });
    });
    fixture
        .services
        .admin()
        .install_archive(&archive, None, PluginSource::Sideload, None)
        .await
        .unwrap();
    fixture.services.registry().rebuild().await.unwrap();
    fixture
        .services
        .playlist_schedules()
        .reconcile(hearthsound_activity::now_millis())
        .await
        .unwrap();

    let response = send(&fixture, reqwest::Method::GET, "/api/v1/me/providers", None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    let service = body["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["slug"] == "discovery")
        .expect("the discovery service is listed");
    assert_eq!(service["playlistSchedule"]["frequency"], "daily");
    assert_eq!(service["playlistSchedule"]["time"], "04:00");
}

/// Creates a listener that may not acquire and returns its id and API key.
///
/// # Parameters
///
/// - `fixture`: the running server.
/// - `username`: the login name.
async fn create_listener(fixture: &Fixture, username: &str) -> (Uuid, String) {
    crate::multi_user::create_user(fixture, username, false).await
}

/// Links one account to one discovery instance.
///
/// # Parameters
///
/// - `fixture`: the running server.
/// - `key`: the account's API key.
/// - `slug`: the instance slug.
async fn link_with(fixture: &Fixture, key: &str, slug: &str) {
    let response = fixture
        .client
        .put(format!(
            "{}/api/v1/me/providers/{slug}/config",
            fixture.base_url()
        ))
        .header(AUTHORIZATION, format!("Bearer {key}"))
        .header(CONTENT_TYPE, "application/json")
        .body(json!({ "config": { "token": "good" } }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
