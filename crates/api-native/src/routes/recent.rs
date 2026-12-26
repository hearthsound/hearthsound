//! `/api/v1/me/recently-played`: what the caller chose to play.
//!
//! A client records what the listener picked - an album, an artist, a playlist,
//! a track (recorded as its album) or a radio station - when playback starts.
//! The list answers those picks newest first, with the album, artist, playlist
//! or station card each row names. A row whose row was deleted, whose playlist
//! the caller may not see, or that a merge made a duplicate of is left out.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use hearthsound_activity::radio::{RadioStation, StationSeed};
use hearthsound_activity::{Playlist, RecentItem, now_millis};
use hearthsound_catalog::views::{AlbumRef, ArtistRef};
use hearthsound_core::{EntityId, EntityKind, IdPrefix};
use hearthsound_library::entities;
use hearthsound_library::query::EntityFacts;
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::Authed;
use crate::extract::{JsonBody, QueryParams};
use crate::problem::{self, Problem};
use crate::routes::radio::{RadioSeedRequest, RadioStationView, parse_seed, station_view};
use crate::state::NativeState;
use crate::views::{AlbumSummary, ArtistSummary, Facts, entity_facts};

/// How many recent rows one list request may return by default.
const DEFAULT_LIMIT: u32 = 20;

/// The most recent rows a list request may answer.
const MAX_LIMIT: u32 = 100;

/// The request body of `POST /api/v1/me/recently-played`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecordRecentRequest {
    /// What the caller chose: `album`, `artist`, `playlist`, `track` or
    /// `station`.
    pub kind: String,
    /// The item's client id for the album, artist, playlist and track kinds.
    #[serde(default)]
    pub id: Option<String>,
    /// The station seed for the station kind.
    #[serde(default)]
    pub seed: Option<RadioSeedRequest>,
}

/// The query of `GET /api/v1/me/recently-played`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecentQuery {
    /// How many items to return, clamped to 1..=100; absent returns 20.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// The Recently Played answer.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecentList {
    /// The recent items, newest first.
    pub items: Vec<RecentItemView>,
}

/// One Recently Played card.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecentItemView {
    /// `album`, `artist`, `playlist` or `station`.
    pub kind: String,
    /// When the caller last chose the item, in unix milliseconds.
    pub played_at: i64,
    /// The album card, for an album item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<AlbumSummary>,
    /// The artist card, for an artist item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<ArtistSummary>,
    /// The playlist card, for a playlist item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist: Option<RecentPlaylistView>,
    /// The station card, for a station item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub station: Option<RadioStationView>,
}

/// One playlist card in Recently Played.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RecentPlaylistView {
    /// The playlist's client id (`pl_...`).
    pub id: String,
    /// The playlist's name.
    pub name: String,
    /// How many songs the playlist holds.
    pub song_count: i64,
    /// Up to eight cover client ids: album ids, or track ids for tracks with
    /// no album.
    pub covers: Vec<String>,
}

/// Validates one required client id of `prefix`.
///
/// # Parameters
///
/// - `value`: the request field's text.
/// - `field`: the request field named in the problem detail.
/// - `prefix`: the required id prefix.
///
/// # Returns
///
/// The parsed entity id.
///
/// # Errors
///
/// Returns `invalid-request` when the field is absent or empty or the text is
/// not an id of `prefix`.
fn require_id(value: Option<&str>, field: &str, prefix: IdPrefix) -> Result<EntityId, Problem> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Err(Problem::invalid_request(format!("`{field}` is required.")));
    };
    match EntityId::parse(value) {
        Ok(id) if id.kind() == prefix => Ok(id),
        _ => Err(Problem::invalid_request(format!(
            "`{field}` must be a `{}` id.",
            prefix.as_str()
        ))),
    }
}

/// Resolves one id through the redirects a merge leaves.
///
/// # Parameters
///
/// - `conn`: the reader connection to query on.
/// - `kind`: the entity kind.
/// - `id`: the entity's client id.
///
/// # Returns
///
/// The surviving row id, or `None` when no row or redirect exists.
///
/// # Errors
///
/// Answers `internal` when the read fails.
async fn canonical_id(
    conn: &mut SqliteConnection,
    kind: EntityKind,
    id: EntityId,
) -> Result<Option<Uuid>, Problem> {
    entities::canonical(conn, kind, id.uuid())
        .await
        .map_err(|error| problem::internal("resolving an entity id", &error))
}

/// Converts a parsed start seed into a station seed, refusing a queue seed.
///
/// # Parameters
///
/// - `seed`: the seed parsed from the request.
///
/// # Returns
///
/// The station seed.
///
/// # Errors
///
/// Answers `invalid-request` for a queue seed, which has no station card.
fn station_seed(seed: hearthsound_activity::RadioSeed) -> Result<StationSeed, Problem> {
    match seed {
        hearthsound_activity::RadioSeed::Track(id) => Ok(StationSeed::Track(id)),
        hearthsound_activity::RadioSeed::Artist(id) => Ok(StationSeed::Artist(id)),
        hearthsound_activity::RadioSeed::Album(id) => Ok(StationSeed::Album(id)),
        hearthsound_activity::RadioSeed::Playlist(id) => Ok(StationSeed::Playlist(id)),
        hearthsound_activity::RadioSeed::Genre(name) => Ok(StationSeed::Genre(name)),
        hearthsound_activity::RadioSeed::Queue(_) => {
            Err(Problem::invalid_request("`seed` must not be a queue seed."))
        }
    }
}

/// Resolves a station seed's entity ids and checks the playlist is visible.
///
/// # Parameters
///
/// - `state`: the shared services.
/// - `conn`: the reader connection to resolve redirects on.
/// - `user`: the caller, for playlist visibility.
/// - `seed`: the station seed.
///
/// # Returns
///
/// The resolved seed, or `None` when the seed's row does not exist or the
/// playlist is not visible to the caller.
///
/// # Errors
///
/// Answers `internal` when a read fails.
async fn resolve_station_seed(
    state: &NativeState,
    conn: &mut SqliteConnection,
    user: Uuid,
    seed: StationSeed,
) -> Result<Option<StationSeed>, Problem> {
    match seed {
        StationSeed::Track(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Track, id);
            Ok(canonical_id(conn, EntityKind::Track, entity)
                .await?
                .map(StationSeed::Track))
        }
        StationSeed::Artist(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Artist, id);
            Ok(canonical_id(conn, EntityKind::Artist, entity)
                .await?
                .map(StationSeed::Artist))
        }
        StationSeed::Album(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Album, id);
            Ok(canonical_id(conn, EntityKind::Album, entity)
                .await?
                .map(StationSeed::Album))
        }
        StationSeed::Playlist(id) => {
            let entity = EntityId::from_uuid(IdPrefix::Playlist, id);
            let playlist = state
                .activity()
                .playlists()
                .get(entity, user)
                .await
                .map_err(|error| problem::internal("reading a playlist", &error))?;
            Ok(playlist.map(|playlist| StationSeed::Playlist(playlist.id.uuid())))
        }
        StationSeed::Genre(name) => Ok(Some(StationSeed::Genre(name))),
    }
}

/// Returns the deduplication key of one recent item.
///
/// # Parameters
///
/// - `item`: the item.
///
/// # Returns
///
/// A key equal for two rows that name the same item.
fn dedupe_key(item: &RecentItem) -> (String, Vec<u8>) {
    match item {
        RecentItem::Album(id) => ("album".to_owned(), id.as_bytes().to_vec()),
        RecentItem::Artist(id) => ("artist".to_owned(), id.as_bytes().to_vec()),
        RecentItem::Playlist(id) => ("playlist".to_owned(), id.as_bytes().to_vec()),
        RecentItem::Station(seed) => match seed {
            StationSeed::Track(id) => ("track-station".to_owned(), id.as_bytes().to_vec()),
            StationSeed::Artist(id) => ("artist-station".to_owned(), id.as_bytes().to_vec()),
            StationSeed::Album(id) => ("album-station".to_owned(), id.as_bytes().to_vec()),
            StationSeed::Playlist(id) => ("playlist-station".to_owned(), id.as_bytes().to_vec()),
            StationSeed::Genre(name) => ("genre-station".to_owned(), name.as_bytes().to_vec()),
        },
    }
}

/// One resolved recent row, before its summary view is composed.
enum Resolved {
    /// An album row.
    Album {
        id: EntityId,
        reference: Box<AlbumRef>,
        played_at: i64,
    },
    /// An artist row.
    Artist {
        id: EntityId,
        reference: Box<ArtistRef>,
        played_at: i64,
    },
    /// A playlist row.
    Playlist {
        playlist: Playlist,
        covers: Vec<EntityId>,
        played_at: i64,
    },
    /// A station row.
    Station {
        station: RadioStation,
        played_at: i64,
    },
}

/// Records what the caller chose to play (`POST /api/v1/me/recently-played`).
///
/// # Parameters
///
/// - `authed`: the caller.
/// - `state`: the shared services.
/// - `body`: the kind and the id or station seed.
///
/// # Returns
///
/// `204 No Content` on success. A `track` whose album is missing records
/// nothing and still answers `204`.
///
/// # Errors
///
/// Answers `invalid-request` (400) for an unknown kind, a missing field, a
/// wrong id prefix or a queue station seed, `not-found` (404) when the item
/// does not exist or the playlist is not visible to the caller, and `internal`
/// when a read or write fails.
#[utoipa::path(
    post,
    path = "/api/v1/me/recently-played",
    tag = "me",
    request_body = RecordRecentRequest,
    responses(
        (status = 204, description = "Recorded"),
        (status = 400, description = "An invalid kind, id or station seed", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid credential", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "The item does not exist or the playlist may not be seen", body = Problem, content_type = "application/problem+json"),
    ),
    security(("bearer" = []), ("session" = []))
)]
pub async fn record_recent(
    authed: Authed,
    State(state): State<NativeState>,
    JsonBody(body): JsonBody<RecordRecentRequest>,
) -> Result<StatusCode, Problem> {
    let user = authed.user_id();
    let kind = body.kind.trim();
    let mut conn = state
        .database()
        .readers()
        .acquire()
        .await
        .map_err(|error| problem::internal("recording a recent item", &error))?;
    let recorded = match kind {
        "album" => {
            let id = require_id(body.id.as_deref(), "id", IdPrefix::Album)?;
            let Some(canonical) = canonical_id(&mut conn, EntityKind::Album, id).await? else {
                return Err(Problem::not_found("No such album is stored."));
            };
            Some(RecentItem::Album(canonical))
        }
        "artist" => {
            let id = require_id(body.id.as_deref(), "id", IdPrefix::Artist)?;
            let Some(canonical) = canonical_id(&mut conn, EntityKind::Artist, id).await? else {
                return Err(Problem::not_found("No such artist is stored."));
            };
            Some(RecentItem::Artist(canonical))
        }
        "track" => {
            let id = require_id(body.id.as_deref(), "id", IdPrefix::Track)?;
            let Some(canonical) = canonical_id(&mut conn, EntityKind::Track, id).await? else {
                return Err(Problem::not_found("No such track is stored."));
            };
            let track = hearthsound_library::tracks::get_track(
                &mut conn,
                EntityId::from_uuid(IdPrefix::Track, canonical),
            )
            .await
            .map_err(|error| problem::internal("reading a track", &error))?;
            track
                .and_then(|track| track.album_id)
                .map(|album| RecentItem::Album(album.uuid()))
        }
        "playlist" => {
            let id = require_id(body.id.as_deref(), "id", IdPrefix::Playlist)?;
            let playlist = state
                .activity()
                .playlists()
                .get(id, user)
                .await
                .map_err(|error| problem::internal("reading a playlist", &error))?;
            let Some(playlist) = playlist else {
                return Err(Problem::not_found(
                    "No such playlist is visible to the caller.",
                ));
            };
            Some(RecentItem::Playlist(playlist.id.uuid()))
        }
        "station" => {
            let Some(seed) = body.seed else {
                return Err(Problem::invalid_request(
                    "`seed` is required for a station.",
                ));
            };
            let parsed = parse_seed(seed)?;
            let seed = station_seed(parsed.seed)?;
            let Some(seed) = resolve_station_seed(&state, &mut conn, user, seed).await? else {
                return Err(Problem::not_found("No such station seed is stored."));
            };
            Some(RecentItem::Station(seed))
        }
        _ => {
            return Err(Problem::invalid_request(format!(
                "unknown recent kind `{kind}`."
            )));
        }
    };
    drop(conn);
    if let Some(item) = recorded {
        state
            .activity()
            .recent()
            .record(user, &item, now_millis())
            .await
            .map_err(|error| problem::internal("recording a recent item", &error))?;
    }
    Ok(StatusCode::NO_CONTENT)
}

/// Lists what the caller recently chose to play
/// (`GET /api/v1/me/recently-played`).
///
/// # Parameters
///
/// - `authed`: the caller.
/// - `state`: the shared services.
/// - `query`: the optional limit.
///
/// # Returns
///
/// Up to `limit` recent items, newest first, with missing, invisible and
/// merge-duplicate rows left out.
///
/// # Errors
///
/// Answers `internal` when a read fails.
#[utoipa::path(
    get,
    path = "/api/v1/me/recently-played",
    tag = "me",
    params(
        ("limit" = Option<u32>, Query, description = "Maximum items to return, clamped to 1..=100; absent returns 20"),
    ),
    responses(
        (status = 200, description = "The recent items, newest first", body = RecentList),
        (status = 401, description = "No valid credential", body = Problem, content_type = "application/problem+json"),
    ),
    security(("bearer" = []), ("session" = []))
)]
pub async fn list_recent(
    authed: Authed,
    State(state): State<NativeState>,
    QueryParams(query): QueryParams<RecentQuery>,
) -> Result<Json<RecentList>, Problem> {
    let user = authed.user_id();
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
    let rows = state
        .activity()
        .recent()
        .list(
            user,
            u32::try_from(hearthsound_activity::RECENT_ITEMS_MAX).unwrap_or(200),
        )
        .await
        .map_err(|error| problem::internal("reading recent items", &error))?;

    let mut conn = state
        .database()
        .readers()
        .acquire()
        .await
        .map_err(|error| problem::internal("reading recent items", &error))?;
    let mut seen: HashSet<(String, Vec<u8>)> = HashSet::new();
    let mut resolved: Vec<Resolved> = Vec::new();
    for (item, played_at) in rows {
        if resolved.len() >= limit {
            break;
        }
        match item {
            RecentItem::Album(id) => {
                let entity = EntityId::from_uuid(IdPrefix::Album, id);
                let Some(canonical) = canonical_id(&mut conn, EntityKind::Album, entity).await?
                else {
                    continue;
                };
                let item = RecentItem::Album(canonical);
                if seen.contains(&dedupe_key(&item)) {
                    continue;
                }
                let entity = EntityId::from_uuid(IdPrefix::Album, canonical);
                let reference = state
                    .services()
                    .catalog
                    .views()
                    .album_reference(entity)
                    .await
                    .map_err(|error| problem::internal("reading an album", &error))?;
                let Some(reference) = reference else {
                    continue;
                };
                seen.insert(dedupe_key(&item));
                resolved.push(Resolved::Album {
                    id: entity,
                    reference: Box::new(reference),
                    played_at,
                });
            }
            RecentItem::Artist(id) => {
                let entity = EntityId::from_uuid(IdPrefix::Artist, id);
                let Some(canonical) = canonical_id(&mut conn, EntityKind::Artist, entity).await?
                else {
                    continue;
                };
                let item = RecentItem::Artist(canonical);
                if seen.contains(&dedupe_key(&item)) {
                    continue;
                }
                let entity = EntityId::from_uuid(IdPrefix::Artist, canonical);
                let reference = state
                    .services()
                    .catalog
                    .views()
                    .artist_reference(entity)
                    .await
                    .map_err(|error| problem::internal("reading an artist", &error))?;
                let Some(reference) = reference else {
                    continue;
                };
                seen.insert(dedupe_key(&item));
                resolved.push(Resolved::Artist {
                    id: entity,
                    reference: Box::new(reference),
                    played_at,
                });
            }
            RecentItem::Playlist(id) => {
                let entity = EntityId::from_uuid(IdPrefix::Playlist, id);
                if seen.contains(&dedupe_key(&RecentItem::Playlist(id))) {
                    continue;
                }
                let playlist = state
                    .activity()
                    .playlists()
                    .get(entity, user)
                    .await
                    .map_err(|error| problem::internal("reading a playlist", &error))?;
                let Some(playlist) = playlist else {
                    continue;
                };
                let covers = state
                    .activity()
                    .playlists()
                    .covers(playlist.id, 8)
                    .await
                    .map_err(|error| problem::internal("reading playlist covers", &error))?;
                seen.insert(dedupe_key(&RecentItem::Playlist(id)));
                resolved.push(Resolved::Playlist {
                    playlist,
                    covers,
                    played_at,
                });
            }
            RecentItem::Station(seed) => {
                let Some(seed) = resolve_station_seed(&state, &mut conn, user, seed).await? else {
                    continue;
                };
                let item = RecentItem::Station(seed.clone());
                if seen.contains(&dedupe_key(&item)) {
                    continue;
                }
                let station = state
                    .radio()
                    .station(user, &seed)
                    .await
                    .map_err(|error| problem::internal("reading a radio station", &error))?;
                let Some(station) = station else {
                    continue;
                };
                seen.insert(dedupe_key(&item));
                resolved.push(Resolved::Station { station, played_at });
            }
        }
    }
    drop(conn);

    let album_ids: Vec<EntityId> = resolved
        .iter()
        .filter_map(|entry| match entry {
            Resolved::Album { id, .. } => Some(*id),
            _ => None,
        })
        .collect();
    let artist_ids: Vec<EntityId> = resolved
        .iter()
        .filter_map(|entry| match entry {
            Resolved::Artist { id, .. } => Some(*id),
            _ => None,
        })
        .collect();
    let album_facts: HashMap<Uuid, EntityFacts> = if album_ids.is_empty() {
        HashMap::new()
    } else {
        entity_facts(&state, user, EntityKind::Album, &album_ids).await?
    };
    let artist_facts: HashMap<Uuid, EntityFacts> = if artist_ids.is_empty() {
        HashMap::new()
    } else {
        entity_facts(&state, user, EntityKind::Artist, &artist_ids).await?
    };

    let items = resolved
        .into_iter()
        .map(|entry| match entry {
            Resolved::Album {
                id,
                reference,
                played_at,
            } => RecentItemView {
                kind: "album".to_owned(),
                played_at,
                album: Some(AlbumSummary::of(
                    &reference,
                    Facts::of(&album_facts, id),
                    1.0,
                )),
                artist: None,
                playlist: None,
                station: None,
            },
            Resolved::Artist {
                id,
                reference,
                played_at,
            } => RecentItemView {
                kind: "artist".to_owned(),
                played_at,
                album: None,
                artist: Some(ArtistSummary::of(
                    &reference,
                    Facts::of(&artist_facts, id),
                    1.0,
                )),
                playlist: None,
                station: None,
            },
            Resolved::Playlist {
                playlist,
                covers,
                played_at,
            } => RecentItemView {
                kind: "playlist".to_owned(),
                played_at,
                album: None,
                artist: None,
                playlist: Some(RecentPlaylistView {
                    id: playlist.id.to_string(),
                    name: playlist.name,
                    song_count: i64::try_from(playlist.entries.len()).unwrap_or(i64::MAX),
                    covers: covers.iter().map(EntityId::to_string).collect(),
                }),
                station: None,
            },
            Resolved::Station { station, played_at } => RecentItemView {
                kind: "station".to_owned(),
                played_at,
                album: None,
                artist: None,
                playlist: None,
                station: Some(station_view(&station)),
            },
        })
        .collect();
    Ok(Json(RecentList { items }))
}
