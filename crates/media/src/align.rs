//! Aligning a progressive fast-start file against the lossless file.
//!
//! A fast-start download is a lossy encoding of the same recording the
//! lossless download will produce, but the two streams do not necessarily start
//! at the same musical position: a lossy source may carry lead-in or missing
//! leading audio. Both files are decoded to mono PCM at 11_025 Hz, a window of
//! the fast file is cross-correlated against a wider window of the lossless
//! file with `rustfft`, and the peak gives both the sample offset and a
//! confidence value.
//!
//! The sign convention of [`Alignment::offset_ms`] is:
//! `lossless_position = fast_position + offset_ms`.

use std::path::Path;
use std::time::Duration;

use rustfft::FftPlanner;
use rustfft::num_complex::Complex;
use tokio::io::AsyncReadExt;

use crate::error::MediaError;
use crate::ffmpeg::FfmpegRunner;

/// The sample rate both files are decoded to for alignment, in hertz.
pub const ALIGN_SAMPLE_RATE: u32 = 11_025;

/// The length of the fast file window that is correlated, in seconds.
pub const ALIGN_WINDOW: Duration = Duration::from_secs(20);

/// How far the fast window may sit from the expected lossless lead, in
/// seconds.
pub const ALIGN_MAX_LAG: Duration = Duration::from_secs(5);

/// The shortest fast window that can still be aligned, in seconds.
pub const ALIGN_MIN_WINDOW: Duration = Duration::from_secs(5);

/// The normalized correlation peak at or above which a match is trusted.
pub const ALIGN_MIN_PEAK: f32 = 0.7;

/// How far into the fast file the preferred alignment window starts, in
/// seconds.
pub const ALIGN_PREFERRED_START: Duration = Duration::from_secs(30);

/// How much of the fast file is decoded to learn its available length, in
/// seconds.
pub const ALIGN_FAST_DECODE: Duration = Duration::from_secs(60);

/// The result of aligning a fast-start file against a lossless file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Alignment {
    /// The position of the lossless file relative to the fast file, in
    /// milliseconds: `lossless_position = fast_position + offset_ms`.
    pub offset_ms: i64,
    /// The normalized correlation peak, in `-1..=1`; higher is more
    /// confident.
    pub peak: f32,
}

impl Alignment {
    /// Returns whether the correlation peak is at least [`ALIGN_MIN_PEAK`].
    pub fn is_confident(&self) -> bool {
        self.peak >= ALIGN_MIN_PEAK
    }
}

/// Decodes a mono slice of a file with ffmpeg.
///
/// # Parameters
///
/// - `runner`: the ffmpeg runner, whose concurrency budget the child spends.
/// - `path`: the file to decode.
/// - `start`: where in the file the decode starts.
/// - `length`: how much audio to decode.
///
/// # Returns
///
/// The decoded samples at [`ALIGN_SAMPLE_RATE`].
///
/// # Errors
///
/// Returns [`MediaError::Process`] when ffmpeg cannot be spawned or exits with
/// a failure before producing at least [`ALIGN_MIN_WINDOW`] of audio, and
/// [`MediaError::Stream`] when reading its output fails.
async fn decode_mono(
    runner: &FfmpegRunner,
    path: &Path,
    start: Duration,
    length: Duration,
) -> Result<Vec<f32>, MediaError> {
    let args = vec![
        "-hide_banner".into(),
        "-v".into(),
        "error".into(),
        "-nostdin".into(),
        "-ss".into(),
        format!("{:.3}", start.as_secs_f64()).into(),
        "-i".into(),
        path.as_os_str().to_owned(),
        "-t".into(),
        format!("{:.3}", length.as_secs_f64()).into(),
        "-vn".into(),
        "-ac".into(),
        "1".into(),
        "-ar".into(),
        ALIGN_SAMPLE_RATE.to_string().into(),
        "-f".into(),
        "f32le".into(),
        "pipe:1".into(),
    ];
    let mut process = runner.spawn(args).await?;
    let mut stdout = process.take_stdout().ok_or_else(|| MediaError::Process {
        program: runner.binary().display().to_string(),
        args: "alignment decode".to_owned(),
        message: "ffmpeg reported no standard output".to_owned(),
    })?;
    let mut bytes = Vec::new();
    let read = stdout.read_to_end(&mut bytes).await;
    let status = process.wait().await?;
    if let Err(error) = read {
        return Err(MediaError::Stream {
            message: error.to_string(),
        });
    }
    let (chunks, _) = bytes.as_chunks::<4>();
    let samples: Vec<f32> = chunks
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect();
    let minimum = (ALIGN_MIN_WINDOW.as_secs_f64() * f64::from(ALIGN_SAMPLE_RATE)) as usize;
    if !status.success() && samples.len() < minimum {
        return Err(MediaError::Process {
            program: runner.binary().display().to_string(),
            args: path.display().to_string(),
            message: format!("ffmpeg exited with {status}"),
        });
    }
    Ok(samples)
}

/// Cross-correlates a fast window against a lossless slice.
///
/// Both slices are mean-subtracted before the correlation. The fast window is
/// compared at every shift `k` within `lead ± max_lag`, normalized by the
/// energies of the two windows so the result is a correlation coefficient.
///
/// # Parameters
///
/// - `fast`: the fast-file window samples.
/// - `lossless`: the lossless-file samples, starting `lead` samples before the
///   expected window position.
/// - `lead`: the sample index in `lossless` matching the start of `fast`.
/// - `max_lag`: how many samples on either side of `lead` shifts are tried.
///
/// # Returns
///
/// The best shift as `(k - lead, peak)`, where a positive value means the
/// matching lossless position is later than expected, or `None` when no valid
/// shift exists or an energy is zero.
pub fn correlate(
    fast: &[f32],
    lossless: &[f32],
    lead: usize,
    max_lag: usize,
) -> Option<(isize, f32)> {
    if fast.is_empty() || lossless.len() < fast.len() {
        return None;
    }
    let max_start = lossless.len() - fast.len();
    let low = lead.saturating_sub(max_lag);
    let high = lead.saturating_add(max_lag).min(max_start);
    if low > high {
        return None;
    }
    let fast_mean = fast.iter().copied().sum::<f32>() / fast.len() as f32;
    let fast_zero: Vec<f32> = fast.iter().map(|value| value - fast_mean).collect();
    let lossless_mean = lossless.iter().copied().sum::<f32>() / lossless.len() as f32;
    let lossless_zero: Vec<f32> = lossless.iter().map(|value| value - lossless_mean).collect();
    let energy_fast: f32 = fast_zero.iter().map(|value| value * value).sum();
    if energy_fast <= f32::EPSILON {
        return None;
    }
    let mut prefix = Vec::with_capacity(lossless_zero.len() + 1);
    prefix.push(0.0f32);
    let mut running = 0.0f32;
    for value in &lossless_zero {
        running += value * value;
        prefix.push(running);
    }

    let fft_len = (fast_zero.len() + lossless_zero.len()).next_power_of_two();
    let mut lossless_buffer = vec![Complex::new(0.0f32, 0.0); fft_len];
    let mut fast_buffer = vec![Complex::new(0.0f32, 0.0); fft_len];
    for (slot, value) in lossless_buffer.iter_mut().zip(&lossless_zero) {
        slot.re = *value;
    }
    for (slot, value) in fast_buffer.iter_mut().zip(&fast_zero) {
        slot.re = *value;
    }
    let mut planner = FftPlanner::<f32>::new();
    let forward = planner.plan_fft_forward(fft_len);
    forward.process(&mut lossless_buffer);
    forward.process(&mut fast_buffer);
    for (lossless_bin, fast_bin) in lossless_buffer.iter_mut().zip(&fast_buffer) {
        *lossless_bin *= fast_bin.conj();
    }
    let inverse = planner.plan_fft_inverse(fft_len);
    inverse.process(&mut lossless_buffer);
    let scale = 1.0 / fft_len as f32;

    let mut best: Option<(usize, f32)> = None;
    for shift in low..=high {
        let energy_lossless = prefix[shift + fast_zero.len()] - prefix[shift];
        if energy_lossless <= f32::EPSILON {
            continue;
        }
        let coefficient =
            (lossless_buffer[shift].re * scale) / (energy_fast * energy_lossless).sqrt();
        if best.is_none_or(|(_, best_peak)| coefficient > best_peak) {
            best = Some((shift, coefficient));
        }
    }
    best.map(|(shift, peak)| (shift as isize - lead as isize, peak))
}

/// Aligns a fast window at `window_start` against the lossless file.
///
/// # Parameters
///
/// - `runner`: the ffmpeg runner used for both decodes.
/// - `fast`: the progressive fast-start file.
/// - `lossless`: the lossless file.
/// - `window_start`: where in the fast file the window starts.
///
/// # Returns
///
/// The alignment and its confidence.
///
/// # Errors
///
/// Returns [`MediaError::Stream`] with `too little audio to align` when the
/// fast window is shorter than [`ALIGN_MIN_WINDOW`] or no shift correlates,
/// and the decode errors of [`decode_mono`].
pub async fn align_at(
    runner: &FfmpegRunner,
    fast: &Path,
    lossless: &Path,
    window_start: Duration,
) -> Result<Alignment, MediaError> {
    align_window(runner, fast, lossless, window_start, ALIGN_WINDOW).await
}

/// Aligns an explicit-length window at `window_start`.
///
/// # Parameters
///
/// - `runner`: the ffmpeg runner used for both decodes.
/// - `fast`: the progressive fast-start file.
/// - `lossless`: the lossless file.
/// - `window_start`: where in the fast file the window starts.
/// - `window`: how long the fast window is.
///
/// # Returns
///
/// The alignment and its confidence.
///
/// # Errors
///
/// Returns [`MediaError::Stream`] with `too little audio to align` when the
/// fast window is shorter than [`ALIGN_MIN_WINDOW`] or no shift correlates,
/// and the decode errors of [`decode_mono`].
async fn align_window(
    runner: &FfmpegRunner,
    fast: &Path,
    lossless: &Path,
    window_start: Duration,
    window: Duration,
) -> Result<Alignment, MediaError> {
    let fast_samples = decode_mono(runner, fast, window_start, window).await?;
    let minimum = (ALIGN_MIN_WINDOW.as_secs_f64() * f64::from(ALIGN_SAMPLE_RATE)) as usize;
    if fast_samples.len() < minimum {
        return Err(MediaError::Stream {
            message: "too little audio to align".to_owned(),
        });
    }
    let lossless_start = window_start.saturating_sub(ALIGN_MAX_LAG);
    let lossless_length = window + ALIGN_MAX_LAG * 2;
    let lossless_samples = decode_mono(runner, lossless, lossless_start, lossless_length).await?;
    let lead = ((window_start - lossless_start).as_secs_f64() * f64::from(ALIGN_SAMPLE_RATE))
        .round() as usize;
    let max_lag = (ALIGN_MAX_LAG.as_secs_f64() * f64::from(ALIGN_SAMPLE_RATE)).round() as usize;
    let correlated = tokio::task::spawn_blocking(move || {
        correlate(&fast_samples, &lossless_samples, lead, max_lag)
    })
    .await
    .map_err(MediaError::task_failed)?;
    let Some((lag, peak)) = correlated else {
        return Err(MediaError::Stream {
            message: "too little audio to align".to_owned(),
        });
    };
    let offset_ms = (lag as f64 * 1000.0 / f64::from(ALIGN_SAMPLE_RATE)).round() as i64;
    Ok(Alignment { offset_ms, peak })
}

/// Aligns a progressive fast-start file against a lossless file.
///
/// Decodes the first [`ALIGN_FAST_DECODE`] of the fast file to learn how much
/// audio it holds, picks a window that fits and prefers [`ALIGN_PREFERRED_START`]
/// into the file when possible, then aligns that window.
///
/// # Parameters
///
/// - `runner`: the ffmpeg runner used for the decodes.
/// - `fast`: the progressive fast-start file.
/// - `lossless`: the lossless file.
///
/// # Returns
///
/// The alignment and its confidence.
///
/// # Errors
///
/// Returns the errors of [`align_at`] and [`decode_mono`].
pub async fn align_files(
    runner: &FfmpegRunner,
    fast: &Path,
    lossless: &Path,
) -> Result<Alignment, MediaError> {
    let decoded = decode_mono(runner, fast, Duration::ZERO, ALIGN_FAST_DECODE).await?;
    let length = Duration::from_secs_f64(decoded.len() as f64 / f64::from(ALIGN_SAMPLE_RATE));
    let window = ALIGN_WINDOW.min(length);
    let start = ALIGN_PREFERRED_START.min(length.saturating_sub(window));
    let alignment = align_window(runner, fast, lossless, start, window).await?;
    tracing::debug!(
        offset_ms = alignment.offset_ms,
        peak = alignment.peak,
        "aligned a fast-start file against the lossless file"
    );
    Ok(alignment)
}
