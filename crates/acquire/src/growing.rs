//! Leases on playable growing files.
//!
//! A growing file is an audio file a download is still writing: the fast-start
//! session's copy, or the acquisition's own progressive download. Both are
//! served to streams with the same lease, [`GrowingFileLease`], which hands the
//! stream the file's path, a signal for whether it may still grow, and the
//! optional handoff to a better file. Dropping the lease tells the owner the
//! stream is gone.
//!
//! Fast-start files are owned by [`crate::fast_start`]. The acquisition's own
//! progressive download is tracked here: [`ProgressiveDownload`] holds the path
//! once [`PLAYABLE_BYTES`](crate::fast_start::PLAYABLE_BYTES) are on disk,
//! whether it is still growing, and the count of streams reading it, so staging
//! cleanup can wait for them.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use tokio::time::Instant;

use hearthsound_media::handoff::HandoffSignal;
use tokio::sync::watch;
use uuid::Uuid;

use crate::orchestrator::AcquisitionOrchestrator;

/// A lease on a playable growing file.
///
/// The lease keeps the owner of the file from cleaning up its staging directory
/// while a stream is playing it. Dropping it tells the owner the stream is
/// gone.
pub struct GrowingFileLease {
    /// The absolute path of the playable growing file.
    pub path: PathBuf,
    /// `true` while the file may still grow.
    pub growing: watch::Receiver<bool>,
    /// The handoff signal for switching to a better file, when one exists; a
    /// fast-start lease carries one, the acquisition's own download does not.
    pub handoff: Option<watch::Receiver<HandoffSignal>>,
    /// When the stream first started playing the file.
    pub(crate) playing: Arc<OnceLock<Instant>>,
    /// The guard that decrements the owner's lease count on drop.
    pub(crate) _guard: Option<LeaseGuard>,
}

impl GrowingFileLease {
    /// Marks the stream as having started playing the file.
    pub fn mark_playing(&self) {
        let _ = self.playing.set(Instant::now());
    }

    /// Builds a lease with no owner behind it, for tests.
    ///
    /// # Parameters
    ///
    /// - `path`: the growing file to serve.
    /// - `growing`: the growth signal.
    /// - `handoff`: the handoff signal, or `None` when the file never hands
    ///   off.
    ///
    /// # Returns
    ///
    /// A lease that decrements nothing when dropped.
    pub fn detached(
        path: PathBuf,
        growing: watch::Receiver<bool>,
        handoff: Option<watch::Receiver<HandoffSignal>>,
    ) -> GrowingFileLease {
        GrowingFileLease {
            path,
            growing,
            handoff,
            playing: Arc::new(OnceLock::new()),
            _guard: None,
        }
    }
}

/// Decrements an owner's lease count when its stream ends.
pub(crate) struct LeaseGuard {
    /// The owner's lease counter.
    pub(crate) leases: Arc<watch::Sender<usize>>,
}

impl Drop for LeaseGuard {
    /// Drops one lease from the owner.
    fn drop(&mut self) {
        self.leases.send_modify(|count| {
            *count = count.saturating_sub(1);
        });
    }
}

/// One acquisition's own growing download.
///
/// Created the moment its progressive file is large enough to play, and removed
/// when the attempt that wrote it ends or its staging directory is released.
/// Streams hold a [`GrowingFileLease`] whose guard counts them so cleanup waits.
pub(crate) struct ProgressiveDownload {
    /// The playable path, once one is known.
    playable: watch::Sender<Option<PathBuf>>,
    /// Whether the file may still grow.
    growing: watch::Sender<bool>,
    /// The number of active leases.
    leases: Arc<watch::Sender<usize>>,
    /// When a stream first marked the file as playing.
    playing: Arc<OnceLock<Instant>>,
}

impl ProgressiveDownload {
    /// Creates an entry for a download that is not playable yet.
    ///
    /// # Returns
    ///
    /// The entry, whose file is not playable, is growing, and has no leases.
    fn new() -> ProgressiveDownload {
        let (playable, _) = watch::channel(None);
        let (growing, _) = watch::channel(true);
        let (leases, _) = watch::channel(0usize);
        ProgressiveDownload {
            playable,
            growing,
            leases: Arc::new(leases),
            playing: Arc::new(OnceLock::new()),
        }
    }

    /// Returns the playable path, when one is known.
    fn path(&self) -> Option<PathBuf> {
        self.playable.borrow().clone()
    }

    /// Returns how many streams currently lease the file.
    pub(crate) fn lease_count(&self) -> usize {
        *self.leases.borrow()
    }

    /// Waits until every stream leasing the file has dropped its lease.
    pub(crate) async fn wait_until_released(&self) {
        let mut leases = self.leases.subscribe();
        let _ = leases.wait_for(|count| *count == 0).await;
    }
}

impl AcquisitionOrchestrator {
    /// Returns a lease on an acquisition's own playable growing download.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition to lease from.
    ///
    /// # Returns
    ///
    /// A lease carrying the growing file's path and growth signal, or `None`
    /// when the acquisition has no progressive download that is playable yet.
    pub fn progressive(&self, id: Uuid) -> Option<GrowingFileLease> {
        let entry = self.progressive_downloads().get(&id).cloned()?;
        let path = entry.path()?;
        entry.leases.send_modify(|count| {
            *count += 1;
        });
        Some(GrowingFileLease {
            path,
            growing: entry.growing.subscribe(),
            handoff: None,
            playing: Arc::clone(&entry.playing),
            _guard: Some(LeaseGuard {
                leases: Arc::clone(&entry.leases),
            }),
        })
    }

    /// Returns the acquisitions whose own download is playable while it grows.
    ///
    /// # Returns
    ///
    /// The acquisition ids with a playable progressive file.
    pub fn playable_progressives(&self) -> HashSet<Uuid> {
        self.progressive_downloads()
            .iter()
            .filter(|(_, entry)| entry.path().is_some())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Returns whether an acquisition's own download is playable while it
    /// grows.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition to check.
    ///
    /// # Returns
    ///
    /// `true` when a growing file has been announced for the acquisition.
    pub(crate) fn progressive_playable(&self, id: Uuid) -> bool {
        self.progressive_downloads()
            .get(&id)
            .is_some_and(|entry| entry.path().is_some())
    }

    /// Announces that an acquisition's progressive download is playable.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition.
    /// - `path`: the resolved absolute path of the growing file.
    pub(crate) fn announce_progressive(&self, id: Uuid, path: PathBuf) {
        let entry = self
            .progressive_downloads()
            .entry(id)
            .or_insert_with(|| Arc::new(ProgressiveDownload::new()))
            .clone();
        entry.playable.send_replace(Some(path));
    }

    /// Marks an acquisition's progressive download complete.
    ///
    /// Moves the playable path to the completed file when one is given, and
    /// tells every stream the file stopped growing. Does nothing when the
    /// download never became playable.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition.
    /// - `path`: the completed file's absolute path, when it could be resolved.
    pub(crate) fn complete_progressive(&self, id: Uuid, path: Option<PathBuf>) {
        let entry = self.progressive_downloads().get(&id).cloned();
        if let Some(entry) = entry {
            if let Some(path) = path {
                entry.playable.send_replace(Some(path));
            }
            entry.growing.send_replace(false);
        }
    }

    /// Forgets an acquisition's progressive download.
    ///
    /// Tells every stream the file stopped growing and removes the entry, so no
    /// new stream starts from a file whose attempt has ended. Streams already
    /// following the file keep their open file descriptor and read to its end.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition.
    ///
    /// # Returns
    ///
    /// The removed entry, when there was one, so cleanup can wait for its
    /// leases.
    pub(crate) fn drop_progressive(&self, id: Uuid) -> Option<Arc<ProgressiveDownload>> {
        let removed = self.progressive_downloads().remove(&id);
        if let Some(entry) = &removed {
            entry.growing.send_replace(false);
        }
        removed
    }
}
