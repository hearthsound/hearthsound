//! Helpers for integration tests in this workspace.
//!
//! The crate locates the workspace root and the fixture plugins built by
//! `cargo xtask fixtures`, so integration tests do not have to repeat that path
//! arithmetic, and it synthesizes audio files with tags and cover art at test
//! time through the [`audio`] module, so the repository never contains
//! copyrighted audio.
#![allow(clippy::expect_used, clippy::unwrap_used)]

pub mod audio;

use std::path::PathBuf;

/// Returns the root of the workspace.
///
/// # Returns
///
/// The directory holding the workspace `Cargo.toml`.
pub fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Returns the path of a fixture plugin archive.
///
/// # Parameters
///
/// - `file_name`: the archive file name, for example [`HELLO_CATALOG`].
///
/// # Returns
///
/// The absolute path of the archive under `target/fixtures/plugins/`.
///
/// # Panics
///
/// Panics when the archive does not exist, because that means the fixtures were
/// never built.
pub fn fixture_plugin(file_name: &str) -> PathBuf {
    let path = workspace_root()
        .join("target/fixtures/plugins")
        .join(file_name);
    assert!(
        path.is_file(),
        "fixture plugin {} is missing; run cargo xtask fixtures first",
        path.display()
    );
    path
}

/// The archive file name of the hello catalog fixture.
pub const HELLO_CATALOG: &str = "com.example.hello-catalog-0.1.0.hsplugin";

/// The archive file name of the album catalog fixture.
pub const ALBUM_CATALOG: &str = "com.example.album-catalog-0.1.0.hsplugin";

/// The archive file name of the discography catalog fixture.
pub const DISCOGRAPHY_CATALOG: &str = "com.example.discography-catalog-0.1.0.hsplugin";

/// The archive file name of the spin catalog fixture.
pub const SPIN_CATALOG: &str = "com.example.spin-catalog-0.1.0.hsplugin";

/// The archive file name of the HTTP catalog fixture.
pub const HTTP_CATALOG: &str = "com.example.http-catalog-0.1.0.hsplugin";

/// The archive file name of the metadata fixture.
pub const METADATA_FIXTURE: &str = "com.example.metadata-fixture-0.1.0.hsplugin";

/// The archive file name of the artwork fixture.
pub const ARTWORK_FIXTURE: &str = "com.example.artwork-fixture-0.1.0.hsplugin";

/// The archive file name of the acquisition fixture.
pub const ACQUISITION_FIXTURE: &str = "com.example.acquisition-fixture-0.1.0.hsplugin";

/// The archive file name of the process fixture.
pub const PROCESS_FIXTURE: &str = "com.example.process-fixture-0.1.0.hsplugin";

/// The archive file name of the scrobble fixture.
pub const SCROBBLE_FIXTURE: &str = "com.example.scrobble-fixture-0.1.0.hsplugin";

/// The archive file name of the verification fixture.
pub const VERIFICATION_FIXTURE: &str = "com.example.verification-fixture-0.1.0.hsplugin";

/// The archive file name of the lyrics fixture.
pub const LYRICS_FIXTURE: &str = "com.example.lyrics-fixture-0.1.0.hsplugin";

/// The archive file name of the legacy catalog fixture, built for the previous
/// plugin API.
pub const LEGACY_CATALOG: &str = "com.example.legacy-catalog-0.1.0.hsplugin";

/// The archive file name of the catalog fixture built for plugin API 0.5.0.
pub const LEGACY_CATALOG_V5: &str = "com.example.legacy-catalog-v5-0.1.0.hsplugin";

/// The archive file name of the catalog fixture built for plugin API 0.6.0.
pub const LEGACY_CATALOG_V6: &str = "com.example.legacy-catalog-v6-0.1.0.hsplugin";

/// The archive file name of the catalog fixture built for plugin API 0.7.0.
pub const LEGACY_CATALOG_V7: &str = "com.example.legacy-catalog-v7-0.1.0.hsplugin";

/// The archive file name of the key-value fixture, whose search reports a
/// `host-kv` read.
pub const KV_FIXTURE: &str = "com.example.kv-fixture-0.1.0.hsplugin";

/// Returns the path of a fixture tool.
///
/// # Parameters
///
/// - `name`: the tool file name, for example [`FAKE_YT_DLP`].
///
/// # Returns
///
/// The absolute path of the executable under
/// `crates/test-support/fixtures/tools/`.
///
/// # Panics
///
/// Panics when the tool does not exist, because that means the checkout is
/// incomplete.
pub fn fixture_tool(name: &str) -> PathBuf {
    let path = workspace_root()
        .join("crates/test-support/fixtures/tools")
        .join(name);
    assert!(path.is_file(), "fixture tool {} is missing", path.display());
    path
}

/// The file name of the stand-in for yt-dlp.
pub const FAKE_YT_DLP: &str = "fake-yt-dlp";
