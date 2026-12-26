//! Radio sessions: discovery-backed stations that keep playing similar music.
//!
//! A session starts from a track, artist, album, playlist, genre or ended queue.
//! Every station is seeded from songs: each seed song asks every discovery
//! source for songs similar to it, and the answers are merged by reciprocal
//! rank fusion so songs several sources agree on rise. Selection is
//! library-neutral: whether a track is already stored or remote never changes
//! its score or its place in the order. The songs of similar artists are a last
//! resort only when no source names any similar song.

mod pool;
mod seed;
mod select;
mod source;
mod stations;
mod store;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use hearthsound_catalog::CatalogError;
use hearthsound_core::EntityKind;
use hearthsound_core::providers::{ArtistSeed, SuggestedTrack};
use hearthsound_db::Database;
use hearthsound_library::LibraryError;
use sqlx::SqlitePool;
use tokio::time::Instant;
use uuid::Uuid;

use crate::now_millis;
use crate::radio::pool::{Candidate, CandidateState, ExpansionReport, ServedRow};
use crate::radio::seed::SeedSong;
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
/// Most seed songs a station uses.
pub const MAX_SEEDS: usize = 60;
/// How many recent distinct plays are excluded.
pub const RECENT_PLAYS_EXCLUDED: usize = 50;
/// Largest persisted initial candidate pool.
pub const POOL_MAX: usize = 400;
/// Open-candidate count below which one drift expansion runs.
pub const DRIFT_THRESHOLD: usize = 30;
/// How many recent served tracks feed one drift expansion.
pub const DRIFT_SEEDS: u32 = 5;
/// Most suggestions one seed or drift list requests.
pub(crate) const SIMILAR_LIMIT: u32 = 100;
/// Weight of one seed song's similar-track lists.
pub(crate) const SEED_WEIGHT: f32 = 1.0;
/// Weight of one drift seed's similar-track lists.
pub(crate) const DRIFT_WEIGHT: f32 = 0.5;
/// Divisor offset of reciprocal rank fusion.
pub(crate) const RANK_OFFSET: f32 = 20.0;
/// Score multiplier per use of one origin.
pub(crate) const ORIGIN_DECAY: f32 = 0.7;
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

/// Seeds a first expansion round asks about.
const FIRST_EXPAND_SEEDS: usize = 4;
/// Seeds each following expansion round asks about.
const EXPAND_ROUND_SEEDS: usize = 4;
/// Unused seeds a refill expands.
const NEXT_EXPAND_SEEDS: usize = 3;
/// Open candidates the expansion targets per requested song.
const EXPAND_TARGET_FACTOR: usize = 3;
/// Time after which enough open candidates stop an expansion wait.
const EXPAND_SOFT_DEADLINE_MS: u64 = 4_000;
/// Time after which an expansion stops waiting for answers.
const EXPAND_HARD_DEADLINE_MS: u64 = 12_000;
/// Time budget for selecting one batch.
const SELECT_DEADLINE_MS: u64 = 10_000;
/// Most candidates one selection call tries per requested song.
const SELECT_ATTEMPT_FACTOR: usize = 4;
/// Most candidates resolved in parallel.
const RESOLVE_CONCURRENCY: usize = 4;
/// Most similar artists the last-resort fallback reads.
const FALLBACK_ARTISTS: usize = 10;
/// Most songs per similar artist the last-resort fallback reads.
const FALLBACK_SONGS: usize = 5;

/// How a radio station was seeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RadioSeed {
    /// A track seed; the track itself plays first.
    Track(Uuid),
    /// An artist seed.
    Artist(Uuid),
    /// An album seed; the album's tracks seed the station and are excluded.
    Album(Uuid),
    /// A playlist seed; the playlist's tracks seed the station and are excluded.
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
    /// Days of listening a genre station reads.
    pub recent_days: u32,
}

impl Default for RadioOptions {
    fn default() -> Self {
        RadioOptions {
            artist_spacing: 4,
            recent_days: 30,
        }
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
    /// The music sources did not answer.
    #[error("the music sources did not answer")]
    Unavailable,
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

/// Which expansion strategy a selection call follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchMode {
    /// Start and preview expand the first four seeds, then four more at a time.
    Initial,
    /// A refill retries missing lists, expands three unused seeds, then drifts.
    Continue,
}

/// Outcome of resolving one picked candidate.
enum Resolved {
    /// The suggestion resolved to a stored track.
    Found(Uuid),
    /// The suggestion resolved to no row.
    NotFound,
    /// The source lookup failed.
    Failed(RadioError),
}

/// The tracks served by one selection call and the counters logged with it.
#[derive(Debug, Default)]
struct BatchOutcome {
    /// The served rows, in order.
    rows: Vec<ServedRow>,
    /// The expansion counters.
    report: ExpansionReport,
    /// Candidates that resolved to no row.
    unresolved: usize,
    /// Candidate lookups that failed.
    failed_lookups: usize,
    /// Whether the last-resort similar-artist path filled the pool.
    fallback: bool,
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
    /// The station is seeded from songs, expanded across every discovery
    /// source on demand, and its first tracks are resolved and served.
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
    /// Returns [`RadioError::Empty`] when no discovery answer produced a
    /// playable track, [`RadioError::Unavailable`] when lookups or lists
    /// failed and nothing could be served, [`RadioError::NotFound`] for a
    /// missing seed, and [`RadioError::Invalid`] for a bad seed.
    pub async fn start(
        &self,
        user: Uuid,
        seed: RadioSeed,
        exclude: &[Uuid],
        count: Option<u32>,
        options: RadioOptions,
    ) -> Result<RadioStart, RadioError> {
        let started_at = Instant::now();
        if !self.source.available() {
            return Err(RadioError::Empty);
        }
        let count = count.unwrap_or(START_BATCH).clamp(1, MAX_BATCH) as usize;
        let now = now_millis();
        let session = Uuid::now_v7();
        let mut seed_data = {
            let mut connection = self.database.readers().acquire().await?;
            seed::read(
                &mut connection,
                user,
                seed,
                session,
                now,
                options.recent_days,
            )
            .await?
        };
        seed::complete(self.source.as_ref(), &mut seed_data).await;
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
        let mut pool = Vec::new();
        if !seed_data.genre_top_tracks.is_empty() {
            pool::merge_direct(&mut pool, &seed_data.genre_top_tracks, session, &exclusions);
            pool::finalize(&mut pool);
        }
        {
            let mut tx = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
            store::insert_session(
                &mut tx,
                session,
                user,
                seed_data.kind,
                &seed_data.seed_ref,
                &seed_data.title,
                &seed_data.seeds,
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
        let mut outcome = BatchOutcome::default();
        if remaining > 0 {
            outcome = self
                .select_batch(
                    user,
                    session,
                    &seed_data.seeds,
                    BatchMode::Initial,
                    seed_data.artist_seed.as_ref(),
                    seed_data.artist_id,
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
            served_rows.extend(std::mem::take(&mut outcome.rows));
        }
        let elapsed_ms = elapsed_ms(started_at);
        if served_rows.is_empty() {
            let mut tx = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
            store::delete_session(&mut tx, session).await?;
            tx.commit().await?;
            let failed = outcome.failed_lookups > 0 || outcome.report.failed > 0;
            let error = if failed {
                RadioError::Unavailable
            } else {
                RadioError::Empty
            };
            log_batch(
                true,
                user,
                session,
                seed_data.kind,
                seed_data.seeds.len(),
                outcome.report,
                pool.len(),
                0,
                outcome.unresolved,
                outcome.failed_lookups,
                outcome.fallback,
                elapsed_ms,
            );
            return Err(error);
        }
        {
            let mut tx = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
            store::persist_selection(&mut tx, session, &served_rows, 0, &pool, &expanded, now)
                .await?;
            tx.commit().await?;
        }
        log_batch(
            false,
            user,
            session,
            seed_data.kind,
            seed_data.seeds.len(),
            outcome.report,
            pool.len(),
            served_rows.len(),
            outcome.unresolved,
            outcome.failed_lookups,
            outcome.fallback,
            elapsed_ms,
        );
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
    /// expired, and [`RadioError::Unavailable`] when lookups or lists failed
    /// and nothing could be served.
    pub async fn next(
        &self,
        user: Uuid,
        session: Uuid,
        exclude: &[Uuid],
        count: Option<u32>,
        options: RadioOptions,
    ) -> Result<Vec<Uuid>, RadioError> {
        let started_at = Instant::now();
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
            seeds,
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
        let outcome = self
            .select_batch(
                user,
                session,
                &seeds,
                BatchMode::Continue,
                None,
                None,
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
                &outcome.rows,
                start_position,
                &pool,
                &expanded,
                now,
            )
            .await?;
            tx.commit().await?;
        }
        let elapsed_ms = elapsed_ms(started_at);
        let failed =
            outcome.rows.is_empty() && (outcome.failed_lookups > 0 || outcome.report.failed > 0);
        log_batch(
            failed,
            user,
            session,
            kind,
            seeds.len(),
            outcome.report,
            pool.len(),
            outcome.rows.len(),
            outcome.unresolved,
            outcome.failed_lookups,
            outcome.fallback,
            elapsed_ms,
        );
        if failed {
            return Err(RadioError::Unavailable);
        }
        Ok(outcome.rows.into_iter().map(|row| row.track_id).collect())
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
    /// Returns [`RadioError::Empty`] when nothing could be served, and
    /// [`RadioError::Unavailable`] when lookups or lists failed and nothing
    /// could be served.
    pub async fn preview(
        &self,
        user: Uuid,
        seed: RadioSeed,
        count: u32,
        options: RadioOptions,
    ) -> Result<Vec<Uuid>, RadioError> {
        let started_at = Instant::now();
        if !self.source.available() {
            return Err(RadioError::Empty);
        }
        let now = now_millis();
        let session = Uuid::now_v7();
        let mut seed_data = {
            let mut connection = self.database.readers().acquire().await?;
            seed::read(
                &mut connection,
                user,
                seed,
                session,
                now,
                options.recent_days,
            )
            .await?
        };
        seed::complete(self.source.as_ref(), &mut seed_data).await;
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
        let mut pool = Vec::new();
        if !seed_data.genre_top_tracks.is_empty() {
            pool::merge_direct(&mut pool, &seed_data.genre_top_tracks, session, &exclusions);
            pool::finalize(&mut pool);
        }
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
        let mut outcome = BatchOutcome::default();
        if remaining > 0 {
            outcome = self
                .select_batch(
                    user,
                    session,
                    &seed_data.seeds,
                    BatchMode::Initial,
                    seed_data.artist_seed.as_ref(),
                    seed_data.artist_id,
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
            rows.extend(std::mem::take(&mut outcome.rows));
        }
        let elapsed_ms = elapsed_ms(started_at);
        if rows.is_empty() {
            let failed = outcome.failed_lookups > 0 || outcome.report.failed > 0;
            let error = if failed {
                RadioError::Unavailable
            } else {
                RadioError::Empty
            };
            log_batch(
                true,
                user,
                session,
                seed_data.kind,
                seed_data.seeds.len(),
                outcome.report,
                pool.len(),
                0,
                outcome.unresolved,
                outcome.failed_lookups,
                outcome.fallback,
                elapsed_ms,
            );
            return Err(error);
        }
        log_batch(
            false,
            user,
            session,
            seed_data.kind,
            seed_data.seeds.len(),
            outcome.report,
            pool.len(),
            rows.len(),
            outcome.unresolved,
            outcome.failed_lookups,
            outcome.fallback,
            elapsed_ms,
        );
        Ok(rows.into_iter().map(|row| row.track_id).collect())
    }

    /// Expands, ranks and resolves one batch of tracks.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `session`: the session id, for jitter and shuffling.
    /// - `seeds`: the station's seed songs.
    /// - `mode`: whether this is the station's first call or a refill.
    /// - `artist_seed`: the station's artist, for the last-resort fallback.
    /// - `artist_id`: the artist's row id, for the last-resort fallback.
    /// - `pool`: the mutable candidate pool.
    /// - `expanded`: answered seed-source markers.
    /// - `history`: artist keys of served tracks, oldest first.
    /// - `served_history`: served rows, oldest first.
    /// - `exclusions`: the call's exclusions.
    /// - `count`: tracks to serve.
    /// - `spacing`: artist spacing.
    /// - `now`: the current time in unix milliseconds.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError`] when a read or lookup fails unexpectedly.
    #[allow(clippy::too_many_arguments)]
    async fn select_batch(
        &self,
        user: Uuid,
        session: Uuid,
        seeds: &[SeedSong],
        mode: BatchMode,
        artist_seed: Option<&ArtistSeed>,
        artist_id: Option<Uuid>,
        pool: &mut Vec<Candidate>,
        expanded: &mut Vec<String>,
        history: &mut Vec<Vec<String>>,
        served_history: &mut Vec<ServedRow>,
        exclusions: &pool::Exclusions,
        count: u32,
        spacing: u32,
        now: i64,
    ) -> Result<BatchOutcome, RadioError> {
        if count == 0 {
            return Ok(BatchOutcome::default());
        }
        let started = Instant::now();
        let soft = started + Duration::from_millis(EXPAND_SOFT_DEADLINE_MS);
        let hard = started + Duration::from_millis(EXPAND_HARD_DEADLINE_MS);
        let target_open = (count as usize).saturating_mul(EXPAND_TARGET_FACTOR);
        let sources = self.source.similar_track_sources();
        let mut report = ExpansionReport::default();
        let mut fallback = false;

        match mode {
            BatchMode::Initial => {
                let mut offset = 0usize;
                while offset < seeds.len() && Instant::now() < hard {
                    if offset > 0 && pool::open_count(pool) >= target_open {
                        break;
                    }
                    let round = if offset == 0 {
                        FIRST_EXPAND_SEEDS
                    } else {
                        EXPAND_ROUND_SEEDS
                    };
                    let end = (offset + round).min(seeds.len());
                    let batch = &seeds[offset..end];
                    offset = end;
                    let part = pool::expand(
                        Arc::clone(&self.source),
                        user,
                        session,
                        batch,
                        SEED_WEIGHT,
                        expanded,
                        pool,
                        exclusions,
                        target_open,
                        soft,
                        hard,
                    )
                    .await;
                    report.merge(part);
                }
                if pool.is_empty() && pool::all_seeds_complete(seeds, &sources, expanded) {
                    fallback = pool::last_resort(
                        self.source.as_ref(),
                        self.database.as_ref(),
                        session,
                        artist_seed,
                        artist_id,
                        seeds,
                        pool,
                        exclusions,
                    )
                    .await?;
                }
            }
            BatchMode::Continue => {
                if Instant::now() < hard {
                    let partial: Vec<SeedSong> = seeds
                        .iter()
                        .filter(|song| {
                            pool::seed_has_any_expanded(song, &sources, expanded)
                                && !pool::seed_is_complete(song, &sources, expanded)
                        })
                        .cloned()
                        .collect();
                    if !partial.is_empty() {
                        let part = pool::expand(
                            Arc::clone(&self.source),
                            user,
                            session,
                            &partial,
                            SEED_WEIGHT,
                            expanded,
                            pool,
                            exclusions,
                            target_open,
                            soft,
                            hard,
                        )
                        .await;
                        report.merge(part);
                    }
                }
                if Instant::now() < hard {
                    let unused: Vec<SeedSong> = seeds
                        .iter()
                        .filter(|song| !pool::seed_has_any_expanded(song, &sources, expanded))
                        .take(NEXT_EXPAND_SEEDS)
                        .cloned()
                        .collect();
                    if !unused.is_empty() {
                        let part = pool::expand(
                            Arc::clone(&self.source),
                            user,
                            session,
                            &unused,
                            SEED_WEIGHT,
                            expanded,
                            pool,
                            exclusions,
                            target_open,
                            soft,
                            hard,
                        )
                        .await;
                        report.merge(part);
                    }
                }
                if Instant::now() < hard
                    && pool::all_seeds_complete(seeds, &sources, expanded)
                    && pool::open_count(pool) < DRIFT_THRESHOLD
                {
                    let drift = pool::drift_seeds(
                        self.database.as_ref(),
                        served_history,
                        expanded,
                        &sources,
                    )
                    .await?;
                    if !drift.is_empty() {
                        let part = pool::expand(
                            Arc::clone(&self.source),
                            user,
                            session,
                            &drift,
                            DRIFT_WEIGHT,
                            expanded,
                            pool,
                            exclusions,
                            DRIFT_THRESHOLD,
                            soft,
                            hard,
                        )
                        .await;
                        report.merge(part);
                    }
                }
            }
        }

        let mut skipped: HashSet<usize> = HashSet::new();
        let mut chosen: HashSet<Uuid> = HashSet::new();
        let mut rows: Vec<ServedRow> = Vec::new();
        let mut attempts = 0usize;
        let max_attempts = (count as usize).saturating_mul(SELECT_ATTEMPT_FACTOR);
        let deadline = Instant::now() + Duration::from_millis(SELECT_DEADLINE_MS);
        let mut unresolved = 0usize;
        let mut failed_lookups = 0usize;

        while rows.len() < count as usize && attempts < max_attempts && Instant::now() < deadline {
            let remaining = count as usize - rows.len();
            let mut simulated = history.clone();
            let mut batch_skip = skipped.clone();
            let mut picked: Vec<(usize, bool)> = Vec::new();
            while picked.len() < remaining {
                let Some((index, relaxed)) = select::pick(pool, &simulated, spacing, &batch_skip)
                else {
                    break;
                };
                simulated.push(pool[index].artist_keys.clone());
                batch_skip.insert(index);
                picked.push((index, relaxed));
            }
            if picked.is_empty() {
                break;
            }
            let mut outcomes: Vec<(usize, bool, Resolved)> = Vec::with_capacity(picked.len());
            for chunk in picked.chunks(RESOLVE_CONCURRENCY) {
                let futures = chunk.iter().map(|&(index, relaxed)| {
                    let source = Arc::clone(&self.source);
                    let track = pool[index].track;
                    let suggestion = SuggestedTrack {
                        title: pool[index].title.clone(),
                        artists: pool[index].artists.clone(),
                        album: pool[index].album.clone(),
                        duration_ms: pool[index].duration_ms,
                        ids: pool[index].ids.clone(),
                        score: None,
                    };
                    async move {
                        let resolved = match track {
                            Some(track_id) => Resolved::Found(track_id),
                            None => match source.resolve_track(&suggestion).await {
                                Ok(Some(entity)) => Resolved::Found(entity.uuid()),
                                Ok(None) => Resolved::NotFound,
                                Err(error) => Resolved::Failed(error),
                            },
                        };
                        (index, relaxed, resolved)
                    }
                });
                let mut group = futures_util::future::join_all(futures).await;
                outcomes.append(&mut group);
            }
            for (index, relaxed, resolved) in outcomes {
                attempts += 1;
                match resolved {
                    Resolved::Failed(error) => {
                        tracing::debug!(%error, %user, "a radio candidate could not be resolved");
                        failed_lookups += 1;
                        skipped.insert(index);
                    }
                    Resolved::NotFound => {
                        unresolved += 1;
                        pool[index].state = CandidateState::Dropped;
                    }
                    Resolved::Found(track_id) => {
                        if exclusions.ids.contains(&track_id) || chosen.contains(&track_id) {
                            pool[index].state = CandidateState::Dropped;
                            continue;
                        }
                        if !self.track_allowed(user, track_id, now).await? {
                            pool[index].state = CandidateState::Dropped;
                            continue;
                        }
                        let keys = pool[index].artist_keys.clone();
                        if !relaxed && select::conflicts_recent(&keys, history, spacing) {
                            pool[index].track = Some(track_id);
                            skipped.insert(index);
                            continue;
                        }
                        pool[index].state = CandidateState::Served;
                        pool[index].track = Some(track_id);
                        chosen.insert(track_id);
                        let row = ServedRow {
                            track_id,
                            dedupe_key: pool[index].key.clone(),
                            artist_keys: keys.clone(),
                        };
                        history.push(keys);
                        served_history.push(row.clone());
                        rows.push(row);
                    }
                }
            }
        }
        Ok(BatchOutcome {
            rows,
            report,
            unresolved,
            failed_lookups,
            fallback,
        })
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

    /// Builds one station card from a seed.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener, for playlist visibility and play history.
    /// - `seed`: the station's seed.
    ///
    /// # Returns
    ///
    /// The station card, or `None` when the seed's row does not exist or the
    /// listener may not see the playlist.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError`] when a read fails or a stored id is malformed.
    pub async fn station(
        &self,
        user: Uuid,
        seed: &StationSeed,
    ) -> Result<Option<RadioStation>, RadioError> {
        let mut connection = self.database.readers().acquire().await?;
        stations::station(&mut connection, user, seed).await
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

/// Returns milliseconds elapsed since `started_at`, rounded down.
fn elapsed_ms(started_at: Instant) -> u64 {
    u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Logs one radio batch's outcome at info or warning level.
///
/// # Parameters
///
/// - `failed`: when `true` the line is logged at warning level.
/// - `user`, `session`, `kind`, `seeds`: the request identity.
/// - `report`: the expansion counters.
/// - `candidates`, `served`, `unresolved`, `failed_lookups`, `fallback`: the
///   batch counters.
/// - `elapsed_ms`: how long the batch took.
#[allow(clippy::too_many_arguments)]
fn log_batch(
    failed: bool,
    user: Uuid,
    session: Uuid,
    kind: RadioSeedKind,
    seeds: usize,
    report: ExpansionReport,
    candidates: usize,
    served: usize,
    unresolved: usize,
    failed_lookups: usize,
    fallback: bool,
    elapsed_ms: u64,
) {
    if failed {
        tracing::warn!(
            %user,
            %session,
            kind = kind.as_str(),
            seeds,
            asked = report.asked,
            answered = report.answered,
            empty = report.empty,
            failed = report.failed,
            pending = report.pending,
            candidates,
            served,
            unresolved,
            failed_lookups,
            fallback,
            elapsed_ms,
            "built a radio batch"
        );
    } else {
        tracing::info!(
            %user,
            %session,
            kind = kind.as_str(),
            seeds,
            asked = report.asked,
            answered = report.answered,
            empty = report.empty,
            failed = report.failed,
            pending = report.pending,
            candidates,
            served,
            unresolved,
            failed_lookups,
            fallback,
            elapsed_ms,
            "built a radio batch"
        );
    }
}
