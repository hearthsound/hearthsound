//! Reading radio seeds into the data the station builder needs.
//!
//! A seed may be a track, artist, album, playlist, genre or the queue an
//! autoplay replaced. Each is read into a title, a seed reference, the tracks
//! that identify the seed collection, and the discovery inputs derived from it.

use std::collections::HashMap;

use hearthsound_catalog::{base_title, normalize};
use hearthsound_core::providers::{ArtistSeed, ExternalId, ISRC, MB_RECORDING, TrackSeed};
use hearthsound_core::{EntityId, EntityKind, IdPrefix};
use hearthsound_library::query::{self, QueueCollection, TrackView};
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::radio::{MAX_QUEUE_SEEDS, RadioError, RadioSeed, RadioSeedKind};

/// One track prepared as a seed input.
#[derive(Debug, Clone)]
pub(crate) struct SeedTrack {
    /// The stored track's row id.
    pub id: Uuid,
    /// The discovery seed for the track.
    pub track: TrackSeed,
    /// The primary credited artist, when one is known.
    pub primary: Option<ArtistSeed>,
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
    /// The collection's tracks in order, for album, playlist and queue seeds.
    pub vibe_tracks: Vec<SeedTrack>,
    /// The tracks of the seed collection, excluded from the pool.
    pub excluded_tracks: Vec<Uuid>,
    /// The folded genre name, for a genre seed.
    pub genre: Option<String>,
}

/// Reads one seed into its station inputs.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `user`: the listener whose playlist visibility and queue are read.
/// - `seed`: the seed to read.
///
/// # Returns
///
/// The seed's title, reference, collection tracks and derived discovery seeds.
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
) -> Result<SeedData, RadioError> {
    match seed {
        RadioSeed::Track(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Track, id);
            let Some(seed_track) = load_seed_track(conn, id).await? else {
                return Err(RadioError::NotFound);
            };
            Ok(SeedData {
                kind: RadioSeedKind::Track,
                seed_ref: entity.to_string(),
                title: format!("{} Radio", seed_track.track.title),
                excluded_tracks: vec![id],
                seed_track: Some(seed_track),
                artist_seed: None,
                vibe_tracks: Vec::new(),
                genre: None,
            })
        }
        RadioSeed::Artist(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Artist, id);
            let Some(artist) = hearthsound_library::artists::get_artist(conn, entity).await? else {
                return Err(RadioError::NotFound);
            };
            let ids =
                hearthsound_library::external_ids::ids_of(conn, EntityKind::Artist, id).await?;
            Ok(SeedData {
                kind: RadioSeedKind::Artist,
                seed_ref: entity.to_string(),
                title: format!("{} Radio", artist.name),
                seed_track: None,
                artist_seed: Some(ArtistSeed {
                    name: artist.name,
                    ids,
                }),
                vibe_tracks: Vec::new(),
                excluded_tracks: Vec::new(),
                genre: None,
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
            let mut vibe_tracks = Vec::with_capacity(track_ids.len());
            for bytes in track_ids {
                let track_id = decode_blob(&bytes)?;
                excluded_tracks.push(track_id);
                if let Some(track) = load_seed_track(conn, track_id).await? {
                    vibe_tracks.push(track);
                }
            }
            Ok(SeedData {
                kind: RadioSeedKind::Album,
                seed_ref: entity.to_string(),
                title: format!("{} Radio", album.title),
                seed_track: None,
                artist_seed: None,
                vibe_tracks,
                excluded_tracks,
                genre: None,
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
            let mut vibe_tracks = Vec::with_capacity(track_ids.len());
            for track_id in &track_ids {
                if let Some(track) = load_seed_track(conn, *track_id).await? {
                    vibe_tracks.push(track);
                }
            }
            Ok(SeedData {
                kind: RadioSeedKind::Playlist,
                seed_ref: entity.to_string(),
                title: format!("{name} Radio"),
                seed_track: None,
                artist_seed: None,
                vibe_tracks,
                excluded_tracks: track_ids,
                genre: None,
            })
        }
        RadioSeed::Genre(genre) => {
            let folded = query::fold_genre(&genre);
            if folded.is_empty() {
                return Err(RadioError::Invalid("genre is empty".to_owned()));
            }
            Ok(SeedData {
                kind: RadioSeedKind::Genre,
                seed_ref: folded.clone(),
                title: format!("{} Radio", genre_display(&folded)),
                seed_track: None,
                artist_seed: None,
                vibe_tracks: Vec::new(),
                excluded_tracks: Vec::new(),
                genre: Some(folded),
            })
        }
        RadioSeed::Queue(tracks) => {
            if tracks.is_empty() || tracks.len() > MAX_QUEUE_SEEDS {
                return Err(RadioError::Invalid(format!(
                    "a queue seed needs 1 to {MAX_QUEUE_SEEDS} tracks"
                )));
            }
            let mut vibe_tracks = Vec::new();
            for id in tracks {
                if let Some(track) = load_seed_track(conn, id).await? {
                    vibe_tracks.push(track);
                }
            }
            if vibe_tracks.is_empty() {
                return Err(RadioError::NotFound);
            }
            let excluded_tracks = vibe_tracks.iter().map(|track| track.id).collect();
            Ok(SeedData {
                kind: RadioSeedKind::Queue,
                seed_ref: String::new(),
                title: "Autoplay".to_owned(),
                seed_track: None,
                artist_seed: None,
                vibe_tracks,
                excluded_tracks,
                genre: None,
            })
        }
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
    let primary = match view.artists.first() {
        Some(artist) => {
            let ids = hearthsound_library::external_ids::ids_of(
                conn,
                EntityKind::Artist,
                artist.id.uuid(),
            )
            .await?;
            Some(ArtistSeed {
                name: artist.name.clone(),
                ids,
            })
        }
        None => track.artists.first().map(|name| ArtistSeed {
            name: name.clone(),
            ids: Vec::new(),
        }),
    };
    let primary_key = primary
        .as_ref()
        .map(|artist| normalize(&artist.name))
        .or_else(|| track.artists.first().map(|name| normalize(name)))
        .unwrap_or_default();
    let artist_keys = track
        .artists
        .iter()
        .map(|name| normalize(name))
        .filter(|name| !name.is_empty())
        .collect();
    let dedupe_key = format!("{primary_key}\u{1f}{}", base_title(&track.title));
    Ok(Some(SeedTrack {
        id,
        track,
        primary,
        primary_key,
        dedupe_key,
        artist_keys,
    }))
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

/// Groups tracks by primary artist and returns the round-robin vibe seeds.
///
/// # Parameters
///
/// - `tracks`: the collection's tracks in order.
/// - `limit`: maximum seeds to return.
///
/// # Returns
///
/// Up to `limit` tracks taken one per artist per round, with artist groups
/// ordered by how many tracks they contribute and ties kept in first-seen order.
pub(crate) fn vibe_seeds(tracks: &[SeedTrack], limit: usize) -> Vec<TrackSeed> {
    let mut groups: Vec<(String, Vec<&SeedTrack>)> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for track in tracks {
        if let Some(&index) = positions.get(&track.primary_key) {
            groups[index].1.push(track);
        } else {
            positions.insert(track.primary_key.clone(), groups.len());
            groups.push((track.primary_key.clone(), vec![track]));
        }
    }
    let mut order: Vec<usize> = (0..groups.len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(groups[index].1.len()));
    let mut seeds = Vec::new();
    let mut round = 0;
    loop {
        let mut any = false;
        for &index in &order {
            if let Some(track) = groups[index].1.get(round) {
                any = true;
                seeds.push(track.track.clone());
                if seeds.len() >= limit {
                    return seeds;
                }
            }
        }
        if !any {
            return seeds;
        }
        round += 1;
    }
}

/// Returns the most frequent primary artists of a collection.
///
/// # Parameters
///
/// - `tracks`: the collection's tracks.
/// - `limit`: maximum artists to return.
///
/// # Returns
///
/// The primary artists ordered by track count descending, ties broken by first
/// appearance.
pub(crate) fn top_collection_artists(tracks: &[SeedTrack], limit: usize) -> Vec<ArtistSeed> {
    let mut counts: Vec<(String, usize, Option<ArtistSeed>)> = Vec::new();
    for track in tracks {
        if let Some((_, count, _)) = counts
            .iter_mut()
            .find(|(key, _, _)| *key == track.primary_key)
        {
            *count += 1;
            continue;
        }
        counts.push((track.primary_key.clone(), 1, track.primary.clone()));
    }
    let mut order: Vec<usize> = (0..counts.len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(counts[index].1));
    order
        .into_iter()
        .filter_map(|index| counts[index].2.clone())
        .filter(|artist| !artist.name.is_empty())
        .take(limit)
        .collect()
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
}
