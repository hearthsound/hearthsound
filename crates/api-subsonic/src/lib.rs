//! The Subsonic-compatible `/rest` surface.
//!
//! Hearthsound answers the Subsonic and OpenSubsonic protocol on `/rest`. This
//! crate owns that surface: the envelope every call is wrapped in, the
//! credential check in front of each endpoint, and the endpoints themselves.
//!
//! # The envelope
//!
//! Every non-binary call answers HTTP 200 with a [`Response`]: a `status`, the
//! base protocol version this server claims, the server type and version, the
//! OpenSubsonic marker, and either the call's payload members or an
//! [`SubsonicError`]. The payload is built from a small ordered value model
//! ([`Object`], [`Array`], and scalars), and one set of members is rendered to
//! both encodings, so the field coverage of the two is identical by
//! construction.
//!
//! XML is the default encoding, as the base protocol defines it; `f=json` and
//! `f=jsonp` select JSON (`f=jsonp` is answered with plain JSON, because
//! callback wrapping is not implemented). A request whose `f` is absent or
//! unrecognized is answered with XML.
//!
//! # The two encodings
//!
//! Both encodings are written from the same values, with these rules:
//!
//! - An [`Object`] becomes one element. Its scalar members become attributes,
//!   its object and array members become child elements, and both keep the
//!   order they were built in, so a response is byte-stable.
//! - An [`Array`] becomes one element per item, named after the member it is
//!   set as. A member that is an array of objects therefore renders as repeated
//!   elements directly inside the enclosing element, which is what the base
//!   protocol's schema prescribes (`musicFolders` holds repeated
//!   `musicFolder` elements). [`Array::named`] overrides the element name for
//!   the members whose JSON name is plural while the schema's element is
//!   singular (`openSubsonicExtensions` holds repeated
//!   `openSubsonicExtension` elements).
//! - An empty array renders as no elements at all; an element with no
//!   attributes and no children renders as a self-closing tag.
//! - An XML element's name is used as written, so member names must be valid
//!   XML names. Values are escaped for both encodings.
//!
//! # Requests
//!
//! A handler takes a [`Call`] as its last argument: it carries the
//! authenticated [`Principal`](hearthsound_auth::Principal), the request's
//! [`Params`], and the shared [`SubsonicState`]. Parameters are read from the
//! query string and from the body of an `application/x-www-form-urlencoded`
//! POST (the `formPost` extension), and the credentials (`u`, `p`, `t`, `s`,
//! `apiKey`) are resolved by `hearthsound-auth` into a principal whose
//! permissions the handler checks. A failed credential check answers a failed
//! envelope at HTTP 200 with the credential error's code and help URL.
//!
//! [`BinaryCall`] is the extractor for the three endpoints that answer with
//! media bytes (`stream`, `download`, `getCoverArt`). Its credential failures
//! are HTTP status codes rather than envelopes, because a client that treats
//! any 200 body as audio would otherwise play an error document as noise; a
//! handler that refuses on permissions uses [`forbidden`].
//!
//! Every endpoint is registered with [`register`], which serves it at both
//! `/rest/<name>` and `/rest/<name>.view` for GET and POST. Everything under
//! `/rest/` that no endpoint matched, including the endpoint families this
//! server never implements, answers Subsonic error 70.
//!
//! The address a request is attributed to is the peer address from the
//! connection, unless that peer is one of `server.trusted_proxies` and sent an
//! `X-Forwarded-For` header; the header of an untrusted peer is ignored, because
//! any client can write it. [`TrustedProxies`](hearthsound_auth::TrustedProxies)
//! is built from the bootstrap configuration and handed to
//! [`SubsonicState::with_trusted_proxies`].
//!
//! # Endpoints
//!
//! | Endpoint | Notes |
//! |---|---|
//! | `ping` | liveness within the protocol |
//! | `getLicense` | always valid, because Hearthsound has no license tiers |
//! | `getOpenSubsonicExtensions` | public, no credentials; advertises `apiKeyAuthentication` 1, `formPost` 1 and `songLyrics` 1 and 2 |
//! | `tokenInfo` | the user an API key belongs to |
//! | `getMusicFolders` | the personal library, and the server view for administrators |
//! | `jukeboxControl` | error 0: this server has no jukebox |
//! | `createBookmark` | saves where the user left off in a track |
//! | `deleteBookmark` | removes the user's bookmark of a track |
//! | `getTranscodeDecision` | what the server would do with one file for one client |
//! | `getTranscodeStream` | the bytes a transcode decision asked for |
//! | `getArtistInfo` | what the metadata layer knows about one artist |
//! | `getArtistInfo2` | the same answer in the ID3 shape |
//! | `getAlbumInfo` | the identifiers the library holds for one album |
//! | `getAlbumInfo2` | the same answer in the ID3 shape |
//! | `getTopSongs` | the most played songs of one artist |
//! | `getSimilarSongs` | a radio list built from the named seed, returned as rows |
//! | `getSimilarSongs2` | the same listing in the ID3 shape |
//! | `download` | the stored file of one track, as an attachment |
//! | `getUser` | one account's name, roles, and music folders |
//! | `getUsers` | every account, for an administrator |
//! | `createUser`, `updateUser`, `deleteUser` | error 50: accounts are managed over the native API or the command line |
//! | `changePassword` | error 50 pointing at the client-credentials documentation (`POST /api/v1/me/password` for the caller's own, `/api/v1/admin/users` for somebody else's) |
//! | `getScanStatus` | what the library scanner is doing |
//! | `startScan` | enqueues a scan of every library folder |
//! | `reportPlayback` | applies one OpenSubsonic playback report |
//! | `getNowPlaying` | what every account the caller may see is playing |
//! | `getBookmarks` | the user's bookmarks, newest first |
//! | `savePlayQueue` | stores the queue a client is playing |
//! | `getPlayQueue` | the queue the account saved most recently |
//! | `savePlayQueueByIndex` | stores a queue whose current entry is named by position |
//! | `getPlayQueueByIndex` | the saved queue with its position in it |
//! | `getPlaylists` | the playlists the caller may see |
//! | `getPlaylist` | one playlist with its entries |
//! | `createPlaylist` | creates a playlist, or replaces an owned one's tracks |
//! | `updatePlaylist` | changes one owned playlist |
//! | `deletePlaylist` | deletes one owned playlist |
//! | `setRating` | records the user's rating of one entity |
//! | `star` | records the user's like of the named entities |
//! | `unstar` | removes the user's like of the named entities |
//! | `getStarred` | the entities the user liked, in the older shape |
//! | `getStarred2` | the entities the user liked, as ID3 entities |
//! | `getGenres` | the genres of the tracks in scope with their counts |
//! | `getSongsByGenre` | the songs in scope that carry one genre |
//! | `getRandomSongs` | a random sample of the songs in scope |
//! | `getIndexes` | the artist index with the instant it last changed |
//! | `getMusicDirectory` | an artist's albums or an album's songs as a browsable directory |
//! | `getArtists` | the artist index over the accessible scope |
//! | `getArtist` | one artist with its albums |
//! | `getAlbum` | one album with its songs |
//! | `getSong` | one song |
//! | `getLyricsBySongId` | the track's lyrics: `structuredLyrics` from sidecar, embedded tags or the lyrics layer; `enhanced=true` adds `kind` and `cueLine` |
//! | `getLyrics` | the legacy lyrics lookup by title and artist |
//! | `getAlbumList` | the albums in scope as folders, in any of the album list orders |
//! | `getAlbumList2` | the same albums as `AlbumID3`, in any of the album list orders |
//! | `search2` | the same matches as `search3`, in the older response shape |
//! | `search3` | the library's matches, then the catalog layer's |
//! | `stream` | the track's media bytes: the stored file with ranges and validators, or a transcode |
//! | `getCoverArt` | the entity's stored image, fetched from a provider when the server has none and scaled to the requested size |
//! | `scrobble` | records a play for a stored track; a now-playing report is listed by `getNowPlaying` |
//! | `hsGetAvailability` | what the server knows about the named tracks and albums: their availability, the caller's library membership, and the acquisition in flight |
//! | `hsAcquire` | asks the acquisition layer for the named tracks and albums, at the priority the request names |
//! | `hsPrewarm` | resolves the fast-start video of the named tracks, so playing one starts in under a second; `scope=list` is honored only for listeners who turned list prewarming on |
//! | `hsGetAcquisitions` | the acquisitions of the caller's account, or of every account for an administrator |
//! | `hsCancelAcquisition` | ends one acquisition, idempotently |
//! | `hsAbandonAcquisition` | cancels an acquisition a listener skipped away from, unless pinned, past half or another account's |
//! | `hsSetQueue` | takes the queue a client is playing and prefetches its next items |
//! | `hsSave` | adds the named tracks, albums and artists to the caller's personal library |
//! | `hsUnsave` | removes the named entities from the caller's personal library |
//! | `hsSetFeedback` | records a like, a dislike, or neither, for the named entities |
//! | `hsSetPlaylistLifetime` | converts an owned playlist between temporary and permanent, which pins or releases its tracks |
//! | `hsGetServerInfo` | what the server can do: its pending mode, its catalog and acquisition layers, and its features |
//!
//! The browse endpoints share one scope rule: an explicit `musicFolderId` of
//! `1` is the requesting user's personal library and of `2` the server-wide
//! view, and a request without one reads the user's `subsonic.default_scope`.
//!
//! The `hs` endpoints belong to the `hearthsound` vendor extension and are
//! answered only when the request carries `hearthsound=1`; without it they answer
//! Subsonic error 70, the way an endpoint this server does not implement does.
//!
//! Every entity a response describes is a stored row with one id: a search hit, a
//! discography entry and a suggestion all resolve to a row, and a row the server
//! has not downloaded yet is projected with its file-derived fields empty and,
//! for a third-party client, the configured title suffix. The catalog layer is a
//! dependency of this crate because it owns that resolution, the composed views
//! every page reads, and the image store.
//!
//! Every other path under `/rest/`, including the endpoint families this server
//! never implements (podcast, internet radio, share, video, and chat), answers
//! Subsonic error 70.
//!
//! # Adding an endpoint
//!
//! 1. Write the handler in `src/endpoints/`: an `async fn` whose last argument
//!    is a [`Call`], or a [`BinaryCall`] for an endpoint that answers with media
//!    bytes, and whose return type is [`Encoded`]. A handler that needs the
//!    shared services takes the extractor's [`Call::state`].
//! 2. Build the payload from [`Object`], [`Array`], and scalars, in the order the
//!    protocol's example shows. One value tree renders to both encodings, so the
//!    field coverage cannot drift between them.
//! 3. Register the handler in [`routes`] with [`register`], which serves it at
//!    `/rest/<name>` and `/rest/<name>.view` for GET and POST.
//! 4. Snapshot both encodings in `tests/`, and cover the credential failure
//!    through the router.
//!
//! Two rules from the design bind every endpoint. A field a server supports is
//! emitted with its default value rather than omitted, so a client can tell a
//! supported-but-unknown value from an unsupported field. And an endpoint or a
//! field that is not part of the base protocol appears only when the request
//! carries the vendor opt-in that [`Params::vendor_enabled`] reports, and is
//! advertised in `getOpenSubsonicExtensions` before any client can rely on it.
//!
//! # Errors: envelopes versus binary endpoints
//!
//! Normal endpoints answer errors with HTTP 200 and a failed envelope, because
//! that is what the base protocol mandates. The binary endpoints (`stream`,
//! `download`, and `getCoverArt`) must not, for the reason [`BinaryCall`]
//! exists: a client that treats any 200 body as audio would play an error
//! document as noise.

#![forbid(unsafe_code)]

mod auth;
mod browse;
mod catalog;
mod endpoints;
mod params;
mod projection;
mod render;
mod response;
mod routes;
mod scope;
mod state;
mod stream;
mod transcode_decision;
mod value;
mod vendor;

pub use auth::{BinaryCall, Call, JsonCall, forbidden};
pub use endpoints::{
    get_album, get_album_list, get_album_list_2, get_artist, get_artists, get_bookmarks,
    get_cover_art, get_genres, get_indexes, get_license, get_lyrics, get_lyrics_by_song_id,
    get_music_directory, get_music_folders, get_open_subsonic_extensions, get_random_songs,
    get_song, get_songs_by_genre, ping, scrobble, search2, search3, star, stream, token_info,
    unstar,
};
pub use params::{MAX_FORM_BODY_BYTES, Params, ParamsRejection};
pub use response::{
    API_VERSION, Encoded, Response, ResponseFormat, SERVER_TYPE, SERVER_VERSION, Status,
    SubsonicError, codes,
};
pub use routes::{register, router, routes};
pub use state::SubsonicState;
pub use stream::{
    FastStartMode, PendingOutcome, PendingSource, StreamError, StreamFormat, StreamRequest,
    StreamService,
};
pub use transcode_decision::{
    ClientInfo, CodecLimitation, CodecProfile, Decision, DirectPlayProfile, SourceStream,
    TranscodeReason, TranscodeTarget, TranscodingProfile, decide,
};
pub use value::{Array, Object, Value};
