//! Reading radio seeds into the data the station builder needs.
//!
//! A seed may be a track, artist, album, playlist, genre or the queue an
//! autoplay replaced. Each is read into a title, a seed reference, the seed
//! songs the station expands from, and the tracks that identify the seed
//! collection.

use std::collections::{HashMap, HashSet};

use hearthsound_catalog::normalize;
use hearthsound_core::providers::{
    ArtistSeed, ExternalId, ISRC, MB_RECORDING, SuggestedTrack, TrackSeed,
};
use hearthsound_core::{EntityId, EntityKind, IdPrefix};
use hearthsound_library::query::{self, QueueCollection, TrackView};
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::radio::pool::{candidate_key, key_from_primary, session_hash};
use crate::radio::{MAX_QUEUE_SEEDS, MAX_SEEDS, RadioError, RadioSeed, RadioSeedKind, RadioSource};

/// One seed song a station expands from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SeedSong {
    /// The seed's deduplication key.
    pub key: String,
    /// The discovery seed for the song.
    pub track: TrackSeed,
}

/// One track prepared as a seed input.
#[derive(Debug, Clone)]
pub(crate) struct SeedTrack {
    /// The stored track's row id.
    pub id: Uuid,
    /// The discovery seed for the track.
    pub track: TrackSeed,
    /// The normalized primary artist name, empty when none is known.
    pub primary_key: String,
    /// The track's deduplication key.
    pub dedupe_key: String,
    /// The normalized names of every credited artist.
    pub artist_keys: Vec<String>,
}

/// Everything the station builder reads from one seed.
#[derive(Debug, Clone)]
pub(crate) struct SeedData {
    /// The seed kind stored with the session.
    pub kind: RadioSeedKind,
    /// The seed's reference stored with the session.
    pub seed_ref: String,
    /// The station title.
    pub title: String,
    /// The seed track served at position zero, for a track seed.
    pub seed_track: Option<SeedTrack>,
    /// The artist seed, for an artist seed.
    pub artist_seed: Option<ArtistSeed>,
    /// The seed artist's row id, for an artist seed.
    pub artist_id: Option<Uuid>,
    /// The seed songs the station expands from, in order.
    pub seeds: Vec<SeedSong>,
    /// The tracks of the seed collection, excluded from the pool.
    pub excluded_tracks: Vec<Uuid>,
    /// The folded genre name, for a genre seed.
    pub genre: Option<String>,
    /// Genre top tracks that seed a genre with no listener plays; they are
    /// added as candidates too.
    pub genre_top_tracks: Vec<SuggestedTrack>,
}

/// Reads one seed into its station inputs.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `user`: the listener whose playlist visibility and plays are read.
/// - `seed`: the seed to read.
/// - `session`: the session id used to shuffle collection songs.
/// - `now`: the current time in unix milliseconds.
/// - `recent_days`: days of plays a genre seed reads.
///
/// # Returns
///
/// The seed's title, reference, seed songs and excluded collection tracks.
///
/// # Errors
///
/// Returns [`RadioError::NotFound`] when the seed row does not exist,
/// [`RadioError::Invalid`] for an empty genre or an unusable queue, and
/// [`RadioError::Database`] or [`RadioError::Library`] when a read fails.
pub(crate) async fn read(
    conn: &mut SqliteConnection,
    user: Uuid,
    seed: RadioSeed,
    session: Uuid,
    now: i64,
    recent_days: u32,
) -> Result<SeedData, RadioError> {
    match seed {
        RadioSeed::Track(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Track, id);
            let Some(seed_track) = load_seed_track(conn, id).await? else {
                return Err(RadioError::NotFound);
            };
            let seeds = vec![seed_song(&seed_track)];
            Ok(SeedData {
                kind: RadioSeedKind::Track,
                seed_ref: entity.to_string(),
                title: format!("{} Radio", seed_track.track.title),
                excluded_tracks: vec![id],
                seed_track: Some(seed_track),
                artist_seed: None,
                artist_id: None,
                seeds,
                genre: None,
                genre_top_tracks: Vec::new(),
            })
        }
        RadioSeed::Artist(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Artist, id);
            let Some(artist) = hearthsound_library::artists::get_artist(conn, entity).await? else {
                return Err(RadioError::NotFound);
            };
            let ids =
                hearthsound_library::external_ids::ids_of(conn, EntityKind::Artist, id).await?;
            let artist_seed = ArtistSeed {
                name: artist.name.clone(),
                ids,
            };
            let mut seeds: Vec<SeedSong> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            let played: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT p.track_id FROM plays p \
                 JOIN track_artists ta ON ta.track_id = p.track_id AND ta.position = 0 \
                 WHERE p.user_id = ? AND p.audio_delivered = 1 AND ta.artist_id = ? \
                 GROUP BY p.track_id \
                 ORDER BY COUNT(*) DESC, MAX(p.started_at) DESC, p.track_id \
                 LIMIT 10",
            )
            .bind(user.as_bytes().as_slice())
            .bind(id.as_bytes().as_slice())
            .fetch_all(&mut *conn)
            .await?;
            for bytes in played {
                let track_id = decode_blob(&bytes)?;
                if let Some(seed_track) = load_seed_track(conn, track_id).await? {
                    push_seed_song(&mut seeds, &mut seen, &seed_track);
                }
            }
            let stored: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT track_id FROM artist_top_tracks WHERE artist_id = ? \
                 ORDER BY position LIMIT 10",
            )
            .bind(id.as_bytes().as_slice())
            .fetch_all(&mut *conn)
            .await?;
            for bytes in stored {
                let track_id = decode_blob(&bytes)?;
                if let Some(seed_track) = load_seed_track(conn, track_id).await? {
                    push_seed_song(&mut seeds, &mut seen, &seed_track);
                }
            }
            Ok(SeedData {
                kind: RadioSeedKind::Artist,
                seed_ref: entity.to_string(),
                title: format!("{} Radio", artist.name),
                seed_track: None,
                artist_seed: Some(artist_seed),
                artist_id: Some(id),
                seeds,
                excluded_tracks: Vec::new(),
                genre: None,
                genre_top_tracks: Vec::new(),
            })
        }
        RadioSeed::Album(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Album, id);
            let Some(album) = hearthsound_library::albums::get_album(conn, entity).await? else {
                return Err(RadioError::NotFound);
            };
            let track_ids: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT id FROM tracks WHERE album_id = ? \
                 ORDER BY disc_number, track_number, id",
            )
            .bind(id.as_bytes().as_slice())
            .fetch_all(&mut *conn)
            .await?;
            let mut excluded_tracks = Vec::with_capacity(track_ids.len());
            let mut loaded = Vec::with_capacity(track_ids.len());
            for bytes in track_ids {
                let track_id = decode_blob(&bytes)?;
                excluded_tracks.push(track_id);
                if let Some(track) = load_seed_track(conn, track_id).await? {
                    loaded.push(track);
                }
            }
            loaded.sort_by_key(|track| session_hash(session, &track.dedupe_key));
            let seeds = distinct_seed_songs(&loaded, MAX_SEEDS);
            Ok(SeedData {
                kind: RadioSeedKind::Album,
                seed_ref: entity.to_string(),
                title: format!("{} Radio", album.title),
                seed_track: None,
                artist_seed: None,
                artist_id: None,
                seeds,
                excluded_tracks,
                genre: None,
                genre_top_tracks: Vec::new(),
            })
        }
        RadioSeed::Playlist(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Playlist, id);
            let Some(items) = query::queue(conn, user, QueueCollection::Playlist(entity)).await?
            else {
                return Err(RadioError::NotFound);
            };
            let name: Option<String> =
                sqlx::query_scalar("SELECT name FROM playlists WHERE id = ?")
                    .bind(id.as_bytes().as_slice())
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some(name) = name else {
                return Err(RadioError::NotFound);
            };
            let track_ids: Vec<Uuid> = items.into_iter().map(|item| item.track_id.uuid()).collect();
            let mut loaded = Vec::with_capacity(track_ids.len());
            for track_id in &track_ids {
                if let Some(track) = load_seed_track(conn, *track_id).await? {
                    loaded.push(track);
                }
            }
            let seeds = playlist_seeds(&loaded, session);
            Ok(SeedData {
                kind: RadioSeedKind::Playlist,
                seed_ref: entity.to_string(),
                title: format!("{name} Radio"),
                seed_track: None,
                artist_seed: None,
                artist_id: None,
                seeds,
                excluded_tracks: track_ids,
                genre: None,
                genre_top_tracks: Vec::new(),
            })
        }
        RadioSeed::Genre(genre) => {
            let folded = query::fold_genre(&genre);
            if folded.is_empty() {
                return Err(RadioError::Invalid("genre is empty".to_owned()));
            }
            let seeds = genre_seeds(conn, user, &folded, now, recent_days).await?;
            Ok(SeedData {
                kind: RadioSeedKind::Genre,
                seed_ref: folded.clone(),
                title: format!("{} Radio", genre_display(&folded)),
                seed_track: None,
                artist_seed: None,
                artist_id: None,
                seeds,
                excluded_tracks: Vec::new(),
                genre: Some(folded),
                genre_top_tracks: Vec::new(),
            })
        }
        RadioSeed::Queue(tracks) => {
            if tracks.is_empty() || tracks.len() > MAX_QUEUE_SEEDS {
                return Err(RadioError::Invalid(format!(
                    "a queue seed needs 1 to {MAX_QUEUE_SEEDS} tracks"
                )));
            }
            let mut loaded = Vec::new();
            for id in tracks {
                if let Some(track) = load_seed_track(conn, id).await? {
                    loaded.push(track);
                }
            }
            if loaded.is_empty() {
                return Err(RadioError::NotFound);
            }
            let excluded_tracks = loaded.iter().map(|track| track.id).collect();
            let seeds = distinct_seed_songs(&loaded, MAX_SEEDS);
            Ok(SeedData {
                kind: RadioSeedKind::Queue,
                seed_ref: String::new(),
                title: "Autoplay".to_owned(),
                seed_track: None,
                artist_seed: None,
                artist_id: None,
                seeds,
                excluded_tracks,
                genre: None,
                genre_top_tracks: Vec::new(),
            })
        }
    }
}

/// Completes the seed songs that need a discovery answer.
///
/// An artist seed under five local seed songs asks the discovery source for
/// the artist's top tracks. A genre seed with no listener plays in the window
/// asks for the genre's top tracks; those tracks become both seed songs and
/// candidates.
///
/// # Parameters
///
/// - `source`: the discovery source.
/// - `data`: the seed data to complete in place.
pub(crate) async fn complete(source: &dyn RadioSource, data: &mut SeedData) {
    match data.kind {
        RadioSeedKind::Artist => {
            if data.seeds.len() < 5
                && let Some(artist) = data.artist_seed.clone()
            {
                match source.artist_top_tracks(&artist, 10).await {
                    Ok(tracks) => append_suggestion_seeds(&mut data.seeds, &tracks),
                    Err(error) => tracing::debug!(
                        %error,
                        artist = %artist.name,
                        "artist top tracks could not complete the radio seeds"
                    ),
                }
            }
        }
        RadioSeedKind::Genre => {
            if data.seeds.is_empty()
                && let Some(genre) = data.genre.clone()
            {
                match source.genre_top_tracks(&genre, 25).await {
                    Ok(tracks) => {
                        append_suggestion_seeds(&mut data.seeds, &tracks);
                        data.genre_top_tracks = tracks;
                    }
                    Err(error) => tracing::debug!(
                        %error,
                        genre = %genre,
                        "genre top tracks could not complete the radio seeds"
                    ),
                }
            }
        }
        _ => {}
    }
}

/// Reads the listener's songs in one genre as round-robin seeds.
///
/// Artists are ordered by play count, then latest play; songs of one artist by
/// play count, then latest play. One song per artist is taken per round, so the
/// two artists named on a genre station card seed it first.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `user`: the listener.
/// - `genre`: the folded genre name.
/// - `now`: the current time in unix milliseconds.
/// - `recent_days`: days of plays that count.
///
/// # Returns
///
/// Up to [`MAX_SEEDS`] seed songs.
///
/// # Errors
///
/// Returns [`RadioError::Database`] or [`RadioError::Corrupt`] when a read
/// fails.
async fn genre_seeds(
    conn: &mut SqliteConnection,
    user: Uuid,
    genre: &str,
    now: i64,
    recent_days: u32,
) -> Result<Vec<SeedSong>, RadioError> {
    let cutoff = now - i64::from(recent_days) * 86_400_000;
    let rows: Vec<(Vec<u8>, Vec<u8>, i64, i64)> = sqlx::query_as(
        "SELECT ta.artist_id, p.track_id, COUNT(*) AS plays, MAX(p.started_at) AS latest \
         FROM plays p \
         JOIN tracks t ON t.id = p.track_id \
         JOIN track_artists ta ON ta.track_id = p.track_id AND ta.position = 0 \
         WHERE p.user_id = ? AND p.audio_delivered = 1 AND p.started_at >= ? \
           AND (EXISTS (SELECT 1 FROM track_genres tg JOIN genres g ON g.id = tg.genre_id \
                        WHERE tg.track_id = t.id AND g.name = ?) \
             OR EXISTS (SELECT 1 FROM album_genres ag JOIN genres g ON g.id = ag.genre_id \
                        WHERE ag.album_id = t.album_id AND g.name = ?)) \
         GROUP BY ta.artist_id, p.track_id \
         ORDER BY ta.artist_id, plays DESC, latest DESC, p.track_id",
    )
    .bind(user.as_bytes().as_slice())
    .bind(cutoff)
    .bind(genre)
    .bind(genre)
    .fetch_all(&mut *conn)
    .await?;

    struct GenresArtist {
        key: Vec<u8>,
        total: i64,
        latest: i64,
        songs: Vec<(Uuid, i64, i64)>,
    }
    let mut artists: Vec<GenresArtist> = Vec::new();
    for (artist_bytes, track_bytes, plays, latest) in rows {
        let track_id = decode_blob(&track_bytes)?;
        if let Some(artist) = artists.iter_mut().find(|artist| artist.key == artist_bytes) {
            artist.total += plays;
            artist.latest = artist.latest.max(latest);
            artist.songs.push((track_id, plays, latest));
        } else {
            artists.push(GenresArtist {
                key: artist_bytes,
                total: plays,
                latest,
                songs: vec![(track_id, plays, latest)],
            });
        }
    }
    for artist in &mut artists {
        artist.songs.sort_by(|left, right| {
            right
                .1
                .cmp(&left.1)
                .then_with(|| right.2.cmp(&left.2))
                .then_with(|| left.0.cmp(&right.0))
        });
    }
    artists.sort_by(|left, right| {
        right
            .total
            .cmp(&left.total)
            .then_with(|| right.latest.cmp(&left.latest))
            .then_with(|| left.key.cmp(&right.key))
    });

    let mut seeds = Vec::new();
    let mut seen = HashSet::new();
    let mut round = 0usize;
    loop {
        let mut any = false;
        for artist in &artists {
            if let Some((track_id, _, _)) = artist.songs.get(round) {
                any = true;
                if let Some(seed_track) = load_seed_track(conn, *track_id).await? {
                    push_seed_song(&mut seeds, &mut seen, &seed_track);
                    if seeds.len() >= MAX_SEEDS {
                        return Ok(seeds);
                    }
                }
            }
        }
        if !any {
            return Ok(seeds);
        }
        round += 1;
    }
}

/// Returns the seed songs of a playlist, round-robin across artists.
///
/// Groups are ordered and the songs within each group are ordered by the
/// session hash, so one session's playlist station differs from another's
/// while remains reproducible.
///
/// # Parameters
///
/// - `tracks`: the playlist's loaded tracks.
/// - `session`: the session id.
///
/// # Returns
///
/// Up to [`MAX_SEEDS`] seed songs.
fn playlist_seeds(tracks: &[SeedTrack], session: Uuid) -> Vec<SeedSong> {
    let mut groups: Vec<(String, Vec<&SeedTrack>)> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for track in tracks {
        let group_key = if track.primary_key.is_empty() {
            format!("~{}", track.dedupe_key)
        } else {
            track.primary_key.clone()
        };
        match positions.get(&group_key) {
            Some(&index) => groups[index].1.push(track),
            None => {
                positions.insert(group_key.clone(), groups.len());
                groups.push((group_key, vec![track]));
            }
        }
    }
    for (_, members) in &mut groups {
        members.sort_by_key(|track| session_hash(session, &track.dedupe_key));
    }
    groups.sort_by_key(|(key, _)| session_hash(session, key));

    let mut seeds = Vec::new();
    let mut seen = HashSet::new();
    let mut round = 0usize;
    loop {
        let mut any = false;
        for (_, members) in &groups {
            if let Some(track) = members.get(round) {
                any = true;
                if seen.insert(track.dedupe_key.clone()) {
                    seeds.push(seed_song(track));
                    if seeds.len() >= MAX_SEEDS {
                        return seeds;
                    }
                }
            }
        }
        if !any {
            return seeds;
        }
        round += 1;
    }
}

/// Reads one stored track as a seed input.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `id`: the track's row id.
///
/// # Returns
///
/// The prepared seed, or `None` when the track does not exist.
///
/// # Errors
///
/// Returns [`RadioError::Database`], [`RadioError::Library`] or
/// [`RadioError::Corrupt`] when a read fails or a stored id is malformed.
pub(crate) async fn load_seed_track(
    conn: &mut SqliteConnection,
    id: Uuid,
) -> Result<Option<SeedTrack>, RadioError> {
    let entity = EntityId::from_uuid(IdPrefix::Track, id);
    let Some(view) = query::track_any(conn, entity).await? else {
        return Ok(None);
    };
    let ids = hearthsound_library::external_ids::ids_of(conn, EntityKind::Track, id).await?;
    let track = track_seed(&view, &ids);
    let primary_name = view
        .artists
        .first()
        .map(|artist| artist.name.clone())
        .or_else(|| track.artists.first().cloned())
        .unwrap_or_default();
    let primary_key = normalize(&primary_name);
    let artist_keys = track
        .artists
        .iter()
        .map(|name| normalize(name))
        .filter(|name| !name.is_empty())
        .collect();
    let dedupe_key = key_from_primary(&primary_name, &track.title);
    Ok(Some(SeedTrack {
        id,
        track,
        primary_key,
        dedupe_key,
        artist_keys,
    }))
}

/// Returns the transport seed song of one loaded track.
fn seed_song(track: &SeedTrack) -> SeedSong {
    SeedSong {
        key: track.dedupe_key.clone(),
        track: track.track.clone(),
    }
}

/// Adds a track's seed song when its key is new and the limit allows.
fn push_seed_song(seeds: &mut Vec<SeedSong>, seen: &mut HashSet<String>, track: &SeedTrack) {
    if seeds.len() < MAX_SEEDS && seen.insert(track.dedupe_key.clone()) {
        seeds.push(seed_song(track));
    }
}

/// Builds the distinct seed songs of a track list in order.
fn distinct_seed_songs(tracks: &[SeedTrack], limit: usize) -> Vec<SeedSong> {
    let mut seeds = Vec::new();
    let mut seen = HashSet::new();
    for track in tracks {
        if seeds.len() >= limit {
            break;
        }
        if seen.insert(track.dedupe_key.clone()) {
            seeds.push(seed_song(track));
        }
    }
    seeds
}

/// Appends discovery suggestions as seed songs, skipping duplicates.
fn append_suggestion_seeds(seeds: &mut Vec<SeedSong>, tracks: &[SuggestedTrack]) {
    let mut seen: HashSet<String> = seeds.iter().map(|seed| seed.key.clone()).collect();
    for track in tracks {
        if seeds.len() >= MAX_SEEDS {
            break;
        }
        let key = candidate_key(&track.artists, &track.title);
        if seen.insert(key.clone()) {
            seeds.push(SeedSong {
                key,
                track: TrackSeed {
                    title: track.title.clone(),
                    artists: track.artists.clone(),
                    ids: canonical_seed_ids(&track.ids),
                },
            });
        }
    }
}

/// Returns the track ids of a persisted seed collection that must be excluded.
///
/// Track, album and playlist seeds derive their collection from the seed
/// reference. Queue seeds carry none here; a client's autoplay exclude list
/// names the queue's own tracks.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `kind`: the session's seed kind.
/// - `seed_ref`: the session's seed reference.
///
/// # Returns
///
/// The collection's track ids, empty when the seed has none or its row vanished.
///
/// # Errors
///
/// Returns [`RadioError::Database`] when a read fails.
pub(crate) async fn exclusion_tracks(
    conn: &mut SqliteConnection,
    kind: RadioSeedKind,
    seed_ref: &str,
) -> Result<Vec<Uuid>, RadioError> {
    match kind {
        RadioSeedKind::Track => {
            let Ok(entity) = EntityId::parse(seed_ref) else {
                return Ok(Vec::new());
            };
            if entity.kind() == IdPrefix::Track {
                Ok(vec![entity.uuid()])
            } else {
                Ok(Vec::new())
            }
        }
        RadioSeedKind::Album => {
            let Ok(entity) = EntityId::parse(seed_ref) else {
                return Ok(Vec::new());
            };
            if entity.kind() != IdPrefix::Album {
                return Ok(Vec::new());
            }
            let rows: Vec<Vec<u8>> = sqlx::query_scalar("SELECT id FROM tracks WHERE album_id = ?")
                .bind(entity.uuid().as_bytes().as_slice())
                .fetch_all(&mut *conn)
                .await?;
            rows.iter().map(|bytes| decode_blob(bytes)).collect()
        }
        RadioSeedKind::Playlist => {
            let Ok(entity) = EntityId::parse(seed_ref) else {
                return Ok(Vec::new());
            };
            if entity.kind() != IdPrefix::Playlist {
                return Ok(Vec::new());
            }
            let rows: Vec<Vec<u8>> = sqlx::query_scalar(
                "SELECT track_id FROM playlist_tracks WHERE playlist_id = ? ORDER BY position",
            )
            .bind(entity.uuid().as_bytes().as_slice())
            .fetch_all(&mut *conn)
            .await?;
            rows.iter().map(|bytes| decode_blob(bytes)).collect()
        }
        RadioSeedKind::Artist | RadioSeedKind::Genre | RadioSeedKind::Queue => Ok(Vec::new()),
    }
}

/// Builds the discovery seed of a stored track.
///
/// # Parameters
///
/// - `view`: the stored track.
/// - `ids`: the track's stored identifiers.
///
/// # Returns
///
/// The title, the credit names in order, and the canonical identifiers a
/// discovery query answers from.
pub(crate) fn track_seed(view: &TrackView, ids: &[ExternalId]) -> TrackSeed {
    let mut artists: Vec<String> = view
        .artists
        .iter()
        .map(|artist| artist.name.clone())
        .collect();
    if artists.is_empty() {
        artists.extend(view.track.display_artist.clone());
    }
    TrackSeed {
        title: view.track.title.clone(),
        artists,
        ids: canonical_seed_ids(ids),
    }
}

/// Returns the identifiers a discovery query answers from.
///
/// # Parameters
///
/// - `ids`: the stored identifiers of a track.
///
/// # Returns
///
/// The ISRC and MusicBrainz recording identifiers, which are the ones a
/// discovery service matches on.
pub(crate) fn canonical_seed_ids(ids: &[ExternalId]) -> Vec<ExternalId> {
    ids.iter()
        .filter(|id| matches!(id.namespace.as_str(), ISRC | MB_RECORDING) && !id.value.is_empty())
        .cloned()
        .collect()
}

/// Formats a stored lowercase genre name for display.
///
/// The stored genre is split on spaces and hyphens, keeping the separators. A
/// word with no vowel (`aeiouy`) becomes uppercase; any other word gets its
/// first letter uppercased.
///
/// # Parameters
///
/// - `genre`: the stored folded genre name.
///
/// # Returns
///
/// The display form, for example `R&B`, `Hip-Hop` or `Indie Rock`.
///
/// # Examples
///
/// ```
/// # use hearthsound_activity::radio::genre_display;
/// assert_eq!(genre_display("hip-hop"), "Hip-Hop");
/// assert_eq!(genre_display("r&b"), "R&B");
/// assert_eq!(genre_display("indie rock"), "Indie Rock");
/// ```
pub fn genre_display(genre: &str) -> String {
    let mut out = String::with_capacity(genre.len());
    let mut word = String::new();
    let fold_word = |word: &str| -> String {
        if word.is_empty() {
            return String::new();
        }
        let has_vowel = word.chars().any(|character| {
            matches!(
                character.to_ascii_lowercase(),
                'a' | 'e' | 'i' | 'o' | 'u' | 'y'
            )
        });
        if has_vowel {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        } else {
            word.to_uppercase()
        }
    };
    for character in genre.chars() {
        if character == ' ' || character == '-' {
            out.push_str(&fold_word(&word));
            word.clear();
            out.push(character);
        } else {
            word.push(character);
        }
    }
    out.push_str(&fold_word(&word));
    out
}

/// Decodes a 16-byte stored id.
///
/// # Parameters
///
/// - `bytes`: the stored blob.
///
/// # Returns
///
/// The decoded UUID.
///
/// # Errors
///
/// Returns [`RadioError::Corrupt`] when the blob is not 16 bytes.
pub(crate) fn decode_blob(bytes: &[u8]) -> Result<Uuid, RadioError> {
    Uuid::from_slice(bytes).map_err(|error| RadioError::Corrupt(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genre_display_capitalises_words_and_keeps_separators() {
        assert_eq!(genre_display("hip-hop"), "Hip-Hop");
        assert_eq!(genre_display("indie rock"), "Indie Rock");
        assert_eq!(genre_display("r&b"), "R&B");
        assert_eq!(genre_display("drum and bass"), "Drum And Bass");
        assert_eq!(genre_display(""), "");
    }

    #[test]
    fn song_title_folding_ignores_featured_credits() {
        assert_eq!(
            hearthsound_catalog::song_title("Money Trees (feat. Jay Rock)"),
            "money trees"
        );
    }
}
