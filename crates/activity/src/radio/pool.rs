//! Candidate pooling, scoring and exclusions for radio stations.
//!
//! Every discovery source is asked for songs similar to each seed song. One
//! list from one source for one seed contributes `weight / (20 + rank)` to
//! every song it names (reciprocal rank fusion), summed per origin, so songs
//! that several sources agree on or that are similar to several seeds rise.
//! Scores get a small deterministic jitter keyed by the session and the
//! candidate, so two sessions seeded alike do not produce the same order while
//! one session stays reproducible.
//!
//! Library membership and storage availability never influence a candidate's
//! score or its inclusion: only the playable check after resolution drops a
//! track that is unavailable.
//!
//! # Library neutrality
//!
//! Pool building and selection never read `availability`, `media_files`,
//! `user_library` or `track_retention`. The only availability read is the
//! unplayable check in [`super::RadioService`].

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use futures_util::stream::{FuturesUnordered, StreamExt};
use hearthsound_catalog::{normalize, song_title};
use hearthsound_core::EntityKind;
use hearthsound_core::providers::{ArtistSeed, ExternalId, SuggestedTrack};
use hearthsound_db::Database;
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};
use tokio::time::Instant;
use uuid::Uuid;

use crate::radio::seed::{SeedSong, SeedTrack, decode_blob, load_seed_track};
use crate::radio::{
    FALLBACK_ARTISTS, FALLBACK_SONGS, POOL_MAX, RANK_OFFSET, RECENT_PLAYS_EXCLUDED, SEED_WEIGHT,
    SIMILAR_LIMIT,
};
use crate::radio::{RadioError, RadioSeedKind, RadioSource};

/// A candidate's lifecycle in one radio session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum CandidateState {
    /// Not served yet.
    Open,
    /// Served to the listener.
    Served,
    /// Rejected by an exclusion or resolution.
    Dropped,
}

/// One suggested track in a station's pool.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Candidate {
    /// The normalized deduplication key.
    pub key: String,
    /// The display title.
    pub title: String,
    /// The credited artist names.
    pub artists: Vec<String>,
    /// The album title, when known.
    pub album: Option<String>,
    /// The duration in milliseconds, when known.
    pub duration_ms: Option<u32>,
    /// The identifiers the suggestion carries.
    pub ids: Vec<ExternalId>,
    /// Normalized names of every credited artist.
    pub artist_keys: Vec<String>,
    /// The merged score.
    pub score: f32,
    /// The summed contribution of each origin (seed key) to this candidate.
    #[serde(default)]
    pub origins: BTreeMap<String, f32>,
    /// The candidate's state.
    pub state: CandidateState,
    /// The stored track row, once resolved.
    pub track: Option<Uuid>,
}

/// A served row, as stored in `radio_session_tracks`.
#[derive(Debug, Clone)]
pub(crate) struct ServedRow {
    /// The served track's row id.
    pub track_id: Uuid,
    /// The track's deduplication key.
    pub dedupe_key: String,
    /// The normalized credited artist names.
    pub artist_keys: Vec<String>,
}

/// Tracks excluded from one selection call.
pub(crate) struct Exclusions {
    /// Excluded deduplication keys.
    pub keys: HashSet<String>,
    /// Excluded track row ids.
    pub ids: HashSet<Uuid>,
    /// Normalized names of artists the listener disliked.
    pub disliked_artist_names: HashSet<String>,
}

/// What one expansion call asked and how the sources answered.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ExpansionReport {
    /// Lists spawned for seeds not yet expanded.
    pub asked: usize,
    /// Non-empty lists merged.
    pub answered: usize,
    /// Empty lists answered by a source.
    pub empty: usize,
    /// Lists that failed.
    pub failed: usize,
    /// Lists still running when the call stopped waiting.
    pub pending: usize,
}

impl ExpansionReport {
    /// Adds another report's counters into this one.
    pub(crate) fn merge(&mut self, other: ExpansionReport) {
        self.asked += other.asked;
        self.answered += other.answered;
        self.empty += other.empty;
        self.failed += other.failed;
        self.pending += other.pending;
    }
}

/// Returns the normalized deduplication key of a track.
///
/// # Parameters
///
/// - `primary_artist`: the primary artist name, or an empty string.
/// - `title`: the track title.
///
/// # Returns
///
/// The normalized primary artist, a unit separator, and the title without
/// featured credits or edition suffixes.
pub(crate) fn key_from_primary(primary_artist: &str, title: &str) -> String {
    format!("{}\u{1f}{}", normalize(primary_artist), song_title(title))
}

/// Returns the deduplication key of a suggested track.
///
/// # Parameters
///
/// - `artists`: the credited artist names.
/// - `title`: the track title.
///
/// # Returns
///
/// The normalized deduplication key.
pub(crate) fn candidate_key(artists: &[String], title: &str) -> String {
    key_from_primary(artists.first().map(String::as_str).unwrap_or(""), title)
}

/// Returns the normalized credited artist names.
///
/// # Parameters
///
/// - `artists`: the credited artist names.
///
/// # Returns
///
/// The non-empty normalized names, in credit order.
pub(crate) fn artist_keys(artists: &[String]) -> Vec<String> {
    artists
        .iter()
        .map(|name| normalize(name))
        .filter(|name| !name.is_empty())
        .collect()
}

/// Returns the deterministic hash of a key in a session.
///
/// # Parameters
///
/// - `session`: the session id.
/// - `key`: the string to order.
///
/// # Returns
///
/// The hash used for session jitter and the deterministic shuffle order.
pub(crate) fn session_hash(session: Uuid, key: &str) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    session.hash(&mut hasher);
    key.hash(&mut hasher);
    hasher.finish()
}

/// Returns the deterministic jitter multiplier for a candidate in a session.
///
/// # Parameters
///
/// - `session`: the session id.
/// - `key`: the candidate's deduplication key.
///
/// # Returns
///
/// A multiplier in `[1 - SCORE_JITTER, 1 + SCORE_JITTER)`.
pub(crate) fn jitter_factor(session: Uuid, key: &str) -> f32 {
    let hash = session_hash(session, key);
    let unit = (hash >> 11) as f64 / ((1_u64 << 53) as f64);
    (1.0 + f64::from(crate::radio::SCORE_JITTER) * (2.0 * unit - 1.0)) as f32
}

/// Returns the jittered score of one candidate's origins.
fn score_of(origins: &BTreeMap<String, f32>, session: Uuid, key: &str) -> f32 {
    let total: f32 = origins.values().sum();
    total * jitter_factor(session, key)
}

/// Merges one suggested track into a pool with one origin's contribution.
#[allow(clippy::too_many_arguments)]
fn merge_one(
    pool: &mut Vec<Candidate>,
    index: &mut HashMap<String, usize>,
    suggestion: &SuggestedTrack,
    origin: &str,
    contribution: f32,
    session: Uuid,
    exclusions: &Exclusions,
) {
    let key = candidate_key(&suggestion.artists, &suggestion.title);
    let keys = artist_keys(&suggestion.artists);
    if exclusions.keys.contains(&key)
        || keys
            .iter()
            .any(|name| exclusions.disliked_artist_names.contains(name))
    {
        return;
    }
    if let Some(&existing) = index.get(&key) {
        let candidate = &mut pool[existing];
        *candidate.origins.entry(origin.to_owned()).or_insert(0.0) += contribution;
        candidate.score = score_of(&candidate.origins, session, &candidate.key);
        return;
    }
    let mut origins = BTreeMap::new();
    origins.insert(origin.to_owned(), contribution);
    let score = score_of(&origins, session, &key);
    let position = pool.len();
    index.insert(key.clone(), position);
    pool.push(Candidate {
        key,
        title: suggestion.title.clone(),
        artists: suggestion.artists.clone(),
        album: suggestion.album.clone(),
        duration_ms: suggestion.duration_ms,
        ids: suggestion.ids.clone(),
        artist_keys: keys,
        score,
        origins,
        state: CandidateState::Open,
        track: None,
    });
}

/// Merges one discovery list into a pool for one seed.
///
/// # Parameters
///
/// - `pool`, `index`: the candidate pool and its key-to-index map.
/// - `suggestions`: the list's suggestions in rank order.
/// - `origin`: the seed key the list belongs to.
/// - `weight`: the seed list's weight.
/// - `session`: the session id, for deterministic jitter.
/// - `exclusions`: the call's exclusions, applied before a new candidate enters.
pub(crate) fn merge_suggestions(
    pool: &mut Vec<Candidate>,
    index: &mut HashMap<String, usize>,
    suggestions: &[SuggestedTrack],
    origin: &str,
    weight: f32,
    session: Uuid,
    exclusions: &Exclusions,
) {
    for (rank, suggestion) in suggestions.iter().enumerate() {
        let contribution = weight / (RANK_OFFSET + rank as f32);
        merge_one(
            pool,
            index,
            suggestion,
            origin,
            contribution,
            session,
            exclusions,
        );
    }
}

/// Merges direct candidates (genre top tracks) into a pool.
///
/// Each candidate's origin is its own key, so a direct candidate is not
/// penalised by sharing an origin with another song.
///
/// # Parameters
///
/// - `pool`: the candidate pool.
/// - `suggestions`: the candidates in rank order.
/// - `session`: the session id, for deterministic jitter.
/// - `exclusions`: the call's exclusions.
pub(crate) fn merge_direct(
    pool: &mut Vec<Candidate>,
    suggestions: &[SuggestedTrack],
    session: Uuid,
    exclusions: &Exclusions,
) {
    let mut index: HashMap<String, usize> = pool
        .iter()
        .enumerate()
        .map(|(position, candidate)| (candidate.key.clone(), position))
        .collect();
    for (rank, suggestion) in suggestions.iter().enumerate() {
        let origin = candidate_key(&suggestion.artists, &suggestion.title);
        let contribution = SEED_WEIGHT / (RANK_OFFSET + rank as f32);
        merge_one(
            pool,
            &mut index,
            suggestion,
            &origin,
            contribution,
            session,
            exclusions,
        );
    }
}

/// Loads the keys and ids of the last played tracks.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `user`: the listener.
///
/// # Returns
///
/// Up to [`RECENT_PLAYS_EXCLUDED`] distinct track ids, newest play first.
///
/// # Errors
///
/// Returns [`RadioError::Database`] when a read fails.
async fn recent_track_ids(
    conn: &mut SqliteConnection,
    user: Uuid,
) -> Result<Vec<Uuid>, RadioError> {
    let rows: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT track_id FROM plays WHERE user_id = ? \
         GROUP BY track_id ORDER BY MAX(started_at) DESC, track_id LIMIT ?",
    )
    .bind(user.as_bytes().as_slice())
    .bind(RECENT_PLAYS_EXCLUDED as i64)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(|bytes| decode_blob(bytes)).collect()
}

/// Reads deduplication keys for stored track ids.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `ids`: track row ids.
///
/// # Returns
///
/// The keys of the ids that exist.
///
/// # Errors
///
/// Returns [`RadioError::Database`] when a read fails and
/// [`RadioError::Corrupt`] when a stored id does not decode.
async fn track_keys(conn: &mut SqliteConnection, ids: &[Uuid]) -> Result<Vec<String>, RadioError> {
    let mut keys = Vec::new();
    for chunk in ids.chunks(500) {
        let mut builder = QueryBuilder::<Sqlite>::new(
            "SELECT t.title, COALESCE(NULLIF((SELECT ar.name FROM track_artists ta \
             JOIN artists ar ON ar.id = ta.artist_id WHERE ta.track_id = t.id \
             ORDER BY ta.position LIMIT 1), ''), COALESCE(t.display_artist, '')) \
             FROM tracks t WHERE t.id IN (",
        );
        let mut separated = builder.separated(", ");
        for id in chunk {
            separated.push_bind(id.as_bytes().to_vec());
        }
        separated.push_unseparated(")");
        let rows: Vec<(String, String)> = builder.build_query_as().fetch_all(&mut *conn).await?;
        for (title, primary) in rows {
            keys.push(key_from_primary(&primary, &title));
        }
    }
    Ok(keys)
}

/// Computes the exclusions of one selection call.
///
/// # Parameters
///
/// - `database`: the open database; reads use a reader connection.
/// - `user`: the listener.
/// - `exclude`: the client's excluded track ids, truncated to 1000.
/// - `served`: the rows already served in the session.
/// - `kind`: the session's seed kind.
/// - `seed_ref`: the session's seed reference.
/// - `extra_ids`: additional track ids to exclude, such as the queue seed's
///   tracks on the first call.
///
/// # Returns
///
/// The call's excluded keys, ids and disliked artist names.
///
/// # Errors
///
/// Returns [`RadioError`] when a read fails.
pub(crate) async fn exclusions(
    database: &Database,
    user: Uuid,
    exclude: &[Uuid],
    served: &[ServedRow],
    kind: RadioSeedKind,
    seed_ref: &str,
    extra_ids: &[Uuid],
) -> Result<Exclusions, RadioError> {
    let mut connection = database.readers().acquire().await?;
    let mut ids: HashSet<Uuid> = HashSet::new();
    let mut keys: HashSet<String> = HashSet::new();

    let recent = recent_track_ids(&mut connection, user).await?;
    keys.extend(track_keys(&mut connection, &recent).await?);
    ids.extend(recent);

    for row in served {
        ids.insert(row.track_id);
        keys.insert(row.dedupe_key.clone());
    }

    let client = &exclude[..exclude.len().min(super::EXCLUDE_MAX)];
    ids.extend(client.iter().copied());
    keys.extend(track_keys(&mut connection, client).await?);

    let collection = super::seed::exclusion_tracks(&mut connection, kind, seed_ref).await?;
    ids.extend(collection.iter().copied());
    ids.extend(extra_ids.iter().copied());
    let mut all_collection = collection;
    all_collection.extend_from_slice(extra_ids);
    keys.extend(track_keys(&mut connection, &all_collection).await?);

    let disliked: Vec<String> = sqlx::query_scalar(
        "SELECT a.name FROM user_feedback f JOIN artists a ON a.id = f.entity_id \
         WHERE f.user_id = ? AND f.entity_kind = 'artist' AND f.value = 'dislike'",
    )
    .bind(user.as_bytes().as_slice())
    .fetch_all(&mut *connection)
    .await?;
    let disliked_artist_names = disliked
        .into_iter()
        .map(|name| normalize(&name))
        .filter(|name| !name.is_empty())
        .collect();

    Ok(Exclusions {
        keys,
        ids,
        disliked_artist_names,
    })
}

/// Returns the expansion marker of one seed and source pair.
fn expand_key(seed_key: &str, source: &str) -> String {
    format!("{seed_key}\u{1f}{source}")
}

/// Reports whether one seed and source pair was answered.
fn seeds_expanded(expanded: &[String], seed_key: &str, source: &str) -> bool {
    let marker = expand_key(seed_key, source);
    expanded.iter().any(|entry| entry == &marker)
}

/// Reports whether one seed song has any answered source list.
///
/// # Parameters
///
/// - `song`: the seed song.
/// - `sources`: the discovery source slugs.
/// - `expanded`: the answered seed-source markers.
pub(crate) fn seed_has_any_expanded(
    song: &SeedSong,
    sources: &[String],
    expanded: &[String],
) -> bool {
    sources
        .iter()
        .any(|source| seeds_expanded(expanded, &song.key, source))
}

/// Reports whether one seed song has an answer from every source.
///
/// # Parameters
///
/// - `song`: the seed song.
/// - `sources`: the discovery source slugs.
/// - `expanded`: the answered seed-source markers.
pub(crate) fn seed_is_complete(song: &SeedSong, sources: &[String], expanded: &[String]) -> bool {
    sources
        .iter()
        .all(|source| seeds_expanded(expanded, &song.key, source))
}

/// Reports whether every seed song was answered by every source.
pub(crate) fn all_seeds_complete(
    seeds: &[SeedSong],
    sources: &[String],
    expanded: &[String],
) -> bool {
    seeds
        .iter()
        .all(|song| seed_is_complete(song, sources, expanded))
}

/// Counts the open candidates in a pool.
pub(crate) fn open_count(pool: &[Candidate]) -> usize {
    pool.iter()
        .filter(|candidate| candidate.state == CandidateState::Open)
        .count()
}

/// Sorts a pool best first and keeps at most [`POOL_MAX`] open candidates.
///
/// Every served and dropped candidate is kept so their state and track remain
/// part of the session; open candidates past the cap are discarded. Ties are
/// broken by key so arrival order never changes the result.
///
/// # Parameters
///
/// - `pool`: the pool to sort and truncate in place.
pub(crate) fn finalize(pool: &mut Vec<Candidate>) {
    pool.sort_by(|left, right| {
        right
            .score
            .total_cmp(&left.score)
            .then_with(|| left.key.cmp(&right.key))
    });
    let mut open = 0usize;
    pool.retain(|candidate| {
        if candidate.state != CandidateState::Open {
            return true;
        }
        if open >= POOL_MAX {
            return false;
        }
        open += 1;
        true
    });
}

/// The pending answer of one spawned similar-tracks lookup.
type ExpandAnswer = (usize, usize, Result<Vec<SuggestedTrack>, RadioError>);

/// Asks every discovery source about a round of seed songs.
///
/// Every seed and source pair not yet in `expanded` is spawned concurrently.
/// The call collects answers until all finish, until the soft deadline has
/// passed with at least `target_open` open candidates, or until the hard
/// deadline. Unfinished tasks keep running after the call returns and fill the
/// answer cache for a later call. Finished answers are merged in seed order
/// then source order, so arrival order never changes the result.
///
/// # Parameters
///
/// - `source`: the discovery source.
/// - `user`: the listener, for log fields.
/// - `session`: the session id, for deterministic jitter.
/// - `seeds`: the seed songs to expand.
/// - `weight`: the weight of each seed list (`1.0` for seeds, `0.5` for drift).
/// - `expanded`: the answered seed-source markers, appended to on success.
/// - `pool`: the candidate pool to merge into.
/// - `exclusions`: the call's exclusions.
/// - `target_open`: open candidates enough to satisfy the caller.
/// - `soft_deadline`: the time after which enough open candidates stop the wait.
/// - `hard_deadline`: the latest time the call waits for answers.
///
/// # Returns
///
/// The asked, answered, empty, failed and pending counts.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn expand(
    source: Arc<dyn RadioSource>,
    user: Uuid,
    session: Uuid,
    seeds: &[SeedSong],
    weight: f32,
    expanded: &mut Vec<String>,
    pool: &mut Vec<Candidate>,
    exclusions: &Exclusions,
    target_open: usize,
    soft_deadline: Instant,
    hard_deadline: Instant,
) -> ExpansionReport {
    let sources = source.similar_track_sources();
    if seeds.is_empty() || sources.is_empty() {
        return ExpansionReport::default();
    }
    let mut tasks = FuturesUnordered::new();
    let mut asked = 0usize;
    for (seed_idx, seed) in seeds.iter().enumerate() {
        for (src_idx, source_slug) in sources.iter().enumerate() {
            if seeds_expanded(expanded, &seed.key, source_slug) {
                continue;
            }
            asked += 1;
            let task_source = Arc::clone(&source);
            let slug = source_slug.clone();
            let track = seed.track.clone();
            tasks.push(tokio::spawn(async move {
                let result = task_source
                    .similar_tracks(&slug, &track, SIMILAR_LIMIT)
                    .await;
                (seed_idx, src_idx, result)
            }));
        }
    }
    if asked == 0 {
        return ExpansionReport::default();
    }

    let mut report = ExpansionReport {
        asked,
        ..ExpansionReport::default()
    };
    let mut finished: Vec<ExpandAnswer> = Vec::new();
    let mut index: HashMap<String, usize> = pool
        .iter()
        .enumerate()
        .map(|(position, candidate)| (candidate.key.clone(), position))
        .collect();
    let mut soft_pending = Instant::now() < soft_deadline;

    loop {
        if tasks.is_empty() {
            break;
        }
        let now = Instant::now();
        if now >= hard_deadline {
            break;
        }
        let deadline = if soft_pending {
            soft_deadline
        } else {
            hard_deadline
        };
        if now >= deadline {
            if soft_pending {
                soft_pending = false;
                merge_finished(
                    &mut finished,
                    &sources,
                    seeds,
                    session,
                    weight,
                    expanded,
                    pool,
                    &mut index,
                    exclusions,
                    &mut report,
                );
                finalize(pool);
                index = pool
                    .iter()
                    .enumerate()
                    .map(|(position, candidate)| (candidate.key.clone(), position))
                    .collect();
                if open_count(pool) >= target_open {
                    break;
                }
                continue;
            }
            break;
        }
        tokio::select! {
            joined = tasks.next() => {
                match joined {
                    Some(Ok(answer)) => finished.push(answer),
                    Some(Err(error)) => {
                        report.failed += 1;
                        tracing::debug!(%error, %user, "a radio expansion task ended without an answer");
                    }
                    None => {}
                }
            }
            () = tokio::time::sleep_until(deadline) => {
                if soft_pending {
                    soft_pending = false;
                    merge_finished(
                        &mut finished,
                        &sources,
                        seeds,
                        session,
                        weight,
                        expanded,
                        pool,
                        &mut index,
                        exclusions,
                        &mut report,
                    );
                    finalize(pool);
                    index = pool
                        .iter()
                        .enumerate()
                        .map(|(position, candidate)| (candidate.key.clone(), position))
                        .collect();
                    if open_count(pool) >= target_open {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }
    if !finished.is_empty() {
        merge_finished(
            &mut finished,
            &sources,
            seeds,
            session,
            weight,
            expanded,
            pool,
            &mut index,
            exclusions,
            &mut report,
        );
        finalize(pool);
    }
    report.pending = tasks.len();
    report
}

/// Merges finished expansion answers in deterministic order.
#[allow(clippy::too_many_arguments)]
fn merge_finished(
    finished: &mut Vec<ExpandAnswer>,
    sources: &[String],
    seeds: &[SeedSong],
    session: Uuid,
    weight: f32,
    expanded: &mut Vec<String>,
    pool: &mut Vec<Candidate>,
    index: &mut HashMap<String, usize>,
    exclusions: &Exclusions,
    report: &mut ExpansionReport,
) {
    finished.sort_by_key(|(seed_idx, src_idx, _)| (*seed_idx, *src_idx));
    for (seed_idx, src_idx, result) in finished.drain(..) {
        let seed = &seeds[seed_idx];
        let source = &sources[src_idx];
        match result {
            Ok(tracks) => {
                expanded.push(expand_key(&seed.key, source));
                if tracks.is_empty() {
                    report.empty += 1;
                } else {
                    report.answered += 1;
                    merge_suggestions(pool, index, &tracks, &seed.key, weight, session, exclusions);
                }
            }
            Err(error) => {
                report.failed += 1;
                tracing::debug!(
                    %error,
                    seed = %seed.key,
                    source = source.as_str(),
                    "a discovery source failed to list similar tracks"
                );
            }
        }
    }
}

/// Builds the suggestion of one stored track for the fallback path.
fn suggestion_from_seed_track(track: &SeedTrack) -> SuggestedTrack {
    SuggestedTrack {
        title: track.track.title.clone(),
        artists: track.track.artists.clone(),
        album: None,
        duration_ms: None,
        ids: track.track.ids.clone(),
        score: None,
    }
}

/// Reads one artist's row id by its display name.
async fn artist_row_by_name(
    conn: &mut SqliteConnection,
    name: &str,
) -> Result<Option<Uuid>, RadioError> {
    let row: Option<Vec<u8>> =
        sqlx::query_scalar("SELECT id FROM artists WHERE name = ? COLLATE NOCASE LIMIT 1")
            .bind(name)
            .fetch_optional(&mut *conn)
            .await?;
    row.map(|bytes| decode_blob(&bytes)).transpose()
}

/// Fills an empty pool from popular songs of similar artists.
///
/// This is the last resort when every seed was expanded by every source and no
/// source named a similar song. Stored similar artists and their stored top
/// tracks are read first, then the discovery source is asked. Each song scores
/// `1 / (20 + artist rank + song rank)`, with the similar artist's normalized
/// name as its origin.
///
/// # Parameters
///
/// - `source`: the discovery source.
/// - `database`: the open database.
/// - `session`: the session id, for deterministic jitter.
/// - `artist_seed`: the seed artist, for an artist station.
/// - `artist_id`: the seed artist's row id, for an artist station.
/// - `seeds`: the station's seed songs.
/// - `pool`: the empty pool to fill.
/// - `exclusions`: the call's exclusions.
///
/// # Returns
///
/// `true` when at least one fallback candidate entered the pool.
///
/// # Errors
///
/// Returns [`RadioError`] when a database read fails.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn last_resort(
    source: &dyn RadioSource,
    database: &Database,
    session: Uuid,
    artist_seed: Option<&ArtistSeed>,
    artist_id: Option<Uuid>,
    seeds: &[SeedSong],
    pool: &mut Vec<Candidate>,
    exclusions: &Exclusions,
) -> Result<bool, RadioError> {
    let mut base: Vec<(Option<Uuid>, ArtistSeed)> = Vec::new();
    if let Some(artist) = artist_seed {
        base.push((artist_id, artist.clone()));
    } else {
        for song in seeds.iter().take(3) {
            let Some(name) = song.track.artists.first() else {
                continue;
            };
            let key = normalize(name);
            if key.is_empty()
                || base
                    .iter()
                    .any(|(_, artist)| normalize(&artist.name) == key)
            {
                continue;
            }
            base.push((
                None,
                ArtistSeed {
                    name: name.clone(),
                    ids: Vec::new(),
                },
            ));
        }
    }
    if base.is_empty() {
        return Ok(false);
    }

    let mut similar: Vec<(String, Option<Uuid>, ArtistSeed)> = Vec::new();
    let mut seen_similar: HashSet<String> = HashSet::new();
    let mut bases: Vec<(Option<Uuid>, ArtistSeed)> = Vec::new();
    {
        let mut conn = database.readers().acquire().await?;
        for (row_id, artist) in base {
            let row_id = match row_id {
                Some(id) => Some(id),
                None => artist_row_by_name(&mut conn, &artist.name).await?,
            };
            if let Some(id) = row_id {
                let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
                    "SELECT a.id, a.name FROM artist_similar s JOIN artists a ON a.id = s.similar_id \
                     WHERE s.artist_id = ? ORDER BY s.position LIMIT ?",
                )
                .bind(id.as_bytes().as_slice())
                .bind(FALLBACK_ARTISTS as i64)
                .fetch_all(&mut *conn)
                .await?;
                for (bytes, name) in rows {
                    let similar_id = decode_blob(&bytes)?;
                    let key = normalize(&name);
                    if key.is_empty() || !seen_similar.insert(key.clone()) {
                        continue;
                    }
                    let ids = hearthsound_library::external_ids::ids_of(
                        &mut conn,
                        EntityKind::Artist,
                        similar_id,
                    )
                    .await?;
                    similar.push((key, Some(similar_id), ArtistSeed { name, ids }));
                    if similar.len() >= FALLBACK_ARTISTS {
                        break;
                    }
                }
            }
            bases.push((row_id, artist));
        }
    }
    if similar.len() < FALLBACK_ARTISTS {
        for (_, artist) in &bases {
            if similar.len() >= FALLBACK_ARTISTS {
                break;
            }
            match source.similar_artists(artist, 10).await {
                Ok(found) => {
                    for artist in found {
                        let key = normalize(&artist.name);
                        if key.is_empty() || !seen_similar.insert(key.clone()) {
                            continue;
                        }
                        similar.push((
                            key,
                            None,
                            ArtistSeed {
                                name: artist.name,
                                ids: artist.ids,
                            },
                        ));
                        if similar.len() >= FALLBACK_ARTISTS {
                            break;
                        }
                    }
                }
                Err(error) => tracing::debug!(
                    %error,
                    artist = %artist.name,
                    "similar artists could not complete the radio fallback"
                ),
            }
        }
    }

    let mut index: HashMap<String, usize> = pool
        .iter()
        .enumerate()
        .map(|(position, candidate)| (candidate.key.clone(), position))
        .collect();
    for (artist_rank, (artist_key, row_id, artist)) in similar.iter().enumerate() {
        let mut songs: Vec<SuggestedTrack> = Vec::new();
        let mut song_keys: HashSet<String> = HashSet::new();
        let row_id = match row_id {
            Some(id) => Some(*id),
            None => {
                let mut conn = database.readers().acquire().await?;
                artist_row_by_name(&mut conn, &artist.name).await?
            }
        };
        if let Some(id) = row_id {
            let mut conn = database.readers().acquire().await?;
            let track_rows: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT track_id FROM artist_top_tracks WHERE artist_id = ? \
                 ORDER BY position LIMIT ?",
            )
            .bind(id.as_bytes().as_slice())
            .bind(FALLBACK_SONGS as i64)
            .fetch_all(&mut *conn)
            .await?;
            for bytes in track_rows {
                let track_id = decode_blob(&bytes)?;
                if let Some(track) = load_seed_track(&mut conn, track_id).await? {
                    let suggestion = suggestion_from_seed_track(&track);
                    let key = candidate_key(&suggestion.artists, &suggestion.title);
                    if song_keys.insert(key) {
                        songs.push(suggestion);
                    }
                    if songs.len() >= FALLBACK_SONGS {
                        break;
                    }
                }
            }
        }
        if songs.len() < FALLBACK_SONGS {
            let remaining = (FALLBACK_SONGS - songs.len()) as u32;
            match source.artist_top_tracks(artist, remaining).await {
                Ok(found) => {
                    for suggestion in found {
                        let key = candidate_key(&suggestion.artists, &suggestion.title);
                        if song_keys.insert(key) {
                            songs.push(suggestion);
                        }
                        if songs.len() >= FALLBACK_SONGS {
                            break;
                        }
                    }
                }
                Err(error) => tracing::debug!(
                    %error,
                    artist = %artist.name,
                    "artist top tracks could not complete the radio fallback"
                ),
            }
        }
        for (song_rank, suggestion) in songs.iter().enumerate() {
            let contribution = 1.0 / (RANK_OFFSET + (artist_rank + song_rank) as f32);
            merge_one(
                pool,
                &mut index,
                suggestion,
                artist_key,
                contribution,
                session,
                exclusions,
            );
        }
    }
    finalize(pool);
    Ok(!pool.is_empty())
}

/// Reads the drift seeds from the last served tracks not yet expanded.
///
/// # Parameters
///
/// - `database`: the open database.
/// - `served`: the session's served rows, oldest first.
/// - `expanded`: the answered seed-source markers.
/// - `sources`: the discovery source slugs.
///
/// # Returns
///
/// Up to [`crate::radio::DRIFT_SEEDS`] drift seed songs.
///
/// # Errors
///
/// Returns [`RadioError`] when a read fails.
pub(crate) async fn drift_seeds(
    database: &Database,
    served: &[ServedRow],
    expanded: &[String],
    sources: &[String],
) -> Result<Vec<SeedSong>, RadioError> {
    let mut seeds = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for row in served.iter().rev() {
        if seeds.len() >= crate::radio::DRIFT_SEEDS as usize {
            break;
        }
        if !seen.insert(row.dedupe_key.clone()) {
            continue;
        }
        if sources
            .iter()
            .all(|source| seeds_expanded(expanded, &row.dedupe_key, source))
        {
            continue;
        }
        let mut connection = database.readers().acquire().await?;
        if let Some(track) = load_seed_track(&mut connection, row.track_id).await? {
            seeds.push(SeedSong {
                key: track.dedupe_key,
                track: track.track,
            });
        }
    }
    Ok(seeds)
}
