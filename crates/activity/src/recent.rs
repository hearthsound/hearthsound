//! The `recent_items` table: what each listener chose to play.
//!
//! A recent item names what a listener picked - an album, an artist, a
//! playlist or a radio station - and when they last picked it. It is not a play:
//! plays stay in `plays` and keep feeding scrobbles, play counts and the
//! discovery inputs, while this table only decides what Recently Played shows.
//! Each listener keeps the newest [`RECENT_ITEMS_MAX`] items; a later pick of
//! the same item moves it to the front.
//!
//! [`RecentItems::record`] is the only writer. [`RecentItems::record_track_album`]
//! records the album of a track for a surface that cannot name what it plays,
//! such as a third-party Subsonic client; the caller decides when that applies.

use hearthsound_db::Database;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::error::ActivityError;
use crate::radio::StationSeed;

/// How many recent items each listener keeps.
pub const RECENT_ITEMS_MAX: i64 = 200;

/// One item a listener chose to play.
///
/// # Examples
///
/// ```
/// use uuid::Uuid;
///
/// use hearthsound_activity::RecentItem;
///
/// let album = RecentItem::Album(Uuid::now_v7());
/// assert!(matches!(album, RecentItem::Album(_)));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecentItem {
    /// An album the listener picked.
    Album(Uuid),
    /// An artist the listener picked.
    Artist(Uuid),
    /// A playlist the listener picked.
    Playlist(Uuid),
    /// A radio station the listener started, with the seed it started from.
    Station(StationSeed),
}

impl RecentItem {
    /// Returns the stored kind literal and reference bytes of this item.
    ///
    /// # Returns
    ///
    /// The `kind` column literal and the `ref` column bytes: the 16-byte row id
    /// for an entity or a station seeded by one, and the UTF-8 folded genre
    /// name for a genre station.
    fn key(&self) -> (&'static str, Vec<u8>) {
        match self {
            RecentItem::Album(id) => ("album", id.as_bytes().to_vec()),
            RecentItem::Artist(id) => ("artist", id.as_bytes().to_vec()),
            RecentItem::Playlist(id) => ("playlist", id.as_bytes().to_vec()),
            RecentItem::Station(seed) => match seed {
                StationSeed::Track(id) => ("track-station", id.as_bytes().to_vec()),
                StationSeed::Artist(id) => ("artist-station", id.as_bytes().to_vec()),
                StationSeed::Album(id) => ("album-station", id.as_bytes().to_vec()),
                StationSeed::Playlist(id) => ("playlist-station", id.as_bytes().to_vec()),
                StationSeed::Genre(name) => ("genre-station", name.as_bytes().to_vec()),
            },
        }
    }

    /// Decodes one stored row.
    ///
    /// # Parameters
    ///
    /// - `kind`: the stored `kind` literal.
    /// - `reference`: the stored `ref` bytes.
    ///
    /// # Returns
    ///
    /// The item the row names.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError::CorruptId`] when an id reference is not 16
    /// bytes and [`ActivityError::CorruptRecent`] when the kind is unknown or
    /// the genre reference is not UTF-8.
    fn decode(kind: &str, reference: &[u8]) -> Result<RecentItem, ActivityError> {
        let uuid = |bytes: &[u8]| -> Result<Uuid, ActivityError> {
            Uuid::from_slice(bytes).map_err(ActivityError::from)
        };
        match kind {
            "album" => Ok(RecentItem::Album(uuid(reference)?)),
            "artist" => Ok(RecentItem::Artist(uuid(reference)?)),
            "playlist" => Ok(RecentItem::Playlist(uuid(reference)?)),
            "track-station" => Ok(RecentItem::Station(StationSeed::Track(uuid(reference)?))),
            "artist-station" => Ok(RecentItem::Station(StationSeed::Artist(uuid(reference)?))),
            "album-station" => Ok(RecentItem::Station(StationSeed::Album(uuid(reference)?))),
            "playlist-station" => Ok(RecentItem::Station(StationSeed::Playlist(uuid(reference)?))),
            "genre-station" => Ok(RecentItem::Station(StationSeed::Genre(
                String::from_utf8(reference.to_vec())
                    .map_err(|_| ActivityError::CorruptRecent(kind.to_owned()))?,
            ))),
            other => Err(ActivityError::CorruptRecent(other.to_owned())),
        }
    }
}

/// The `recent_items` table.
///
/// Cloning is cheap: every clone shares the same two pools.
///
/// # Examples
///
/// ```no_run
/// # async fn example(db: &hearthsound_db::Database) {
/// let recent = hearthsound_activity::RecentItems::new(db);
/// # let _ = recent;
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct RecentItems {
    /// The writer pool every mutation goes through.
    writer: SqlitePool,
    /// The reader pool every query goes through.
    readers: SqlitePool,
}

impl RecentItems {
    /// Builds the repository over a database.
    ///
    /// # Parameters
    ///
    /// - `db`: the open database; its writer and reader pools are borrowed, not
    ///   taken.
    ///
    /// # Returns
    ///
    /// The repository.
    pub fn new(db: &Database) -> RecentItems {
        RecentItems {
            writer: db.writer().clone(),
            readers: db.readers().clone(),
        }
    }

    /// Records that a listener chose an item, keeping the newest
    /// [`RECENT_ITEMS_MAX`] items in one transaction.
    ///
    /// Recording an item the listener already has moves it to `at` when that is
    /// later than its stored time, and leaves it where it is otherwise. After
    /// the write, the listener's rows older than the newest
    /// [`RECENT_ITEMS_MAX`] are deleted.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `item`: the item they chose.
    /// - `at`: when they chose it, in unix milliseconds.
    ///
    /// # Returns
    ///
    /// Nothing; the write is committed when this returns `Ok`.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError::Database`] when the transaction fails.
    pub async fn record(
        &self,
        user: Uuid,
        item: &RecentItem,
        at: i64,
    ) -> Result<(), ActivityError> {
        let (kind, reference) = item.key();
        let mut tx = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
        sqlx::query(
            "INSERT INTO recent_items (user_id, kind, ref, played_at) VALUES (?, ?, ?, ?) \
             ON CONFLICT (user_id, kind, ref) \
             DO UPDATE SET played_at = MAX(played_at, excluded.played_at)",
        )
        .bind(user.as_bytes().as_slice())
        .bind(kind)
        .bind(reference)
        .bind(at)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "DELETE FROM recent_items WHERE user_id = ? AND rowid NOT IN ( \
                 SELECT rowid FROM recent_items WHERE user_id = ? \
                 ORDER BY played_at DESC, kind, ref LIMIT ?)",
        )
        .bind(user.as_bytes().as_slice())
        .bind(user.as_bytes().as_slice())
        .bind(RECENT_ITEMS_MAX)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Records the album of a track, when the track has one.
    ///
    /// This is for surfaces that cannot name what the listener chose, such as
    /// a third-party Subsonic client reporting a play. A track with no album,
    /// or a track id that has no row, records nothing.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `track`: the track's row id.
    /// - `at`: when the play happened, in unix milliseconds.
    ///
    /// # Returns
    ///
    /// Nothing; an album without a row records nothing.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError::Database`] when a read or the write fails and
    /// [`ActivityError::CorruptId`] when the stored album id is not a UUID.
    pub async fn record_track_album(
        &self,
        user: Uuid,
        track: Uuid,
        at: i64,
    ) -> Result<(), ActivityError> {
        let album: Option<Option<Vec<u8>>> =
            sqlx::query_scalar("SELECT album_id FROM tracks WHERE id = ?")
                .bind(track.as_bytes().as_slice())
                .fetch_optional(&mut *self.readers.acquire().await?)
                .await?;
        let Some(Some(bytes)) = album else {
            return Ok(());
        };
        let id = Uuid::from_slice(&bytes)?;
        self.record(user, &RecentItem::Album(id), at).await
    }

    /// Lists a listener's recent items, newest first.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `limit`: the most items to return.
    ///
    /// # Returns
    ///
    /// Up to `limit` items with the time each was last picked, ordered by
    /// `played_at DESC, kind, ref`.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError::Database`] when the read fails,
    /// [`ActivityError::CorruptId`] when an id reference is not 16 bytes and
    /// [`ActivityError::CorruptRecent`] when a stored row cannot be decoded.
    pub async fn list(
        &self,
        user: Uuid,
        limit: u32,
    ) -> Result<Vec<(RecentItem, i64)>, ActivityError> {
        let mut conn = self.readers.acquire().await?;
        let rows: Vec<(String, Vec<u8>, i64)> = sqlx::query_as(
            "SELECT kind, ref, played_at FROM recent_items WHERE user_id = ? \
             ORDER BY played_at DESC, kind, ref LIMIT ?",
        )
        .bind(user.as_bytes().as_slice())
        .bind(i64::from(limit))
        .fetch_all(&mut *conn)
        .await?;
        let mut items = Vec::with_capacity(rows.len());
        for (kind, reference, played_at) in rows {
            items.push((RecentItem::decode(&kind, &reference)?, played_at));
        }
        Ok(items)
    }
}
