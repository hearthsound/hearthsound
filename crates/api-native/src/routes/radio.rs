//! `/api/v1/radio`: radio stations, their batches and Recommended Stations.
//!
//! Stations are seeded by a track, artist, album, playlist, genre or the ended
//! queue (autoplay). A station returns the first batch when it starts; later
//! batches are requested by session id. Recommended Stations lists the artist
//! and genre cards built from the caller's recent listening.

use axum::Json;
use axum::extract::{Path, State};
use hearthsound_activity::now_millis;
use hearthsound_activity::radio::{
    MAX_BATCH, MAX_QUEUE_SEEDS, MAX_STATIONS, RadioError, RadioOptions, RadioSeed, StationSeed,
};
use hearthsound_config::keys;
use hearthsound_core::{EntityId, IdPrefix};
use hearthsound_library::query;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::Authed;
use crate::extract::{JsonBody, QueryParams};
use crate::problem::{self, Problem};
use crate::routes::library::QueueItemView;
use crate::state::NativeState;
use crate::views::parse_id;

/// The default number of Recommended Stations returned.
const DEFAULT_STATIONS: u32 = 12;

/// The default server window in days when `radio.recent_days` cannot be read.
const FALLBACK_RECENT_DAYS: i64 = 30;

/// The default artist spacing when the setting cannot be read.
const FALLBACK_ARTIST_SPACING: i64 = 4;

/// The request body of `POST /api/v1/radio`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RadioStartRequest {
    /// The seed the station starts from.
    pub seed: RadioSeedRequest,
    /// Client track ids to exclude, for example the current queue.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Tracks to return; 1 to 25, absent returns the station's first batch.
    #[serde(default)]
    pub count: Option<u32>,
}

/// The seed named by a radio start request.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RadioSeedRequest {
    /// The seed kind: `track`, `artist`, `album`, `playlist`, `genre` or
    /// `queue`.
    pub kind: String,
    /// The seed's client id for the track, artist, album and playlist kinds.
    #[serde(default)]
    pub id: Option<String>,
    /// The genre name for the genre kind.
    #[serde(default)]
    pub genre: Option<String>,
    /// The track client ids for the queue kind.
    #[serde(default)]
    pub tracks: Option<Vec<String>>,
}

/// The body of `POST /api/v1/radio/{id}/tracks`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RadioNextRequest {
    /// Tracks to return; 1 to 25, absent returns the default batch.
    #[serde(default)]
    pub count: Option<u32>,
    /// Client track ids to exclude.
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// A started or loaded radio station.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RadioView {
    /// The session's client id (`rs_...`).
    pub id: String,
    /// The seed kind.
    pub kind: String,
    /// The station title.
    pub title: String,
    /// The seed's client id for an id seed; `null` for a genre or queue seed.
    pub seed_id: Option<String>,
    /// The folded genre name for a genre seed; `null` otherwise.
    pub genre: Option<String>,
    /// The served tracks in order.
    pub items: Vec<QueueItemView>,
}

/// One batch of tracks for an existing station.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RadioBatchView {
    /// The next tracks; empty means the station is exhausted.
    pub items: Vec<QueueItemView>,
}

/// The query of `GET /api/v1/radio/stations`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RadioStationsQuery {
    /// Maximum stations to return, clamped to 1..=24; absent returns 12.
    #[serde(default)]
    pub limit: Option<u32>,
}

/// The Recommended Stations answer.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RadioStationList {
    /// The stations, interleaved artist and genre.
    pub stations: Vec<RadioStationView>,
}

/// One station card: a Recommended Station or a station built from a seed.
#[derive(Debug, Clone, Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub struct RadioStationView {
    /// The seed kind: `track`, `artist`, `album`, `playlist` or `genre`.
    pub kind: String,
    /// The seed's client id for a track, artist, album or playlist station;
    /// `null` for a genre station.
    pub id: Option<String>,
    /// The folded genre name for a genre station; `null` otherwise.
    pub genre: Option<String>,
    /// The station title.
    pub title: String,
    /// The subtitle naming the seed's or the similar artists.
    pub subtitle: String,
    /// Up to four cover client ids for the cover mosaic: albums, or the
    /// artist or track id when no album is named.
    pub covers: Vec<String>,
}

/// A validated start seed with its response fields.
pub(crate) struct ParsedSeed {
    /// The activity engine seed.
    pub(crate) seed: RadioSeed,
    /// The seed's client id, for an id seed.
    pub(crate) seed_id: Option<String>,
    /// The folded genre name, for a genre seed.
    pub(crate) genre: Option<String>,
}

/// Parses one client id that must carry `prefix`, answering a bad-request problem.
///
/// # Parameters
///
/// - `field`: the request field named in the problem detail.
/// - `value`: the client id text.
/// - `prefix`: the required id prefix.
///
/// # Returns
///
/// The decoded UUID.
///
/// # Errors
///
/// Returns `invalid-request` when the text is not an id of `prefix`.
fn parse_seed_id(field: &str, value: &str, prefix: IdPrefix) -> Result<Uuid, Problem> {
    match EntityId::parse(value) {
        Ok(id) if id.kind() == prefix => Ok(id.uuid()),
        _ => Err(Problem::invalid_request(format!(
            "`{field}` must be a `{}` id.",
            prefix.as_str()
        ))),
    }
}

/// Validates and parses a radio start seed.
///
/// # Parameters
///
/// - `seed`: the request seed.
///
/// # Returns
///
/// The activity engine seed and its response fields.
///
/// # Errors
///
/// Returns `invalid-request` for an unknown kind, a missing field or a wrong id
/// prefix.
pub(crate) fn parse_seed(seed: RadioSeedRequest) -> Result<ParsedSeed, Problem> {
    let kind = seed.kind.trim();
    let require_id =
        |prefix: IdPrefix| -> Result<(RadioSeed, Option<String>, Option<String>), Problem> {
            let Some(value) = seed.id.as_deref().filter(|value| !value.is_empty()) else {
                return Err(Problem::invalid_request(format!(
                    "`seed.id` is required for a {kind} seed."
                )));
            };
            let uuid = parse_seed_id("seed.id", value, prefix)?;
            let canonical = EntityId::from_uuid(prefix, uuid).to_string();
            let radio_seed = match prefix {
                IdPrefix::Track => RadioSeed::Track(uuid),
                IdPrefix::Artist => RadioSeed::Artist(uuid),
                IdPrefix::Album => RadioSeed::Album(uuid),
                IdPrefix::Playlist => RadioSeed::Playlist(uuid),
                _ => return Err(Problem::invalid_request("unsupported seed id kind")),
            };
            Ok((radio_seed, Some(canonical), None))
        };
    match kind {
        "track" => {
            let (radio_seed, seed_id, genre) = require_id(IdPrefix::Track)?;
            Ok(ParsedSeed {
                seed: radio_seed,
                seed_id,
                genre,
            })
        }
        "artist" => {
            let (radio_seed, seed_id, genre) = require_id(IdPrefix::Artist)?;
            Ok(ParsedSeed {
                seed: radio_seed,
                seed_id,
                genre,
            })
        }
        "album" => {
            let (radio_seed, seed_id, genre) = require_id(IdPrefix::Album)?;
            Ok(ParsedSeed {
                seed: radio_seed,
                seed_id,
                genre,
            })
        }
        "playlist" => {
            let (radio_seed, seed_id, genre) = require_id(IdPrefix::Playlist)?;
            Ok(ParsedSeed {
                seed: radio_seed,
                seed_id,
                genre,
            })
        }
        "genre" => {
            let Some(genre) = seed.genre.as_deref() else {
                return Err(Problem::invalid_request(
                    "`seed.genre` is required for a genre seed.",
                ));
            };
            let folded = query::fold_genre(genre);
            if folded.is_empty() {
                return Err(Problem::invalid_request("`seed.genre` must not be empty."));
            }
            Ok(ParsedSeed {
                seed: RadioSeed::Genre(folded.clone()),
                seed_id: None,
                genre: Some(folded),
            })
        }
        "queue" => {
            let Some(tracks) = seed.tracks.as_deref() else {
                return Err(Problem::invalid_request(
                    "`seed.tracks` is required for a queue seed.",
                ));
            };
            if tracks.is_empty() || tracks.len() > MAX_QUEUE_SEEDS {
                return Err(Problem::invalid_request(format!(
                    "`seed.tracks` must name 1 to {MAX_QUEUE_SEEDS} tracks."
                )));
            }
            let mut ids = Vec::with_capacity(tracks.len());
            for value in tracks {
                ids.push(parse_seed_id("seed.tracks", value, IdPrefix::Track)?);
            }
            Ok(ParsedSeed {
                seed: RadioSeed::Queue(ids),
                seed_id: None,
                genre: None,
            })
        }
        _ => Err(Problem::invalid_request(format!(
            "unknown radio seed kind `{kind}`."
        ))),
    }
}

/// Parses client exclude ids, ignoring unparseable values.
///
/// # Parameters
///
/// - `values`: the request strings.
///
/// # Returns
///
/// The track UUIDs the values that parse as track ids name.
fn parse_exclude(values: &[String]) -> Vec<Uuid> {
    values
        .iter()
        .filter_map(|value| EntityId::parse(value).ok())
        .filter(|id| id.kind() == IdPrefix::Track)
        .map(|id| id.uuid())
        .collect()
}

/// Validates an optional batch count.
///
/// # Parameters
///
/// - `count`: the requested count.
///
/// # Returns
///
/// The count, or `invalid-request` outside 1..=[`MAX_BATCH`].
fn checked_count(count: Option<u32>) -> Result<Option<u32>, Problem> {
    match count {
        Some(value) if !(1..=MAX_BATCH).contains(&value) => Err(Problem::invalid_request(format!(
            "`count` must be between 1 and {MAX_BATCH}."
        ))),
        other => Ok(other),
    }
}

/// Resolves the caller's artist spacing selection options.
///
/// # Parameters
///
/// - `state`: the shared services.
/// - `user`: the listener.
///
/// # Returns
///
/// The options, preferring the user's override and falling back to the server
/// value and then to 4.
async fn radio_options(state: &NativeState, user: Uuid) -> RadioOptions {
    let server = match state.settings().current().get(keys::RADIO_ARTIST_SPACING) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(user = %user, %error, "could not read radio artist spacing; using 4");
            FALLBACK_ARTIST_SPACING
        }
    };
    let spacing = match state
        .user_settings()
        .get_typed(user, keys::RADIO_ARTIST_SPACING)
        .await
    {
        Ok(Some(value)) => value,
        Ok(None) => server,
        Err(error) => {
            tracing::warn!(user = %user, %error, "could not read radio artist spacing override; using server value");
            server
        }
    };
    let recent_days = match state.settings().current().get(keys::RADIO_RECENT_DAYS) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(user = %user, %error, "could not read radio recent days; using 30");
            FALLBACK_RECENT_DAYS
        }
    };
    RadioOptions {
        artist_spacing: u32::try_from(spacing).unwrap_or(4).clamp(1, 10),
        recent_days: u32::try_from(recent_days).unwrap_or(30).clamp(1, 365),
    }
}

/// Maps a radio engine error to a problem document.
///
/// # Parameters
///
/// - `error`: the engine error.
/// - `context`: what the handler was doing, for internal errors.
///
/// # Returns
///
/// The matching problem response.
fn radio_problem(error: RadioError, context: &str) -> Problem {
    match error {
        RadioError::NotFound => Problem::not_found("No such radio seed or session."),
        RadioError::Invalid(detail) => Problem::invalid_request(detail),
        RadioError::Empty => Problem::radio_empty("No similar music was found for this radio."),
        RadioError::Unavailable => {
            Problem::radio_unavailable("The music sources did not answer. Try again in a moment.")
        }
        RadioError::Database(_)
        | RadioError::Catalog(_)
        | RadioError::Library(_)
        | RadioError::Corrupt(_) => problem::internal(context, &error),
    }
}

/// Projects stored track ids as queue item views in their order.
///
/// # Parameters
///
/// - `state`: the shared services.
/// - `user`: the listener, for annotations.
/// - `tracks`: the track row ids.
///
/// # Returns
///
/// The projected views, skipping ids whose rows vanished.
///
/// # Errors
///
/// Returns `internal` when the read fails.
async fn queue_views(
    state: &NativeState,
    user: Uuid,
    tracks: &[Uuid],
) -> Result<Vec<QueueItemView>, Problem> {
    let mut connection = state
        .database()
        .readers()
        .acquire()
        .await
        .map_err(|error| problem::internal("reading radio tracks", &error))?;
    let items = query::queue_items(&mut connection, user, tracks)
        .await
        .map_err(|error| problem::internal("reading radio tracks", &error))?;
    Ok(items.into_iter().map(QueueItemView::of).collect())
}

/// Builds the subtitle of a station card from its artist names.
///
/// # Parameters
///
/// - `names`: the station's artist names.
///
/// # Returns
///
/// `<A>, <B> and more`, `<A> and more`, or `Based on your listening`.
fn station_subtitle(names: &[String]) -> String {
    match names {
        [first, second, ..] => format!("{first}, {second} and more"),
        [only] => format!("{only} and more"),
        [] => "Based on your listening".to_owned(),
    }
}

/// Builds the view of one station card.
///
/// # Parameters
///
/// - `station`: the station card.
///
/// # Returns
///
/// The view the native API and Recently Played serve for the station.
pub(crate) fn station_view(
    station: &hearthsound_activity::radio::RadioStation,
) -> RadioStationView {
    let (kind, id, genre) = match &station.seed {
        StationSeed::Track(track) => (
            "track",
            Some(EntityId::from_uuid(IdPrefix::Track, *track).to_string()),
            None,
        ),
        StationSeed::Artist(artist) => (
            "artist",
            Some(EntityId::from_uuid(IdPrefix::Artist, *artist).to_string()),
            None,
        ),
        StationSeed::Album(album) => (
            "album",
            Some(EntityId::from_uuid(IdPrefix::Album, *album).to_string()),
            None,
        ),
        StationSeed::Playlist(playlist) => (
            "playlist",
            Some(EntityId::from_uuid(IdPrefix::Playlist, *playlist).to_string()),
            None,
        ),
        StationSeed::Genre(name) => ("genre", None, Some(name.clone())),
    };
    RadioStationView {
        kind: kind.to_owned(),
        id,
        genre,
        title: station.title(),
        subtitle: station_subtitle(&station.names),
        covers: station.covers.iter().map(EntityId::to_string).collect(),
    }
}

/// Starts a radio station (`POST /api/v1/radio`).
///
/// # Parameters
///
/// - `authed`: the listener.
/// - `state`: the shared services.
/// - `body`: the seed, excluded ids and optional count.
///
/// # Returns
///
/// The session id, title and first served items.
///
/// # Errors
///
/// Answers `invalid-request` (400) for an unknown seed kind, a missing seed
/// field, a wrong id prefix or a count outside 1..=25, `not-found` (404) when
/// the seed row does not exist, `radio-empty` (422) when discovery found
/// nothing, `radio-unavailable` (503) when the music sources did not answer,
/// and `internal` when a read fails.
#[utoipa::path(
    post,
    path = "/api/v1/radio",
    tag = "radio",
    request_body = RadioStartRequest,
    responses(
        (status = 200, description = "The started station and its first items", body = RadioView),
        (status = 400, description = "An invalid seed or count", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid credential", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "The seed row does not exist", body = Problem, content_type = "application/problem+json"),
        (status = 422, description = "No similar music was found", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The music sources did not answer", body = Problem, content_type = "application/problem+json"),
    ),
    security(("bearer" = []), ("session" = []))
)]
pub async fn start_radio(
    authed: Authed,
    State(state): State<NativeState>,
    JsonBody(body): JsonBody<RadioStartRequest>,
) -> Result<Json<RadioView>, Problem> {
    let user = authed.user_id();
    let count = checked_count(body.count)?;
    let parsed = parse_seed(body.seed)?;
    let exclude = parse_exclude(&body.exclude);
    let options = radio_options(&state, user).await;
    let started = state
        .radio()
        .start(user, parsed.seed, &exclude, count, options)
        .await
        .map_err(|error| radio_problem(error, "starting a radio station"))?;
    let items = queue_views(&state, user, &started.tracks).await?;
    Ok(Json(RadioView {
        id: EntityId::from_uuid(IdPrefix::RadioSession, started.session).to_string(),
        kind: started.kind.as_str().to_owned(),
        title: started.title,
        seed_id: parsed.seed_id,
        genre: parsed.genre,
        items,
    }))
}

/// Serves the next batch of an existing station
/// (`POST /api/v1/radio/{id}/tracks`).
///
/// # Parameters
///
/// - `authed`: the listener.
/// - `state`: the shared services.
/// - `id`: the session client id (`rs_...`).
/// - `body`: the optional count and excluded ids.
///
/// # Returns
///
/// The next items, possibly empty when the station is exhausted.
///
/// # Errors
///
/// Answers `invalid-request` (400) for a count outside 1..=25, `not-found`
/// (404) for an unknown, foreign or expired session,
/// `radio-unavailable` (503) when the music sources did not answer and nothing
/// could be served, and `internal` when a read fails.
#[utoipa::path(
    post,
    path = "/api/v1/radio/{id}/tracks",
    tag = "radio",
    params(("id" = String, Path, description = "The radio session's client id")),
    request_body = RadioNextRequest,
    responses(
        (status = 200, description = "The next batch of items", body = RadioBatchView),
        (status = 400, description = "An invalid count", body = Problem, content_type = "application/problem+json"),
        (status = 401, description = "No valid credential", body = Problem, content_type = "application/problem+json"),
        (status = 404, description = "No such session belongs to the caller", body = Problem, content_type = "application/problem+json"),
        (status = 503, description = "The music sources did not answer", body = Problem, content_type = "application/problem+json"),
    ),
    security(("bearer" = []), ("session" = []))
)]
pub async fn next_radio_tracks(
    authed: Authed,
    State(state): State<NativeState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody<RadioNextRequest>,
) -> Result<Json<RadioBatchView>, Problem> {
    let user = authed.user_id();
    let session = parse_id(&id, IdPrefix::RadioSession)?;
    let count = checked_count(body.count)?;
    let exclude = parse_exclude(&body.exclude);
    let options = radio_options(&state, user).await;
    let tracks = state
        .radio()
        .next(user, session, &exclude, count, options)
        .await
        .map_err(|error| radio_problem(error, "serving the next radio tracks"))?;
    let items = queue_views(&state, user, &tracks).await?;
    Ok(Json(RadioBatchView { items }))
}

/// Lists Recommended Stations (`GET /api/v1/radio/stations`).
///
/// # Parameters
///
/// - `authed`: the listener.
/// - `state`: the shared services.
/// - `query`: the optional limit.
///
/// # Returns
///
/// The artist and genre stations built from recent listening.
///
/// # Errors
///
/// Answers `unauthenticated` without credentials and `internal` when a read
/// fails.
#[utoipa::path(
    get,
    path = "/api/v1/radio/stations",
    tag = "radio",
    params(
        ("limit" = Option<u32>, Query, description = "Maximum stations to return, clamped to 1..=24; absent returns 12"),
    ),
    responses(
        (status = 200, description = "The recommended stations", body = RadioStationList),
        (status = 401, description = "No valid credential", body = Problem, content_type = "application/problem+json"),
    ),
    security(("bearer" = []), ("session" = []))
)]
pub async fn list_radio_stations(
    authed: Authed,
    State(state): State<NativeState>,
    QueryParams(query): QueryParams<RadioStationsQuery>,
) -> Result<Json<RadioStationList>, Problem> {
    let user = authed.user_id();
    let limit = query
        .limit
        .unwrap_or(DEFAULT_STATIONS)
        .clamp(1, MAX_STATIONS as u32);
    let window_days = match state.settings().current().get(keys::RADIO_RECENT_DAYS) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(user = %user, %error, "could not read radio recent days; using 30");
            FALLBACK_RECENT_DAYS
        }
    };
    let stations = state
        .radio()
        .stations(user, now_millis(), window_days, limit)
        .await
        .map_err(|error| radio_problem(error, "listing recommended stations"))?;
    let stations = stations.iter().map(station_view).collect();
    Ok(Json(RadioStationList { stations }))
}
