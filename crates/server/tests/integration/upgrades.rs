//! Full-stack tests of automatic quality upgrades.
//!
//! A run is started through the real job queue, and the acquisition fixture
//! serves a lossless copy of the fixture's first track, so the verified
//! download, the replacement import, the events and the database state are the
//! ones a nightly pass produces.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hearthsound_config::{SettingValue, keys};
use hearthsound_core::events::{EventEnvelope, ServerEvent};
use hearthsound_core::{
    AcquisitionState, Availability, EntityId, IdPrefix, PinReason, QualityTier, StorageClass,
};
use hearthsound_jobs::NewJob;
use hearthsound_library::{LibraryRepository, ManagedMediaFile, media_files, retention, tracks};
use hearthsound_server::upgrades::UPGRADE_JOB_KIND;
use hearthsound_test_support::audio::{AudioFixture, AudioFormat, TrackTags};
use reqwest::Method;
use reqwest::StatusCode;
use serde_json::json;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::common::Fixture;
use crate::native::{assert_problem, bearer};
use crate::on_demand::{
    AUDIO_SECONDS, TRACK_MS, downloads_dir, install_acquisition, install_catalog, place_audio,
    resolve_track,
};

/// Waits for an event that matches the predicate, up to thirty seconds.
async fn wait_for_event<F>(
    events: &mut broadcast::Receiver<EventEnvelope>,
    mut matches: F,
) -> EventEnvelope
where
    F: FnMut(&ServerEvent) -> bool,
{
    let wait = async {
        loop {
            match events.recv().await {
                Ok(envelope) => {
                    if matches(&envelope.event) {
                        return envelope;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("the event stream closed"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait)
        .await
        .expect("the expected event arrived in time")
}

/// Writes a 192 kbps MP3 of the fixture's first track into the managed library
/// and records it as the track's pinned preferred file.
///
/// # Parameters
///
/// - `fixture`: the running server.
/// - `track`: the track to give the stored file.
/// - `rel_path`: the file's path relative to the managed library root.
///
/// # Returns
///
/// The absolute path of the written MP3.
async fn seed_stored_mp3(fixture: &Fixture, track: EntityId, rel_path: &str) -> PathBuf {
    let services = &fixture.services;
    let root = services.config().paths.library.clone();
    let path = root.join(rel_path);
    let parent = path.parent().unwrap();
    std::fs::create_dir_all(parent).unwrap();
    let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
    AudioFixture::new(AudioFormat::Mp3Cbr)
        .bitrate_kbps(Some(192))
        .seconds(AUDIO_SECONDS)
        .file_name(file_name)
        .tags(TrackTags::new("Fixture Song 1", "Fixture Artist").album("Fixture Album"))
        .write_into(parent)
        .await
        .unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let mtime_ms = metadata
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut tx = services.database().writer().begin().await.unwrap();
    media_files::insert_managed_media_file(
        &mut tx,
        &ManagedMediaFile {
            track_id: track,
            storage: StorageClass::Library,
            rel_path: rel_path.to_owned(),
            size: metadata.len() as i64,
            mtime_ms,
            format: Some("mp3".to_owned()),
            codec: Some("mp3".to_owned()),
            bitrate_kbps: Some(192),
            sample_rate: Some(44_100),
            bit_depth: None,
            channels: Some(2),
            duration_ms: Some(TRACK_MS as i64),
            lossless: Some(false),
            quality_tier: None,
            replaygain: None,
            has_embedded_art: None,
            uploaded_by: None,
            acquisition_id: None,
        },
    )
    .await
    .unwrap();
    retention::add_pin_reason(&mut tx, track, PinReason::UserLibrary)
        .await
        .unwrap();
    tracks::set_track_availability(&mut tx, track, Availability::Local, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    path
}

/// Writes a 16-bit FLAC of the fixture's first track into the managed library
/// and records it as the track's pinned preferred file.
///
/// # Parameters
///
/// - `fixture`: the running server.
/// - `track`: the track to give the stored file.
/// - `rel_path`: the file's path relative to the managed library root.
async fn seed_stored_flac(fixture: &Fixture, track: EntityId, rel_path: &str) {
    let services = &fixture.services;
    let root = services.config().paths.library.clone();
    let path = root.join(rel_path);
    let parent = path.parent().unwrap();
    std::fs::create_dir_all(parent).unwrap();
    let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
    AudioFixture::new(AudioFormat::Flac)
        .seconds(AUDIO_SECONDS)
        .file_name(file_name)
        .tags(TrackTags::new("Fixture Song", "Fixture Artist").album("Fixture Album"))
        .write_into(parent)
        .await
        .unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let mut tx = services.database().writer().begin().await.unwrap();
    media_files::insert_managed_media_file(
        &mut tx,
        &ManagedMediaFile {
            track_id: track,
            storage: StorageClass::Library,
            rel_path: rel_path.to_owned(),
            size: metadata.len() as i64,
            mtime_ms: 0,
            format: Some("flac".to_owned()),
            codec: Some("flac".to_owned()),
            bitrate_kbps: None,
            sample_rate: Some(44_100),
            bit_depth: Some(16),
            channels: Some(2),
            duration_ms: Some(TRACK_MS as i64),
            lossless: Some(true),
            quality_tier: None,
            replaygain: None,
            has_embedded_art: None,
            uploaded_by: None,
            acquisition_id: None,
        },
    )
    .await
    .unwrap();
    retention::add_pin_reason(&mut tx, track, PinReason::UserLibrary)
        .await
        .unwrap();
    tracks::set_track_availability(&mut tx, track, Availability::Local, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Writes a 192 kbps MP3 as an unpinned cached file of the track.
async fn seed_cached_mp3(fixture: &Fixture, track: EntityId, rel_path: &str) {
    let services = &fixture.services;
    let root = services.config().paths.cache.clone();
    let path = root.join(rel_path);
    let parent = path.parent().unwrap();
    std::fs::create_dir_all(parent).unwrap();
    let file_name = path.file_name().unwrap().to_string_lossy().into_owned();
    AudioFixture::new(AudioFormat::Mp3Cbr)
        .bitrate_kbps(Some(192))
        .seconds(AUDIO_SECONDS)
        .file_name(file_name)
        .tags(TrackTags::new("Fixture Song", "Fixture Artist").album("Fixture Album"))
        .write_into(parent)
        .await
        .unwrap();
    let mut tx = services.database().writer().begin().await.unwrap();
    media_files::insert_managed_media_file(
        &mut tx,
        &ManagedMediaFile {
            track_id: track,
            storage: StorageClass::Cache,
            rel_path: rel_path.to_owned(),
            size: 4_000,
            mtime_ms: 0,
            format: Some("mp3".to_owned()),
            codec: Some("mp3".to_owned()),
            bitrate_kbps: Some(192),
            sample_rate: Some(44_100),
            bit_depth: None,
            channels: Some(2),
            duration_ms: Some(TRACK_MS as i64),
            lossless: Some(false),
            quality_tier: None,
            replaygain: None,
            has_embedded_art: None,
            uploaded_by: None,
            acquisition_id: None,
        },
    )
    .await
    .unwrap();
    tracks::set_track_availability(&mut tx, track, Availability::Cached, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
}

/// Reads the number of plays, playlist entries and media files of a track.
async fn stored_counts(fixture: &Fixture, track: EntityId) -> (i64, i64, i64) {
    let pool = fixture.services.database().readers();
    let plays: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM plays WHERE track_id = ?")
        .bind(track.uuid().as_bytes().as_slice())
        .fetch_one(pool)
        .await
        .unwrap();
    let playlist_entries: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM playlist_tracks WHERE track_id = ?")
            .bind(track.uuid().as_bytes().as_slice())
            .fetch_one(pool)
            .await
            .unwrap();
    let files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_files WHERE track_id = ?")
        .bind(track.uuid().as_bytes().as_slice())
        .fetch_one(pool)
        .await
        .unwrap();
    (plays, playlist_entries, files)
}

/// Reads a track's availability and cooldown.
async fn availability_of(fixture: &Fixture, track: EntityId) -> (String, Option<i64>) {
    let row: (String, Option<i64>) =
        sqlx::query_as("SELECT availability, unavailable_until FROM tracks WHERE id = ?")
            .bind(track.uuid().as_bytes().as_slice())
            .fetch_one(fixture.services.database().readers())
            .await
            .unwrap();
    row
}

/// Reads the newest acquisition row of a track as `(priority, reason, state)`.
async fn latest_acquisition(fixture: &Fixture, track: EntityId) -> (String, String, String) {
    sqlx::query_as(
        "SELECT priority, reason, state FROM acquisitions WHERE track_id = ? \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(track.uuid().as_bytes().as_slice())
    .fetch_one(fixture.services.database().readers())
    .await
    .unwrap()
}

/// Reads the preferred file's `(storage, rel_path)` of a track.
async fn preferred_file(fixture: &Fixture, track: EntityId) -> (String, String) {
    sqlx::query_as(
        "SELECT storage, rel_path FROM media_files WHERE track_id = ? AND is_preferred = 1",
    )
    .bind(track.uuid().as_bytes().as_slice())
    .fetch_one(fixture.services.database().readers())
    .await
    .unwrap()
}

#[tokio::test]
async fn a_run_replaces_a_lossy_pinned_file_and_keeps_its_statistics() {
    let fixture = Fixture::new().await;
    let services = Arc::clone(&fixture.services);
    let downloads = downloads_dir(&fixture);
    install_catalog(&services).await;
    install_acquisition(&services, &downloads, "normal", 0).await;
    services.registry().rebuild().await.unwrap();
    let track = resolve_track(services.catalog(), 1).await;
    place_audio(&downloads).await;
    let rel_path = "Fixture Artist/Fixture Album/01 - Fixture Song 1.mp3";
    let mp3 = seed_stored_mp3(&fixture, track, rel_path).await;

    let mut tx = services.database().writer().begin().await.unwrap();
    for index in 0..3i64 {
        sqlx::query(
            "INSERT INTO plays (id, user_id, track_id, client, started_at, listened_ms, \
             audio_delivered, scrobbled) VALUES (?, ?, ?, ?, ?, ?, 1, 0)",
        )
        .bind(Uuid::now_v7().as_bytes().as_slice())
        .bind(fixture.user_id.as_bytes().as_slice())
        .bind(track.uuid().as_bytes().as_slice())
        .bind(Option::<String>::None)
        .bind(index)
        .bind(TRACK_MS as i64)
        .execute(&mut *tx)
        .await
        .unwrap();
    }
    let playlist = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO playlists (id, owner_user_id, name, is_public, is_temporary, created_at, \
         updated_at) VALUES (?, ?, 'upgrade test', 0, 0, 0, 0)",
    )
    .bind(playlist.as_bytes().as_slice())
    .bind(fixture.user_id.as_bytes().as_slice())
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO playlist_tracks (playlist_id, position, track_id, added_at) VALUES (?, 0, ?, 0)",
    )
    .bind(playlist.as_bytes().as_slice())
    .bind(track.uuid().as_bytes().as_slice())
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let mut events = services.events().subscribe();
    services
        .queue()
        .enqueue(NewJob::new(UPGRADE_JOB_KIND))
        .await
        .unwrap();
    let envelope = wait_for_event(&mut events, |event| {
        matches!(event, ServerEvent::TrackUpgraded(upgraded) if upgraded.track_id == track.to_string())
    })
    .await;
    let ServerEvent::TrackUpgraded(upgraded) = envelope.event else {
        unreachable!("the predicate matched only a track.upgraded event");
    };
    assert_eq!(upgraded.quality, QualityTier::Lossless);
    assert_eq!(upgraded.content_type.as_deref(), Some("audio/flac"));

    let (storage, stored_path) = preferred_file(&fixture, track).await;
    assert_eq!(storage, "library");
    assert!(
        stored_path.ends_with("01 - Fixture Song 1.flac"),
        "unexpected replacement path: {stored_path}"
    );
    assert!(
        services.config().paths.library.join(&stored_path).exists(),
        "the replacement file exists in the managed library"
    );
    assert!(!mp3.exists(), "the replaced MP3 was removed");

    let (plays, playlist_entries, files) = stored_counts(&fixture, track).await;
    assert_eq!(plays, 3);
    assert_eq!(playlist_entries, 1);
    assert_eq!(files, 1, "the track keeps exactly one media file");
    assert_eq!(availability_of(&fixture, track).await.0, "local");
    let row = latest_acquisition(&fixture, track).await;
    assert_eq!(
        row,
        (
            "upgrade".to_owned(),
            "upgrade".to_owned(),
            "completed".to_owned()
        )
    );
}

#[tokio::test]
async fn a_folder_file_is_replaced_in_its_own_folder() {
    let fixture = Fixture::new().await;
    let services = Arc::clone(&fixture.services);
    let downloads = downloads_dir(&fixture);
    install_acquisition(&services, &downloads, "normal", 0).await;
    services.registry().rebuild().await.unwrap();

    let root = fixture.library_dir("upgrade-folder");
    let artist_dir = root.join("Fixture Artist");
    std::fs::create_dir_all(&artist_dir).unwrap();
    let mp3_name = "01 - Fixture Song 1.mp3";
    AudioFixture::new(AudioFormat::Mp3Cbr)
        .bitrate_kbps(Some(192))
        .seconds(AUDIO_SECONDS)
        .file_name(mp3_name)
        .tags(TrackTags::new("Fixture Song 1", "Fixture Artist").album("Fixture Album"))
        .write_into(&artist_dir)
        .await
        .unwrap();
    let library = LibraryRepository::new(services.database());
    let folder = library
        .add_library_folder(&root, Some(fixture.user_id))
        .await
        .unwrap();
    let report = services.scanner().scan_folder(folder.id).await.unwrap();
    assert_eq!(report.files_indexed, 1);

    let bytes: Vec<u8> = sqlx::query_scalar("SELECT id FROM tracks WHERE title = ?")
        .bind("Fixture Song 1")
        .fetch_one(services.database().readers())
        .await
        .unwrap();
    let track = EntityId::from_uuid(
        IdPrefix::Track,
        Uuid::from_slice(&bytes).expect("a track id is a UUID"),
    );
    place_audio(&downloads).await;

    let mut events = services.events().subscribe();
    services
        .queue()
        .enqueue(NewJob::new(UPGRADE_JOB_KIND))
        .await
        .unwrap();
    wait_for_event(&mut events, |event| {
        matches!(event, ServerEvent::TrackUpgraded(upgraded) if upgraded.track_id == track.to_string())
    })
    .await;

    assert!(
        root.join("Fixture Artist/01 - Fixture Song 1.flac")
            .exists()
    );
    assert!(!root.join(format!("Fixture Artist/{mp3_name}")).exists());

    services.scanner().scan_folder(folder.id).await.unwrap();
    let tracks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks WHERE title = ?")
        .bind("Fixture Song 1")
        .fetch_one(services.database().readers())
        .await
        .unwrap();
    assert_eq!(tracks, 1, "a second scan does not create a duplicate track");
    let (_, _, files) = stored_counts(&fixture, track).await;
    assert_eq!(files, 1, "the track keeps exactly one media file");
}

#[tokio::test]
async fn a_failed_upgrade_leaves_the_track_playable() {
    let fixture = Fixture::new().await;
    let services = Arc::clone(&fixture.services);
    let downloads = downloads_dir(&fixture);
    install_catalog(&services).await;
    install_acquisition(&services, &downloads, "no-candidates", 0).await;
    services.registry().rebuild().await.unwrap();
    let track = resolve_track(services.catalog(), 1).await;
    let rel_path = "Fixture Artist/Fixture Album/01 - Fixture Song 1.mp3";
    let mp3 = seed_stored_mp3(&fixture, track, rel_path).await;

    let mut events = services.events().subscribe();
    services
        .queue()
        .enqueue(NewJob::new(UPGRADE_JOB_KIND))
        .await
        .unwrap();
    wait_for_event(&mut events, |event| {
        matches!(
            event,
            ServerEvent::AcquisitionUpdated(updated)
                if updated.target_id == track.to_string()
                    && updated.state == AcquisitionState::Failed
        )
    })
    .await;

    let (availability, until) = availability_of(&fixture, track).await;
    assert_eq!(availability, "local");
    assert_eq!(until, None, "a failed upgrade sets no cooldown");
    let (storage, stored_path) = preferred_file(&fixture, track).await;
    assert_eq!(storage, "library");
    assert_eq!(stored_path, rel_path);
    assert!(mp3.exists(), "the stored MP3 is still there");
}

#[tokio::test]
async fn only_pinned_files_below_the_cutoff_are_candidates() {
    let fixture = Fixture::new().await;
    let services = Arc::clone(&fixture.services);
    install_catalog(&services).await;
    services.registry().rebuild().await.unwrap();
    let pinned_mp3 = resolve_track(services.catalog(), 1).await;
    let pinned_flac = resolve_track(services.catalog(), 2).await;
    let cached_mp3 = resolve_track(services.catalog(), 3).await;

    seed_stored_mp3(
        &fixture,
        pinned_mp3,
        "Fixture Artist/Fixture Album/01 - Fixture Song 1.mp3",
    )
    .await;
    seed_stored_flac(
        &fixture,
        pinned_flac,
        "Fixture Artist/Fixture Album/02 - Fixture Song 2.flac",
    )
    .await;
    seed_cached_mp3(
        &fixture,
        cached_mp3,
        "Fixture Artist/03 - Fixture Song 3.mp3",
    )
    .await;

    let orchestrator = services.orchestrator();
    let pinned_only = orchestrator.upgrade_candidates(false, 10).await.unwrap();
    assert_eq!(pinned_only, vec![pinned_mp3]);
    let with_cached = orchestrator.upgrade_candidates(true, 10).await.unwrap();
    assert!(with_cached.contains(&pinned_mp3));
    assert!(with_cached.contains(&cached_mp3));
    assert!(!with_cached.contains(&pinned_flac));
}

#[tokio::test]
async fn max_per_run_caps_one_pass() {
    let fixture = Fixture::new().await;
    let services = Arc::clone(&fixture.services);
    let downloads = downloads_dir(&fixture);
    install_catalog(&services).await;
    install_acquisition(&services, &downloads, "no-candidates", 0).await;
    services.registry().rebuild().await.unwrap();
    let first = resolve_track(services.catalog(), 1).await;
    let second = resolve_track(services.catalog(), 2).await;
    seed_stored_mp3(
        &fixture,
        first,
        "Fixture Artist/Fixture Album/01 - Fixture Song 1.mp3",
    )
    .await;
    seed_stored_mp3(
        &fixture,
        second,
        "Fixture Artist/Fixture Album/02 - Fixture Song 2.mp3",
    )
    .await;

    services
        .settings()
        .set(
            keys::UPGRADES_MAX_PER_RUN.name(),
            SettingValue::Integer(1),
            None,
        )
        .await
        .unwrap();
    let report = services.orchestrator().run_upgrades().await.unwrap();
    assert_eq!(report.admitted, 1);
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM acquisitions WHERE priority = 'upgrade'")
            .fetch_one(services.database().readers())
            .await
            .unwrap();
    assert_eq!(rows, 1);
}

#[tokio::test]
async fn the_upgrade_schedule_follows_its_setting() {
    let fixture = Fixture::new().await;
    let services = Arc::clone(&fixture.services);
    let schedules = services.scheduler().list().await.unwrap();
    let schedule = schedules
        .iter()
        .find(|schedule| schedule.kind.as_str() == UPGRADE_JOB_KIND)
        .expect("the upgrade schedule exists at startup");
    assert_eq!(schedule.cron, "0 2 * * *");

    let patched = bearer(
        &fixture,
        Method::PATCH,
        "/api/v1/admin/settings",
        Some(json!({ "settings": { "upgrades.schedule": "*/5 * * * *" } })),
    )
    .await;
    assert_eq!(patched.status(), StatusCode::OK);
    services.sync_upgrade_schedule().await;
    let schedules = services.scheduler().list().await.unwrap();
    let schedule = schedules
        .iter()
        .find(|schedule| schedule.kind.as_str() == UPGRADE_JOB_KIND)
        .expect("the upgrade schedule still exists");
    assert_eq!(schedule.cron, "*/5 * * * *");

    let refused = bearer(
        &fixture,
        Method::PATCH,
        "/api/v1/admin/settings",
        Some(json!({ "settings": { "upgrades.schedule": "not a cron" } })),
    )
    .await;
    assert_problem(refused, StatusCode::BAD_REQUEST, "invalid-request").await;
}
