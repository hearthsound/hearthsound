//! Tests for the fast-start session, fallback and handoff.
//!
//! Two provider instances are configured over the acquisition fixture: `acq`
//! serves the lossless quality chain and `fast` is the progressive instance a
//! `play` request starts its fast-start session on.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::process::Stdio;
use std::time::{Duration, Instant};

use hearthsound_acquire::orchestrator::{AcquireOutcome, AcquireRequest};
use hearthsound_acquire::prewarm::PrewarmScope;
use hearthsound_core::events::ServerEvent;
use hearthsound_core::{AcquisitionState, EntityId, FailureReason, Priority, QualityTier};
use hearthsound_media::handoff::HandoffSignal;
use hearthsound_test_support::audio::{AudioFixture, AudioFormat, Signal};
use serde_json::{Value, json};

use crate::common::{
    Env, INSTANCE, InstanceLimits, WAIT_POLL_INTERVAL, WAIT_TIMEOUT, candidate, config,
    one_candidate, wait_for_events,
};

/// The environment that turns fast start on for the `fast` instance.
const FAST_START_ENV: [(&str, &str); 3] = [
    ("HEARTHSOUND__ACQUISITION__FAST_START__ENABLED", "true"),
    ("HEARTHSOUND__ACQUISITION__FAST_START__INSTANCE", "fast"),
    ("HEARTHSOUND__ACQUISITION__FAST_START__WHEN", "always"),
];

/// The environment with one global worker slot.
const ONE_SLOT_ENV: [(&str, &str); 4] = [
    ("HEARTHSOUND__ACQUISITION__FAST_START__ENABLED", "true"),
    ("HEARTHSOUND__ACQUISITION__FAST_START__INSTANCE", "fast"),
    ("HEARTHSOUND__ACQUISITION__FAST_START__WHEN", "always"),
    ("HEARTHSOUND__ACQUISITION__MAX_CONCURRENT", "1"),
];

/// The environment that turns fast start on for the default `acq` instance.
const FAST_START_ACQ_ENV: [(&str, &str); 3] = [
    ("HEARTHSOUND__ACQUISITION__FAST_START__ENABLED", "true"),
    ("HEARTHSOUND__ACQUISITION__FAST_START__INSTANCE", INSTANCE),
    ("HEARTHSOUND__ACQUISITION__FAST_START__WHEN", "always"),
];

/// A candidate with a chosen duration in milliseconds.
fn candidate_of(token: &str, duration_ms: u32) -> Value {
    let mut value = candidate(token, "flac", None);
    value["files"][0]["durationMs"] = json!(duration_ms);
    value
}

/// The quality instance's configuration with a completion marker.
fn quality_config(duration_ms: u32, marker: &str) -> Value {
    json!({
        "candidates": [candidate_of("cand-1", duration_ms)],
        "scenario": "normal",
        "searchPolls": 1,
        "downloadQueuedPolls": 0,
        "downloadRunningPolls": 1,
        "downloadBytesPerPoll": 5000,
        "outputRoot": "downloads",
        "matchSuffix": ".flac",
        "completeWhen": marker,
    })
}

/// The fast-start instance's configuration.
fn fast_config(duration_ms: u32, progressive: &str, marker: &str) -> Value {
    json!({
        "candidates": [candidate_of("cand-1", duration_ms)],
        "scenario": "normal",
        "searchPolls": 1,
        "downloadQueuedPolls": 0,
        "downloadRunningPolls": 1,
        "downloadBytesPerPoll": 5000,
        "outputRoot": "staging",
        "matchSuffix": ".flac",
        "progressive": true,
        "progressiveFile": progressive,
        "completeWhen": marker,
    })
}

/// Runs ffmpeg and panics when it fails.
async fn ffmpeg(args: &[&str]) {
    let output = tokio::process::Command::new("ffmpeg")
        .args(args)
        .stdin(Stdio::null())
        .output()
        .await
        .expect("ffmpeg starts");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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

/// Sets a track's duration in the library.
async fn set_duration(env: &Env, track: EntityId, duration_ms: i64) {
    sqlx::query("UPDATE tracks SET duration_ms = ? WHERE id = ?")
        .bind(duration_ms)
        .bind(track.uuid().as_bytes().to_vec())
        .execute(env.database.writer())
        .await
        .unwrap();
}

/// Builds the delayed OPUS file used as a fast-start file.
async fn delayed_opus(lossless: &std::path::Path, fast: &std::path::Path, delay_ms: u32) {
    let filter = format!("adelay={delay_ms}|{delay_ms}");
    ffmpeg(&[
        "-hide_banner",
        "-v",
        "error",
        "-y",
        "-i",
        &lossless.to_string_lossy(),
        "-af",
        &filter,
        "-c:a",
        "libopus",
        "-b:a",
        "128k",
        &fast.to_string_lossy(),
    ])
    .await;
}

#[tokio::test]
async fn a_play_request_serves_the_fast_start_file_then_hands_off() {
    let env = Env::new(
        quality_config(40_000, "quality.done"),
        InstanceLimits::default(),
        &FAST_START_ENV,
    )
    .await;
    env.add_instance("fast", fast_config(40_000, "fast.ogg", "fast.done"))
        .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    set_duration(&env, track, 40_000).await;
    env.start();

    // The quality download completes with this noise file when its marker
    // appears.
    let lossless = AudioFixture::new(AudioFormat::Flac)
        .seconds(40.0)
        .signal(Signal::Noise)
        .file_name("01 - Hello Song.flac".to_owned())
        .write_into(&env.downloads)
        .await
        .unwrap();
    let delayed = env.root.join("delayed.opus");
    delayed_opus(&lossless, &delayed, 250).await;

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

    let fast_dir = env.orchestrator.fast_start_staging_dir(id);
    tokio::fs::create_dir_all(&fast_dir).await.unwrap();
    tokio::fs::copy(&delayed, fast_dir.join("fast.ogg"))
        .await
        .unwrap();

    let snap_handle = handle.clone();
    wait_for("the fast-start file became playable", || {
        let handle = snap_handle.clone();
        async move { handle.snapshot().fast_start }
    })
    .await;
    let lease = env.orchestrator.fast_start(id).expect("a fast-start lease");
    assert_eq!(
        lease.path.file_name().and_then(|name| name.to_str()),
        Some("fast.ogg")
    );
    wait_for("the quality download started", || async {
        env.downloads_started("acq").await == 1
    })
    .await;
    assert_eq!(env.searches_started("fast").await, 1);

    tokio::fs::write(env.orchestrator.staging_dir(id).join("quality.done"), b"")
        .await
        .unwrap();

    let published = wait_for_events(&mut events, "the track upgrade event", |events| {
        events.iter().any(|event| {
            matches!(
                event,
                ServerEvent::TrackUpgraded(upgraded) if upgraded.track_id == track.to_string()
            )
        })
    })
    .await;
    let upgraded = published
        .iter()
        .find_map(|event| match event {
            ServerEvent::TrackUpgraded(upgraded) if upgraded.track_id == track.to_string() => {
                Some(upgraded)
            }
            _ => None,
        })
        .expect("the track upgrade event");
    let offset_ms = upgraded
        .align_offset_ms
        .expect("the upgrade carries the alignment offset");
    assert!(
        (-252..=-248).contains(&offset_ms),
        "alignment offset was {offset_ms} ms"
    );
    assert_eq!(upgraded.quality, QualityTier::Lossless);

    let mut handoff = lease
        .handoff
        .clone()
        .expect("a fast-start lease carries a handoff");
    let signal = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if !matches!(*handoff.borrow(), HandoffSignal::Pending) {
                return handoff.borrow().clone();
            }
            if handoff.changed().await.is_err() {
                panic!("the handoff channel closed");
            }
        }
    })
    .await
    .expect("the handoff signal arrives");
    let HandoffSignal::Switch {
        offset_ms: handoff_offset,
        ..
    } = signal
    else {
        panic!("the handoff should switch, got {signal:?}");
    };
    assert!((-252..=-248).contains(&handoff_offset));

    let row = env.wait_for_terminal(id).await;
    assert_eq!(row.state, AcquisitionState::Completed);
    assert_eq!(env.media_files_for(track).await, 1);
    drop(lease);
    assert!(handle.snapshot().fast_start);
}

#[tokio::test]
async fn a_failed_fast_start_candidate_falls_through_to_the_next_one() {
    let env = Env::new(
        quality_config(40_000, "quality.done"),
        InstanceLimits::default(),
        &FAST_START_ENV,
    )
    .await;
    // The progressive backend refuses the first candidate, as a site refuses a
    // blocked video, and serves the second.
    env.add_instance(
        "fast",
        json!({
            "candidates": [candidate_of("cand-1", 40_000), candidate_of("cand-2", 40_000)],
            "failTokens": ["cand-1"],
            "scenario": "normal",
            "searchPolls": 0,
            "downloadQueuedPolls": 0,
            "downloadRunningPolls": 1,
            "downloadBytesPerPoll": 5000,
            "outputRoot": "staging",
            "matchSuffix": ".flac",
            "progressive": true,
        }),
    )
    .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    set_duration(&env, track, 40_000).await;
    env.start();

    let started = env
        .orchestrator
        .request(AcquireRequest::new(track, Priority::Play, "play"))
        .await
        .unwrap();
    let AcquireOutcome::Started(handle) = started else {
        panic!("the request must start, got {started:?}");
    };
    let id = handle.id;
    let fast_dir = env.orchestrator.fast_start_staging_dir(id);
    tokio::fs::create_dir_all(&fast_dir).await.unwrap();
    AudioFixture::new(AudioFormat::Flac)
        .seconds(1.0)
        .file_name("fast.flac".to_owned())
        .write_into(&fast_dir)
        .await
        .unwrap();

    let snap_handle = handle.clone();
    wait_for("the second fast-start candidate became playable", || {
        let handle = snap_handle.clone();
        async move { handle.snapshot().fast_start }
    })
    .await;
    assert_eq!(env.downloads_started("fast").await, 2);
    let lease = env.orchestrator.fast_start(id).expect("a fast-start lease");
    assert_eq!(
        lease.path.file_name().and_then(|name| name.to_str()),
        Some("fast.flac")
    );
}

#[tokio::test]
async fn the_hopeless_rule_hands_the_slot_to_the_next_queue_item() {
    let env = Env::new(
        json!({
            "candidates": [],
            "scenario": "no-candidates",
            "searchPolls": 1,
            "downloadQueuedPolls": 0,
            "downloadRunningPolls": 1,
            "downloadBytesPerPoll": 5000,
            "outputRoot": "downloads",
            "matchSuffix": ".flac",
        }),
        InstanceLimits::default(),
        &ONE_SLOT_ENV,
    )
    .await;
    env.add_instance("fast", fast_config(200, "fast.flac", "fast.done"))
        .await;
    let first = env.remote_track("Hello Song", "Hello Artist").await;
    let second = env.remote_track("Hello Song", "Hello Artist").await;
    env.start();

    let started = env
        .orchestrator
        .request(AcquireRequest::new(first, Priority::Play, "play"))
        .await
        .unwrap();
    let AcquireOutcome::Started(first_handle) = started else {
        panic!("the first request must start, got {started:?}");
    };
    let first_id = first_handle.id;

    let started = env
        .orchestrator
        .request(AcquireRequest::new(second, Priority::Next, "next"))
        .await
        .unwrap();
    let AcquireOutcome::Started(second_handle) = started else {
        panic!("the second request must start, got {started:?}");
    };
    let second_id = second_handle.id;

    let fast_dir = env.orchestrator.fast_start_staging_dir(first_id);
    tokio::fs::create_dir_all(&fast_dir).await.unwrap();
    AudioFixture::new(AudioFormat::Flac)
        .seconds(0.2)
        .file_name("fast.flac".to_owned())
        .write_into(&fast_dir)
        .await
        .unwrap();

    env.wait_for_state(second_id, AcquisitionState::Downloading)
        .await;
    assert!(
        !env.acquisition(first_id).await.state.is_terminal(),
        "the first acquisition must still be waiting for its fast-start file"
    );

    tokio::fs::write(fast_dir.join("fast.done"), b"")
        .await
        .unwrap();
    let row = env.wait_for_terminal(first_id).await;
    assert_eq!(row.state, AcquisitionState::Completed);
    assert_eq!(env.media_files_for(first).await, 1);
    let log = env.log(first_id).await;
    assert!(
        log.iter().any(|entry| {
            entry
                .message
                .as_deref()
                .is_some_and(|message| {
                    message
                        == "the lossless download was abandoned for this play; keeping the fast-start file"
                })
        }),
        "the fallback was not logged: {log:?}"
    );
}

#[tokio::test]
async fn three_failed_candidates_fall_back_to_the_fast_start_file() {
    let candidates = json!([
        candidate_of("cand-1", 200),
        candidate_of("cand-2", 200),
        candidate_of("cand-3", 200),
    ]);
    let env = Env::new(
        config(candidates, "download-failure", 0, "downloads", ".flac"),
        InstanceLimits::default(),
        &FAST_START_ENV,
    )
    .await;
    env.add_instance("fast", fast_config(200, "fast.flac", "fast.done"))
        .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    env.start();

    let started = env
        .orchestrator
        .request(AcquireRequest::new(track, Priority::Play, "play"))
        .await
        .unwrap();
    let AcquireOutcome::Started(handle) = started else {
        panic!("the request must start, got {started:?}");
    };
    let id = handle.id;
    let fast_dir = env.orchestrator.fast_start_staging_dir(id);
    tokio::fs::create_dir_all(&fast_dir).await.unwrap();
    AudioFixture::new(AudioFormat::Flac)
        .seconds(0.2)
        .file_name("fast.flac".to_owned())
        .write_into(&fast_dir)
        .await
        .unwrap();
    tokio::fs::write(fast_dir.join("fast.done"), b"")
        .await
        .unwrap();

    let row = env.wait_for_terminal(id).await;
    assert_eq!(row.state, AcquisitionState::Completed);
    assert_eq!(env.media_files_for(track).await, 1);
}

#[tokio::test]
async fn fast_start_stays_off_by_default() {
    let env = Env::normal(&[]).await;
    env.add_instance(
        "fast",
        config(one_candidate(), "normal", 0, "downloads", ".flac"),
    )
    .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    env.start();

    let started = env
        .orchestrator
        .request(AcquireRequest::new(track, Priority::Play, "play"))
        .await
        .unwrap();
    let AcquireOutcome::Started(handle) = started else {
        panic!("the request must start, got {started:?}");
    };
    let id = handle.id;
    let row = env.wait_for_terminal(id).await;
    assert_eq!(row.state, AcquisitionState::Completed);
    assert_eq!(env.downloads_started("fast").await, 0);
    assert!(!handle.snapshot().fast_start);
    assert!(env.orchestrator.fast_start(id).is_none());
    assert!(env.orchestrator.playable_fast_starts().is_empty());
}

#[tokio::test]
async fn a_prewarm_is_skipped_once_the_hourly_searches_are_used_up() {
    let env = Env::new(
        fast_config(40_000, "fast.flac", "fast.done"),
        InstanceLimits {
            searches_per_hour: 1,
            ..InstanceLimits::default()
        },
        &[
            ("HEARTHSOUND__ACQUISITION__FAST_START__ENABLED", "true"),
            ("HEARTHSOUND__ACQUISITION__FAST_START__INSTANCE", INSTANCE),
            ("HEARTHSOUND__ACQUISITION__FAST_START__WHEN", "always"),
        ],
    )
    .await;
    let first = env.remote_track("First Song", "Hello Artist").await;
    let second = env.remote_track("Second Song", "Hello Artist").await;
    env.start();

    // The first prewarm spends the instance's only search of the hour.
    assert_eq!(
        env.orchestrator
            .prewarm(&[first], PrewarmScope::Focus)
            .await
            .unwrap(),
        1
    );
    wait_for("the first prewarm searched", || async {
        env.searches_started(INSTANCE).await == 1
    })
    .await;

    // The second is skipped without reaching the backend, and dropped, so a
    // later request may ask for it again.
    assert_eq!(
        env.orchestrator
            .prewarm(&[second], PrewarmScope::Focus)
            .await
            .unwrap(),
        1
    );
    wait_for("the skipped prewarm can be asked for again", || async {
        env.orchestrator
            .prewarm(&[second], PrewarmScope::Focus)
            .await
            .unwrap()
            == 1
    })
    .await;
    assert_eq!(
        env.searches_started(INSTANCE).await,
        1,
        "a prewarm over the budget must not reach the backend"
    );

    // A play still searches: a listener is waiting for it.
    env.orchestrator
        .request(AcquireRequest::new(second, Priority::Play, "play"))
        .await
        .unwrap();
    wait_for("the play searched over the spent budget", || async {
        env.searches_started(INSTANCE).await >= 2
    })
    .await;
}

#[tokio::test]
async fn a_prewarmed_track_starts_its_fast_start_without_searching_again() {
    let env = Env::new(
        quality_config(40_000, "quality.done"),
        InstanceLimits::default(),
        &FAST_START_ENV,
    )
    .await;
    env.add_instance("fast", fast_config(40_000, "fast.flac", "fast.done"))
        .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    set_duration(&env, track, 40_000).await;
    env.start();

    // The track is shown to a listener before anyone presses play.
    assert_eq!(
        env.orchestrator
            .prewarm(&[track], PrewarmScope::Focus)
            .await
            .unwrap(),
        1
    );
    wait_for("the prewarm searched the fast-start instance", || async {
        env.searches_started("fast").await == 1
    })
    .await;
    assert_eq!(
        env.orchestrator
            .prewarm(&[track], PrewarmScope::Focus)
            .await
            .unwrap(),
        0,
        "a track already being resolved is not searched twice"
    );

    let started = env
        .orchestrator
        .request(AcquireRequest::new(track, Priority::Play, "play"))
        .await
        .unwrap();
    let AcquireOutcome::Started(handle) = started else {
        panic!("the request must start, got {started:?}");
    };
    let fast_dir = env.orchestrator.fast_start_staging_dir(handle.id);
    wait_for("the session took over the prewarm's staging folder", || {
        let fast_dir = fast_dir.clone();
        async move { tokio::fs::metadata(&fast_dir).await.is_ok() }
    })
    .await;
    AudioFixture::new(AudioFormat::Flac)
        .seconds(1.0)
        .file_name("fast.flac".to_owned())
        .write_into(&fast_dir)
        .await
        .unwrap();
    // The download completes once its file is there.
    tokio::fs::write(fast_dir.join("fast.done"), b"")
        .await
        .unwrap();
    wait_for("the fast-start file became playable", || {
        let handle = handle.clone();
        async move { handle.snapshot().fast_start }
    })
    .await;
    assert_eq!(
        env.searches_started("fast").await,
        1,
        "the fast start used the prewarm's search instead of its own"
    );
    assert_eq!(env.downloads_started("fast").await, 1);
}

/// A look-ahead request that fails below the quality profile and sets a
/// cooldown does not hold the play that comes next.
#[tokio::test]
async fn a_failed_prefetch_does_not_block_a_play() {
    let env = Env::new(
        config(
            json!([candidate("cand-1", "mp3", Some(64))]),
            "normal",
            0,
            "downloads",
            ".flac",
        ),
        InstanceLimits::default(),
        &FAST_START_ACQ_ENV,
    )
    .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    env.start();

    let prefetched = env
        .orchestrator
        .request(AcquireRequest::new(
            track,
            Priority::Queue,
            "look-ahead prefetch",
        ))
        .await
        .unwrap();
    let id = prefetched
        .acquisition_id()
        .expect("the prefetch admits an acquisition");
    let row = env.wait_for_terminal(id).await;
    assert_eq!(row.state, AcquisitionState::Failed);
    assert_eq!(row.failure_reason, Some(FailureReason::NoAcceptableQuality));
    assert!(
        env.track(track).await.unavailable_until.is_some(),
        "a failed prefetch cools the track down"
    );

    let played = env
        .orchestrator
        .request(AcquireRequest::new(
            track,
            Priority::Play,
            "user pressed play",
        ))
        .await
        .unwrap();
    assert!(
        matches!(played, AcquireOutcome::Started(_)),
        "a failed prefetch must not hold a play, got {played:?}"
    );
}

/// A play that fails still holds the next play for the cooldown.
#[tokio::test]
async fn a_failed_play_still_cools_down() {
    let env = Env::new(
        config(
            json!([candidate("cand-1", "mp3", Some(64))]),
            "normal",
            0,
            "downloads",
            ".flac",
        ),
        InstanceLimits::default(),
        &FAST_START_ACQ_ENV,
    )
    .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    env.start();

    let played = env
        .orchestrator
        .request(AcquireRequest::new(
            track,
            Priority::Play,
            "user pressed play",
        ))
        .await
        .unwrap();
    let id = played
        .acquisition_id()
        .expect("the play admits an acquisition");
    let row = env.wait_for_terminal(id).await;
    assert_eq!(row.state, AcquisitionState::Failed);
    assert_eq!(row.failure_reason, Some(FailureReason::NoAcceptableQuality));
    assert_eq!(row.priority, Priority::Play);
    assert!(
        env.track(track).await.unavailable_until.is_some(),
        "a failed play cools the track down"
    );

    let refused = env
        .orchestrator
        .request(AcquireRequest::new(
            track,
            Priority::Play,
            "user pressed play again",
        ))
        .await
        .unwrap();
    assert!(
        matches!(refused, AcquireOutcome::CoolingDown { .. }),
        "a failed play must hold the next play, got {refused:?}"
    );
}

/// A prewarm may name a track whose cooldown a failed look-ahead request set.
#[tokio::test]
async fn a_failed_prefetch_can_be_prewarmed() {
    let env = Env::new(
        config(
            json!([candidate("cand-1", "mp3", Some(64))]),
            "normal",
            0,
            "downloads",
            ".flac",
        ),
        InstanceLimits::default(),
        &FAST_START_ACQ_ENV,
    )
    .await;
    let track = env.remote_track("Hello Song", "Hello Artist").await;
    env.start();

    let prefetched = env
        .orchestrator
        .request(AcquireRequest::new(
            track,
            Priority::Queue,
            "look-ahead prefetch",
        ))
        .await
        .unwrap();
    let id = prefetched
        .acquisition_id()
        .expect("the prefetch admits an acquisition");
    let row = env.wait_for_terminal(id).await;
    assert_eq!(row.state, AcquisitionState::Failed);
    assert_eq!(row.failure_reason, Some(FailureReason::NoAcceptableQuality));
    assert!(
        env.track(track).await.unavailable_until.is_some(),
        "a failed prefetch cools the track down"
    );

    assert_eq!(
        env.orchestrator
            .prewarm(&[track], PrewarmScope::Focus)
            .await
            .unwrap(),
        1,
        "a look-ahead cooldown must not keep a prewarm from naming the track"
    );
    wait_for("the prewarm searched the fast-start instance", || async {
        env.searches_started(INSTANCE).await == 1
    })
    .await;
}
