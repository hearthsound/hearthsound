//! Integration tests for the lyrics service over a temporary database and
//! generated audio fixtures.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use hearthsound_config::settings::Settings;
use hearthsound_config::{SettingSources, SettingsRegistry};
use hearthsound_core::providers::{
    LyricsAnswer, LyricsDocument, LyricsFormat, LyricsKind, LyricsProvider, LyricsRequest,
    ProviderLifecycle,
};
use hearthsound_core::{Availability, EntityId, ProviderError, StorageClass};
use hearthsound_db::{Database, MIGRATOR};
use hearthsound_library::{LibraryRepository, MediaFileInput, StorageRoots, TrackInput};
use hearthsound_lyrics::{Document, LyricsInstance, LyricsInstances, LyricsService, SourceKind};
use hearthsound_test_support::audio::{AudioFixture, AudioFormat};
use lofty::config::WriteOptions;
use lofty::ogg::tag::VorbisComments;
use lofty::prelude::TagExt;
use std::sync::Mutex;
use tempfile::TempDir;

/// What a fake lyrics provider answers on each call.
#[derive(Clone)]
enum Behavior {
    Documents(Vec<LyricsDocument>),
    Instrumental,
    None,
    Unavailable,
}

/// A lyrics provider that counts its calls and answers a configurable value.
struct FakeProvider {
    calls: AtomicUsize,
    behavior: Mutex<Behavior>,
}

impl FakeProvider {
    fn new(behavior: Behavior) -> Arc<FakeProvider> {
        Arc::new(FakeProvider {
            calls: AtomicUsize::new(0),
            behavior: Mutex::new(behavior),
        })
    }

    fn set(&self, behavior: Behavior) {
        *self.behavior.lock().unwrap() = behavior;
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ProviderLifecycle for FakeProvider {
    async fn validate_config(&self, _server_config: &str) -> Result<Vec<String>, ProviderError> {
        Ok(Vec::new())
    }

    async fn health(&self) -> Result<String, ProviderError> {
        Ok("fake ready".to_owned())
    }
}

#[async_trait]
impl LyricsProvider for FakeProvider {
    async fn find_lyrics(
        &self,
        _request: &LyricsRequest,
    ) -> Result<Option<LyricsAnswer>, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.behavior.lock().unwrap().clone() {
            Behavior::Documents(documents) => Ok(Some(LyricsAnswer {
                documents,
                instrumental: false,
            })),
            Behavior::Instrumental => Ok(Some(LyricsAnswer {
                documents: Vec::new(),
                instrumental: true,
            })),
            Behavior::None => Ok(None),
            Behavior::Unavailable => Err(ProviderError::Unavailable),
        }
    }
}

/// Hands the service a fixed list of fake instances.
struct FakeInstances {
    entries: Vec<(String, String, Arc<FakeProvider>)>,
}

impl LyricsInstances for FakeInstances {
    fn lyrics_instances(&self) -> Vec<LyricsInstance> {
        self.entries
            .iter()
            .map(|(slug, name, provider)| {
                let provider: Arc<dyn LyricsProvider> = provider.clone();
                LyricsInstance {
                    slug: slug.clone(),
                    name: name.clone(),
                    provider,
                }
            })
            .collect()
    }
}

/// A seeded test library: one track with one generated audio file.
struct Fixture {
    dir: TempDir,
    database: Arc<Database>,
    track: EntityId,
    audio_path: PathBuf,
    service: LyricsService,
}

/// Builds the fixture with an empty instance list and optional embedded LRC.
async fn fixture(embedded: Option<&str>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(&dir.path().join("hearthsound.db"))
        .await
        .unwrap();
    MIGRATOR.run(database.writer()).await.unwrap();
    let database = Arc::new(database);
    let library = LibraryRepository::new(&database);

    let folder_root = dir.path().join("music");
    std::fs::create_dir_all(folder_root.join("artist")).unwrap();
    let folder = library
        .add_library_folder(&folder_root, None)
        .await
        .unwrap();
    let audio_path = folder_root.join("artist").join("01 - Song.flac");
    AudioFixture::new(AudioFormat::Flac)
        .seconds(1.0)
        .file_name("01 - Song.flac".to_owned())
        .write_into(&folder_root.join("artist"))
        .await
        .unwrap();
    if let Some(text) = embedded {
        let mut comments = VorbisComments::default();
        comments.insert("LYRICS".to_owned(), text.to_owned());
        comments
            .save_to_path(&audio_path, WriteOptions::default())
            .unwrap();
    }

    let mut input = TrackInput::new("Song", Availability::Local);
    input.display_artist = Some("Artist".to_owned());
    input.duration_ms = Some(227_000);
    let track = library.insert_track(&input, &[], &[]).await.unwrap();
    let meta = std::fs::metadata(&audio_path).unwrap();
    let mtime_ms = i64::try_from(
        meta.modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap();
    library
        .insert_media_file(&MediaFileInput {
            track_id: track,
            storage: StorageClass::Folder,
            folder_id: Some(folder.id),
            rel_path: "artist/01 - Song.flac".to_owned(),
            size: i64::try_from(meta.len()).unwrap(),
            mtime_ms,
            format: Some("flac".to_owned()),
            codec: Some("flac".to_owned()),
            bitrate_kbps: None,
            sample_rate: None,
            bit_depth: None,
            channels: None,
            duration_ms: Some(227_000),
            lossless: Some(true),
            quality_tier: None,
            replaygain: None,
            has_embedded_art: None,
            uploaded_by: None,
            acquisition_id: None,
        })
        .await
        .unwrap();

    let settings = Settings::load(
        database.readers().clone(),
        SettingsRegistry::builtin(),
        SettingSources::default(),
    )
    .await
    .unwrap();
    let service = LyricsService::new(
        Arc::clone(&database),
        settings,
        Arc::new(FakeInstances {
            entries: Vec::new(),
        }),
        StorageRoots::new(dir.path().join("library"), dir.path().join("cache")),
    );
    Fixture {
        dir,
        database,
        track,
        audio_path,
        service,
    }
}

/// Builds the service over the fixture's database with the given instances.
async fn service_with(
    fixture: &Fixture,
    entries: Vec<(String, String, Arc<FakeProvider>)>,
) -> LyricsService {
    let settings = Settings::load(
        fixture.database.readers().clone(),
        SettingsRegistry::builtin(),
        SettingSources::default(),
    )
    .await
    .unwrap();
    LyricsService::new(
        Arc::clone(&fixture.database),
        settings,
        Arc::new(FakeInstances { entries }),
        StorageRoots::new(
            fixture.dir.path().join("library"),
            fixture.dir.path().join("cache"),
        ),
    )
}

fn write_sidecar(fixture: &Fixture, name: &str, text: &str) -> PathBuf {
    let path = fixture.audio_path.with_extension(name);
    std::fs::write(&path, text).unwrap();
    path
}

fn sync_document(text: &str) -> LyricsDocument {
    LyricsDocument {
        format: LyricsFormat::Lrc,
        text: text.to_owned(),
        kind: LyricsKind::Main,
        language: Some("eng".to_owned()),
    }
}

#[tokio::test]
async fn sidecar_beats_embedded() {
    let fixture = fixture(Some("[00:01.00]Embedded line")).await;
    write_sidecar(&fixture, "lrc", "[00:01.00]Sidecar line");

    let lyrics = fixture
        .service
        .lyrics(fixture.track)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(lyrics.source, SourceKind::Sidecar);
    assert_eq!(lyrics.source_name, "01 - Song.lrc");
    assert_eq!(lyrics.documents[0].parsed.lines[0].text, "Sidecar line");
}

#[tokio::test]
async fn removing_the_sidecar_falls_back_to_embedded() {
    let fixture = fixture(Some("[00:01.00]Embedded line")).await;
    let sidecar = write_sidecar(&fixture, "lrc", "[00:01.00]Sidecar line");
    assert_eq!(
        fixture
            .service
            .lyrics(fixture.track)
            .await
            .unwrap()
            .unwrap()
            .source,
        SourceKind::Sidecar
    );

    std::fs::remove_file(sidecar).unwrap();
    let lyrics = fixture
        .service
        .lyrics(fixture.track)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(lyrics.source, SourceKind::Embedded);
    assert_eq!(lyrics.source_name, "embedded tags");
    assert_eq!(lyrics.documents[0].parsed.lines[0].text, "Embedded line");
}

#[tokio::test]
async fn a_synced_plugin_beats_plain_embedded_lyrics() {
    let fixture = fixture(Some("Plain embedded line")).await;
    let provider = FakeProvider::new(Behavior::Documents(vec![sync_document(
        "[00:01.00]Plugin line",
    )]));
    let service = service_with(
        &fixture,
        vec![("lrclib".to_owned(), "LRCLIB".to_owned(), provider.clone())],
    )
    .await;

    let lyrics = service.lyrics(fixture.track).await.unwrap().unwrap();

    assert_eq!(lyrics.source, SourceKind::Plugin);
    assert_eq!(lyrics.source_name, "LRCLIB");
    assert_eq!(lyrics.documents[0].parsed.lines[0].text, "Plugin line");
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn synced_embedded_lyrics_never_call_a_plugin() {
    let fixture = fixture(Some("[00:01.00]Embedded line")).await;
    let provider = FakeProvider::new(Behavior::Documents(vec![sync_document(
        "[00:01.00]Plugin line",
    )]));
    let service = service_with(
        &fixture,
        vec![("lrclib".to_owned(), "LRCLIB".to_owned(), provider.clone())],
    )
    .await;

    let lyrics = service.lyrics(fixture.track).await.unwrap().unwrap();

    assert_eq!(lyrics.source, SourceKind::Embedded);
    assert_eq!(provider.calls(), 0);
}

#[tokio::test]
async fn editing_the_sidecar_is_read_again() {
    let fixture = fixture(None).await;
    write_sidecar(&fixture, "lrc", "[00:01.00]First line");
    let first = fixture
        .service
        .lyrics(fixture.track)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.documents[0].parsed.lines[0].text, "First line");

    write_sidecar(&fixture, "lrc", "[00:01.00]Second, longer line");
    let second = fixture
        .service
        .lyrics(fixture.track)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        second.documents[0].parsed.lines[0].text,
        "Second, longer line"
    );
}

#[tokio::test]
async fn a_plugin_miss_is_cached_until_the_retry_window() {
    let fixture = fixture(None).await;
    let provider = FakeProvider::new(Behavior::None);
    let service = service_with(
        &fixture,
        vec![("lrclib".to_owned(), "LRCLIB".to_owned(), provider.clone())],
    )
    .await;

    assert!(service.lyrics(fixture.track).await.unwrap().is_none());
    assert!(service.lyrics(fixture.track).await.unwrap().is_none());
    assert_eq!(provider.calls(), 1, "the miss is cached");

    // Backdate the miss past the retry window.
    sqlx::query("UPDATE lyrics SET fetched_at = 0 WHERE source = 'plugin'")
        .execute(fixture.database.writer())
        .await
        .unwrap();
    provider.set(Behavior::Documents(vec![sync_document(
        "[00:02.00]Fresh line",
    )]));
    let lyrics = service.lyrics(fixture.track).await.unwrap().unwrap();
    assert_eq!(provider.calls(), 2, "the stale miss is asked again");
    assert_eq!(lyrics.source, SourceKind::Plugin);
    assert_eq!(lyrics.documents[0].parsed.lines[0].text, "Fresh line");
}

#[tokio::test]
async fn a_plugin_error_is_not_cached() {
    let fixture = fixture(None).await;
    let provider = FakeProvider::new(Behavior::Unavailable);
    let service = service_with(
        &fixture,
        vec![("lrclib".to_owned(), "LRCLIB".to_owned(), provider.clone())],
    )
    .await;

    assert!(service.lyrics(fixture.track).await.unwrap().is_none());
    assert!(service.lyrics(fixture.track).await.unwrap().is_none());
    assert_eq!(provider.calls(), 2, "a failed lookup is asked again");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM lyrics WHERE source = 'plugin'")
        .fetch_one(fixture.database.writer())
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn an_instrumental_answer_is_cached_and_returns_none() {
    let fixture = fixture(None).await;
    let provider = FakeProvider::new(Behavior::Instrumental);
    let service = service_with(
        &fixture,
        vec![("lrclib".to_owned(), "LRCLIB".to_owned(), provider.clone())],
    )
    .await;

    assert!(service.lyrics(fixture.track).await.unwrap().is_none());
    assert!(service.lyrics(fixture.track).await.unwrap().is_none());
    assert_eq!(provider.calls(), 1);
    let instrumental: i64 =
        sqlx::query_scalar("SELECT instrumental FROM lyrics WHERE source = 'plugin'")
            .fetch_one(fixture.database.writer())
            .await
            .unwrap();
    assert_eq!(instrumental, 1);
}

#[tokio::test]
async fn deleting_the_track_removes_its_lyrics_rows() {
    let fixture = fixture(None).await;
    write_sidecar(&fixture, "lrc", "[00:01.00]Sidecar line");
    assert!(
        fixture
            .service
            .lyrics(fixture.track)
            .await
            .unwrap()
            .is_some()
    );

    sqlx::query("DELETE FROM tracks WHERE id = ?")
        .bind(fixture.track.uuid().as_bytes().to_vec())
        .execute(fixture.database.writer())
        .await
        .unwrap();

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM lyrics")
        .fetch_one(fixture.database.writer())
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[tokio::test]
async fn a_track_can_be_found_by_title_and_artist() {
    let fixture = fixture(None).await;

    let found =
        hearthsound_lyrics::repo::track_by_title_artist(&fixture.database, "song", Some("ARTIST"))
            .await
            .unwrap();
    assert_eq!(found, Some(fixture.track));

    let missing = hearthsound_lyrics::repo::track_by_title_artist(
        &fixture.database,
        "song",
        Some("Someone else"),
    )
    .await
    .unwrap();
    assert_eq!(missing, None);
}

#[tokio::test]
async fn a_plain_plugin_document_is_parsed_as_plain_text() {
    let fixture = fixture(None).await;
    let provider = FakeProvider::new(Behavior::Documents(vec![LyricsDocument {
        format: LyricsFormat::Plain,
        text: "Verse one\n\nVerse two\n".to_owned(),
        kind: LyricsKind::Main,
        language: None,
    }]));
    let service = service_with(
        &fixture,
        vec![("lrclib".to_owned(), "LRCLIB".to_owned(), provider.clone())],
    )
    .await;

    let lyrics = service.lyrics(fixture.track).await.unwrap().unwrap();

    assert_eq!(lyrics.source, SourceKind::Plugin);
    let documents: &Vec<Document> = &lyrics.documents;
    assert!(!documents[0].parsed.synced);
    assert_eq!(documents[0].parsed.lines.len(), 3);
    assert!(documents[0].parsed.lines[1].text.is_empty());
}
