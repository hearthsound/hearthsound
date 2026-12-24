//! The lyrics endpoints: OpenSubsonic `getLyricsBySongId` and the legacy
//! `getLyrics`.
//!
//! `getLyricsBySongId` answers one `structuredLyrics` entry per document the
//! winning source offered: synced lines with `start`, plain lines without,
//! and, when `enhanced=true`, the document kind and the enhanced-LRC word
//! cues. The legacy `getLyrics` answers one flattened text block for the first
//! track matching a title and artist.

use hearthsound_core::IdPrefix;
use hearthsound_core::providers::LyricsKind;
use hearthsound_lyrics::{Document, TrackLyrics};

use crate::auth::Call;
use crate::browse;
use crate::response::{Encoded, Response, SubsonicError};
use crate::value::{Array, Object};

/// Answers `getLyricsBySongId`: the lyrics of one track.
///
/// # Parameters
///
/// - `call`: the authenticated call. `id` names the track; `enhanced=true`
///   or `enhanced=1` asks for the OpenSubsonic v2 fields (`kind` and
///   `cueLine`).
///
/// # Returns
///
/// A successful envelope carrying `lyricsList`, or a failed envelope.
///
/// # Errors
///
/// Answers Subsonic error 10 when `id` is missing, error 70 when it names no
/// track, and a generic error when the library or lyrics cache cannot be read.
pub async fn get_lyrics_by_song_id(call: Call) -> Encoded {
    let Some(value) = call.get("id") else {
        return call.encode(Response::failed(SubsonicError::missing_parameter("id")));
    };
    let id = match browse::entity_id(call.state(), IdPrefix::Track, value).await {
        Ok(Some(id)) => id,
        Ok(None) => return call.encode(Response::failed(SubsonicError::not_found())),
        Err(error) => return call.encode(Response::failed(error)),
    };
    let enhanced = call.matches("enhanced", "true") || call.matches("enhanced", "1");
    let Some(service) = call.state().lyrics() else {
        return call.respond(empty_lyrics_list()).await;
    };
    let lyrics = match service.lyrics(id).await {
        Ok(Some(lyrics)) => lyrics,
        Ok(None) => return call.respond(empty_lyrics_list()).await,
        Err(error) => {
            tracing::warn!(track = %id, %error, "lyrics lookup failed");
            return call.encode(Response::failed(SubsonicError::generic()));
        }
    };
    let vendor = call.params().vendor_enabled();
    let entries: Vec<Object> = lyrics
        .documents
        .iter()
        .filter(|document| enhanced || document.kind == LyricsKind::Main)
        .map(|document| structured_lyrics(&lyrics, document, enhanced, vendor))
        .collect();
    call.respond(Response::ok().member(
        "lyricsList",
        Object::new().set("structuredLyrics", Array::new(entries)),
    ))
    .await
}

/// Answers `getLyrics`: the legacy lyrics lookup by title and artist.
///
/// # Parameters
///
/// - `call`: the authenticated call. `title` and an optional `artist` name the
///   track.
///
/// # Returns
///
/// A successful envelope carrying `lyrics`, empty when no track or no lyrics
/// match.
///
/// # Errors
///
/// Answers a generic error when the library or lyrics cache cannot be read.
pub async fn get_lyrics(call: Call) -> Encoded {
    let Some(title) = call.get("title").filter(|title| !title.is_empty()) else {
        return call.respond(empty_lyrics()).await;
    };
    let artist = call.get("artist").filter(|artist| !artist.is_empty());
    let Some(service) = call.state().lyrics() else {
        return call.respond(empty_lyrics()).await;
    };
    let track = match hearthsound_lyrics::repo::track_by_title_artist(
        call.state().database(),
        title,
        artist,
    )
    .await
    {
        Ok(Some(track)) => track,
        Ok(None) => return call.respond(empty_lyrics()).await,
        Err(error) => {
            tracing::warn!(%error, "lyrics title lookup failed");
            return call.encode(Response::failed(SubsonicError::generic()));
        }
    };
    let lyrics = match service.lyrics(track).await {
        Ok(Some(lyrics)) => lyrics,
        Ok(None) => return call.respond(empty_lyrics()).await,
        Err(error) => {
            tracing::warn!(track = %track, %error, "lyrics lookup failed");
            return call.encode(Response::failed(SubsonicError::generic()));
        }
    };
    let Some(main) = lyrics
        .documents
        .iter()
        .find(|document| document.kind == LyricsKind::Main)
    else {
        return call.respond(empty_lyrics()).await;
    };
    let text = main
        .parsed
        .lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut object = Object::new();
    if let Some(artist) = &lyrics.display_artist {
        object = object.set("artist", artist.clone());
    }
    object = object
        .set("title", lyrics.display_title.clone())
        .set_content(text);
    call.respond(Response::ok().member("lyrics", object)).await
}

/// Builds an empty successful `getLyricsBySongId` response.
fn empty_lyrics_list() -> Response {
    Response::ok().member(
        "lyricsList",
        Object::new().set("structuredLyrics", Array::new(Vec::<Object>::new())),
    )
}

/// Builds an empty successful `getLyrics` response.
fn empty_lyrics() -> Response {
    Response::ok().member("lyrics", Object::new())
}

/// Builds one `structuredLyrics` entry.
///
/// # Parameters
///
/// - `track`: the resolved lyrics, supplying the display name and source.
/// - `document`: the document to render.
/// - `enhanced`: whether the OpenSubsonic v2 fields are rendered.
/// - `vendor`: whether the `hearthsound` member is rendered.
///
/// # Returns
///
/// The entry.
fn structured_lyrics(
    track: &TrackLyrics,
    document: &Document,
    enhanced: bool,
    vendor: bool,
) -> Object {
    let parsed = &document.parsed;
    let mut entry = Object::new();
    if let Some(artist) = &track.display_artist {
        entry = entry.set("displayArtist", artist.clone());
    }
    entry = entry.set("displayTitle", track.display_title.clone()).set(
        "lang",
        parsed.language.clone().unwrap_or_else(|| "und".to_owned()),
    );
    if parsed.offset_ms != 0 {
        entry = entry.set("offset", i64::from(parsed.offset_ms));
    }
    entry = entry.set("synced", parsed.synced);
    let lines: Vec<Object> = parsed
        .lines
        .iter()
        .map(|line| {
            let mut object = Object::new();
            if parsed.synced
                && let Some(start) = line.start_ms
            {
                object = object.set("start", i64::from(start));
            }
            object.set_content(line.text.clone())
        })
        .collect();
    entry = entry.set("line", Array::new(lines));
    if enhanced {
        entry = entry.set("kind", document.kind.as_str());
        let cue_lines: Vec<Object> = parsed
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| parsed.synced && !line.cues.is_empty())
            .map(|(index, line)| {
                let Some(first) = line.cues.first() else {
                    return Object::new();
                };
                let cues: Vec<Object> = line
                    .cues
                    .iter()
                    .map(|cue| {
                        Object::new()
                            .set("start", i64::from(cue.start_ms))
                            .set("byteStart", i64::from(cue.byte_start))
                            .set("byteEnd", i64::from(cue.byte_end))
                            .set_content(cue.text.clone())
                    })
                    .collect();
                Object::new()
                    .set("index", i64::try_from(index).unwrap_or(i64::MAX))
                    .set("start", i64::from(first.start_ms))
                    .set("value", line.text.clone())
                    .set("cue", Array::new(cues))
            })
            .collect();
        if !cue_lines.is_empty() {
            entry = entry.set("cueLine", Array::new(cue_lines));
        }
    }
    if vendor {
        entry = entry.set(
            "hearthsound",
            Object::new()
                .set("source", track.source_name.clone())
                .set("sourceKind", track.source.as_str()),
        );
    }
    entry
}
