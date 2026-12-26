//! The Recommended Stations shelf: the listener's top artists and genres.
//!
//! Stations come from the last `window_days` days of delivered plays. An artist
//! station needs at least three plays and is dropped when the listener dislikes
//! the artist; a genre station needs at least three plays, is not a stoplist
//! name, and takes its two top artists from the same window.

use std::collections::{HashMap, HashSet};

use hearthsound_core::EntityKind;
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::radio::seed::{decode_blob, genre_display};
use crate::radio::{
    GENRE_STOPLIST, MAX_STATIONS, MIN_STATION_PLAYS, RadioError, map_activity_error,
};

/// How an artist or genre station was seeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StationSeed {
    /// An artist station.
    Artist(Uuid),
    /// A genre station, carrying the folded stored genre name.
    Genre(String),
}

/// One recommended station card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioStation {
    /// The station's seed.
    pub seed: StationSeed,
    /// The artist name or the stored folded genre name.
    pub name: String,
    /// The two artist names that make the subtitle, when there are any.
    pub names: Vec<String>,
    /// Up to four album ids for the cover mosaic.
    pub albums: Vec<Uuid>,
}

impl RadioStation {
    /// Formats the station's display title.
    ///
    /// # Returns
    ///
    /// `<artist name> Radio` or `<genre display> Radio`.
    pub fn title(&self) -> String {
        match &self.seed {
            StationSeed::Artist(_) => format!("{} Radio", self.name),
            StationSeed::Genre(_) => format!("{} Radio", genre_display(&self.name)),
        }
    }
}

/// One artist-station aggregate row.
struct ArtistStationRow {
    artist_id: Uuid,
    name: String,
}

/// One genre-station aggregate.
struct GenreAggregate {
    count: usize,
    latest: i64,
    albums: Vec<(Uuid, i64)>,
}

/// Lists the listener's recommended stations interleaved artist, genre, ... .
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `user`: the listener.
/// - `now`: the current time in unix milliseconds.
/// - `window_days`: how many days of plays count.
/// - `limit`: maximum stations to return; clamped to 24.
///
/// # Returns
///
/// Up to `limit` stations, alternating artists and genres while both sides have
/// one, then continuing with whichever side remains.
///
/// # Errors
///
/// Returns [`RadioError`] when a read fails.
pub async fn stations(
    conn: &mut SqliteConnection,
    user: Uuid,
    now: i64,
    window_days: i64,
    limit: u32,
) -> Result<Vec<RadioStation>, RadioError> {
    let cap = (limit as usize).min(MAX_STATIONS);
    if cap == 0 {
        return Ok(Vec::new());
    }
    let cutoff = now - window_days.max(0) * 86_400_000;
    let artists = artist_stations(conn, user, cutoff, cap).await?;
    let genres = genre_stations(conn, user, cutoff, cap).await?;

    let mut stations = Vec::with_capacity(cap);
    let mut artists = artists.into_iter();
    let mut genres = genres.into_iter();
    while stations.len() < cap {
        let mut added = false;
        if let Some(station) = artists.next() {
            stations.push(station);
            added = true;
            if stations.len() >= cap {
                break;
            }
        }
        if let Some(station) = genres.next() {
            stations.push(station);
            added = true;
        }
        if !added {
            break;
        }
    }
    Ok(stations)
}

/// Reads the listener's top artist stations.
async fn artist_stations(
    conn: &mut SqliteConnection,
    user: Uuid,
    cutoff: i64,
    limit: usize,
) -> Result<Vec<RadioStation>, RadioError> {
    let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
        "SELECT ta.artist_id, a.name \
         FROM plays p \
         JOIN track_artists ta ON ta.track_id = p.track_id AND ta.position = 0 \
         JOIN artists a ON a.id = ta.artist_id \
         WHERE p.user_id = ? AND p.audio_delivered = 1 AND p.started_at >= ? \
         GROUP BY ta.artist_id, a.name \
         HAVING COUNT(*) >= ? \
         ORDER BY COUNT(*) DESC, MAX(p.started_at) DESC, ta.artist_id",
    )
    .bind(user.as_bytes().as_slice())
    .bind(cutoff)
    .bind(MIN_STATION_PLAYS as i64)
    .fetch_all(&mut *conn)
    .await?;
    let mut candidates = Vec::with_capacity(rows.len());
    for (bytes, name) in rows {
        candidates.push(ArtistStationRow {
            artist_id: decode_blob(&bytes)?,
            name,
        });
    }
    let ids: Vec<Uuid> = candidates.iter().map(|row| row.artist_id).collect();
    let disliked = crate::disliked_ids(conn, user, EntityKind::Artist, &ids)
        .await
        .map_err(map_activity_error)?;
    let mut stations = Vec::new();
    for row in candidates {
        if disliked.contains(&row.artist_id) {
            continue;
        }
        let albums = artist_albums(conn, user, cutoff, row.artist_id).await?;
        let names = artist_names(conn, row.artist_id).await?;
        stations.push(RadioStation {
            seed: StationSeed::Artist(row.artist_id),
            name: row.name,
            names,
            albums,
        });
        if stations.len() >= limit {
            break;
        }
    }
    Ok(stations)
}

/// Reads up to four album ids the listener played from one artist, newest first.
async fn artist_albums(
    conn: &mut SqliteConnection,
    user: Uuid,
    cutoff: i64,
    artist_id: Uuid,
) -> Result<Vec<Uuid>, RadioError> {
    let rows: Vec<Vec<u8>> = sqlx::query_scalar(
        "SELECT t.album_id \
         FROM plays p JOIN tracks t ON t.id = p.track_id \
         WHERE p.user_id = ? AND p.audio_delivered = 1 AND p.started_at >= ? \
           AND t.album_id IS NOT NULL \
           AND EXISTS (SELECT 1 FROM track_artists ta WHERE ta.track_id = p.track_id \
                       AND ta.position = 0 AND ta.artist_id = ?) \
         GROUP BY t.album_id ORDER BY MAX(p.started_at) DESC, t.album_id LIMIT 4",
    )
    .bind(user.as_bytes().as_slice())
    .bind(cutoff)
    .bind(artist_id.as_bytes().as_slice())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(|bytes| decode_blob(bytes)).collect()
}

/// Reads the first two stored similar-artist names.
async fn artist_names(
    conn: &mut SqliteConnection,
    artist_id: Uuid,
) -> Result<Vec<String>, RadioError> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT a.name FROM artist_similar s JOIN artists a ON a.id = s.similar_id \
         WHERE s.artist_id = ? ORDER BY s.position LIMIT 2",
    )
    .bind(artist_id.as_bytes().as_slice())
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().filter(|name| !name.is_empty()).collect())
}

/// One genre station query row: name, play id, album id and play time.
type GenreStationRow = (String, Vec<u8>, Option<Vec<u8>>, i64);

/// Reads the listener's top genre stations.
async fn genre_stations(
    conn: &mut SqliteConnection,
    user: Uuid,
    cutoff: i64,
    limit: usize,
) -> Result<Vec<RadioStation>, RadioError> {
    let rows: Vec<GenreStationRow> = sqlx::query_as(
        "SELECT DISTINCT g.name, pg.play_id, pg.album_id, pg.started_at \
         FROM (SELECT p.id AS play_id, p.track_id, p.started_at, t.album_id \
               FROM plays p JOIN tracks t ON t.id = p.track_id \
               WHERE p.user_id = ? AND p.audio_delivered = 1 AND p.started_at >= ?) pg \
         JOIN (SELECT tg.track_id AS track_id, tg.genre_id FROM track_genres tg \
               UNION \
               SELECT t2.id AS track_id, ag.genre_id FROM album_genres ag \
               JOIN tracks t2 ON t2.album_id = ag.album_id) rel \
           ON rel.track_id = pg.track_id \
         JOIN genres g ON g.id = rel.genre_id",
    )
    .bind(user.as_bytes().as_slice())
    .bind(cutoff)
    .fetch_all(&mut *conn)
    .await?;

    let mut aggregates: HashMap<String, GenreAggregate> = HashMap::new();
    let mut play_ids: HashMap<String, HashSet<Vec<u8>>> = HashMap::new();
    for (name, play_id, album_id, started_at) in rows {
        let seen = play_ids.entry(name.clone()).or_default();
        if !seen.insert(play_id) {
            continue;
        }
        let aggregate = aggregates.entry(name).or_insert_with(|| GenreAggregate {
            count: 0,
            latest: started_at,
            albums: Vec::new(),
        });
        aggregate.count += 1;
        aggregate.latest = aggregate.latest.max(started_at);
        if let Some(bytes) = album_id {
            let album = decode_blob(&bytes)?;
            if let Some((_, latest)) = aggregate.albums.iter_mut().find(|(id, _)| *id == album) {
                *latest = (*latest).max(started_at);
            } else {
                aggregate.albums.push((album, started_at));
            }
        }
    }

    let mut sortable: Vec<(String, GenreAggregate)> = aggregates
        .into_iter()
        .filter(|(name, aggregate)| {
            aggregate.count >= MIN_STATION_PLAYS
                && !GENRE_STOPLIST.contains(&name.to_lowercase().as_str())
        })
        .collect();
    sortable.sort_by(|(left_name, left), (right_name, right)| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| right.latest.cmp(&left.latest))
            .then_with(|| left_name.cmp(right_name))
    });

    let mut stations = Vec::new();
    for (name, mut aggregate) in sortable {
        if stations.len() >= limit {
            break;
        }
        aggregate
            .albums
            .sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(&right.0)));
        let albums = aggregate
            .albums
            .into_iter()
            .take(4)
            .map(|(id, _)| id)
            .collect();
        let names = genre_artists(conn, user, cutoff, &name).await?;
        stations.push(RadioStation {
            seed: StationSeed::Genre(name.clone()),
            name,
            names,
            albums,
        });
    }
    Ok(stations)
}

/// Reads the two most played artists in one genre over the window.
async fn genre_artists(
    conn: &mut SqliteConnection,
    user: Uuid,
    cutoff: i64,
    genre: &str,
) -> Result<Vec<String>, RadioError> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT a.name, COUNT(*) AS plays \
         FROM plays p JOIN tracks t ON t.id = p.track_id \
         JOIN track_artists ta ON ta.track_id = p.track_id AND ta.position = 0 \
         JOIN artists a ON a.id = ta.artist_id \
         WHERE p.user_id = ? AND p.audio_delivered = 1 AND p.started_at >= ? \
           AND (EXISTS (SELECT 1 FROM track_genres tg JOIN genres g ON g.id = tg.genre_id \
                        WHERE tg.track_id = t.id AND g.name = ?) \
             OR EXISTS (SELECT 1 FROM album_genres ag JOIN genres g ON g.id = ag.genre_id \
                        WHERE ag.album_id = t.album_id AND g.name = ?)) \
         GROUP BY ta.artist_id, a.name \
         ORDER BY plays DESC, MAX(p.started_at) DESC, ta.artist_id LIMIT 2",
    )
    .bind(user.as_bytes().as_slice())
    .bind(cutoff)
    .bind(genre)
    .bind(genre)
    .fetch_all(&mut *conn)
    .await?;
    Ok(rows.into_iter().map(|(name, _)| name).collect())
}
