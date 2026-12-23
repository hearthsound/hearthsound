//! Tests for aligning a fast-start file against its lossless source.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::process::Stdio;

use hearthsound_media::{FfmpegRunner, align_files};
use hearthsound_test_support::audio::{AudioFixture, AudioFormat, Signal};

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

/// Builds a fast file that is `lossless` delayed by 250 ms and encoded as OPUS.
async fn delayed_opus(lossless: &Path, fast: &Path, delay_ms: u32) {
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
async fn aligns_a_delayed_fast_file() {
    let dir = tempfile::tempdir().unwrap();
    let lossless = AudioFixture::new(AudioFormat::Flac)
        .seconds(40.0)
        .signal(Signal::Noise)
        .write_into(dir.path())
        .await
        .unwrap();
    let fast = dir.path().join("fast.opus");
    delayed_opus(&lossless, &fast, 250).await;

    let runner = FfmpegRunner::new(None, 4);
    let alignment = align_files(&runner, &fast, &lossless).await.unwrap();
    assert!(
        (-252..=-248).contains(&alignment.offset_ms),
        "offset was {} ms, peak {}",
        alignment.offset_ms,
        alignment.peak
    );
    assert!(alignment.is_confident(), "peak was {}", alignment.peak);
}

/// Generates a 40 second pink-noise FLAC with an explicit noise seed.
async fn seeded_noise(path: &Path, seed: u32) {
    let source = format!("anoisesrc=d=40:c=pink:r=44100:a=0.5:seed={seed}");
    ffmpeg(&[
        "-hide_banner",
        "-v",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        &source,
        "-c:a",
        "flac",
        &path.to_string_lossy(),
    ])
    .await;
}

#[tokio::test]
async fn independent_noise_files_are_not_confident() {
    let dir = tempfile::tempdir().unwrap();
    let fast = dir.path().join("fast.flac");
    let lossless = dir.path().join("lossless.flac");
    seeded_noise(&fast, 7).await;
    seeded_noise(&lossless, 99).await;

    let runner = FfmpegRunner::new(None, 4);
    let alignment = align_files(&runner, &fast, &lossless).await.unwrap();
    assert!(
        !alignment.is_confident(),
        "independent noise matched with peak {} at {} ms",
        alignment.peak,
        alignment.offset_ms
    );
}
