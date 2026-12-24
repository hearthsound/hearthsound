//! Integration tests for the lyrics endpoints: `getLyricsBySongId` and the
//! legacy `getLyrics`.
//!
//! Every test seeds the common library and writes the sidecar `.lrc` file
//! beside the first track's audio file, so the endpoint reads it through the
//! real lyrics service and the real router.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::common::seed::{Seeded, library};
use crate::common::{Fixture, assert_error, assert_ok, get};

const SIDECAR: &str = "[00:01.00]First line\n[00:03.00]Second line\n";

const WORD_CUES: &str = "[ar:The Cardinals]\n[la:eng]\n[00:01.00]<00:01.00>Fixture <00:01.50>line\n[00:03.00]Second line\n";

/// Builds a fixture with the seeded library.
async fn fixture() -> (Fixture, Seeded) {
    let fixture = Fixture::new().await;
    let seeded = library(
        &fixture.database,
        &fixture.subdir("owned"),
        &fixture.subdir("generic"),
        fixture.user_id,
    )
    .await;
    (fixture, seeded)
}

/// Writes the sidecar `.lrc` file beside the seeded track's audio file.
fn write_sidecar(fixture: &Fixture, name: &str, text: &str) {
    let dir = fixture.subdir("owned").join("the-cardinals");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), text).unwrap();
}

/// `getLyricsBySongId` answers the synced sidecar in JSON and XML.
#[tokio::test]
async fn answers_synced_sidecar_lyrics_in_both_encodings() {
    let (fixture, seeded) = fixture().await;
    write_sidecar(&fixture, "01 - Zero.lrc", SIDECAR);
    let app = fixture.app();
    let track = seeded.alpha_tracks[0];

    let json = get(
        &app,
        &format!(
            "/rest/getLyricsBySongId?id={track}&apiKey={}&f=json",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&json);
    assert!(
        !json.body.contains("\"sourceKind\"") && !json.body.contains("\"source\":"),
        "a standard response carries no vendor member: {}",
        json.body
    );
    insta::assert_snapshot!("lyrics-by-song-id-json", json.body.clone());

    let xml = get(
        &app,
        &format!(
            "/rest/getLyricsBySongId?id={track}&apiKey={}",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&xml);
    insta::assert_snapshot!("lyrics-by-song-id-xml", xml.body.clone());
}

/// `enhanced=true` adds the document kind and the word cues.
#[tokio::test]
async fn enhanced_answers_kind_and_cue_lines() {
    let (fixture, seeded) = fixture().await;
    write_sidecar(&fixture, "01 - Zero.lrc", WORD_CUES);
    let app = fixture.app();
    let track = seeded.alpha_tracks[0];

    let json = get(
        &app,
        &format!(
            "/rest/getLyricsBySongId?id={track}&enhanced=true&apiKey={}&f=json",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&json);
    insta::assert_snapshot!("lyrics-by-song-id-enhanced-json", json.body.clone());

    let xml = get(
        &app,
        &format!(
            "/rest/getLyricsBySongId?id={track}&enhanced=1&apiKey={}",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&xml);
    insta::assert_snapshot!("lyrics-by-song-id-enhanced-xml", xml.body.clone());
}

/// `hearthsound=1` adds the source member to each entry.
#[tokio::test]
async fn the_vendor_member_is_added_only_when_opted_in() {
    let (fixture, seeded) = fixture().await;
    write_sidecar(&fixture, "01 - Zero.lrc", SIDECAR);
    let app = fixture.app();
    let track = seeded.alpha_tracks[0];

    let json = get(
        &app,
        &format!(
            "/rest/getLyricsBySongId?id={track}&apiKey={}&f=json&hearthsound=1",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&json);
    assert!(
        json.body.contains("\"source\":\"01 - Zero.lrc\""),
        "{}",
        json.body
    );
    assert!(
        json.body.contains("\"sourceKind\":\"sidecar\""),
        "{}",
        json.body
    );
    insta::assert_snapshot!("lyrics-by-song-id-vendor-json", json.body.clone());

    let xml = get(
        &app,
        &format!(
            "/rest/getLyricsBySongId?id={track}&apiKey={}&hearthsound=1",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&xml);
    insta::assert_snapshot!("lyrics-by-song-id-vendor-xml", xml.body.clone());
}

/// A track with no lyrics answers an empty list.
#[tokio::test]
async fn a_track_without_lyrics_answers_an_empty_list() {
    let (fixture, seeded) = fixture().await;
    let app = fixture.app();
    let track = seeded.alpha_tracks[1];

    let json = get(
        &app,
        &format!(
            "/rest/getLyricsBySongId?id={track}&apiKey={}&f=json",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&json);
    assert!(
        json.body
            .contains("\"lyricsList\":{\"structuredLyrics\":[]}"),
        "{}",
        json.body
    );
    insta::assert_snapshot!("lyrics-by-song-id-empty-json", json.body.clone());
}

/// A missing or unknown track id answers errors 10 and 70.
#[tokio::test]
async fn missing_and_unknown_ids_are_rejected() {
    let (fixture, _seeded) = fixture().await;
    let app = fixture.app();

    let missing = get(
        &app,
        &format!("/rest/getLyricsBySongId?apiKey={}&f=json", fixture.api_key),
    )
    .await;
    assert_error(&missing, 10);

    let unknown = get(
        &app,
        &format!(
            "/rest/getLyricsBySongId?id=tr_00000000000000000000000000&apiKey={}&f=json",
            fixture.api_key
        ),
    )
    .await;
    assert_error(&unknown, 70);
}

/// `getLyrics` answers the flattened text by title and artist, and an empty
/// object with no match.
#[tokio::test]
async fn legacy_get_lyrics_finds_a_track_by_title_and_artist() {
    let (fixture, _seeded) = fixture().await;
    write_sidecar(&fixture, "01 - Zero.lrc", SIDECAR);
    let app = fixture.app();

    let json = get(
        &app,
        &format!(
            "/rest/getLyrics?title=Zero&artist=The%20Cardinals&apiKey={}&f=json",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&json);
    insta::assert_snapshot!("get-lyrics-json", json.body.clone());

    let xml = get(
        &app,
        &format!(
            "/rest/getLyrics?title=Zero&artist=The%20Cardinals&apiKey={}",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&xml);
    insta::assert_snapshot!("get-lyrics-xml", xml.body.clone());

    let none = get(
        &app,
        &format!(
            "/rest/getLyrics?title=No%20Such%20Song&apiKey={}&f=json",
            fixture.api_key
        ),
    )
    .await;
    assert_ok(&none);
    assert!(
        none.body.contains("\"lyrics\":{}"),
        "no matching track answers an empty lyrics object: {}",
        none.body
    );

    let no_title = get(
        &app,
        &format!("/rest/getLyrics?apiKey={}&f=json", fixture.api_key),
    )
    .await;
    assert_ok(&no_title);
    assert!(no_title.body.contains("\"lyrics\":{}"), "{}", no_title.body);
}
