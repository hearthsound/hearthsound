//! Tests for playing an acquisition's own growing download.
//!
//! The acquisition instance reports a progressive file while its download
//! runs; the orchestrator announces it playable once
//! [`PLAYABLE_BYTES`](hearthsound_acquire::fast_start::PLAYABLE_BYTES) are on
//! disk, before the download completes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use hearthsound_acquire::fast_start::PLAYABLE_BYTES;
use hearthsound_acquire::orchestrator::{AcquireOutcome, AcquireRequest};
use hearthsound_core::events::ServerEvent;
use hearthsound_core::{AcquisitionState, IdPrefix, Priority};
use hearthsound_test_support::audio::{AudioFixture, AudioFormat};
use serde_json::{Value, json};

use crate::common::{
    Env, InstanceLimits, WAIT_POLL_INTERVAL, WAIT_TIMEOUT, candidate, wait_for_events,
};

/// A progressive instance whose download completes when `marker` appears in
/// the staging directory.
fn progressive_config(search_polls: u32, marker: &str) -> Value {
    let mut cand = candidate("cand-1", "flac", None);
    cand["files"][0]["durationMs"] = json!(20_000);
    json!({
        "candidates": [cand],
        "scenario": "normal",
        "searchPolls": search_polls,
        "downloadQueuedPolls": 0,
        "downloadRunningPolls": 1,
        "downloadBytesPerPoll": 5000,
        "outputRoot": "staging",
        "matchSuffix": ".flac",
        "progressive": true,
        "progressiveFile": "song.flac",
        "completeWhen": marker,
    })
}

/// Waits until an async condition holds.
async fn wait_for<F, Fut>(description: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if condition().await {
            return;
        }
        if Instant::now() >= deadline {
            panic!("{description} did not happen within {WAIT_TIMEOUT:?}");
        }
        tokio::time::sleep(WAIT_POLL_INTERVAL).await;
    }
}

/// Writes a generated ogg large enough to be playable into an acquisition's
/// staging directory.
async fn place_progressive_file(env: &Env, id: uuid::Uuid) -> std::path::PathBuf {
    let staging = env.orchestrator.staging_dir(id);
    let path = AudioFixture::new(AudioFormat::Flac)
        .seconds(20.0)
        .file_name("song.flac")
        .write_into(&staging)
        .await
        .unwrap();
    assert!(
        std::fs::metadata(&path).unwrap().len() >= PLAYABLE_BYTES,
        "the generated ogg is large enough to be playable"
    );
    path
}

/// Sets a track's duration in the library, so verification accepts a 20 s copy.
async fn set_duration(env: &Env, track: hearthsound_core::EntityId, duration_ms: i64) {
    sqlx::query("UPDATE tracks SET duration_ms = ? WHERE id = ?")
        .bind(duration_ms)
        .bind(track.uuid().as_bytes().to_vec())
        .execute(env.database.writer())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_play_request_streams_the_acquisitions_own_progressive_download() {
    let env = Env::new(
        progressive_config(1, "done.marker"),
        InstanceLimits::default(),
        &[],
    )
    .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    set_duration(&env, track, 20_000).await;
    env.start();
    let mut events = env.events.subscribe();
    let started = env
        .orchestrator
        .request(AcquireRequest::new(
            track,
            Priority::Play,
            "user pressed play",
        ))
        .await
        .unwrap();
    let AcquireOutcome::Started(handle) = started else {
        panic!("the request must start an acquisition, got {started:?}");
    };
    let id = handle.id;

    wait_for("the main download started", || async {
        env.downloads_started("acq").await >= 1
    })
    .await;
    let path = place_progressive_file(&env, id).await;
    let snap_handle = handle.clone();
    wait_for("the progressive download became playable", || {
        let handle = snap_handle.clone();
        async move { handle.snapshot().progressive }
    })
    .await;

    let lease = env
        .orchestrator
        .progressive(id)
        .expect("a progressive lease once the file is playable");
    assert_eq!(lease.path, path);
    assert!(*lease.growing.borrow(), "the file is still growing");
    assert!(
        lease.handoff.is_none(),
        "a progressive lease has no handoff"
    );

    let client_id = hearthsound_core::EntityId::from_uuid(IdPrefix::Acquisition, id).to_string();
    wait_for_events(
        &mut events,
        "the progressive acquisition update",
        |events| {
            events.iter().any(|event| {
                matches!(
                    event,
                    ServerEvent::AcquisitionUpdated(update)
                        if update.progressive && update.acquisition_id == client_id
                )
            })
        },
    )
    .await;

    tokio::fs::write(env.orchestrator.staging_dir(id).join("done.marker"), b"")
        .await
        .unwrap();
    let mut growing = lease.growing.clone();
    let stopped = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if !*growing.borrow() {
                return;
            }
            if growing.changed().await.is_err() {
                panic!("the growth channel closed before the download completed");
            }
        }
    })
    .await;
    assert!(
        stopped.is_ok(),
        "the growing signal ends when the file is complete"
    );

    let row = env.wait_for_terminal(id).await;
    assert_eq!(
        row.state,
        AcquisitionState::Completed,
        "state {:?}: {:?}",
        row.state,
        row.error_detail
    );
    let track_row = env.track(track).await;
    assert!(
        matches!(
            track_row.availability,
            hearthsound_core::Availability::Local | hearthsound_core::Availability::Cached
        ),
        "the completed track is playable locally, got {:?}",
        track_row.availability
    );
}

#[tokio::test]
async fn fast_start_yields_when_the_own_download_is_playable() {
    let fast_start_env = [
        ("HEARTHSOUND__ACQUISITION__FAST_START__ENABLED", "true"),
        ("HEARTHSOUND__ACQUISITION__FAST_START__INSTANCE", "fast"),
        ("HEARTHSOUND__ACQUISITION__FAST_START__WHEN", "always"),
    ];
    let env = Env::new(
        progressive_config(1, "done.marker"),
        InstanceLimits::default(),
        &fast_start_env,
    )
    .await;
    // The fast instance searches slowly enough that the main download's file is
    // playable before its session reaches the download decision.
    let fast = json!({
        "candidates": [candidate("cand-1", "flac", None)],
        "scenario": "normal",
        "searchPolls": 20,
        "downloadQueuedPolls": 0,
        "downloadRunningPolls": 1,
        "downloadBytesPerPoll": 5000,
        "outputRoot": "staging",
        "matchSuffix": ".flac",
        "progressive": true,
        "progressiveFile": "fast.ogg",
    });
    env.add_instance("fast", fast).await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    set_duration(&env, track, 20_000).await;
    env.start();
    let started = env
        .orchestrator
        .request(AcquireRequest::new(
            track,
            Priority::Play,
            "user pressed play",
        ))
        .await
        .unwrap();
    let AcquireOutcome::Started(handle) = started else {
        panic!("the request must start an acquisition, got {started:?}");
    };
    let id = handle.id;

    wait_for("the main download started", || async {
        env.downloads_started("acq").await >= 1
    })
    .await;
    place_progressive_file(&env, id).await;
    let snap_handle = handle.clone();
    wait_for("the progressive download became playable", || {
        let handle = snap_handle.clone();
        async move { handle.snapshot().progressive }
    })
    .await;
    wait_for("the fast-start session to stand down", || async {
        !env.orchestrator.fast_start_live(id)
    })
    .await;
    assert_eq!(
        env.downloads_started("fast").await,
        0,
        "fast start never downloaded when the main download was already playable"
    );

    tokio::fs::write(env.orchestrator.staging_dir(id).join("done.marker"), b"")
        .await
        .unwrap();
    let row = env.wait_for_terminal(id).await;
    assert_eq!(
        row.state,
        AcquisitionState::Completed,
        "state {:?}: {:?}",
        row.state,
        row.error_detail
    );
}
