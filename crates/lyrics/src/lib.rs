//! Song lyrics: sidecar files, embedded tags, lyrics-layer plugins and the
//! `lyrics` cache.
//!
//! Lyrics come from three sources, selected in a fixed order: a sidecar `.lrc`
//! file beside the audio file, then lyrics embedded in the audio file's tags,
//! then the instances assigned to the `lyrics` layer in layer order. Selection
//! is synced-first: the first source in that order with time-synced main lyrics
//! wins; when no source has synced lyrics, the first source with any lyrics
//! wins. Each source is cached in the `lyrics` table by a fingerprint of what
//! it was read from, so a changed file or a changed plugin instance is re-read
//! and an unchanged one is served without touching disk or plugin again.
//!
//! Every text source is parsed by [`lrc`] into one structure, so the Subsonic
//! endpoints and the web client see the same lines whether the text came from
//! an ID3v2 frame, an LRC file or a provider.

pub mod error;
pub mod instances;
pub mod lrc;
pub mod model;
pub mod repo;
pub mod service;

pub use error::LyricsError;
pub use instances::{LyricsInstance, LyricsInstances};
pub use model::{Document, SourceKind, TrackLyrics};
pub use service::LyricsService;
