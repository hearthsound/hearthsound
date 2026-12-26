//! Radio sessions: discovery-backed stations that keep playing similar music.
//!
//! A session starts from a track, artist, album, playlist, genre or ended queue.
//! It builds a scored candidate pool from the discovery layer, then serves
//! tracks one batch at a time while filtering dislikes, recent plays, duplicates
//! and repeated artists. Selection is library-neutral: whether a track is
//! already stored or remote never changes its score or its place in the order.

mod pool;
mod seed;
mod select;
mod source;
mod stations;
mod store;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use hearthsound_catalog::CatalogError;
use hearthsound_core::EntityKind;
use hearthsound_core::providers::SuggestedTrack;
use hearthsound_db::Database;
use hearthsound_library::LibraryError;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::now_millis;
use crate::radio::pool::{Candidate, CandidateState, ServedRow};
use crate::radio::store::SessionRow;

pub use crate::radio::seed::genre_display;
pub use crate::radio::source::RadioSource;
pub use crate::radio::stations::{RadioStation, StationSeed};

/// Tracks served when a station starts and no count is given.
pub const START_BATCH: u32 = 5;
/// Tracks served by a refill when no count is given.
pub const DEFAULT_BATCH: u32 = 10;
/// Most tracks one call may request.
pub const MAX_BATCH: u32 = 25;
/// Most tracks a queue seed may carry.
pub const MAX_QUEUE_SEEDS: usize = 25;
/// How many tracks a playlist, album or queue vibe uses as seeds.
pub const VIBE_SEEDS: u32 = 8;
/// How many recent distinct plays are excluded.
pub const RECENT_PLAYS_EXCLUDED: usize = 50;
/// Largest persisted initial candidate pool.
pub const POOL_MAX: usize = 400;
/// Open-candidate count below which one drift expansion runs.
pub const DRIFT_THRESHOLD: usize = 30;
/// How many recent served tracks feed one drift expansion.
pub const DRIFT_SEEDS: u32 = 5;
/// Most suggestions one drift seed requests.
pub const DRIFT_LIMIT: u32 = 30;
/// Weight of one drift suggestion list.
pub(crate) const DRIFT_WEIGHT: f32 = 0.7;
/// Score jitter range around one.
pub const SCORE_JITTER: f32 = 0.15;
/// Session lifetime in milliseconds.
pub const SESSION_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Most sessions kept per listener.
pub const SESSIONS_PER_USER: usize = 20;
/// Most client excluded ids one call reads.
pub const EXCLUDE_MAX: usize = 1000;
/// Plays needed before an artist or genre gets a station.
pub const MIN_STATION_PLAYS: usize = 3;
/// Most stations Recommended Stations returns.
pub const MAX_STATIONS: usize = 24;
/// Genre names that never become stations.
pub const GENRE_STOPLIST: [&str; 5] = ["unknown", "other", "misc", "none", "genre"];

/// How a radio station was seeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RadioSeed {
    /// A track seed; the track itself plays first.
    Track(Uuid),
    /// An artist seed.
    Artist(Uuid),
    /// An album seed; the album's tracks form the vibe and are excluded.
    Album(Uuid),
    /// A playlist seed; the playlist's tracks form the vibe and are excluded.
    Playlist(Uuid),
    /// A genre seed, carrying the genre or tag name.
    Genre(String),
    /// An ended queue used for autoplay.
    Queue(Vec<Uuid>),
}

/// The kind stored with a radio session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RadioSeedKind {
    /// A track seed.
    Track,
    /// An artist seed.
    Artist,
    /// An album seed.
    Album,
    /// A playlist seed.
    Playlist,
    /// A genre seed.
    Genre,
    /// A queue seed.
    Queue,
}

impl RadioSeedKind {
    /// Returns the stored literal of the kind.
    pub fn as_str(self) -> &'static str {
        match self {
            RadioSeedKind::Track => "track",
            RadioSeedKind::Artist => "artist",
            RadioSeedKind::Album => "album",
            RadioSeedKind::Playlist => "playlist",
            RadioSeedKind::Genre => "genre",
            RadioSeedKind::Queue => "queue",
        }
    }

    /// Parses a stored literal into a seed kind.
    ///
    /// # Parameters
    ///
    /// - `value`: the stored literal.
    ///
    /// # Returns
    ///
    /// The kind, or `None` when the literal is unknown.
    pub fn parse(value: &str) -> Option<RadioSeedKind> {
        match value {
            "track" => Some(RadioSeedKind::Track),
            "artist" => Some(RadioSeedKind::Artist),
            "album" => Some(RadioSeedKind::Album),
            "playlist" => Some(RadioSeedKind::Playlist),
            "genre" => Some(RadioSeedKind::Genre),
            "queue" => Some(RadioSeedKind::Queue),
            _ => None,
        }
    }
}

/// Selection options for one radio call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RadioOptions {
    /// How many songs must play before the same artist returns.
    pub artist_spacing: u32,
}

impl Default for RadioOptions {
    fn default() -> Self {
        RadioOptions { artist_spacing: 4 }
    }
}

/// A started radio session and its first tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioStart {
    /// The session id.
    pub session: Uuid,
    /// The seed kind.
    pub kind: RadioSeedKind,
    /// The station title.
    pub title: String,
    /// The seed reference.
    pub seed_ref: String,
    /// The first served tracks, in order.
    pub tracks: Vec<Uuid>,
}

/// An error from the radio engine.
#[derive(Debug, thiserror::Error)]
pub enum RadioError {
    /// The seed or session row does not exist, belongs to another listener or
    /// has expired.
    #[error("radio seed or session was not found")]
    NotFound,
    /// The request is malformed, for example an empty genre or an unusable
    /// queue.
    #[error("invalid radio request: {0}")]
    Invalid(String),
    /// No discovery answer produced a playable track.
    #[error("no similar music was found for this radio")]
    Empty,
    /// The database rejected a read or a write.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    /// The catalog or discovery layer refused a lookup.
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    /// The library layer refused a read.
    #[error(transparent)]
    Library(#[from] LibraryError),
    /// Stored radio state could not be decoded.
    #[error("corrupt radio state: {0}")]
    Corrupt(String),
}

/// Maps an activity error to the radio error vocabulary.
///
/// # Parameters
///
/// - `error`: the activity error to map.
///
/// # Returns
///
/// The equivalent radio error.
pub(crate) fn map_activity_error(error: crate::ActivityError) -> RadioError {
    match error {
        crate::ActivityError::Database(error) => RadioError::Database(error),
        crate::ActivityError::CorruptId(error) => RadioError::Corrupt(error.to_string()),
        other => RadioError::Corrupt(other.to_string()),
    }
}

/// The radio engine over a database and a discovery source.
pub struct RadioService {
    database: Arc<Database>,
    source: Arc<dyn RadioSource>,
    writer: SqlitePool,
    locks: Mutex<HashMap<Uuid, Weak<tokio::sync::Mutex<()>>>>,
}

impl RadioService {
    /// Builds the radio service.
    ///
    /// # Parameters
    ///
    /// - `database`: the open database.
    /// - `source`: the discovery source stations are built from.
    pub fn new(database: Arc<Database>, source: Arc<dyn RadioSource>) -> RadioService {
        let writer = database.writer().clone();
        RadioService {
            database,
            source,
            writer,
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the per-session lock, pruning dead weak entries.
    fn session_lock(&self, session: Uuid) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(&session).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(session, Arc::downgrade(&lock));
        lock
    }

    /// Starts a radio station.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `seed`: the station seed.
    /// - `exclude`: track ids the client excludes.
    /// - `count`: tracks to serve, default [`START_BATCH`].
    /// - `options`: selection options.
    ///
    /// # Returns
    ///
    /// The session id, title and first served tracks.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::Empty`] when no discovery instance exists or no
    /// track could be served, [`RadioError::NotFound`] for a missing seed, and
    /// [`RadioError::Invalid`] for a bad seed.
    pub async fn start(
        &self,
        user: Uuid,
        seed: RadioSeed,
        exclude: &[Uuid],
        count: Option<u32>,
        options: RadioOptions,
    ) -> Result<RadioStart, RadioError> {
        if !self.source.available() {
            return Err(RadioError::Empty);
        }
        let count = count.unwrap_or(START_BATCH).clamp(1, MAX_BATCH) as usize;
        let now = now_millis();
        let session = Uuid::now_v7();
        let seed_data = {
            let mut connection = self.database.readers().acquire().await?;
            seed::read(&mut connection, user, seed).await?
        };
        let exclusions = pool::exclusions(
            self.database.as_ref(),
            user,
            exclude,
            &[],
            seed_data.kind,
            &seed_data.seed_ref,
            &seed_data.excluded_tracks,
        )
        .await?;
        let mut pool = pool::build(
            self.source.as_ref(),
            self.database.as_ref(),
            user,
            session,
            &seed_data,
            &exclusions,
            now,
        )
        .await?;
        {
            let mut tx = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
            store::insert_session(
                &mut tx,
                session,
                user,
                seed_data.kind,
                &seed_data.seed_ref,
                &seed_data.title,
                &pool,
                now,
            )
            .await?;
            store::prune_sessions(&mut tx, user, now - SESSION_TTL_MS).await?;
            tx.commit().await?;
        }

        let mut expanded = Vec::new();
        let mut history: Vec<Vec<String>> = Vec::new();
        let mut served_history: Vec<ServedRow> = Vec::new();
        let mut served_rows: Vec<ServedRow> = Vec::new();
        if let Some(seed_track) = &seed_data.seed_track {
            let row = ServedRow {
                track_id: seed_track.id,
                dedupe_key: seed_track.dedupe_key.clone(),
                artist_keys: seed_track.artist_keys.clone(),
            };
            history.push(row.artist_keys.clone());
            served_history.push(row.clone());
            served_rows.push(row);
        }
        let remaining = count.saturating_sub(served_rows.len()) as u32;
        if remaining > 0 {
            let selected = self
                .select_batch(
                    user,
                    session,
                    &mut pool,
                    &mut expanded,
                    &mut history,
                    &mut served_history,
                    &exclusions,
                    remaining,
                    options.artist_spacing,
                    now,
                )
                .await?;
            served_rows.extend(selected);
        }
        if served_rows.is_empty() {
            let mut tx = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
            store::delete_session(&mut tx, session).await?;
            tx.commit().await?;
            return Err(RadioError::Empty);
        }
        {
            let mut tx = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
            store::persist_selection(&mut tx, session, &served_rows, 0, &pool, &expanded, now)
                .await?;
            tx.commit().await?;
        }
        Ok(RadioStart {
            session,
            kind: seed_data.kind,
            title: seed_data.title,
            seed_ref: seed_data.seed_ref,
            tracks: served_rows.into_iter().map(|row| row.track_id).collect(),
        })
    }

    /// Serves the next batch of an existing station.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `session`: the session id.
    /// - `exclude`: track ids the client excludes.
    /// - `count`: tracks to serve, default [`DEFAULT_BATCH`].
    /// - `options`: selection options.
    ///
    /// # Returns
    ///
    /// The next tracks; an empty list means the station is exhausted.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::NotFound`] when the session is missing, foreign or
    /// expired.
    pub async fn next(
        &self,
        user: Uuid,
        session: Uuid,
        exclude: &[Uuid],
        count: Option<u32>,
        options: RadioOptions,
    ) -> Result<Vec<Uuid>, RadioError> {
        let count = count.unwrap_or(DEFAULT_BATCH).clamp(1, MAX_BATCH);
        let lock = self.session_lock(session);
        let _guard = lock.lock().await;
        let now = now_millis();
        let loaded = {
            let mut connection = self.database.readers().acquire().await?;
            store::load_session(&mut connection, user, session, now).await?
        };
        let SessionRow {
            kind,
            seed_ref,
            pool,
            expanded,
            ..
        } = loaded.row;
        let mut pool = pool;
        let mut expanded = expanded;
        let exclusions = pool::exclusions(
            self.database.as_ref(),
            user,
            exclude,
            &loaded.served,
            kind,
            &seed_ref,
            &[],
        )
        .await?;
        let mut served_history = loaded.served;
        let mut history: Vec<Vec<String>> = served_history
            .iter()
            .map(|row| row.artist_keys.clone())
            .collect();
        let selected = self
            .select_batch(
                user,
                session,
                &mut pool,
                &mut expanded,
                &mut history,
                &mut served_history,
                &exclusions,
                count,
                options.artist_spacing,
                now,
            )
            .await?;
        let start_position = {
            let mut connection = self.database.readers().acquire().await?;
            store::next_position(&mut connection, session).await?
        };
        {
            let mut tx = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
            store::persist_selection(
                &mut tx,
                session,
                &selected,
                start_position,
                &pool,
                &expanded,
                now,
            )
            .await?;
            tx.commit().await?;
        }
        Ok(selected.into_iter().map(|row| row.track_id).collect())
    }

    /// Serves a radio list for a seed without persisting a session.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `seed`: the station seed.
    /// - `count`: tracks to return.
    /// - `options`: selection options.
    ///
    /// # Returns
    ///
    /// Up to `count` tracks in station order.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::Empty`] when nothing could be served.
    pub async fn preview(
        &self,
        user: Uuid,
        seed: RadioSeed,
        count: u32,
        options: RadioOptions,
    ) -> Result<Vec<Uuid>, RadioError> {
        if !self.source.available() {
            return Err(RadioError::Empty);
        }
        let now = now_millis();
        let session = Uuid::now_v7();
        let seed_data = {
            let mut connection = self.database.readers().acquire().await?;
            seed::read(&mut connection, user, seed).await?
        };
        let exclusions = pool::exclusions(
            self.database.as_ref(),
            user,
            &[],
            &[],
            seed_data.kind,
            &seed_data.seed_ref,
            &seed_data.excluded_tracks,
        )
        .await?;
        let mut pool = pool::build(
            self.source.as_ref(),
            self.database.as_ref(),
            user,
            session,
            &seed_data,
            &exclusions,
            now,
        )
        .await?;
        let mut expanded = Vec::new();
        let mut history: Vec<Vec<String>> = Vec::new();
        let mut served_history: Vec<ServedRow> = Vec::new();
        let mut rows: Vec<ServedRow> = Vec::new();
        if let Some(seed_track) = &seed_data.seed_track {
            let row = ServedRow {
                track_id: seed_track.id,
                dedupe_key: seed_track.dedupe_key.clone(),
                artist_keys: seed_track.artist_keys.clone(),
            };
            history.push(row.artist_keys.clone());
            served_history.push(row.clone());
            rows.push(row);
        }
        let remaining = (count as usize).saturating_sub(rows.len()) as u32;
        if remaining > 0 {
            let selected = self
                .select_batch(
                    user,
                    session,
                    &mut pool,
                    &mut expanded,
                    &mut history,
                    &mut served_history,
                    &exclusions,
                    remaining,
                    options.artist_spacing,
                    now,
                )
                .await?;
            rows.extend(selected);
        }
        if rows.is_empty() {
            return Err(RadioError::Empty);
        }
        Ok(rows.into_iter().map(|row| row.track_id).collect())
    }

    /// Selects and resolves up to `count` tracks from a pool.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `session`: the session id, for drift jitter.
    /// - `pool`: the mutable candidate pool.
    /// - `expanded`: drift keys already expanded.
    /// - `history`: artist keys of served tracks, oldest first.
    /// - `served_history`: served rows for drift seeding.
    /// - `exclusions`: the call's exclusions.
    /// - `count`: tracks to serve.
    /// - `spacing`: artist spacing.
    /// - `now`: the current time in unix milliseconds.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError`] when a read or lookup fails.
    #[allow(clippy::too_many_arguments)]
    async fn select_batch(
        &self,
        user: Uuid,
        session: Uuid,
        pool: &mut Vec<Candidate>,
        expanded: &mut Vec<String>,
        history: &mut Vec<Vec<String>>,
        served_history: &mut Vec<ServedRow>,
        exclusions: &pool::Exclusions,
        count: u32,
        spacing: u32,
        now: i64,
    ) -> Result<Vec<ServedRow>, RadioError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut index: HashMap<String, usize> = pool
            .iter()
            .enumerate()
            .map(|(position, candidate)| (candidate.key.clone(), position))
            .collect();
        let mut chosen: HashSet<Uuid> = HashSet::new();
        let mut output = Vec::new();
        let mut attempts = 0_u32;
        let max_attempts = count.saturating_mul(3);
        let mut drifted = false;
        while output.len() < count as usize && attempts < max_attempts {
            let open = pool
                .iter()
                .filter(|candidate| candidate.state == CandidateState::Open)
                .count();
            if open < DRIFT_THRESHOLD && !drifted {
                drifted = true;
                pool::expand_drift(
                    &pool::DriftContext {
                        database: self.database.as_ref(),
                        source: self.source.as_ref(),
                        user,
                        session,
                        served: served_history,
                        exclusions,
                    },
                    expanded,
                    pool,
                    &mut index,
                )
                .await?;
            }
            let Some(position) = select::pick(pool, history, spacing) else {
                break;
            };
            attempts += 1;
            let suggestion = {
                let candidate = &pool[position];
                SuggestedTrack {
                    title: candidate.title.clone(),
                    artists: candidate.artists.clone(),
                    album: candidate.album.clone(),
                    duration_ms: candidate.duration_ms,
                    ids: candidate.ids.clone(),
                    score: None,
                }
            };
            let key = pool[position].key.clone();
            let keys = pool[position].artist_keys.clone();
            let track_id = match self.source.resolve_track(&suggestion).await {
                Ok(Some(entity)) => entity.uuid(),
                Ok(None) => {
                    pool[position].state = CandidateState::Dropped;
                    continue;
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        %user,
                        "a radio candidate could not be resolved"
                    );
                    pool[position].state = CandidateState::Dropped;
                    continue;
                }
            };
            if exclusions.ids.contains(&track_id) || chosen.contains(&track_id) {
                pool[position].state = CandidateState::Dropped;
                continue;
            }
            if !self.track_allowed(user, track_id, now).await? {
                pool[position].state = CandidateState::Dropped;
                continue;
            }
            pool[position].state = CandidateState::Served;
            pool[position].track = Some(track_id);
            chosen.insert(track_id);
            let row = ServedRow {
                track_id,
                dedupe_key: key,
                artist_keys: keys.clone(),
            };
            history.push(keys);
            served_history.push(row.clone());
            output.push(row);
        }
        Ok(output)
    }

    /// Reports whether a resolved track may be served.
    async fn track_allowed(
        &self,
        user: Uuid,
        track_id: Uuid,
        now: i64,
    ) -> Result<bool, RadioError> {
        let mut connection = self.database.readers().acquire().await?;
        let row: Option<(String, Option<i64>, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT availability, unavailable_until, album_id FROM tracks WHERE id = ?",
        )
        .bind(track_id.as_bytes().as_slice())
        .fetch_optional(&mut *connection)
        .await?;
        let Some((availability, unavailable_until, album_id)) = row else {
            return Ok(false);
        };
        if availability == "unavailable" && unavailable_until.is_some_and(|until| until > now) {
            return Ok(false);
        }
        let disliked_track =
            crate::disliked_ids(&mut connection, user, EntityKind::Track, &[track_id])
                .await
                .map_err(map_activity_error)?;
        if disliked_track.contains(&track_id) {
            return Ok(false);
        }
        if let Some(bytes) = album_id {
            let album = seed::decode_blob(&bytes)?;
            let disliked_album =
                crate::disliked_ids(&mut connection, user, EntityKind::Album, &[album])
                    .await
                    .map_err(map_activity_error)?;
            if disliked_album.contains(&album) {
                return Ok(false);
            }
        }
        let artist_blobs: Vec<Vec<u8>> = sqlx::query_scalar(
            "SELECT artist_id FROM track_artists WHERE track_id = ? ORDER BY position",
        )
        .bind(track_id.as_bytes().as_slice())
        .fetch_all(&mut *connection)
        .await?;
        let mut artist_ids = Vec::with_capacity(artist_blobs.len());
        for bytes in artist_blobs {
            artist_ids.push(seed::decode_blob(&bytes)?);
        }
        if !artist_ids.is_empty() {
            let disliked_artists =
                crate::disliked_ids(&mut connection, user, EntityKind::Artist, &artist_ids)
                    .await
                    .map_err(map_activity_error)?;
            if artist_ids
                .iter()
                .any(|artist| disliked_artists.contains(artist))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Lists the listener's Recommended Stations.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `now`: the current time in unix milliseconds.
    /// - `window_days`: days of plays that count.
    /// - `limit`: maximum stations, clamped to [`MAX_STATIONS`].
    ///
    /// # Returns
    ///
    /// Interleaved artist and genre stations.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError`] when a read fails.
    pub async fn stations(
        &self,
        user: Uuid,
        now: i64,
        window_days: i64,
        limit: u32,
    ) -> Result<Vec<RadioStation>, RadioError> {
        let mut connection = self.database.readers().acquire().await?;
        stations::stations(&mut connection, user, now, window_days, limit).await
    }
}
