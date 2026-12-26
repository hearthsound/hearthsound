//! Prewarming: resolving a track's fast-start video before play is pressed.
//!
//! A fast start spends most of its time before the first byte in the search:
//! starting yt-dlp, querying the site and extracting the first result. A
//! listener who points at a track that is not stored yet is likely to play
//! it, so the server runs that search ahead of time when a client names the
//! track, and keeps the chosen candidates, together with the staging folder
//! the plugin wrote the extraction into, for [`PREWARM_TTL`]. A fast start for
//! the track then takes them over: it renames the folder into its own staging
//! directory, so the extraction the candidate's token names is still where the
//! plugin expects it, and goes straight to the download.
//!
//! A client names a track for one of two reasons, its [`PrewarmScope`]: the
//! listener points at it or focuses it (`focus`), or it is one of the songs a
//! list shows (`list`), which only listeners who turned that on send. Every
//! prewarm spends one of the instance's hourly searches, and is skipped when
//! none is left, so prewarming never eats into the searches a play or the
//! bulk work needs; that is also why lists are not prewarmed by default.
//!
//! Prewarming is bounded on every side: a request names at most
//! [`PREWARM_MAX_TRACKS`] tracks; the searches run on the fast-start
//! instance's search slots, holding at most one fewer than its
//! `maxConcurrentSearches` and leaving a freed slot to a listener's search;
//! at most [`PREWARM_MAX_PENDING`] wait for a slot; and a track resolved
//! within the TTL is not searched again. When a prewarm slot frees up, the
//! waiting track the listener focused most recently runs first, then the
//! newest listed one, because that is what the listener sees now; when the
//! queue is full, the oldest listed track waiting gives up its place.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use hearthsound_config::keys;
use hearthsound_core::providers::AcquisitionContext;
use hearthsound_core::{Availability, EntityId};
use hearthsound_plugin_host::RegistryInstance;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;
use uuid::Uuid;

use crate::orchestrator::AcquisitionOrchestrator;
use crate::select::ScoredCandidate;

/// The folder under the staging root prewarm searches write into.
pub(crate) const PREWARM_DIR: &str = "prewarm";

/// How many tracks one prewarm request may name; the rest are ignored.
pub const PREWARM_MAX_TRACKS: usize = 5;

/// How long a prewarmed track stays ready. The site's stream URLs in the kept
/// extraction stay valid for hours, so an hour leaves a wide margin.
pub const PREWARM_TTL: Duration = Duration::from_secs(3_600);

/// How many prewarm searches may wait for a slot; a request beyond that is
/// dropped, since a listener who scrolls on no longer sees those tracks.
pub const PREWARM_MAX_PENDING: usize = 10;

/// How long a fast start waits for a prewarm search of its track that is
/// still running, instead of starting a second search for the same track.
const PREWARM_JOIN_TIMEOUT: Duration = Duration::from_secs(20);

/// Why a client names tracks to prewarm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrewarmScope {
    /// The listener points at the track or focuses its row: it runs before
    /// every listed track.
    Focus,
    /// The track is one of the songs a list shows; clients send these only
    /// for listeners who turned on prewarming lists.
    List,
}

impl PrewarmScope {
    /// Parses the scope a client names.
    ///
    /// # Parameters
    ///
    /// - `value`: `focus` or `list`.
    ///
    /// # Returns
    ///
    /// The scope, or `None` for anything else.
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_acquire::prewarm::PrewarmScope;
    ///
    /// assert_eq!(PrewarmScope::parse("list"), Some(PrewarmScope::List));
    /// assert_eq!(PrewarmScope::parse("everything"), None);
    /// ```
    pub fn parse(value: &str) -> Option<PrewarmScope> {
        match value {
            "focus" => Some(PrewarmScope::Focus),
            "list" => Some(PrewarmScope::List),
            _ => None,
        }
    }
}

/// What is known about one track's prewarm.
#[derive(Clone)]
enum PrewarmState {
    /// The search is queued, or running once `running` is set; `done` turns
    /// `true` when it ends.
    Pending {
        /// Turned `true` when the search ends.
        done: watch::Receiver<bool>,
        /// The sender of `done`, held by whichever runner takes the search.
        finished: Arc<watch::Sender<bool>>,
        /// Whether the search holds a slot and is running.
        running: bool,
        /// Where the search stands in line for a prewarm slot.
        rank: WaitingRank,
        /// The fast-start instance to search.
        instance: Arc<RegistryInstance>,
    },
    /// The search selected candidates.
    Ready {
        /// The instance that was searched.
        instance: Uuid,
        /// The staging folder the plugin wrote the search's extraction into.
        dir: PathBuf,
        /// The candidates in the order to try them, best first.
        candidates: Vec<ScoredCandidate>,
    },
    /// The search found nothing usable; a fast start searches again itself.
    Empty,
}

impl PrewarmState {
    /// Returns where a search still waiting for a slot stands in line.
    ///
    /// # Returns
    ///
    /// The search's rank, or `None` for a search that is running or over.
    fn waiting_rank(&self) -> Option<WaitingRank> {
        match self {
            PrewarmState::Pending {
                running: false,
                rank,
                ..
            } => Some(*rank),
            _ => None,
        }
    }
}

/// Where a waiting prewarm search stands in line; the greatest runs first.
///
/// The fields compare in order: a track the listener focused runs before a
/// listed one, a track named by a newer request before one named by an older
/// request (it is what the listener sees now), and within one request the
/// track named first before the later ones (a client names the rows it shows
/// in order, the likeliest first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct WaitingRank {
    /// Whether the listener focused the track.
    focus: bool,
    /// The order number of the request that last named the track.
    request: u64,
    /// The track's position in that request, reversed so the first is
    /// greatest.
    position: Reverse<usize>,
}

impl WaitingRank {
    /// Returns whether a waiting search with this rank gives up its place in
    /// a full queue to a newly named track.
    ///
    /// # Parameters
    ///
    /// - `newcomer_focus`: whether the listener focused the new track.
    ///
    /// # Returns
    ///
    /// `true` unless this search is focused and the new track only listed:
    /// a list never pushes out a track the listener pointed at.
    fn yields_to(self, newcomer_focus: bool) -> bool {
        newcomer_focus || !self.focus
    }
}

/// One track's prewarm and when it started.
#[derive(Clone)]
struct PrewarmEntry {
    /// What is known about the prewarm.
    state: PrewarmState,
    /// When the prewarm was requested.
    at: Instant,
}

/// The prewarm entries of the server.
pub(crate) struct Prewarms {
    /// The entries, keyed by track.
    entries: Mutex<HashMap<EntityId, PrewarmEntry>>,
    /// The next request order number.
    next_seq: AtomicU64,
}

impl Prewarms {
    /// Creates an empty set of prewarms.
    pub(crate) fn new() -> Prewarms {
        Prewarms {
            entries: Mutex::new(HashMap::new()),
            next_seq: AtomicU64::new(0),
        }
    }
}

impl AcquisitionOrchestrator {
    /// Resolves the fast-start video of tracks a listener is about to play.
    ///
    /// Only tracks a play would fetch are searched - remote ones, and
    /// unavailable ones whose cooldown has passed - and only while fast start
    /// and prewarming are both enabled. A track already resolved within
    /// [`PREWARM_TTL`], or being resolved, is skipped; a focused track that is
    /// still waiting for a slot moves to the front instead. When
    /// [`PREWARM_MAX_PENDING`] searches already wait, the oldest waiting
    /// listed track gives up its place to the new one, unless only focused
    /// tracks wait and the new one is listed. The searches run in the
    /// background; this returns once they are queued.
    ///
    /// Which scopes a listener may send is the caller's decision: the
    /// `/rest` surface accepts `list` only from listeners whose
    /// `acquisition.fast_start.prewarm_lists` is on.
    ///
    /// # Parameters
    ///
    /// - `tracks`: the tracks named, most likely to be played first; only the
    ///   first [`PREWARM_MAX_TRACKS`] are considered.
    /// - `scope`: why the client named them.
    ///
    /// # Returns
    ///
    /// How many prewarm searches were queued.
    ///
    /// # Errors
    ///
    /// Returns the library error that stopped a track from being read.
    pub async fn prewarm(
        &self,
        tracks: &[EntityId],
        scope: PrewarmScope,
    ) -> Result<usize, crate::AcquireError> {
        self.release_cooldowns_if_layer_changed().await?;
        let snapshot = self.settings().current();
        let enabled = snapshot
            .get(keys::ACQUISITION_FAST_START_ENABLED)
            .unwrap_or(false)
            && snapshot
                .get(keys::ACQUISITION_FAST_START_PREWARM)
                .unwrap_or(false);
        if !enabled {
            return Ok(0);
        }
        let Some(instance) = self.fast_start_target() else {
            return Ok(0);
        };
        self.expire_prewarms();
        let focus = scope == PrewarmScope::Focus;
        let request = self.prewarms().next_seq.fetch_add(1, Ordering::Relaxed);
        let mut queued = 0;
        for (position, &track) in tracks.iter().take(PREWARM_MAX_TRACKS).enumerate() {
            let now = crate::now_millis();
            let track_row = self.library().get_track(track).await?;
            let mut fetchable = match &track_row {
                Some(row) => match row.availability {
                    Availability::Remote => true,
                    // A play tries a track again once its cooldown has passed.
                    Availability::Unavailable => {
                        row.unavailable_until.is_none_or(|until| until <= now)
                    }
                    _ => false,
                },
                None => false,
            };
            if !fetchable
                && matches!(
                    track_row.as_ref().map(|row| row.availability),
                    Some(Availability::Unavailable)
                )
            {
                // A cooldown a look-ahead attempt set does not hold a play, so
                // a prewarm may still name the track.
                let mut conn = self.database().readers().acquire().await?;
                fetchable = self.play_may_ignore_cooldown(&mut conn, track).await?;
            }
            if !fetchable {
                continue;
            }
            let rank = WaitingRank {
                focus,
                request,
                position: Reverse(position),
            };
            {
                let mut entries = lock(&self.prewarms().entries);
                if let Some(entry) = entries.get_mut(&track) {
                    // Pointing at a track that still waits moves it to the
                    // front; a running or finished prewarm stays as it is.
                    if focus
                        && let PrewarmState::Pending {
                            running: false,
                            rank: waiting,
                            ..
                        } = &mut entry.state
                    {
                        *waiting = rank;
                    }
                    continue;
                }
                let pending = entries
                    .values()
                    .filter(|entry| matches!(entry.state, PrewarmState::Pending { .. }))
                    .count();
                if pending >= PREWARM_MAX_PENDING {
                    let victim = entries
                        .iter()
                        .filter_map(|(track, entry)| {
                            entry.state.waiting_rank().map(|rank| (*track, rank))
                        })
                        .min_by_key(|(_, rank)| *rank);
                    match victim {
                        Some((victim, victim_rank)) if victim_rank.yields_to(focus) => {
                            entries.remove(&victim);
                        }
                        _ => continue,
                    }
                }
                let (finished, done) = watch::channel(false);
                entries.insert(
                    track,
                    PrewarmEntry {
                        state: PrewarmState::Pending {
                            done,
                            finished: Arc::new(finished),
                            running: false,
                            rank,
                            instance: Arc::clone(&instance),
                        },
                        at: Instant::now(),
                    },
                );
            }
            queued += 1;
            let this = self.clone();
            let instance = Arc::clone(&instance);
            tokio::spawn(async move {
                this.run_next_prewarm(instance).await;
            });
        }
        Ok(queued)
    }

    /// Runs the best waiting prewarm search once a prewarm slot is free.
    ///
    /// One runner is spawned for every queued track, so there are always
    /// enough of them, but a runner does not run the track it was spawned
    /// for: it takes whichever waiting track ranks first when its slot comes
    /// (see [`PrewarmState::waiting_rank`]), and ends without searching when
    /// nothing waits any more - a fast start took the track over, or it gave
    /// up its place in a full queue.
    ///
    /// # Parameters
    ///
    /// - `instance`: the fast-start instance whose prewarm slots to use.
    async fn run_next_prewarm(self, instance: Arc<RegistryInstance>) {
        let budget = self.search_budgets().search_budget(&instance);
        let Ok(_slot) = Arc::clone(&budget.prewarms).acquire_owned().await else {
            return;
        };
        let picked = {
            let mut entries = lock(&self.prewarms().entries);
            let best = entries
                .iter()
                .filter_map(|(track, entry)| entry.state.waiting_rank().map(|rank| (*track, rank)))
                .max_by_key(|(_, rank)| *rank)
                .map(|(track, _)| track);
            best.and_then(|track| match entries.get_mut(&track) {
                Some(PrewarmEntry {
                    state:
                        PrewarmState::Pending {
                            running,
                            finished,
                            instance,
                            ..
                        },
                    ..
                }) => {
                    *running = true;
                    Some((track, Arc::clone(finished), Arc::clone(instance)))
                }
                _ => None,
            })
        };
        let Some((track, finished, instance)) = picked else {
            return;
        };
        let started = Instant::now();
        let dir = self
            .staging_root()
            .join(PREWARM_DIR)
            .join(Uuid::now_v7().to_string());
        let state = match self.search_prewarm(track, &instance, &dir).await {
            Ok(Some(candidates)) if !candidates.is_empty() => {
                tracing::info!(
                    track = %track,
                    instance = instance.slug().as_str(),
                    best = candidates[0].candidate.title.as_str(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "prewarmed a track's fast start"
                );
                Some(PrewarmState::Ready {
                    instance: instance.id(),
                    dir,
                    candidates,
                })
            }
            Ok(Some(_)) => {
                tracing::debug!(track = %track, "a prewarm search found no candidate");
                remove_dir(&dir).await;
                Some(PrewarmState::Empty)
            }
            // The instance could not be searched at all - it was failing, or
            // its searches for this hour are used up - so nothing is known
            // about the track yet, and the entry is dropped so the track can
            // be prewarmed again.
            Ok(None) => {
                tracing::debug!(track = %track, "a prewarm could not search the instance");
                remove_dir(&dir).await;
                None
            }
            Err(error) => {
                tracing::debug!(track = %track, %error, "a prewarm search failed");
                remove_dir(&dir).await;
                Some(PrewarmState::Empty)
            }
        };
        let stale = {
            let mut entries = lock(&self.prewarms().entries);
            match (entries.get_mut(&track), state) {
                // The entry is still this search's own: record the result.
                (Some(entry), Some(state))
                    if matches!(entry.state, PrewarmState::Pending { .. }) =>
                {
                    entry.state = state;
                    None
                }
                (Some(entry), None) if matches!(entry.state, PrewarmState::Pending { .. }) => {
                    entries.remove(&track);
                    None
                }
                // The entry was dropped meanwhile; nobody will take the folder.
                (_, Some(PrewarmState::Ready { dir, .. })) => Some(dir),
                _ => None,
            }
        };
        if let Some(dir) = stale {
            remove_dir(&dir).await;
        }
        let _ = finished.send(true);
    }

    /// Searches the fast-start instance for one track into `dir`.
    ///
    /// # Returns
    ///
    /// The candidates, best first, or `None` when the instance could not be
    /// searched at all - it failed, or its searches for this hour are used
    /// up - so the track is worth trying again later.
    ///
    /// # Errors
    ///
    /// Returns the filesystem, library or settings error that stopped it.
    async fn search_prewarm(
        &self,
        track: EntityId,
        instance: &Arc<RegistryInstance>,
        dir: &Path,
    ) -> Result<Option<Vec<ScoredCandidate>>, crate::AcquireError> {
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|source| crate::AcquireError::Io {
                path: dir.to_path_buf(),
                source,
            })?;
        let context = AcquisitionContext::new(dir.to_path_buf());
        let Some(provider) = instance.acquisition().cloned() else {
            return Ok(Some(Vec::new()));
        };
        match provider.get_capabilities(&context).await {
            Ok(capabilities) if capabilities.progressive => {}
            _ => return Ok(Some(Vec::new())),
        }
        self.search_fast_start(
            track,
            instance,
            &context,
            &std::collections::HashSet::new(),
            Arc::new(Notify::new()),
            true,
        )
        .await
        .map(|found| (!found.backend_failed && !found.budget_spent).then_some(found.candidates))
    }

    /// Takes over a track's prewarmed candidates for a fast start.
    ///
    /// A prewarm search of the track that is already running is waited for,
    /// up to [`PREWARM_JOIN_TIMEOUT`], instead of searching a second time; one
    /// still waiting for a slot is dropped, since the fast start's own search
    /// starts sooner. A ready prewarm of the same instance has its staging
    /// folder renamed to `into`, which must not exist yet, so the extraction
    /// its candidates name is where the plugin will look for it.
    ///
    /// # Parameters
    ///
    /// - `track`: the track the fast start plays.
    /// - `instance`: the instance the fast start downloads through.
    /// - `into`: the fast start's staging directory.
    ///
    /// # Returns
    ///
    /// The candidates, best first, or `None` when nothing prewarmed is usable
    /// and the fast start has to search itself.
    pub(crate) async fn take_prewarm(
        &self,
        track: EntityId,
        instance: Uuid,
        into: &Path,
    ) -> Option<Vec<ScoredCandidate>> {
        let running = {
            let mut entries = lock(&self.prewarms().entries);
            match entries.get(&track) {
                Some(PrewarmEntry {
                    state: PrewarmState::Pending { done, running, .. },
                    ..
                }) => {
                    if *running {
                        Some(done.clone())
                    } else {
                        entries.remove(&track);
                        return None;
                    }
                }
                _ => None,
            }
        };
        if let Some(mut done) = running {
            let _ = tokio::time::timeout(PREWARM_JOIN_TIMEOUT, done.wait_for(|done| *done)).await;
        }
        let entry = {
            let mut entries = lock(&self.prewarms().entries);
            match entries.get(&track) {
                Some(PrewarmEntry {
                    state:
                        PrewarmState::Ready {
                            instance: ready, ..
                        },
                    at,
                }) if *ready == instance && at.elapsed() < PREWARM_TTL => entries.remove(&track),
                _ => None,
            }
        }?;
        let PrewarmState::Ready {
            dir, candidates, ..
        } = entry.state
        else {
            return None;
        };
        if let Some(parent) = into.parent()
            && let Err(error) = tokio::fs::create_dir_all(parent).await
        {
            tracing::warn!(path = %parent.display(), %error, "could not create the fast-start staging root");
            remove_dir(&dir).await;
            return None;
        }
        if let Err(error) = tokio::fs::rename(&dir, into).await {
            tracing::warn!(
                from = %dir.display(),
                to = %into.display(),
                %error,
                "could not take over a prewarmed track's staging folder"
            );
            remove_dir(&dir).await;
            return None;
        }
        Some(candidates)
    }

    /// Drops the prewarms older than [`PREWARM_TTL`] and removes their
    /// staging folders.
    fn expire_prewarms(&self) {
        let expired: Vec<PathBuf> = {
            let mut entries = lock(&self.prewarms().entries);
            let mut dirs = Vec::new();
            entries.retain(|_, entry| {
                let fresh = matches!(entry.state, PrewarmState::Pending { .. })
                    || entry.at.elapsed() < PREWARM_TTL;
                if !fresh && let PrewarmState::Ready { dir, .. } = &entry.state {
                    dirs.push(dir.clone());
                }
                fresh
            });
            dirs
        };
        if !expired.is_empty() {
            tokio::spawn(async move {
                for dir in expired {
                    remove_dir(&dir).await;
                }
            });
        }
    }
}

/// Removes a prewarm staging folder, logging anything but its absence.
async fn remove_dir(dir: &Path) {
    if let Err(error) = tokio::fs::remove_dir_all(dir).await
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(path = %dir.display(), %error, "a prewarm staging folder could not be removed");
    }
}

/// Locks a mutex, recovering the data of a poisoned one.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a rank.
    fn rank(focus: bool, request: u64, position: usize) -> WaitingRank {
        WaitingRank {
            focus,
            request,
            position: Reverse(position),
        }
    }

    #[test]
    fn a_focused_track_runs_before_any_listed_one() {
        // Pointed at long ago, it still beats the list that just came in.
        assert!(rank(true, 1, 4) > rank(false, 9, 0));
    }

    #[test]
    fn a_newer_request_runs_before_an_older_one() {
        assert!(rank(false, 2, 4) > rank(false, 1, 0));
        assert!(rank(true, 2, 0) > rank(true, 1, 0));
    }

    #[test]
    fn within_one_request_the_first_named_track_runs_first() {
        let mut ranks = [rank(false, 3, 2), rank(false, 3, 0), rank(false, 3, 1)];
        ranks.sort_unstable_by(|left, right| right.cmp(left));
        assert_eq!(
            ranks.map(|rank| rank.position.0),
            [0, 1, 2],
            "the rows run in the order the client named them"
        );
    }

    #[test]
    fn a_list_never_pushes_out_a_focused_track() {
        assert!(!rank(true, 1, 0).yields_to(false));
        assert!(rank(true, 1, 0).yields_to(true));
        assert!(rank(false, 1, 0).yields_to(false));
    }
}
