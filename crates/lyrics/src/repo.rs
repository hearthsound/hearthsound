//! The `lyrics` table: cached documents per track and source.

use hearthsound_core::{EntityId, IdPrefix};
use hearthsound_db::Database;
use uuid::Uuid;

use crate::error::LyricsError;
use crate::model::{Document, SourceKind};

/// One cached row of the `lyrics` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The source the row describes.
    pub source: SourceKind,
    /// What the row was read from: a file fingerprint or a plugin instance slug.
    pub fingerprint: String,
    /// The source's display name.
    pub source_name: String,
    /// The parsed documents, empty when the source found none.
    pub documents: Vec<Document>,
    /// Whether the source answered that the track has no lyrics.
    pub instrumental: bool,
    /// When the row was written, in unix milliseconds.
    pub fetched_at: i64,
}

/// Reads one cached row.
///
/// # Parameters
///
/// - `database`: the open database.
/// - `track_id`: the track's raw UUID primary key.
/// - `source`: the source to read.
///
/// # Returns
///
/// The row, or `None` when nothing is cached for that track and source.
///
/// # Errors
///
/// Returns [`LyricsError::Database`] when the query fails and
/// [`LyricsError::Json`] when the stored documents cannot be decoded.
pub async fn get(
    database: &Database,
    track_id: Uuid,
    source: SourceKind,
) -> Result<Option<Row>, LyricsError> {
    let mut conn = database.readers().acquire().await?;
    let row = sqlx::query!(
        "SELECT fingerprint, source_name, documents, instrumental, fetched_at \
         FROM lyrics WHERE track_id = ? AND source = ?",
        track_id.as_bytes().to_vec(),
        source.as_str(),
    )
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        None => Ok(None),
        Some(row) => {
            let documents: Vec<Document> = serde_json::from_str(&row.documents)?;
            Ok(Some(Row {
                source,
                fingerprint: row.fingerprint,
                source_name: row.source_name,
                documents,
                instrumental: row.instrumental != 0,
                fetched_at: row.fetched_at,
            }))
        }
    }
}

/// Writes or replaces one cached row in its own short transaction.
///
/// # Parameters
///
/// - `database`: the open database.
/// - `track_id`: the track's raw UUID primary key.
/// - `row`: the row to store.
///
/// # Errors
///
/// Returns [`LyricsError::Database`] when the write fails.
pub async fn put(database: &Database, track_id: Uuid, row: &Row) -> Result<(), LyricsError> {
    let documents = serde_json::to_string(&row.documents)?;
    let mut tx = database.writer().begin().await?;
    sqlx::query!(
        "INSERT INTO lyrics (track_id, source, fingerprint, source_name, documents, instrumental, fetched_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (track_id, source) DO UPDATE SET \
           fingerprint = excluded.fingerprint, \
           source_name = excluded.source_name, \
           documents = excluded.documents, \
           instrumental = excluded.instrumental, \
           fetched_at = excluded.fetched_at",
        track_id.as_bytes().to_vec(),
        row.source.as_str(),
        row.fingerprint.as_str(),
        row.source_name.as_str(),
        documents.as_str(),
        i64::from(row.instrumental),
        row.fetched_at,
    )
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

/// Finds a track by its exact title and artist, ignoring case.
///
/// The match prefers a track that has a stored media file, then the oldest row,
/// so a track with nothing to play does not shadow one that can.
///
/// # Parameters
///
/// - `database`: the open database.
/// - `title`: the track title.
/// - `artist`: the display artist, or `None` to match any artist.
///
/// # Returns
///
/// The matching track's client id, or `None` when no track matches.
///
/// # Errors
///
/// Returns [`LyricsError::Database`] when the query fails and
/// [`LyricsError::Id`] when a stored id is not a valid UUID.
pub async fn track_by_title_artist(
    database: &Database,
    title: &str,
    artist: Option<&str>,
) -> Result<Option<EntityId>, LyricsError> {
    let mut conn = database.readers().acquire().await?;
    let id: Option<Vec<u8>> = sqlx::query_scalar!(
        "SELECT id FROM tracks \
         WHERE title = ? COLLATE NOCASE \
           AND (? IS NULL OR display_artist = ? COLLATE NOCASE) \
         ORDER BY EXISTS (SELECT 1 FROM media_files m WHERE m.track_id = tracks.id) DESC, \
                  created_at ASC \
         LIMIT 1",
        title,
        artist,
        artist,
    )
    .fetch_optional(&mut *conn)
    .await?;
    match id {
        None => Ok(None),
        Some(bytes) => {
            let uuid = Uuid::from_slice(&bytes)?;
            Ok(Some(EntityId::from_uuid(IdPrefix::Track, uuid)))
        }
    }
}
