//! Tests for the fast-start handoff pipeline.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use futures_util::StreamExt;
use hearthsound_media::handoff::{HandoffRequest, HandoffSignal};
use hearthsound_media::{FfmpegRunner, MediaError, TranscodeFormat};
use hearthsound_test_support::audio::{AudioFixture, AudioFormat, Signal};
use tokio::sync::watch;

/// How long a freshly spawned handoff may take to deliver the first chunk.
const FIRST_CHUNK_DEADLINE: Duration = Duration::from_secs(15);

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

/// Drains an encoded stream into one byte vector.
async fn drain(
    mut stream: impl futures_util::Stream<Item = Result<bytes::Bytes, MediaError>> + Unpin,
) -> Vec<u8> {
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk.unwrap());
    }
    bytes
}

/// Decodes encoded bytes to 44.1 kHz stereo f32 PCM and returns the frame count.
async fn decoded_frames(dir: &Path, name: &str, bytes: &[u8]) -> usize {
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    let output = tokio::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-v", "error", "-i"])
        .arg(&path)
        .args(["-f", "f32le", "-ar", "44100", "-ac", "2", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .await
        .expect("ffmpeg decodes");
    assert!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout.len() / 8
}

/// What to send on the switch channel right after the first encoded chunk.
enum Action {
    Stay,
    Switch { path: PathBuf, offset_ms: i64 },
}

/// Streams a handoff and returns the encoded bytes.
async fn stream_handoff(runner: &FfmpegRunner, fast: &Path, action: Action) -> Vec<u8> {
    let (growing_tx, growing_rx) = watch::channel(false);
    let (switch_tx, switch_rx) = watch::channel(HandoffSignal::Pending);
    let request = HandoffRequest {
        path: fast.to_path_buf(),
        growing: growing_rx,
        switch: Some(switch_rx),
        format: TranscodeFormat::Mp3,
        max_bitrate_kbps: None,
    };
    let mut stream = runner.handoff_transcode(request).await.unwrap();
    let first = tokio::time::timeout(FIRST_CHUNK_DEADLINE, stream.next())
        .await
        .expect("the first chunk arrives")
        .expect("the stream has data")
        .unwrap();
    let signal = match action {
        Action::Stay => HandoffSignal::Stay,
        Action::Switch { path, offset_ms } => HandoffSignal::Switch { path, offset_ms },
    };
    switch_tx.send(signal).unwrap();
    let mut bytes = first.to_vec();
    bytes.extend(drain(stream).await);
    drop(growing_tx);
    bytes
}

#[tokio::test]
async fn a_switch_continues_without_gap_or_repeat() {
    let dir = tempfile::tempdir().unwrap();
    let lossless = AudioFixture::new(AudioFormat::Flac)
        .seconds(30.0)
        .signal(Signal::Noise)
        .write_into(dir.path())
        .await
        .unwrap();
    let fast = dir.path().join("fast.opus");
    let filter = "adelay=300|300,atrim=duration=25";
    ffmpeg(&[
        "-hide_banner",
        "-v",
        "error",
        "-y",
        "-i",
        &lossless.to_string_lossy(),
        "-filter_complex",
        &format!("[0:a]{filter}[out]"),
        "-map",
        "[out]",
        "-c:a",
        "libopus",
        "-b:a",
        "128k",
        &fast.to_string_lossy(),
    ])
    .await;

    let runner = FfmpegRunner::new(None, 8);
    let control = stream_handoff(&runner, &fast, Action::Stay).await;
    let switched = stream_handoff(
        &runner,
        &fast,
        Action::Switch {
            path: lossless.clone(),
            offset_ms: -300,
        },
    )
    .await;

    let control_frames = decoded_frames(dir.path(), "control.mp3", &control).await;
    let switched_frames = decoded_frames(dir.path(), "switched.mp3", &switched).await;
    let delay = control_frames as i64 - (25.0_f64 * 44_100.0) as i64;
    let expected = (30.3_f64 * 44_100.0) as i64;
    let difference = (switched_frames as i64 - delay - expected).abs();
    assert!(
        difference <= (0.05_f64 * 44_100.0) as i64,
        "switched length {} frames (delay {delay}) is {difference} frames from {expected}",
        switched_frames
    );
    assert!(
        switched_frames > control_frames,
        "the switch should have moved to the longer lossless file"
    );
}
