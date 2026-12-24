//! Lyrics fixture: a lyrics provider driven by the track title.
//!
//! Three titles exercise the branches a test needs: `Instrumental` answers a
//! track with no lyrics, `Unknown` answers that the provider does not know the
//! track, and `Unavailable` answers with a provider error. Every other title
//! answers one synced LRC document with word cues.

use hearthsound_plugin::lyrics_provider::exports::hearthsound::plugin::lifecycle;
use hearthsound_plugin::lyrics_provider::exports::hearthsound::plugin::lyrics::{
    Guest, LyricsAnswer, LyricsDocument, LyricsFormat, LyricsKind, LyricsRequest,
};
use hearthsound_plugin::types::ProviderError;

/// The plugin implementation.
struct LyricsFixture;

/// Implements the lifecycle interface.
impl lifecycle::Guest for LyricsFixture {
    fn validate_config(_server_config: String) -> Result<(), Vec<String>> {
        Ok(())
    }

    fn health() -> Result<String, ProviderError> {
        Ok("lyrics-fixture ready".to_string())
    }
}

/// Implements the lyrics interface.
impl Guest for LyricsFixture {
    fn find_lyrics(request: LyricsRequest) -> Result<Option<LyricsAnswer>, ProviderError> {
        match request.title.as_str() {
            "Instrumental" => Ok(Some(LyricsAnswer {
                documents: Vec::new(),
                instrumental: true,
            })),
            "Unknown" => Ok(None),
            "Unavailable" => Err(ProviderError::Unavailable("fixture".to_string())),
            _ => Ok(Some(LyricsAnswer {
                documents: vec![LyricsDocument {
                    format: LyricsFormat::Lrc,
                    text: "[00:01.00]<00:01.00>Fixture <00:01.50>line\n[00:03.00]Second line\n"
                        .to_string(),
                    kind: LyricsKind::Main,
                    language: Some("eng".to_string()),
                }],
                instrumental: false,
            })),
        }
    }
}

hearthsound_plugin::export_lyrics_provider!(LyricsFixture);
