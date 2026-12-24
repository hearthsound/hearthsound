//! The lyrics service: resolves a track's lyrics from the three sources and
//! caches each source in the `lyrics` table.
//!
//! Sources are tried in the fixed order sidecar, embedded tags, lyrics-layer
//! instances. Selection is synced-first: the first source in that order with
//! synced main lyrics wins, and when none has synced lyrics the first source
//! with any lyrics wins.

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use hearthsound_config::keys;
use hearthsound_config::settings::Settings;
use hearthsound_core::providers::{LyricsDocument, LyricsFormat, LyricsKind, LyricsRequest};
use hearthsound_core::{EntityId, EntityKind, ProviderError, StorageClass};
use hearthsound_db::Database;
use hearthsound_library::external_ids;
use hearthsound_library::{LibraryRepository, StorageRoots};
use hearthsound_media::EmbeddedText;
use uuid::Uuid;

use crate::error::LyricsError;
use crate::instances::{LyricsInstance, LyricsInstances};
use crate::lrc;
use crate::model::{Document, SourceKind, TrackLyrics};
use crate::repo::{self, Row};

/// The largest sidecar `.lrc` file the service reads.
const MAX_SIDECAR_BYTES: u64 = 1024 * 1024;

/// The source display name of embedded tags.
const EMBEDDED_SOURCE_NAME: &str = "embedded tags";

/// Resolves and caches the lyrics of one track.
pub struct LyricsService {
    /// The open database; cache rows are read and written here.
    database: Arc<Database>,
    /// The library reads that find the track, its album and its preferred file.
    library: LibraryRepository,
    /// The live settings, read on every lookup.
    settings: Settings,
    /// The lyrics-layer instances to query when local sources do not have
    /// synced lyrics.
    instances: Arc<dyn LyricsInstances>,
    /// The storage roots the preferred file reads resolve against.
    roots: StorageRoots,
}

impl LyricsService {
    /// Builds the service.
    ///
    /// # Parameters
    ///
    /// - `database`: the open database.
    /// - `settings`: the live settings, read for the lookup deadline and the
    ///   retry window.
    /// - `instances`: the lyrics-layer instances in layer order.
    /// - `roots`: the managed storage roots.
    pub fn new(
        database: Arc<Database>,
        settings: Settings,
        instances: Arc<dyn LyricsInstances>,
        roots: StorageRoots,
    ) -> LyricsService {
        let library = LibraryRepository::new(&database);
        LyricsService {
            database,
            library,
            settings,
            instances,
            roots,
        }
    }

    /// Returns the lyrics of one track, from the winning source.
    ///
    /// # Parameters
    ///
    /// - `track`: the track's client id.
    ///
    /// # Returns
    ///
    /// The track's lyrics, or `None` when the track is unknown or no source
    /// has any lyrics.
    ///
    /// # Errors
    ///
    /// Returns [`LyricsError`] when the library, database or settings cannot be
    /// read.
    pub async fn lyrics(&self, track: EntityId) -> Result<Option<TrackLyrics>, LyricsError> {
        let track_id = track.uuid();
        let Some(track_row) = self.library.get_track(track).await? else {
            return Ok(None);
        };

        let album_title = match track_row.album_id {
            Some(album_id) => self
                .library
                .get_album(album_id)
                .await?
                .map(|album| album.title),
            None => None,
        };
        let mut artist_names: Vec<String> = self
            .library
            .list_track_artists(track)
            .await?
            .into_iter()
            .map(|artist| artist.name)
            .collect();
        if artist_names.is_empty()
            && let Some(display_artist) = &track_row.display_artist
        {
            artist_names.push(display_artist.clone());
        }
        let ids = {
            let mut conn = self.database.readers().acquire().await?;
            external_ids::ids_of(&mut conn, EntityKind::Track, track_id).await?
        };

        let media = self.library.preferred_media_file(track).await?;
        let audio_path = match &media {
            Some(file) => {
                let folder_path = match (file.storage, file.folder_id) {
                    (StorageClass::Folder, Some(folder_id)) => self
                        .library
                        .get_library_folder(folder_id)
                        .await?
                        .map(|folder| folder.path),
                    _ => None,
                };
                Some(file.absolute_path(folder_path.as_deref(), &self.roots))
            }
            None => None,
        };

        let sidecar = self.read_sidecar(track_id, audio_path.as_deref()).await?;
        if let Some(found) = &sidecar
            && has_synced(&found.documents)
        {
            return Ok(Some(self.serve(track, &track_row, found)));
        }

        let embedded = self
            .read_embedded(track_id, media.as_ref(), audio_path.as_deref())
            .await?;
        if let Some(found) = &embedded
            && has_synced(&found.documents)
        {
            return Ok(Some(self.serve(track, &track_row, found)));
        }

        let plugin = self
            .lookup_plugin(
                track,
                track_id,
                &track_row.title,
                &artist_names,
                &album_title,
                &track_row.duration_ms,
                &ids,
            )
            .await?;

        let mut candidates: Vec<&Found> = Vec::with_capacity(3);
        if let Some(found) = &sidecar {
            candidates.push(found);
        }
        if let Some(found) = &embedded {
            candidates.push(found);
        }
        if let Some(found) = &plugin {
            candidates.push(found);
        }
        if let Some(found) = candidates.iter().find(|found| has_synced(&found.documents)) {
            return Ok(Some(self.serve(track, &track_row, found)));
        }
        if let Some(found) = candidates.iter().find(|found| !found.documents.is_empty()) {
            return Ok(Some(self.serve(track, &track_row, found)));
        }
        tracing::debug!(target: "hearthsound::lyrics", track = %track, "no lyrics found");
        Ok(None)
    }

    /// Reads the sidecar `.lrc` file beside the audio file, when there is one.
    ///
    /// # Parameters
    ///
    /// - `track_id`: the track's raw UUID primary key.
    /// - `audio_path`: the preferred media file's absolute path, if any.
    ///
    /// # Returns
    ///
    /// The sidecar source, or `None` when no sidecar exists or it cannot be
    /// read.
    ///
    /// # Errors
    ///
    /// Returns [`LyricsError::Database`] when the cache cannot be read or
    /// written.
    async fn read_sidecar(
        &self,
        track_id: Uuid,
        audio_path: Option<&std::path::Path>,
    ) -> Result<Option<Found>, LyricsError> {
        let Some(audio_path) = audio_path else {
            return Ok(None);
        };
        for extension in ["lrc", "LRC"] {
            let candidate = audio_path.with_extension(extension);
            let Ok(meta) = tokio::fs::metadata(&candidate).await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if meta.len() > MAX_SIDECAR_BYTES {
                tracing::debug!(
                    target: "hearthsound::lyrics",
                    path = %candidate.display(),
                    size = meta.len(),
                    "lyrics sidecar is too large"
                );
                continue;
            }
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
                .unwrap_or(0);
            let fingerprint = format!("{}:{}", meta.len(), mtime_ms);
            let source_name = candidate
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let cached = repo::get(&self.database, track_id, SourceKind::Sidecar).await?;
            let (documents, cached_hit) = match cached {
                Some(row) if row.fingerprint == fingerprint => (row.documents, true),
                _ => {
                    let bytes = match tokio::fs::read(&candidate).await {
                        Ok(bytes) => bytes,
                        Err(error) => {
                            tracing::debug!(
                                target: "hearthsound::lyrics",
                                path = %candidate.display(),
                                error = %error,
                                "could not read lyrics sidecar"
                            );
                            continue;
                        }
                    };
                    let text = String::from_utf8_lossy(&bytes);
                    let documents = match lrc::parse_lrc(&text) {
                        Some(parsed) => vec![Document {
                            kind: LyricsKind::Main,
                            parsed,
                        }],
                        None => Vec::new(),
                    };
                    let row = Row {
                        source: SourceKind::Sidecar,
                        fingerprint: fingerprint.clone(),
                        source_name: source_name.clone(),
                        documents: documents.clone(),
                        instrumental: false,
                        fetched_at: now_millis(),
                    };
                    repo::put(&self.database, track_id, &row).await?;
                    (documents, false)
                }
            };
            return Ok(Some(Found {
                source: SourceKind::Sidecar,
                source_name,
                documents,
                instance: None,
                cached: cached_hit,
            }));
        }
        Ok(None)
    }

    /// Reads lyrics embedded in the audio file's tags, caching the result.
    ///
    /// # Parameters
    ///
    /// - `track_id`: the track's raw UUID primary key.
    /// - `media`: the track's preferred media file, if any.
    /// - `audio_path`: the preferred media file's absolute path, if any.
    ///
    /// # Returns
    ///
    /// The embedded source, or `None` when there is no preferred file.
    ///
    /// # Errors
    ///
    /// Returns [`LyricsError::Database`] when the cache cannot be read or
    /// written.
    async fn read_embedded(
        &self,
        track_id: Uuid,
        media: Option<&hearthsound_library::MediaFile>,
        audio_path: Option<&std::path::Path>,
    ) -> Result<Option<Found>, LyricsError> {
        let (Some(file), Some(audio_path)) = (media, audio_path) else {
            return Ok(None);
        };
        let fingerprint = format!("{}:{}:{}", file.id, file.size, file.mtime_ms);
        let cached = repo::get(&self.database, track_id, SourceKind::Embedded).await?;
        let (documents, cached_hit) = match cached {
            Some(row) if row.fingerprint == fingerprint => (row.documents, true),
            _ => {
                let embedded = hearthsound_media::read_lyrics(audio_path).await;
                let mut documents = Vec::new();
                for item in embedded {
                    let parsed = match item.text {
                        EmbeddedText::Synced(entries) => lrc::from_synced(&entries),
                        EmbeddedText::Text(text) => lrc::parse_lrc(&text),
                    };
                    if let Some(parsed) = parsed {
                        documents.push(Document {
                            kind: LyricsKind::Main,
                            parsed,
                        });
                    }
                }
                let row = Row {
                    source: SourceKind::Embedded,
                    fingerprint,
                    source_name: EMBEDDED_SOURCE_NAME.to_owned(),
                    documents: documents.clone(),
                    instrumental: false,
                    fetched_at: now_millis(),
                };
                repo::put(&self.database, track_id, &row).await?;
                (documents, false)
            }
        };
        Ok(Some(Found {
            source: SourceKind::Embedded,
            source_name: EMBEDDED_SOURCE_NAME.to_owned(),
            documents,
            instance: None,
            cached: cached_hit,
        }))
    }

    /// Queries the lyrics-layer instances, honoring a cached answer or miss.
    ///
    /// # Parameters
    ///
    /// - `track`: the track's client id, for logs.
    /// - `track_id`: the track's raw UUID primary key.
    /// - `title`: the track title.
    /// - `artists`: the artist names in credit order.
    /// - `album`: the album title, if any.
    /// - `duration_ms`: the track duration in milliseconds, if known.
    /// - `ids`: the track's external identifiers.
    ///
    /// # Returns
    ///
    /// The plugin source when an instance answered with documents, or `None`
    /// when no instance knew the track, answered instrumentally, or the lookup
    /// failed or timed out.
    ///
    /// # Errors
    ///
    /// Returns [`LyricsError`] when the cache, settings or a settings read
    /// fails.
    #[allow(clippy::too_many_arguments)]
    async fn lookup_plugin(
        &self,
        track: EntityId,
        track_id: Uuid,
        title: &str,
        artists: &[String],
        album: &Option<String>,
        duration_ms: &Option<i64>,
        ids: &[hearthsound_core::providers::ExternalId],
    ) -> Result<Option<Found>, LyricsError> {
        let instances = self.instances.lyrics_instances();
        if instances.is_empty() {
            return Ok(None);
        }
        let snapshot = self.settings.current();
        let timeout_ms = snapshot.get(keys::LYRICS_TIMEOUT_MS)?;
        let retry_hours = snapshot.get(keys::LYRICS_RETRY_AFTER_HOURS)?;
        let now = now_millis();

        if let Some(row) = repo::get(&self.database, track_id, SourceKind::Plugin).await? {
            let hit = !row.documents.is_empty() || row.instrumental;
            if hit
                && instances
                    .iter()
                    .any(|instance| instance.slug == row.fingerprint)
            {
                if row.documents.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(Found {
                    source: SourceKind::Plugin,
                    source_name: row.source_name,
                    documents: row.documents,
                    instance: Some(row.fingerprint),
                    cached: true,
                }));
            }
            if !hit {
                let retry_ms = retry_hours.saturating_mul(3_600_000);
                if now.saturating_sub(row.fetched_at) < retry_ms {
                    return Ok(None);
                }
            }
        }

        let request = LyricsRequest {
            title: title.to_owned(),
            artists: artists.to_vec(),
            album: album.clone(),
            duration_ms: duration_ms
                .and_then(|ms| u32::try_from(ms).ok())
                .filter(|ms| *ms > 0),
            ids: ids.to_vec(),
        };
        let timeout = Duration::from_millis(u64::try_from(timeout_ms).unwrap_or(5_000).max(1));
        match tokio::time::timeout(timeout, self.walk_instances(&instances, &request, track_id))
            .await
        {
            Ok(Ok(Some((slug, name, documents)))) => Ok(Some(Found {
                source: SourceKind::Plugin,
                source_name: name,
                documents,
                instance: Some(slug),
                cached: false,
            })),
            Ok(Ok(None)) => Ok(None),
            Ok(Err(error)) => Err(error),
            Err(_) => {
                tracing::warn!(
                    target: "hearthsound::lyrics",
                    track = %track,
                    timeout_ms,
                    "lyrics lookup timed out"
                );
                Ok(None)
            }
        }
    }

    /// Walks the instances in order until one answers with documents or marks
    /// the track instrumental; stores a miss when the walk was complete.
    ///
    /// # Parameters
    ///
    /// - `instances`: the instances in layer order.
    /// - `request`: the track lookup request.
    /// - `track_id`: the track's raw UUID primary key.
    ///
    /// # Returns
    ///
    /// `Some((slug, name, documents))` when an instance answered with
    /// documents; `None` when no instance answered or the answer was
    /// instrumental.
    ///
    /// # Errors
    ///
    /// Returns [`LyricsError`] when the cache write fails.
    async fn walk_instances(
        &self,
        instances: &[LyricsInstance],
        request: &LyricsRequest,
        track_id: Uuid,
    ) -> Result<Option<(String, String, Vec<Document>)>, LyricsError> {
        let mut complete = true;
        for instance in instances {
            match instance.provider.find_lyrics(request).await {
                Ok(Some(answer)) if !answer.documents.is_empty() || answer.instrumental => {
                    let documents: Vec<Document> = answer
                        .documents
                        .iter()
                        .filter_map(parse_plugin_document)
                        .collect();
                    let row = Row {
                        source: SourceKind::Plugin,
                        fingerprint: instance.slug.clone(),
                        source_name: instance.name.clone(),
                        documents: documents.clone(),
                        instrumental: answer.instrumental,
                        fetched_at: now_millis(),
                    };
                    repo::put(&self.database, track_id, &row).await?;
                    return Ok(Some((
                        instance.slug.clone(),
                        instance.name.clone(),
                        documents,
                    )));
                }
                Ok(Some(_)) | Ok(None) | Err(ProviderError::NotFound) => {}
                Err(error) => {
                    tracing::warn!(
                        target: "hearthsound::lyrics",
                        instance = %instance.slug,
                        error = %error,
                        "lyrics lookup failed"
                    );
                    complete = false;
                }
            }
        }
        if complete {
            let row = Row {
                source: SourceKind::Plugin,
                fingerprint: String::new(),
                source_name: String::new(),
                documents: Vec::new(),
                instrumental: false,
                fetched_at: now_millis(),
            };
            repo::put(&self.database, track_id, &row).await?;
        }
        Ok(None)
    }

    /// Builds the answer and logs the feature signal.
    ///
    /// # Parameters
    ///
    /// - `track`: the track's client id, for logs.
    /// - `track_row`: the track's row.
    /// - `found`: the winning source.
    ///
    /// # Returns
    ///
    /// The lyrics answer.
    fn serve(
        &self,
        track: EntityId,
        track_row: &hearthsound_library::Track,
        found: &Found,
    ) -> TrackLyrics {
        let synced = has_synced(&found.documents);
        if let Some(instance) = &found.instance {
            tracing::debug!(
                target: "hearthsound::lyrics",
                track = %track,
                source = found.source.as_str(),
                instance = %instance,
                cached = found.cached,
                synced,
                "lyrics served"
            );
        } else {
            tracing::debug!(
                target: "hearthsound::lyrics",
                track = %track,
                source = found.source.as_str(),
                cached = found.cached,
                synced,
                "lyrics served"
            );
        }
        TrackLyrics {
            source: found.source,
            source_name: found.source_name.clone(),
            display_title: track_row.title.clone(),
            display_artist: track_row.display_artist.clone(),
            documents: found.documents.clone(),
        }
    }
}

/// One source's documents and how they were resolved.
struct Found {
    /// The source kind.
    source: SourceKind,
    /// The source's display name.
    source_name: String,
    /// The parsed documents.
    documents: Vec<Document>,
    /// The plugin instance slug, for plugin sources.
    instance: Option<String>,
    /// Whether the answer came from the cache.
    cached: bool,
}

/// Reports whether any main document carries synced lines.
///
/// # Parameters
///
/// - `documents`: the documents to inspect.
///
/// # Returns
///
/// `true` when a main document is synced.
fn has_synced(documents: &[Document]) -> bool {
    documents
        .iter()
        .any(|document| document.kind == LyricsKind::Main && document.parsed.synced)
}

/// Parses one document a plugin returned.
///
/// # Parameters
///
/// - `document`: the plugin's document.
///
/// # Returns
///
/// The parsed document, or `None` when its format does not parse to usable
/// text.
fn parse_plugin_document(document: &LyricsDocument) -> Option<Document> {
    let parsed = match document.format {
        LyricsFormat::Lrc => lrc::parse_lrc(&document.text)?,
        LyricsFormat::Plain => lrc::parse_plain(&document.text)?,
    };
    Some(Document {
        kind: document.kind,
        parsed,
    })
}

/// Returns the current time in unix milliseconds.
fn now_millis() -> i64 {
    let nanos = time::OffsetDateTime::now_utc().unix_timestamp_nanos();
    i64::try_from(nanos / 1_000_000).unwrap_or(i64::MAX)
}
