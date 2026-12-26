//! The genre and suggestion endpoints: `getGenres`, `getSongsByGenre`,
//! `getRandomSongs`, `getTopSongs`, `getSimilarSongs`, and `getSimilarSongs2`.
//!
//! A suggestion answers from the radio engine when the server has one: the id
//! seeds a radio list through the same exclusion, spacing and discovery rules
//! a station uses. Every track is a stored row before it is projected, so a
//! song the list names is served as its row. Without a radio service the
//! suggestion endpoints answer empty.
//!
//! `getTopSongs` reads the artist's page instead: its top tracks are the
//! popularity the indexer stored, followed by the artist's own library tracks,
//! so a panel does not wait on a provider.

use hearthsound_activity::radio::{RadioError, RadioOptions, RadioSeed};
use hearthsound_config::keys;
use hearthsound_core::{EntityId, IdPrefix};

use crate::auth::Call;
use crate::endpoints::browse::{number, record_listing, viewer};
use crate::response::{Encoded, Response, SubsonicError};
use crate::scope;
use crate::value::{Array, Object};
use crate::{browse, catalog};

/// The number of songs a genre or random listing returns when `count` or `size`
/// is absent.
const DEFAULT_SONGS: i64 = 10;

/// The largest number of songs a genre or random listing returns.
const MAX_SONGS: i64 = 500;

/// The number of songs `getTopSongs` returns without a count parameter.
const DEFAULT_TOP_SONGS: i64 = 50;

/// The number of similar songs a request returns without a count parameter.
const DEFAULT_SIMILAR_SONGS: i64 = 50;

/// The largest number of similar songs a request may ask for.
const MAX_SIMILAR_SONGS: i64 = 500;

/// The default artist spacing when the setting cannot be read.
const FALLBACK_ARTIST_SPACING: i64 = 4;

/// The default recent-days window when the setting cannot be read.
const FALLBACK_RECENT_DAYS: i64 = 30;

/// Answers `getGenres`: the genres of the tracks in scope with their counts.
///
/// The list is what a client offers to filter by, and the counts are what the
/// scope holds, so a personal listing never offers a genre only another
/// library's tracks carry.
///
/// # Parameters
///
/// - `call`: the authenticated call.
///
/// # Returns
///
/// A successful envelope carrying `genres`, or a failed envelope.
///
/// # Errors
///
/// Answers Subsonic error 70 for an unknown `musicFolderId` and a generic error
/// when a read fails.
pub async fn get_genres(call: Call) -> Encoded {
    let scope = match scope::resolve(&call).await {
        Ok(scope) => scope,
        Err(error) => return call.encode(Response::failed(error)),
    };
    let counted = match browse::genres(call.state().database(), scope).await {
        Ok(counted) => counted,
        Err(error) => return call.encode(Response::failed(browse::failure("getGenres", &error))),
    };
    let genres: Vec<Object> = counted
        .iter()
        .map(|genre| {
            Object::new()
                .set("songCount", genre.song_count)
                .set("albumCount", genre.album_count)
                .set_content(genre.name.clone())
        })
        .collect();
    call.encode(Response::ok().member("genres", Object::new().set("genre", Array::new(genres))))
}

/// Answers `getSongsByGenre`: the songs in scope that carry one genre.
///
/// # Parameters
///
/// - `call`: the authenticated call. `genre` is required, `count` is the number
///   of songs (default 10, capped at 500), `offset` how many to skip, and
///   `musicFolderId` the scope.
///
/// # Returns
///
/// A successful envelope carrying `songsByGenre`, or a failed envelope.
///
/// # Errors
///
/// Answers Subsonic error 10 when `genre` is missing, error 0 when `count` or
/// `offset` is not a number, error 70 for an unknown `musicFolderId`, and a
/// generic error when a read fails.
pub async fn get_songs_by_genre(call: Call) -> Encoded {
    let scope = match scope::resolve(&call).await {
        Ok(scope) => scope,
        Err(error) => return call.encode(Response::failed(error)),
    };
    let Some(genre) = call.get("genre").filter(|genre| !genre.is_empty()) else {
        return call.encode(Response::failed(SubsonicError::missing_parameter("genre")));
    };
    let count = match number(&call, "count", DEFAULT_SONGS) {
        Ok(count) => count.clamp(0, MAX_SONGS),
        Err(error) => return call.encode(Response::failed(error)),
    };
    let offset = match number(&call, "offset", 0) {
        Ok(offset) => offset.max(0),
        Err(error) => return call.encode(Response::failed(error)),
    };

    let views =
        match browse::tracks_by_genre(call.state().database(), scope, genre, count, offset).await {
            Ok(views) => views,
            Err(error) => {
                return call.encode(Response::failed(browse::failure("getSongsByGenre", &error)));
            }
        };
    let ids: Vec<EntityId> = views.into_iter().map(|view| view.track.id).collect();
    let songs = match browse::songs(&call, &ids).await {
        Ok(songs) => songs,
        Err(error) => return call.encode(Response::failed(error)),
    };
    call.respond(
        Response::ok().member("songsByGenre", Object::new().set("song", Array::new(songs))),
    )
    .await
}

/// Answers `getRandomSongs`: a random sample of the songs in scope.
///
/// # Parameters
///
/// - `call`: the authenticated call. `size` is the number of songs (default 10,
///   capped at 500), `genre`, `fromYear`, and `toYear` narrow the sample, and
///   `musicFolderId` is the scope.
///
/// # Returns
///
/// A successful envelope carrying `randomSongs`, or a failed envelope.
///
/// # Errors
///
/// Answers Subsonic error 0 when `size`, `fromYear`, or `toYear` is not a
/// number, error 70 for an unknown `musicFolderId`, and a generic error when a
/// read fails.
pub async fn get_random_songs(call: Call) -> Encoded {
    let scope = match scope::resolve(&call).await {
        Ok(scope) => scope,
        Err(error) => return call.encode(Response::failed(error)),
    };
    let size = match number(&call, "size", DEFAULT_SONGS) {
        Ok(size) => size.clamp(0, MAX_SONGS),
        Err(error) => return call.encode(Response::failed(error)),
    };
    let genre = call.get("genre").filter(|genre| !genre.is_empty());
    // An absent year is no filter at all, so zero is read as "no bound".
    let from_year = match number(&call, "fromYear", 0) {
        Ok(year) => (year != 0).then_some(year),
        Err(error) => return call.encode(Response::failed(error)),
    };
    let to_year = match number(&call, "toYear", 0) {
        Ok(year) => (year != 0).then_some(year),
        Err(error) => return call.encode(Response::failed(error)),
    };

    let views = match browse::random_tracks(
        call.state().database(),
        scope,
        size,
        genre,
        from_year,
        to_year,
    )
    .await
    {
        Ok(views) => views,
        Err(error) => {
            return call.encode(Response::failed(browse::failure("getRandomSongs", &error)));
        }
    };
    let ids: Vec<EntityId> = views.into_iter().map(|view| view.track.id).collect();
    let songs = match browse::songs(&call, &ids).await {
        Ok(songs) => songs,
        Err(error) => return call.encode(Response::failed(error)),
    };
    call.respond(Response::ok().member("randomSongs", Object::new().set("song", Array::new(songs))))
        .await
}

/// Answers `getTopSongs`: the most popular songs of one artist.
///
/// The artist's page answers: its stored top tracks first, then the artist's own
/// library tracks, so the panel is the same list the artist page shows.
///
/// # Parameters
///
/// - `call`: the authenticated call. `id` names an artist and takes precedence
///   over `artist`, a name; `count` is the number of songs (default 50, capped
///   at 500).
///
/// # Returns
///
/// A successful envelope carrying `topSongs`, or a failed envelope.
///
/// # Errors
///
/// Answers Subsonic error 10 when neither `id` nor `artist` is given, error 0
/// when `count` is not a number, error 70 when `id` is not an artist id, and a
/// generic error when a read fails. A name no artist has answers an empty
/// listing.
pub async fn get_top_songs(call: Call) -> Encoded {
    let count = match number(&call, "count", DEFAULT_TOP_SONGS) {
        Ok(count) => count.clamp(0, MAX_SONGS),
        Err(error) => return call.encode(Response::failed(error)),
    };
    let artist = match requested_artist(&call).await {
        Ok(Some(artist)) => artist,
        Ok(None) => return empty_top_songs(&call).await,
        Err(error) => return call.encode(Response::failed(error)),
    };
    let tracks = match call
        .state()
        .catalog()
        .views()
        .top_tracks(
            artist,
            u32::try_from(count).unwrap_or(u32::MAX),
            viewer(&call),
        )
        .await
    {
        Ok(tracks) => tracks,
        Err(error) => return call.encode(Response::failed(catalog::failure(&error))),
    };
    let ids: Vec<EntityId> = tracks.into_iter().map(|track| track.track.id).collect();
    let songs = match browse::songs(&call, &ids).await {
        Ok(songs) => songs,
        Err(error) => return call.encode(Response::failed(error)),
    };
    call.respond(Response::ok().member("topSongs", Object::new().set("song", Array::new(songs))))
        .await
}

/// Answers `getSimilarSongs` and `getSimilarSongs2` from the radio engine.
///
/// The named id seeds a radio list through the same discovery, exclusion and
/// artist-spacing rules a station uses. An album or playlist id excludes its
/// own tracks; a track id starts with the seed itself. A server with no radio
/// service, or one whose discovery finds nothing, answers an empty list rather
/// than failing, so a client can call the endpoint unconditionally.
///
/// # Parameters
///
/// - `call`: the authenticated call. `id` names a track, album, artist or
///   playlist; `count` is the number of songs (default 50, capped at 500).
///
/// # Returns
///
/// A successful envelope carrying `similarSongs` or `similarSongs2`, or a
/// failed envelope.
///
/// # Errors
///
/// Answers Subsonic error 10 when `id` is missing, error 0 when `count` is not
/// a number, error 70 when `id` names no radio seed, and a generic error when a
/// read or a radio call fails.
pub async fn get_similar_songs(call: Call) -> Encoded {
    similar_songs(&call, "similarSongs").await
}

/// Answers `getSimilarSongs2`: the ID3 shape of the same answer.
///
/// # Parameters
///
/// - `call`: the authenticated call.
///
/// # Returns
///
/// A successful envelope carrying `similarSongs2`, or a failed envelope.
///
/// # Errors
///
/// Answers the errors [`get_similar_songs`] documents.
pub async fn get_similar_songs_2(call: Call) -> Encoded {
    similar_songs(&call, "similarSongs2").await
}

/// Answers a similar-songs request.
///
/// # Parameters
///
/// - `call`: the authenticated call.
/// - `member`: the member the listing is carried in.
///
/// # Returns
///
/// A successful envelope, or a failed envelope.
///
/// # Errors
///
/// Answers the errors [`get_similar_songs`] documents.
async fn similar_songs(call: &Call, member: &'static str) -> Encoded {
    let Some(value) = call.get("id").filter(|value| !value.is_empty()) else {
        return call.encode(Response::failed(SubsonicError::missing_parameter("id")));
    };
    let count = match number(call, "count", DEFAULT_SIMILAR_SONGS) {
        Ok(count) => count.clamp(0, MAX_SIMILAR_SONGS),
        Err(error) => return call.encode(Response::failed(error)),
    };
    if count == 0 {
        return empty_similar_songs(call, member).await;
    }
    let Some(radio) = call.state().radio() else {
        return empty_similar_songs(call, member).await;
    };
    let entity = match browse::any_entity(call.state(), value).await {
        Ok(Some(entity)) => entity,
        Ok(None) => return call.encode(Response::failed(SubsonicError::not_found())),
        Err(error) => return call.encode(Response::failed(error)),
    };
    let seed = match entity.kind() {
        IdPrefix::Track => RadioSeed::Track(entity.uuid()),
        IdPrefix::Album => RadioSeed::Album(entity.uuid()),
        IdPrefix::Artist => RadioSeed::Artist(entity.uuid()),
        IdPrefix::Playlist => RadioSeed::Playlist(entity.uuid()),
        _ => return call.encode(Response::failed(SubsonicError::not_found())),
    };
    let limit = u32::try_from(count).unwrap_or(u32::MAX);
    let options = similar_options(call).await;
    let ids = match radio
        .preview(call.principal().user_id.uuid(), seed, limit, options)
        .await
    {
        Ok(ids) => ids,
        Err(RadioError::Empty) | Err(RadioError::Unavailable) => {
            return empty_similar_songs(call, member).await;
        }
        Err(RadioError::NotFound) => {
            return call.encode(Response::failed(SubsonicError::not_found()));
        }
        Err(error) => {
            tracing::warn!(%error, "a radio similar-songs call failed");
            return call.encode(Response::failed(SubsonicError::generic()));
        }
    };
    let entity_ids: Vec<EntityId> = ids
        .into_iter()
        .map(|id| EntityId::from_uuid(IdPrefix::Track, id))
        .collect();
    record_listing(call, entity_ids.clone());
    let songs = match browse::songs(call, &entity_ids).await {
        Ok(songs) => songs,
        Err(error) => return call.encode(Response::failed(error)),
    };
    call.respond(Response::ok().member(member, Object::new().set("song", Array::new(songs))))
        .await
}

/// Resolves the caller's artist spacing for a similar-songs call.
///
/// # Parameters
///
/// - `call`: the authenticated call.
///
/// # Returns
///
/// The options, preferring the caller's override and falling back to the
/// server value and then to 4.
async fn similar_options(call: &Call) -> RadioOptions {
    let user = call.principal().user_id.uuid();
    let server = call
        .state()
        .settings_snapshot()
        .get(keys::RADIO_ARTIST_SPACING)
        .unwrap_or(FALLBACK_ARTIST_SPACING);
    let spacing = match call
        .state()
        .user_settings()
        .get_typed(user, keys::RADIO_ARTIST_SPACING)
        .await
    {
        Ok(Some(value)) => value,
        Ok(None) => server,
        Err(error) => {
            tracing::warn!(user = %user, %error, "could not read radio artist spacing; using server value");
            server
        }
    };
    RadioOptions {
        artist_spacing: u32::try_from(spacing).unwrap_or(4).clamp(1, 10),
        recent_days: u32::try_from(
            call.state()
                .settings_snapshot()
                .get(keys::RADIO_RECENT_DAYS)
                .unwrap_or(FALLBACK_RECENT_DAYS),
        )
        .unwrap_or(30)
        .clamp(1, 365),
    }
}

/// Answers an empty similar-songs listing.
///
/// # Parameters
///
/// - `call`: the authenticated call.
/// - `member`: the member the listing is carried in.
///
/// # Returns
///
/// A successful envelope carrying no songs.
async fn empty_similar_songs(call: &Call, member: &'static str) -> Encoded {
    call.encode(Response::ok().member(
        member,
        Object::new().set("song", Array::new(Vec::<Object>::new())),
    ))
}

/// Answers an empty top-songs listing.
///
/// # Parameters
///
/// - `call`: the authenticated call.
///
/// # Returns
///
/// A successful envelope carrying no songs.
async fn empty_top_songs(call: &Call) -> Encoded {
    call.encode(Response::ok().member(
        "topSongs",
        Object::new().set("song", Array::new(Vec::<Object>::new())),
    ))
}

/// Reads the artist a `getTopSongs` request names.
///
/// # Parameters
///
/// - `call`: the authenticated call.
///
/// # Returns
///
/// The artist, or `None` when the request named a name no stored artist has.
///
/// # Errors
///
/// Answers Subsonic error 10 when neither parameter is given, error 70 when
/// `id` is not an artist id or names no artist, and a generic error when a read
/// fails.
async fn requested_artist(call: &Call) -> Result<Option<EntityId>, SubsonicError> {
    if let Some(value) = call.get("id").filter(|value| !value.is_empty()) {
        return match browse::entity_id(call.state(), IdPrefix::Artist, value).await {
            Ok(artist) => Ok(artist),
            Err(error) => Err(error),
        };
    }
    let Some(name) = call.get("artist").filter(|name| !name.is_empty()) else {
        return Err(SubsonicError::missing_parameter("artist"));
    };
    match browse::find_artist_by_name(call.state().database(), name).await {
        Ok(found) => Ok(found.map(|artist| artist.id)),
        Err(error) => Err(browse::failure("getTopSongs", &error)),
    }
}
