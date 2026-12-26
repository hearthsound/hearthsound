//! Candidate pooling, scoring and exclusions for radio stations.
//!
//! Discovery lists are merged by normalized deduplication key. Each list
//! contributes a rank-decayed score, and a candidate suggested by several lists
//! sums their contributions. Scores get a small deterministic jitter keyed by
//! the session and the candidate, so two sessions seeded alike do not produce
//! the same order while one session stays reproducible.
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

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use hearthsound_catalog::{base_title, normalize};
use hearthsound_core::providers::{ArtistSeed, ExternalId, SuggestedArtist, SuggestedTrack};
use hearthsound_db::Database;
use serde::{Deserialize, Serialize};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};
use uuid::Uuid;

use crate::radio::seed::{SeedData, top_collection_artists, vibe_seeds};
use crate::radio::{
    DRIFT_LIMIT, DRIFT_SEEDS, POOL_MAX, RECENT_PLAYS_EXCLUDED, SCORE_JITTER, VIBE_SEEDS,
};
use crate::radio::{RadioError, RadioSeedKind, RadioSource};

/// How many days of listening feed the genre listener-artist list.
const GENRE_LISTENING_DAYS: i64 = 30;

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

/// Returns the normalized deduplication key of a track.
///
/// # Parameters
///
/// - `primary_artist`: the primary artist name, or an empty string.
/// - `title`: the track title.
///
/// # Returns
///
/// The normalized primary artist, a unit separator, and the base title.
pub(crate) fn key_from_primary(primary_artist: &str, title: &str) -> String {
    format!("{}\u{1f}{}", normalize(primary_artist), base_title(title))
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
    let mut hasher = std::hash::DefaultHasher::new();
    session.hash(&mut hasher);
    key.hash(&mut hasher);
    let hash = hasher.finish();
    let unit = (hash >> 11) as f64 / ((1_u64 << 53) as f64);
    (1.0 + f64::from(SCORE_JITTER) * (2.0 * unit - 1.0)) as f32
}

/// Merges suggested tracks into a pool.
///
/// # Parameters
///
/// - `pool`: the candidate list.
/// - `index`: the key-to-index map of `pool`.
/// - `suggestions`: the list's suggestions in rank order.
/// - `weight`: the list's weight.
/// - `session`: when set, the jitter multiplier to apply to each contribution.
/// - `exclusions`: the call's exclusions, applied before a new candidate enters.
pub(crate) fn merge_suggestions(
    pool: &mut Vec<Candidate>,
    index: &mut HashMap<String, usize>,
    suggestions: Vec<SuggestedTrack>,
    weight: f32,
    session: Option<Uuid>,
    exclusions: &Exclusions,
) {
    let total = suggestions.len() as f32;
    for (rank, suggestion) in suggestions.into_iter().enumerate() {
        let key = candidate_key(&suggestion.artists, &suggestion.title);
        let keys = artist_keys(&suggestion.artists);
        if exclusions.keys.contains(&key)
            || keys
                .iter()
                .any(|name| exclusions.disliked_artist_names.contains(name))
        {
            continue;
        }
        let mut score = weight * (1.0 - rank as f32 / (total + 1.0));
        if let Some(session) = session {
            score *= jitter_factor(session, &key);
        }
        if let Some(&existing) = index.get(&key) {
            pool[existing].score += score;
            continue;
        }
        let position = pool.len();
        index.insert(key.clone(), position);
        pool.push(Candidate {
            key,
            title: suggestion.title,
            artists: suggestion.artists,
            album: suggestion.album,
            duration_ms: suggestion.duration_ms,
            ids: suggestion.ids,
            artist_keys: keys,
            score,
            state: CandidateState::Open,
            track: None,
        });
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
    rows.iter()
        .map(|bytes| super::seed::decode_blob(bytes))
        .collect()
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

/// Returns the listener's most played artists in a genre over recent days.
///
/// # Parameters
///
/// - `database`: the open database.
/// - `user`: the listener.
/// - `genre`: the folded genre name.
/// - `now`: the current time in unix milliseconds.
///
/// # Returns
///
/// Up to three artists with their identifiers.
///
/// # Errors
///
/// Returns [`RadioError`] when a read fails.
async fn genre_listener_artists(
    database: &Database,
    user: Uuid,
    genre: &str,
    now: i64,
) -> Result<Vec<ArtistSeed>, RadioError> {
    let cutoff = now - GENRE_LISTENING_DAYS * 86_400_000;
    let mut connection = database.readers().acquire().await?;
    let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT ta.artist_id, ar.name \
         FROM plays p \
         JOIN tracks t ON t.id = p.track_id \
         JOIN track_artists ta ON ta.track_id = p.track_id AND ta.position = 0 \
         JOIN artists ar ON ar.id = ta.artist_id \
         WHERE p.user_id = ? AND p.audio_delivered = 1 AND p.started_at >= ? \
           AND (EXISTS (SELECT 1 FROM track_genres tg JOIN genres g ON g.id = tg.genre_id \
                        WHERE tg.track_id = t.id AND g.name = ?) \
             OR EXISTS (SELECT 1 FROM album_genres ag JOIN genres g ON g.id = ag.genre_id \
                        WHERE ag.album_id = t.album_id AND g.name = ?)) \
         GROUP BY ta.artist_id, ar.name \
         ORDER BY COUNT(*) DESC, MAX(p.started_at) DESC, ta.artist_id LIMIT 3",
    )
    .bind(user.as_bytes().as_slice())
    .bind(cutoff)
    .bind(genre)
    .bind(genre)
    .fetch_all(&mut *connection)
    .await?;
    let mut artists = Vec::with_capacity(rows.len());
    for (bytes, name) in rows {
        let id = super::seed::decode_blob(&bytes)?;
        let ids = hearthsound_library::external_ids::ids_of(
            &mut connection,
            hearthsound_core::EntityKind::Artist,
            id,
        )
        .await?;
        artists.push(ArtistSeed { name, ids });
    }
    Ok(artists)
}

/// Fetches artist suggestions, logging and swallowing a failed call.
///
/// # Parameters
///
/// - `user`: the listener, for the log field.
/// - `query`: the query name, for the log field.
/// - `result`: the call's answer.
///
/// # Returns
///
/// The artists, or an empty list when the call failed.
fn artists_or_empty(
    user: Uuid,
    query: &'static str,
    result: Result<Vec<SuggestedArtist>, RadioError>,
) -> Vec<SuggestedArtist> {
    match result {
        Ok(artists) => artists,
        Err(error) => {
            tracing::debug!(
                %error,
                %user,
                query,
                "a discovery query failed while building a radio station"
            );
            Vec::new()
        }
    }
}

/// Fetches and merges one track list, logging and swallowing a failed call.
///
/// # Parameters
///
/// - `user`: the listener, for the log field.
/// - `query`: the query name, for the log field.
/// - `result`: the call's answer.
/// - `pool`, `index`, `weight`, `exclusions`: the merge inputs.
#[allow(clippy::too_many_arguments)]
fn merge_track_result(
    user: Uuid,
    query: &'static str,
    result: Result<Vec<SuggestedTrack>, RadioError>,
    pool: &mut Vec<Candidate>,
    index: &mut HashMap<String, usize>,
    weight: f32,
    exclusions: &Exclusions,
) {
    match result {
        Ok(tracks) => merge_suggestions(pool, index, tracks, weight, None, exclusions),
        Err(error) => {
            tracing::debug!(
                %error,
                %user,
                query,
                "a discovery query failed while building a radio station"
            );
        }
    }
}

/// Builds the initial candidate pool of a station.
///
/// # Parameters
///
/// - `source`: the discovery source.
/// - `database`: the open database, for the genre listener-artist lookup.
/// - `user`: the listener.
/// - `session`: the session id, used for deterministic jitter.
/// - `seed`: the read seed data.
/// - `exclusions`: the call's exclusions.
/// - `now`: the current time in unix milliseconds.
///
/// # Returns
///
/// The jittered, filtered, sorted and truncated candidate pool.
///
/// # Errors
///
/// Returns [`RadioError::Database`] or [`RadioError::Library`] when a read
/// fails.
pub(crate) async fn build(
    source: &dyn RadioSource,
    database: &Database,
    user: Uuid,
    session: Uuid,
    seed: &SeedData,
    exclusions: &Exclusions,
    now: i64,
) -> Result<Vec<Candidate>, RadioError> {
    let mut pool = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    match seed.kind {
        RadioSeedKind::Track => {
            let Some(track) = seed.seed_track.as_ref() else {
                return Err(RadioError::Corrupt(
                    "track seed carries no seed track".to_owned(),
                ));
            };
            merge_track_result(
                user,
                "similar-tracks",
                source.similar_tracks(&track.track, 100).await,
                &mut pool,
                &mut index,
                1.0,
                exclusions,
            );
            if let Some(primary) = &track.primary {
                let similar = artists_or_empty(
                    user,
                    "similar-artists",
                    source.similar_artists(primary, 8).await,
                );
                for (rank, artist) in similar.iter().take(8).enumerate() {
                    let artist_seed = ArtistSeed {
                        name: artist.name.clone(),
                        ids: artist.ids.clone(),
                    };
                    let weight = 0.6 * (1.0 - rank as f32 / 9.0);
                    merge_track_result(
                        user,
                        "artist-top-tracks",
                        source.artist_top_tracks(&artist_seed, 10).await,
                        &mut pool,
                        &mut index,
                        weight,
                        exclusions,
                    );
                }
                merge_track_result(
                    user,
                    "artist-top-tracks",
                    source.artist_top_tracks(primary, 10).await,
                    &mut pool,
                    &mut index,
                    0.3,
                    exclusions,
                );
            }
        }
        RadioSeedKind::Artist => {
            let Some(artist) = seed.artist_seed.as_ref() else {
                return Err(RadioError::Corrupt(
                    "artist seed carries no artist seed".to_owned(),
                ));
            };
            merge_track_result(
                user,
                "artist-top-tracks",
                source.artist_top_tracks(artist, 20).await,
                &mut pool,
                &mut index,
                0.8,
                exclusions,
            );
            let similar = artists_or_empty(
                user,
                "similar-artists",
                source.similar_artists(artist, 15).await,
            );
            for (rank, similar) in similar.iter().take(15).enumerate() {
                let artist_seed = ArtistSeed {
                    name: similar.name.clone(),
                    ids: similar.ids.clone(),
                };
                let weight = 1.0 - rank as f32 / 16.0;
                merge_track_result(
                    user,
                    "artist-top-tracks",
                    source.artist_top_tracks(&artist_seed, 10).await,
                    &mut pool,
                    &mut index,
                    weight,
                    exclusions,
                );
            }
        }
        RadioSeedKind::Album | RadioSeedKind::Playlist | RadioSeedKind::Queue => {
            for seed_track in vibe_seeds(&seed.vibe_tracks, VIBE_SEEDS as usize) {
                merge_track_result(
                    user,
                    "similar-tracks",
                    source.similar_tracks(&seed_track, 50).await,
                    &mut pool,
                    &mut index,
                    1.0,
                    exclusions,
                );
            }
            let artists = top_collection_artists(&seed.vibe_tracks, 3);
            for artist in artists {
                let similar = artists_or_empty(
                    user,
                    "similar-artists",
                    source.similar_artists(&artist, 5).await,
                );
                for similar in similar {
                    let artist_seed = ArtistSeed {
                        name: similar.name,
                        ids: similar.ids,
                    };
                    merge_track_result(
                        user,
                        "artist-top-tracks",
                        source.artist_top_tracks(&artist_seed, 5).await,
                        &mut pool,
                        &mut index,
                        0.5,
                        exclusions,
                    );
                }
            }
        }
        RadioSeedKind::Genre => {
            let Some(genre) = seed.genre.as_deref() else {
                return Err(RadioError::Corrupt(
                    "genre seed carries no genre".to_owned(),
                ));
            };
            merge_track_result(
                user,
                "genre-top-tracks",
                source.genre_top_tracks(genre, 100).await,
                &mut pool,
                &mut index,
                1.0,
                exclusions,
            );
            let top = artists_or_empty(
                user,
                "genre-top-artists",
                source.genre_top_artists(genre, 15).await,
            );
            for (rank, artist) in top.iter().take(15).enumerate() {
                let artist_seed = ArtistSeed {
                    name: artist.name.clone(),
                    ids: artist.ids.clone(),
                };
                let weight = 0.8 * (1.0 - rank as f32 / 16.0);
                merge_track_result(
                    user,
                    "artist-top-tracks",
                    source.artist_top_tracks(&artist_seed, 8).await,
                    &mut pool,
                    &mut index,
                    weight,
                    exclusions,
                );
            }
            for artist in genre_listener_artists(database, user, genre, now).await? {
                let similar = artists_or_empty(
                    user,
                    "similar-artists",
                    source.similar_artists(&artist, 5).await,
                );
                for similar in similar {
                    let artist_seed = ArtistSeed {
                        name: similar.name,
                        ids: similar.ids,
                    };
                    merge_track_result(
                        user,
                        "artist-top-tracks",
                        source.artist_top_tracks(&artist_seed, 5).await,
                        &mut pool,
                        &mut index,
                        0.4,
                        exclusions,
                    );
                }
            }
        }
    }

    for candidate in &mut pool {
        candidate.score *= jitter_factor(session, &candidate.key);
    }
    pool.retain(|candidate| {
        !exclusions.keys.contains(&candidate.key)
            && !candidate
                .artist_keys
                .iter()
                .any(|name| exclusions.disliked_artist_names.contains(name))
    });
    pool.sort_by(|left, right| right.score.total_cmp(&left.score));
    pool.truncate(POOL_MAX);
    Ok(pool)
}

/// Merges one drift-expansion suggestion list into the pool.
///
/// # Parameters
///
/// - `pool`, `index`: the live pool and its key index.
/// - `suggestions`: the drift list.
/// - `session`: the session id for jitter.
/// - `exclusions`: the call's exclusions.
pub(crate) fn merge_drift(
    pool: &mut Vec<Candidate>,
    index: &mut HashMap<String, usize>,
    suggestions: Vec<SuggestedTrack>,
    session: Uuid,
    exclusions: &Exclusions,
) {
    merge_suggestions(
        pool,
        index,
        suggestions,
        super::DRIFT_WEIGHT,
        Some(session),
        exclusions,
    );
}

/// The fixed inputs of one drift expansion.
#[derive(Clone, Copy)]
pub(crate) struct DriftContext<'a> {
    /// The open database.
    pub database: &'a Database,
    /// The discovery source for the expansion calls.
    pub source: &'a dyn RadioSource,
    /// The listener, for log fields.
    pub user: Uuid,
    /// The session id for jitter.
    pub session: Uuid,
    /// The session's served rows, oldest first.
    pub served: &'a [ServedRow],
    /// The call's exclusions.
    pub exclusions: &'a Exclusions,
}

/// Loads the drift track seeds from the last served tracks not yet expanded.
///
/// # Parameters
///
/// - `context`: the database, source, listener, session, served rows and
///   exclusions the expansion works from.
/// - `expanded`: the deduplication keys already used as drift seeds.
/// - `pool`, `index`: the pool to merge into.
///
/// # Returns
///
/// The expanded keys added to `expanded`.
///
/// # Errors
///
/// Returns [`RadioError`] when a read fails.
pub(crate) async fn expand_drift(
    context: &DriftContext<'_>,
    expanded: &mut Vec<String>,
    pool: &mut Vec<Candidate>,
    index: &mut HashMap<String, usize>,
) -> Result<(), RadioError> {
    let DriftContext {
        database,
        source,
        user,
        session,
        served,
        exclusions,
    } = *context;
    let already: HashSet<String> = expanded.iter().cloned().collect();
    let seeds: Vec<(Uuid, String)> = served
        .iter()
        .rev()
        .filter(|row| !already.contains(&row.dedupe_key))
        .take(DRIFT_SEEDS as usize)
        .map(|row| (row.track_id, row.dedupe_key.clone()))
        .collect();
    for (track_id, key) in seeds {
        expanded.push(key);
        let seed_track = {
            let mut connection = database.readers().acquire().await?;
            super::seed::load_seed_track(&mut connection, track_id).await?
        };
        let Some(seed_track) = seed_track else {
            continue;
        };
        match source.similar_tracks(&seed_track.track, DRIFT_LIMIT).await {
            Ok(tracks) => merge_drift(pool, index, tracks, session, exclusions),
            Err(error) => {
                tracing::debug!(
                    %error,
                    %user,
                    query = "drift-similar-tracks",
                    "a discovery query failed while expanding a radio station"
                );
            }
        }
    }
    Ok(())
}
