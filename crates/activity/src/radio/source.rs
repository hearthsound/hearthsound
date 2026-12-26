//! The discovery operations the radio engine reads through.
//!
//! The server's [`DiscoveryService`] is the production implementation; a test
//! supplies a deterministic fake instead. Keeping the engine behind a trait
//! means selection, spacing and exclusions are tested without plugins or
//! network calls.

use async_trait::async_trait;
use hearthsound_core::EntityId;
use hearthsound_core::providers::{ArtistSeed, SuggestedArtist, SuggestedTrack, TrackSeed};

use crate::radio::RadioError;

/// The discovery queries a radio station is built from.
#[async_trait]
pub trait RadioSource: Send + Sync {
    /// Suggests tracks similar to a seed track.
    ///
    /// # Parameters
    ///
    /// - `seed`: the track to find similar tracks for.
    /// - `limit`: the maximum number of suggestions.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::Catalog`] when the lookup failed.
    async fn similar_tracks(
        &self,
        seed: &TrackSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError>;

    /// Suggests artists similar to a seed artist.
    ///
    /// # Parameters
    ///
    /// - `seed`: the artist to find similar artists for.
    /// - `limit`: the maximum number of suggestions.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::Catalog`] when the lookup failed.
    async fn similar_artists(
        &self,
        seed: &ArtistSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedArtist>, RadioError>;

    /// Lists an artist's most popular tracks.
    ///
    /// # Parameters
    ///
    /// - `seed`: the artist whose popular tracks are wanted.
    /// - `limit`: the maximum number of tracks.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::Catalog`] when the lookup failed.
    async fn artist_top_tracks(
        &self,
        seed: &ArtistSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError>;

    /// Lists the tracks most popular for a genre or tag.
    ///
    /// # Parameters
    ///
    /// - `genre`: the lowercase genre or tag name.
    /// - `limit`: the maximum number of tracks.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::Catalog`] when the lookup failed.
    async fn genre_top_tracks(
        &self,
        genre: &str,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError>;

    /// Lists the artists most popular for a genre or tag.
    ///
    /// # Parameters
    ///
    /// - `genre`: the lowercase genre or tag name.
    /// - `limit`: the maximum number of artists.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::Catalog`] when the lookup failed.
    async fn genre_top_artists(
        &self,
        genre: &str,
        limit: u32,
    ) -> Result<Vec<SuggestedArtist>, RadioError>;

    /// Resolves one suggested track into a stored row.
    ///
    /// # Parameters
    ///
    /// - `suggestion`: the suggestion to resolve.
    ///
    /// # Errors
    ///
    /// Returns [`RadioError::Catalog`] when the lookup failed.
    async fn resolve_track(
        &self,
        suggestion: &SuggestedTrack,
    ) -> Result<Option<EntityId>, RadioError>;

    /// Reports whether any discovery instance can answer queries.
    fn available(&self) -> bool;
}

#[async_trait]
impl RadioSource for hearthsound_catalog::DiscoveryService {
    async fn similar_tracks(
        &self,
        seed: &TrackSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError> {
        hearthsound_catalog::DiscoveryService::similar_tracks(self, seed, limit)
            .await
            .map_err(RadioError::from)
    }

    async fn similar_artists(
        &self,
        seed: &ArtistSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedArtist>, RadioError> {
        hearthsound_catalog::DiscoveryService::similar_artists(self, seed, limit)
            .await
            .map_err(RadioError::from)
    }

    async fn artist_top_tracks(
        &self,
        seed: &ArtistSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError> {
        hearthsound_catalog::DiscoveryService::artist_top_tracks(self, seed, limit)
            .await
            .map_err(RadioError::from)
    }

    async fn genre_top_tracks(
        &self,
        genre: &str,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError> {
        hearthsound_catalog::DiscoveryService::genre_top_tracks(self, genre, limit)
            .await
            .map_err(RadioError::from)
    }

    async fn genre_top_artists(
        &self,
        genre: &str,
        limit: u32,
    ) -> Result<Vec<SuggestedArtist>, RadioError> {
        hearthsound_catalog::DiscoveryService::genre_top_artists(self, genre, limit)
            .await
            .map_err(RadioError::from)
    }

    async fn resolve_track(
        &self,
        suggestion: &SuggestedTrack,
    ) -> Result<Option<EntityId>, RadioError> {
        hearthsound_catalog::DiscoveryService::resolve_track(self, suggestion)
            .await
            .map_err(RadioError::from)
    }

    fn available(&self) -> bool {
        hearthsound_catalog::DiscoveryService::has_discovery(self)
    }
}
