//! Integration tests for calling a lyrics plugin through the core trait.
//!
//! The lyrics fixture branches on the track title, so these tests cover the
//! whole path: the installed component, the request the caller builds, and the
//! answer the plugin returns for each branch.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;

use hearthsound_config::{SettingSources, SettingsRegistry, SettingsStore};
use hearthsound_core::providers::{
    ExternalId, LyricsFormat, LyricsKind, LyricsProvider, LyricsRequest,
};
use hearthsound_core::{ProviderError, Slug};
use hearthsound_db::{Database, MIGRATOR};
use hearthsound_plugin_host::{InstanceConfig, PluginHost};
use hearthsound_test_support::{LYRICS_FIXTURE, fixture_plugin};

fn settings() -> Arc<SettingsStore> {
    Arc::new(
        SettingsStore::resolve(&SettingsRegistry::builtin(), &SettingSources::default()).unwrap(),
    )
}

/// Opens a migrated temporary database for a test.
async fn database(dir: &Path) -> Arc<Database> {
    let database = Database::open(&dir.join("hearthsound.db")).await.unwrap();
    MIGRATOR.run(database.writer()).await.unwrap();
    Arc::new(database)
}

/// Installs the fixture and returns a lyrics provider.
async fn provider() -> (tempfile::TempDir, Arc<dyn LyricsProvider>) {
    let dir = tempfile::tempdir().unwrap();
    let host = PluginHost::new(
        dir.path().join("plugins"),
        settings(),
        database(dir.path()).await,
    )
    .unwrap();
    let installed = host.install(&fixture_plugin(LYRICS_FIXTURE)).await.unwrap();

    let provider = host
        .lyrics_provider(
            &installed,
            InstanceConfig::new(Slug::new("lyrics").unwrap()),
        )
        .unwrap();
    (dir, provider)
}

/// Builds a lyrics request for one track title.
fn request(title: &str) -> LyricsRequest {
    LyricsRequest {
        title: title.to_owned(),
        artists: vec!["Fixture Artist".to_owned()],
        album: Some("Fixture Album".to_owned()),
        duration_ms: Some(227_000),
        ids: vec![ExternalId {
            namespace: "isrc".to_owned(),
            value: "GBUM71505203".to_owned(),
        }],
    }
}

/// A known track is answered with one synced main document.
#[tokio::test]
async fn a_known_track_is_answered_with_synced_lyrics() {
    let (_dir, provider) = provider().await;

    let answer = provider
        .find_lyrics(&request("Hysteria"))
        .await
        .unwrap()
        .unwrap();

    assert!(!answer.instrumental);
    assert_eq!(answer.documents.len(), 1);
    let document = &answer.documents[0];
    assert_eq!(document.format, LyricsFormat::Lrc);
    assert_eq!(document.kind, LyricsKind::Main);
    assert_eq!(document.language.as_deref(), Some("eng"));
    assert!(document.text.contains("Fixture"));
}

/// The `Instrumental` title answers a track with no lyrics.
#[tokio::test]
async fn an_instrumental_track_is_answered_without_documents() {
    let (_dir, provider) = provider().await;

    let answer = provider
        .find_lyrics(&request("Instrumental"))
        .await
        .unwrap()
        .unwrap();

    assert!(answer.instrumental);
    assert!(answer.documents.is_empty());
}

/// The `Unknown` title answers none, which is not an error.
#[tokio::test]
async fn an_unknown_track_is_answered_with_none() {
    let (_dir, provider) = provider().await;

    let answer = provider.find_lyrics(&request("Unknown")).await.unwrap();

    assert!(answer.is_none());
}

/// The `Unavailable` title reports the provider's unavailable error.
#[tokio::test]
async fn an_unavailable_lookup_reports_the_provider_error() {
    let (_dir, provider) = provider().await;

    let error = provider
        .find_lyrics(&request("Unavailable"))
        .await
        .unwrap_err();

    assert!(
        matches!(error, ProviderError::Unavailable),
        "unexpected: {error}"
    );
}
