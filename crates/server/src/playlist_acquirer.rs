//! The acquisition side of generated-playlist refreshes.
//!
//! The activity crate owns the `discovery.sync` job but may not depend on the
//! acquisition crate, so it asks a [`PlaylistAcquirer`] to start acquisitions
//! for the tracks of a written generated playlist. This module implements that
//! trait over the acquisition orchestrator: it reads the playlist owner, skips
//! a missing, disabled or non-acquiring account, and requests the tracks at
//! background priority.

use std::sync::Arc;

use async_trait::async_trait;
use hearthsound_acquire::adopt::acquire_generated_playlist;
use hearthsound_acquire::orchestrator::AcquisitionOrchestrator;
use hearthsound_activity::PlaylistAcquirer;
use hearthsound_auth::Users;
use hearthsound_core::EntityId;
use uuid::Uuid;

/// Requests acquisitions for the tracks of a written generated playlist.
pub(crate) struct GeneratedPlaylistAcquirer {
    orchestrator: Arc<AcquisitionOrchestrator>,
    users: Users,
}

impl GeneratedPlaylistAcquirer {
    /// Builds the acquirer.
    ///
    /// # Parameters
    ///
    /// - `orchestrator`: the acquisition orchestrator the requests go through.
    /// - `users`: the user repository the playlist owner is read from.
    ///
    /// # Returns
    ///
    /// The acquirer.
    pub(crate) fn new(
        orchestrator: Arc<AcquisitionOrchestrator>,
        users: Users,
    ) -> GeneratedPlaylistAcquirer {
        GeneratedPlaylistAcquirer {
            orchestrator,
            users,
        }
    }
}

#[async_trait]
impl PlaylistAcquirer for GeneratedPlaylistAcquirer {
    /// Requests the missing tracks of a generated playlist on the owner's
    /// behalf.
    ///
    /// The owner's `can_acquire` permission decides whether anything is
    /// requested: without it, or when the owner is missing or disabled, the
    /// playlist stands and nothing is acquired. A request failure is logged and
    /// not retried here; the next refresh tries again.
    async fn acquire_missing(&self, owner: Uuid, tracks: &[EntityId]) {
        let user = match self.users.find_by_id(owner).await {
            Ok(Some(user)) => user,
            Ok(None) => return,
            Err(error) => {
                tracing::warn!(
                    %error,
                    %owner,
                    "could not read the owner of a generated playlist"
                );
                return;
            }
        };
        if user.is_disabled() || !user.can_acquire {
            return;
        }
        if let Err(error) = acquire_generated_playlist(&self.orchestrator, owner, tracks).await {
            tracing::warn!(
                %error,
                %owner,
                "could not request acquisitions for a generated playlist"
            );
        }
    }
}
