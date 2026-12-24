//! The error type of the lyrics service.

use hearthsound_config::ConfigError;
use hearthsound_library::LibraryError;

/// Something that went wrong while resolving a track's lyrics.
#[derive(Debug, thiserror::Error)]
pub enum LyricsError {
    /// A database statement failed.
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    /// A library read failed.
    #[error(transparent)]
    Library(#[from] LibraryError),
    /// A setting could not be read.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The cached documents could not be decoded.
    #[error("lyrics cache: {0}")]
    Json(#[from] serde_json::Error),
    /// A stored identifier is not a valid UUID.
    #[error("stored id: {0}")]
    Id(#[from] uuid::Error),
}
