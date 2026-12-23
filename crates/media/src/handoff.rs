//! Serving a growing progressive file and switching to the lossless one.
//!
//! The pipeline decodes the fast-start file into raw stereo PCM, feeds an
//! encoder, and watches a [`HandoffSignal`] for when the lossless file is ready
//! and aligned. While the fast file is still growing the follower task keeps
//! reading it; at a quiet frame near the switch point the splicer fades to the
//! lossless file and forwards it to the encoder. A switch that cannot be made
//! confident keeps the fast file to its end.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::watch;

use crate::error::MediaError;
use crate::ffmpeg::{FfmpegProcess, FfmpegRunner};
use crate::transcode::{AudioStream, TranscodeFormat, chunk_stream, output_args};

/// The PCM sample rate inside the pipeline, in hertz.
const PCM_SAMPLE_RATE: u32 = 44_100;

/// How many channels the PCM inside the pipeline has.
const PCM_CHANNELS: usize = 2;

/// Bytes of one stereo f32 frame.
const FRAME_BYTES: usize = PCM_CHANNELS * 4;

/// Frames in a 10 ms analysis window (441 frames at 44.1 kHz).
const QUIET_WINDOW_FRAMES: usize = 441;

/// Frames in one 200 ms read block (8_820 frames).
const BLOCK_FRAMES: usize = 8_820;

/// Frames in the 30 ms equal-power crossfade (1_323 frames).
const FADE_FRAMES: usize = 1_323;

/// Bytes of one 200 ms read block.
const BLOCK_BYTES: usize = BLOCK_FRAMES * FRAME_BYTES;

/// Bytes of the 30 ms crossfade head.
const FADE_BYTES: usize = FADE_FRAMES * FRAME_BYTES;

/// Bytes of a 2 second look-ahead read (88_200 frames).
const LOOK_BYTES: usize = 88_200 * FRAME_BYTES;

/// How long the follower waits for a growing file to change before rereading.
const GROW_POLL: Duration = Duration::from_millis(100);

/// How long the switch may wait for decoder B to start and produce its head.
const SWITCH_TIMEOUT: Duration = Duration::from_secs(1);

/// How many bytes the follower copies per read.
const FOLLOW_READ_BYTES: usize = 64 * 1024;

/// What a running fast-start handoff stream should do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffSignal {
    /// Nothing to do yet; keep streaming the fast-start file.
    Pending,
    /// Switch to the lossless file at the given playback-frame offset.
    Switch {
        /// The lossless file to switch to.
        path: PathBuf,
        /// `lossless_position = fast_position + offset_ms`.
        offset_ms: i64,
    },
    /// Do not switch; play the fast-start file to its end.
    Stay,
}

/// The request to stream a fast-start file with an optional handoff.
#[derive(Debug)]
pub struct HandoffRequest {
    /// The fast-start file to stream.
    pub path: PathBuf,
    /// `true` while the file may still grow; becomes `false` when complete.
    pub growing: watch::Receiver<bool>,
    /// The handoff signal; `None` never switches to a lossless file.
    pub switch: Option<watch::Receiver<HandoffSignal>>,
    /// The encoded output format.
    pub format: TranscodeFormat,
    /// The encoded bitrate cap in kbit/s, or `None` for the format default.
    pub max_bitrate_kbps: Option<u32>,
}

impl FfmpegRunner {
    /// Streams a fast-start file and optionally hands off to a lossless file.
    ///
    /// The returned stream is encoded as `request.format` and reads the
    /// encoder's output; the pipeline stops and kills its children when the
    /// stream is dropped by the caller.
    ///
    /// # Parameters
    ///
    /// - `request`: the file to stream, its growth and switch channels, and the
    ///   output format.
    ///
    /// # Returns
    ///
    /// The encoded byte stream.
    ///
    /// # Errors
    ///
    /// Returns [`MediaError::Process`] when the encoder or decoder cannot be
    /// spawned.
    pub async fn handoff_transcode(
        &self,
        request: HandoffRequest,
    ) -> Result<AudioStream, MediaError> {
        let HandoffRequest {
            path,
            mut growing,
            switch,
            format,
            max_bitrate_kbps,
        } = request;
        let bitrate = max_bitrate_kbps
            .unwrap_or_else(|| format.default_bitrate_kbps())
            .max(8);
        let mut encoder_args: Vec<OsString> = vec![
            "-hide_banner".into(),
            "-v".into(),
            "error".into(),
            "-f".into(),
            "f32le".into(),
            "-ar".into(),
            PCM_SAMPLE_RATE.to_string().into(),
            "-ac".into(),
            PCM_CHANNELS.to_string().into(),
            "-i".into(),
            "pipe:0".into(),
        ];
        encoder_args.extend(output_args(format, bitrate, None));
        let mut encoder = self.spawn_piped(encoder_args).await?;
        let encoder_stdout = encoder.take_stdout().ok_or_else(|| MediaError::Process {
            program: self.binary().display().to_string(),
            args: "handoff encoder".to_owned(),
            message: "ffmpeg reported no standard output".to_owned(),
        })?;
        let mut encoder_stdin = encoder.take_stdin().ok_or_else(|| MediaError::Process {
            program: self.binary().display().to_string(),
            args: "handoff encoder".to_owned(),
            message: "ffmpeg reported no standard input".to_owned(),
        })?;
        let stream = chunk_stream(encoder, encoder_stdout, PathBuf::from("handoff"));

        let decoder_args: Vec<OsString> = vec![
            "-hide_banner".into(),
            "-v".into(),
            "error".into(),
            "-i".into(),
            "pipe:0".into(),
            "-vn".into(),
            "-f".into(),
            "f32le".into(),
            "-ar".into(),
            PCM_SAMPLE_RATE.to_string().into(),
            "-ac".into(),
            PCM_CHANNELS.to_string().into(),
            "pipe:1".into(),
        ];
        let mut decoder_a = self.spawn_piped(decoder_args).await?;
        let mut a_stdin = decoder_a.take_stdin().ok_or_else(|| MediaError::Process {
            program: self.binary().display().to_string(),
            args: "handoff decoder".to_owned(),
            message: "ffmpeg reported no standard input".to_owned(),
        })?;
        let mut a_stdout = decoder_a.take_stdout().ok_or_else(|| MediaError::Process {
            program: self.binary().display().to_string(),
            args: "handoff decoder".to_owned(),
            message: "ffmpeg reported no standard output".to_owned(),
        })?;
        let follow_path = path.clone();
        let follower = tokio::spawn(async move {
            if let Err(error) = follow(&follow_path, &mut a_stdin, &mut growing).await {
                tracing::debug!(error = %error, "fast-start follower stopped");
            }
        });

        let runner = self.clone();
        tokio::spawn(async move {
            let mut switch = switch;
            let mut written_frames: u64 = 0;
            let mut block = vec![0u8; BLOCK_BYTES];
            'read: loop {
                let signal = match switch.as_mut() {
                    Some(receiver) if receiver.has_changed().unwrap_or(false) => {
                        Some(receiver.borrow_and_update().clone())
                    }
                    _ => None,
                };
                match signal {
                    Some(HandoffSignal::Stay) => switch = None,
                    Some(HandoffSignal::Pending) | None => {}
                    Some(HandoffSignal::Switch {
                        path: lossless,
                        offset_ms,
                    }) => {
                        let look = read_look(&mut a_stdout).await;
                        let look_frames = look.len() / FRAME_BYTES;
                        if look_frames >= FADE_FRAMES {
                            let look_samples = bytes_to_samples(&look[..look_frames * FRAME_BYTES]);
                            let quietest = quietest_frame(
                                &look_samples,
                                QUIET_WINDOW_FRAMES,
                                look_frames - FADE_FRAMES,
                            );
                            let switch_frame = written_frames as i64 + quietest as i64;
                            let offset_frames = (offset_ms as f64 * 44.1).round() as i64;
                            let lossless_frame = switch_frame + offset_frames;
                            if lossless_frame >= 0
                                && let Some((mut decoder_b, mut b_stdout, head)) =
                                    spawn_decoder_b(&runner, &lossless, lossless_frame).await
                            {
                                let head_samples = bytes_to_samples(&head);
                                let splice_samples =
                                    crossfade_splice(&look_samples, &head_samples, quietest);
                                let splice_bytes = samples_to_bytes(&splice_samples);
                                if encoder_stdin.write_all(&splice_bytes).await.is_err() {
                                    let _ = decoder_b.kill();
                                    let _ = decoder_a.kill();
                                    follower.abort();
                                    return;
                                }
                                let _ = decoder_a.kill();
                                follower.abort();
                                let forwarded =
                                    forward(&mut b_stdout, &mut encoder_stdin).await.is_err();
                                if forwarded {
                                    let _ = decoder_b.kill();
                                }
                                let _ = decoder_b.wait().await;
                                drop(encoder_stdin);
                                return;
                            }
                        }
                        // Stay: the look-ahead bytes were read from A and
                        // still have to reach the encoder.
                        let usable = look_frames * FRAME_BYTES;
                        if encoder_stdin.write_all(&look[..usable]).await.is_err() {
                            let _ = decoder_a.kill();
                            follower.abort();
                            return;
                        }
                        written_frames += look_frames as u64;
                        switch = None;
                        continue 'read;
                    }
                }
                let mut filled = 0usize;
                while filled < BLOCK_BYTES {
                    match a_stdout.read(&mut block[filled..]).await {
                        Ok(0) => break,
                        Ok(read) => filled += read,
                        Err(_) => break,
                    }
                }
                let usable = filled - filled % FRAME_BYTES;
                if usable == 0 {
                    break;
                }
                if encoder_stdin.write_all(&block[..usable]).await.is_err() {
                    let _ = decoder_a.kill();
                    follower.abort();
                    return;
                }
                written_frames += (usable / FRAME_BYTES) as u64;
            }
            drop(encoder_stdin);
            let _ = decoder_a.kill();
            follower.abort();
        });
        Ok(stream)
    }
}

/// Copies a growing file into decoder A's standard input.
///
/// Waits while the file is at its current end and still marked growing; closes
/// the decoder's input once the file is complete and at EOF.
///
/// # Parameters
///
/// - `path`: the fast-start file.
/// - `stdin`: decoder A's standard input.
/// - `growing`: `true` while the file may still grow.
///
/// # Errors
///
/// Returns the I/O error that ended the copy early.
async fn follow(
    path: &Path,
    stdin: &mut ChildStdin,
    growing: &mut watch::Receiver<bool>,
) -> std::io::Result<()> {
    let mut file = tokio::fs::File::open(path).await?;
    let mut buffer = vec![0u8; FOLLOW_READ_BYTES];
    loop {
        match file.read(&mut buffer).await {
            Ok(0) => {
                if !*growing.borrow() {
                    break;
                }
                tokio::select! {
                    changed = growing.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    () = tokio::time::sleep(GROW_POLL) => {}
                }
            }
            Ok(read) => stdin.write_all(&buffer[..read]).await?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Reads up to two seconds of PCM from decoder A.
///
/// # Parameters
///
/// - `stdout`: decoder A's standard output.
async fn read_look(stdout: &mut ChildStdout) -> Vec<u8> {
    let mut look = vec![0u8; LOOK_BYTES];
    let mut filled = 0usize;
    while filled < LOOK_BYTES {
        match stdout.read(&mut look[filled..]).await {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(_) => break,
        }
    }
    look.truncate(filled);
    look
}

/// Starts decoder B at a position and reads the crossfade head.
///
/// # Parameters
///
/// - `runner`: the ffmpeg runner.
/// - `path`: the lossless file.
/// - `position_frames`: the start position in 44.1 kHz stereo frames.
///
/// # Returns
///
/// The running decoder, its output, and the 30 ms head, or `None` when it could
/// not start or produce the head in time.
async fn spawn_decoder_b(
    runner: &FfmpegRunner,
    path: &Path,
    position_frames: i64,
) -> Option<(FfmpegProcess, ChildStdout, Vec<u8>)> {
    let seconds = position_frames as f64 / f64::from(PCM_SAMPLE_RATE);
    let args: Vec<OsString> = vec![
        "-hide_banner".into(),
        "-v".into(),
        "error".into(),
        "-nostdin".into(),
        "-ss".into(),
        format!("{seconds:.3}").into(),
        "-i".into(),
        path.as_os_str().to_owned(),
        "-vn".into(),
        "-f".into(),
        "f32le".into(),
        "-ar".into(),
        PCM_SAMPLE_RATE.to_string().into(),
        "-ac".into(),
        PCM_CHANNELS.to_string().into(),
        "pipe:1".into(),
    ];
    let mut decoder = match tokio::time::timeout(SWITCH_TIMEOUT, runner.spawn_piped(args)).await {
        Ok(Ok(decoder)) => decoder,
        _ => return None,
    };
    let mut stdout = decoder.take_stdout()?;
    let mut head = vec![0u8; FADE_BYTES];
    let read = tokio::time::timeout(SWITCH_TIMEOUT, async {
        let mut filled = 0usize;
        while filled < FADE_BYTES {
            match stdout.read(&mut head[filled..]).await {
                Ok(0) => break,
                Ok(count) => filled += count,
                Err(_) => break,
            }
        }
        filled
    })
    .await;
    match read {
        Ok(FADE_BYTES) => Some((decoder, stdout, head)),
        _ => {
            let _ = decoder.kill();
            None
        }
    }
}

/// Forwards decoder B's remaining output to the encoder.
///
/// # Parameters
///
/// - `stdout`: decoder B's standard output.
/// - `stdin`: the encoder's standard input.
///
/// # Errors
///
/// Returns the I/O error that stopped the forward.
async fn forward(stdout: &mut ChildStdout, stdin: &mut ChildStdin) -> std::io::Result<()> {
    let mut buffer = vec![0u8; FOLLOW_READ_BYTES];
    loop {
        match stdout.read(&mut buffer).await {
            Ok(0) => return Ok(()),
            Ok(read) => stdin.write_all(&buffer[..read]).await?,
            Err(error) => return Err(error),
        }
    }
}

/// Finds the quietest 10 ms frame region in a stereo PCM buffer.
///
/// # Parameters
///
/// - `pcm`: interleaved stereo f32 samples.
/// - `window`: the candidate window length in frames.
/// - `max_start`: the latest frame index a window may start at.
///
/// # Returns
///
/// The frame index of the quietest window, stepping by `window` frames.
pub(crate) fn quietest_frame(pcm: &[f32], window: usize, max_start: usize) -> usize {
    if window == 0 {
        return 0;
    }
    let frames = pcm.len() / PCM_CHANNELS;
    if frames < window {
        return 0;
    }
    let max = max_start.min(frames - window);
    let mut best_start = 0;
    let mut best_energy = f64::INFINITY;
    let mut start = 0;
    while start <= max {
        let mut energy = 0.0f64;
        for frame in start..start + window {
            let left = f64::from(pcm[frame * PCM_CHANNELS]);
            let right = f64::from(pcm[frame * PCM_CHANNELS + 1]);
            energy += left * left + right * right;
        }
        if energy < best_energy {
            best_energy = energy;
            best_start = start;
        }
        start += window;
    }
    best_start
}

/// Builds the spliced PCM: audio before `at`, then a 30 ms equal-power fade.
///
/// # Parameters
///
/// - `look`: interleaved stereo f32 samples from the fast file.
/// - `head`: interleaved stereo f32 samples from the lossless file.
/// - `at`: the frame index where the crossfade starts.
///
/// # Returns
///
/// Interleaved stereo f32 samples with `at + 1_323` frames.
pub(crate) fn crossfade_splice(look: &[f32], head: &[f32], at: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity((at + FADE_FRAMES) * PCM_CHANNELS);
    let prefix_end = (at * PCM_CHANNELS).min(look.len());
    out.extend_from_slice(&look[..prefix_end]);
    for index in 0..FADE_FRAMES {
        let t = (index as f32 + 0.5) / FADE_FRAMES as f32;
        let angle = t * std::f32::consts::FRAC_PI_2;
        let gain_a = angle.cos();
        let gain_b = angle.sin();
        for channel in 0..PCM_CHANNELS {
            let a = look
                .get((at + index) * PCM_CHANNELS + channel)
                .copied()
                .unwrap_or(0.0);
            let b = head
                .get(index * PCM_CHANNELS + channel)
                .copied()
                .unwrap_or(0.0);
            out.push(a * gain_a + b * gain_b);
        }
    }
    out
}

/// Converts interleaved little-endian f32 bytes to samples.
///
/// # Parameters
///
/// - `bytes`: the PCM bytes; a trailing partial sample is ignored.
fn bytes_to_samples(bytes: &[u8]) -> Vec<f32> {
    let (chunks, _) = bytes.as_chunks::<4>();
    chunks
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect()
}

/// Converts interleaved f32 samples to little-endian bytes.
///
/// # Parameters
///
/// - `samples`: the PCM samples.
fn samples_to_bytes(samples: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 4);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quietest_frame_finds_the_silent_window() {
        let frames = QUIET_WINDOW_FRAMES * 4;
        let mut pcm = Vec::with_capacity(frames * 2);
        for frame in 0..frames {
            let value = if (QUIET_WINDOW_FRAMES..QUIET_WINDOW_FRAMES * 2).contains(&frame) {
                0.0
            } else {
                0.5
            };
            pcm.push(value);
            pcm.push(value);
        }
        let found = quietest_frame(&pcm, QUIET_WINDOW_FRAMES, frames - QUIET_WINDOW_FRAMES);
        assert_eq!(found, QUIET_WINDOW_FRAMES);
    }

    #[test]
    fn crossfade_splice_has_the_expected_length() {
        let at = 500;
        let look_frames = at + FADE_FRAMES;
        let look = vec![0.1f32; look_frames * 2];
        let head = vec![0.2f32; FADE_FRAMES * 2];
        let out = crossfade_splice(&look, &head, at);
        assert_eq!(out.len(), (at + FADE_FRAMES) * 2);
        assert_eq!(out.len() / 2, at + FADE_FRAMES);
        assert!((out[0] - 0.1).abs() < f32::EPSILON);
    }

    #[test]
    fn crossfade_splice_keeps_equal_power_energy() {
        let mut look = Vec::with_capacity(FADE_FRAMES * 2);
        let mut head = Vec::with_capacity(FADE_FRAMES * 2);
        let mut state = 0x1234_5678u32;
        let mut next = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f32 / (1u32 << 24) as f32 - 0.5
        };
        for _ in 0..FADE_FRAMES * 2 {
            look.push(next());
            head.push(next());
        }
        let out = crossfade_splice(&look, &head, 0);
        assert_eq!(out.len(), FADE_FRAMES * 2);
        let chunk = QUIET_WINDOW_FRAMES * 2;
        let mut energies = Vec::new();
        for start in (0..out.len()).step_by(chunk) {
            let end = (start + chunk).min(out.len());
            let energy: f64 = out[start..end]
                .iter()
                .map(|value| f64::from(*value) * f64::from(*value))
                .sum();
            energies.push(energy / (end - start) as f64);
        }
        let min = energies.iter().copied().fold(f64::INFINITY, f64::min);
        let max = energies.iter().copied().fold(0.0, f64::max);
        assert!(
            max / min <= 10f64.powf(0.1),
            "energy should stay within one decibel: {energies:?}"
        );
    }
}
