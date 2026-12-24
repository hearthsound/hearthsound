//! Full-stack tests of the lyrics endpoints with a lyrics-layer plugin.
//!
//! The lyrics fixture answers a synced LRC document with word cues for any
//! track title except its three reserved titles, so these tests install it,
//! assign it to the `lyrics` layer, rebuild the registry and read the answer
//! through `/rest/getLyricsBySongId`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::sync::Arc;

use hearthsound_core::{Availability, EntityId, Layer, StorageClass};
use hearthsound_library::{LibraryRepository, MediaFileInput, TrackInput};
use hearthsound_plugin_host::{InstanceSpec, PluginRepository, PluginSource};
use hearthsound_test_support::{LYRICS_FIXTURE, fixture_plugin};
use serde_json::{Value, json};

use crate::common::Fixture;

/// The manifest id of the lyrics fixture.
const LYRICS_ID: &str = "com.example.lyrics-fixture";

/// The slug of the lyrics instance.
const LYRICS_SLUG: &str = "lrclib";

/// Installs the lyrics fixture and assigns it to the `lyrics` layer.
async fn install_lyrics(services: &Arc<hearthsound_server::Services>) {
    let installed = services
        .plugins()
        .install(&fixture_plugin(LYRICS_FIXTURE))
        .await
        .unwrap();
    let registration = PluginRepository::new(services.database())
        .register(&installed, PluginSource::Sideload)
        .await
        .unwrap();
    assert_eq!(registration.id, LYRICS_ID);
    services
        .instances()
        .create(&InstanceSpec {
            slug: LYRICS_SLUG.to_owned(),
            plugin_id: LYRICS_ID.to_owned(),
            display_name: "Lyrics Fixture".to_owned(),
            server_config: json!({}),
            host_config: Value::Null,
        })
        .await
        .unwrap();
    services
        .instances()
        .set_layer(Layer::Lyrics, &[LYRICS_SLUG.to_owned()])
        .await
        .unwrap();
    services.registry().rebuild().await.unwrap();
}

/// Seeds one track with a stored media file, so the service has something to
/// resolve.
async fn seed_track(fixture: &Fixture, title: &str, artist: &str) -> EntityId {
    let library = LibraryRepository::new(fixture.services.database());
    let folder_root: PathBuf = fixture.library_dir("lyrics");
    std::fs::create_dir_all(&folder_root).unwrap();
    let folder = library
        .add_library_folder(&folder_root, None)
        .await
        .unwrap();
    let mut input = TrackInput::new(title, Availability::Local);
    input.display_artist = Some(artist.to_owned());
    input.duration_ms = Some(227_000);
    let track = library.insert_track(&input, &[], &[]).await.unwrap();
    library
        .insert_media_file(&MediaFileInput {
            track_id: track,
            storage: StorageClass::Folder,
            folder_id: Some(folder.id),
            rel_path: format!("01 - {title}.flac"),
            size: 4,
            mtime_ms: 1,
            format: Some("flac".to_owned()),
            codec: Some("flac".to_owned()),
            bitrate_kbps: None,
            sample_rate: None,
            bit_depth: None,
            channels: None,
            duration_ms: Some(227_000),
            lossless: Some(true),
            quality_tier: None,
            replaygain: None,
            has_embedded_art: None,
            uploaded_by: None,
            acquisition_id: None,
        })
        .await
        .unwrap();
    track
}

/// A track without local lyrics is answered from the lyrics-layer plugin,
/// including the vendor source and the enhanced word cues.
#[tokio::test]
async fn a_lyrics_plugin_answers_synced_lyrics_with_cues() {
    let fixture = Fixture::new().await;
    let services = Arc::clone(&fixture.services);
    install_lyrics(&services).await;
    let track = seed_track(&fixture, "Hysteria", "Muse").await;

    let basic = fixture
        .get(&format!(
            "/rest/getLyricsBySongId?id={track}&apiKey={}&f=json&hearthsound=1",
            fixture.api_key
        ))
        .await;
    assert_eq!(basic.status(), reqwest::StatusCode::OK);
    let body: Value = serde_json::from_str(&basic.text().await.unwrap()).unwrap();
    let entry = &body["subsonic-response"]["lyricsList"]["structuredLyrics"][0];
    assert_eq!(entry["synced"], json!(true));
    assert_eq!(entry["displayTitle"], json!("Hysteria"));
    assert_eq!(entry["displayArtist"], json!("Muse"));
    assert_eq!(entry["hearthsound"]["source"], json!("Lyrics fixture"));
    assert_eq!(entry["hearthsound"]["sourceKind"], json!("plugin"));
    assert_eq!(entry["line"][0]["start"], json!(1000));
    assert_eq!(entry["line"][0]["value"], json!("Fixture line"));

    let enhanced = fixture
        .get(&format!(
            "/rest/getLyricsBySongId?id={track}&enhanced=true&apiKey={}&f=json",
            fixture.api_key
        ))
        .await;
    assert_eq!(enhanced.status(), reqwest::StatusCode::OK);
    let body: Value = serde_json::from_str(&enhanced.text().await.unwrap()).unwrap();
    let entry = &body["subsonic-response"]["lyricsList"]["structuredLyrics"][0];
    assert_eq!(entry["kind"], json!("main"));
    let cue_line = &entry["cueLine"][0];
    assert_eq!(cue_line["index"], json!(0));
    assert_eq!(cue_line["start"], json!(1000));
    assert_eq!(cue_line["value"], json!("Fixture line"));
    assert_eq!(cue_line["cue"][0]["start"], json!(1000));
    assert_eq!(cue_line["cue"][0]["byteStart"], json!(0));
    assert_eq!(cue_line["cue"][0]["byteEnd"], json!(7));
    assert_eq!(cue_line["cue"][0]["value"], json!("Fixture "));
    assert_eq!(cue_line["cue"][1]["start"], json!(1500));
    assert_eq!(cue_line["cue"][1]["byteStart"], json!(8));
    assert_eq!(cue_line["cue"][1]["byteEnd"], json!(11));
    assert_eq!(cue_line["cue"][1]["value"], json!("line"));
}
