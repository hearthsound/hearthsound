//! Measures fast-start alignment for one pair of files.
//!
//! Usage: `cargo run -p hearthsound-media --example align_pair -- <fast> <lossless>`
//!
//! Prints the full-file alignment and the alignment at 30, 60 and 90 seconds,
//! with the offset in milliseconds and the normalized correlation peak.

use std::path::PathBuf;
use std::time::Duration;

use hearthsound_media::{FfmpegRunner, align_at, align_files};

/// Runs the alignment measurements on the two files given on the command line.
///
/// # Errors
///
/// Returns an error when the arguments are missing, the runtime cannot be
/// built, or the media operations fail.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let fast = PathBuf::from(args.next().ok_or("usage: align_pair <fast> <lossless>")?);
    let lossless = PathBuf::from(args.next().ok_or("usage: align_pair <fast> <lossless>")?);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        let runner = FfmpegRunner::new(None, 8);
        let alignment = align_files(&runner, &fast, &lossless).await?;
        println!(
            "align_files offset_ms={} peak={:.4}",
            alignment.offset_ms, alignment.peak
        );
        for seconds in [30u64, 60, 90] {
            match align_at(&runner, &fast, &lossless, Duration::from_secs(seconds)).await {
                Ok(alignment) => println!(
                    "align_at {seconds}s offset_ms={} peak={:.4}",
                    alignment.offset_ms, alignment.peak
                ),
                Err(error) => println!("align_at {seconds}s error={error}"),
            }
        }
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    Ok(())
}
