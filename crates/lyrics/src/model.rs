//! The types the lyrics cache stores and the service returns.

use hearthsound_core::providers::LyricsKind;
use serde::{Deserialize, Serialize};

use crate::lrc::Parsed;

/// Where a lyrics document came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// A `.lrc` sidecar file beside the audio file.
    Sidecar,
    /// Tags embedded in the audio file.
    Embedded,
    /// A lyrics-layer plugin instance.
    Plugin,
}

impl SourceKind {
    /// Returns the stable wire name of this source kind.
    ///
    /// The name is the lowercase form stored in the `lyrics` table and sent as
    /// the vendor `sourceKind` member.
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_lyrics::SourceKind;
    ///
    /// assert_eq!(SourceKind::Sidecar.as_str(), "sidecar");
    /// assert_eq!(SourceKind::Plugin.as_str(), "plugin");
    /// ```
    pub const fn as_str(self) -> &'static str {
        match self {
            SourceKind::Sidecar => "sidecar",
            SourceKind::Embedded => "embedded",
            SourceKind::Plugin => "plugin",
        }
    }
}

/// One parsed lyrics document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    /// What the document holds.
    pub kind: LyricsKind,
    /// The parsed lines.
    pub parsed: Parsed,
}

/// The lyrics resolved for one track, from the winning source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackLyrics {
    /// The source that won.
    pub source: SourceKind,
    /// The source's display name: the sidecar file name, `embedded tags`, or
    /// the plugin instance's manifest name.
    pub source_name: String,
    /// The track's display title.
    pub display_title: String,
    /// The track's display artist, when known.
    pub display_artist: Option<String>,
    /// The documents the source offered, best first.
    pub documents: Vec<Document>,
}
