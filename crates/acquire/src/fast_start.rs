//! Fast-start sessions: a progressive download played while the lossless one runs.
//!
//! When a `play` request is admitted, the orchestrator also starts a fast-start
//! session on the progressive instance named by
//! `acquisition.fast_start.instance`. The session searches that instance with
//! the fast-start quality profile, downloads the best candidate, and exposes the
//! growing file through a [`FastStartLease`] once at least [`PLAYABLE_BYTES`]
//! are on disk. A client holding a lease starts playing the fast file while the
//! lossless acquisition continues; when the lossless file is imported, the
//! session aligns the two and publishes a [`HandoffSignal`] so the stream
//! switches to the lossless file.
//!
//! A fast-start session is also what the lossless download can fall back to:
//! when the lossless download cannot finish before the fast-start file ends
//! (or the plan is exhausted), [`AcquisitionOrchestrator::fall_back_to_fast_start`]
//! moves the fast-start file into the acquisition's staging directory and runs
//! the normal verification and import on it.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use hearthsound_config::keys;
use hearthsound_core::events::{ServerEvent, TrackUpgraded};
use hearthsound_core::providers::{AcquisitionContext, Candidate, DownloadState};
use hearthsound_core::{AcquisitionState, EntityId, FailureReason, Layer, Priority, QualityTier};
use hearthsound_media::handoff::HandoffSignal;
use hearthsound_plugin_host::RegistryInstance;
use tokio::sync::watch;
use tokio::time::Instant;
use uuid::Uuid;

use crate::download::{
    DownloadOutcome, POLL_RETRY_LIMIT, ResolvedFile, STAGING_ROOT, resolve_output,
};
use crate::error::AcquireError;
use crate::import::HandoffOutcome;
use crate::orchestrator::AcquisitionOrchestrator;
use crate::repo::AcquisitionRow;

/// How many bytes a progressive file must have before it is playable.
pub const PLAYABLE_BYTES: u64 = 65_536;

/// How much sooner the lossless ETA must be than the fast-start end to keep
/// waiting for lossless.
pub const HOPELESS_MARGIN: Duration = Duration::from_secs(10);

/// How long the hopeless condition must hold before the lossless download is
/// abandoned.
pub const HOPELESS_HOLD: Duration = Duration::from_secs(15);

/// How many candidates must fail before the fast-start file takes over.
pub const HOPELESS_FAILED_CANDIDATES: usize = 3;

/// The directory under the staging root that holds fast-start sessions.
pub(crate) const FAST_START_DIR: &str = "fast-start";

/// How often the fast-start poll loop checks for cancellation.
const STOP_CHECK: Duration = Duration::from_millis(50);

/// How often a fast-start session polls its search and its download until the
/// file is playable.
///
/// A listener is waiting for the first audio, so the interactive poll
/// interval (`acquisition.poll_interval_ms.interactive`, 2 s by default) would
/// add up to its whole length to the start. Once the file is playable the
/// download is polled at the interactive interval again.
pub(crate) const FAST_START_POLL: Duration = Duration::from_millis(50);

/// How many fast-start candidates a session tries before it gives up.
///
/// A progressive source refuses some candidates (a video blocked in the
/// server's region, a format the site will not serve), so the next one is
/// tried while nothing is playing yet. Once a stream follows a file, the
/// session cannot switch files and a failure ends it.
pub const FAST_START_ATTEMPTS: usize = 3;

/// How one fast-start candidate's download ended.
#[derive(Debug)]
enum FastAttempt {
    /// The session is settled: the download completed, or the acquisition
    /// ended or was cancelled, so another candidate cannot help.
    Settled,
    /// The candidate failed; another candidate may still work.
    Failed {
        /// Why the candidate failed.
        detail: String,
        /// Whether the candidate's file had already been announced playable,
        /// so a stream may be following it.
        playable: bool,
    },
}

/// The lifecycle state of a fast-start session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionState {
    /// Looking for a candidate on the fast-start instance.
    Searching,
    /// Deciding whether the lossless download is expected to be slow enough.
    Deciding,
    /// Downloading and polling the progressive file.
    Downloading,
    /// The fast-start download completed.
    Complete,
    /// The fast-start download failed or was cancelled.
    Failed,
    /// The session decided not to run.
    Skipped,
}

/// What the fast-start download finished with.
#[derive(Debug, Clone)]
pub(crate) enum FastStartFinish {
    /// The download completed and produced this file.
    Complete {
        /// The resolved fast-start file.
        file: ResolvedFile,
        /// The candidate that was downloaded.
        candidate: Box<Candidate>,
        /// The plugin's token for the download.
        token: String,
        /// The quality tier of the candidate.
        tier: QualityTier,
    },
    /// The fast-start download failed or the session did not run, with why in
    /// plain words when the listener should hear it.
    Failed(Option<String>),
}

/// A lease on a playable fast-start file.
///
/// The lease keeps the session from cleaning up its staging directory while a
/// stream is playing the fast file. Dropping it tells the session the stream
/// is gone.
pub struct FastStartLease {
    /// The absolute path of the playable fast file.
    pub path: PathBuf,
    /// `true` while the file may still grow.
    pub growing: watch::Receiver<bool>,
    /// The handoff signal for switching to the lossless file.
    pub handoff: watch::Receiver<HandoffSignal>,
    /// When the stream first started playing the file.
    playing: Arc<OnceLock<Instant>>,
    /// The guard that decrements the session's lease count on drop.
    _guard: Option<LeaseGuard>,
}

impl FastStartLease {
    /// Marks the stream as having started playing the file.
    pub fn mark_playing(&self) {
        let _ = self.playing.set(Instant::now());
    }

    /// Builds a lease with no session behind it, for tests.
    ///
    /// # Parameters
    ///
    /// - `path`: the fast-start file to serve.
    /// - `growing`: the growth signal.
    /// - `handoff`: the handoff signal.
    pub fn detached(
        path: PathBuf,
        growing: watch::Receiver<bool>,
        handoff: watch::Receiver<HandoffSignal>,
    ) -> FastStartLease {
        FastStartLease {
            path,
            growing,
            handoff,
            playing: Arc::new(OnceLock::new()),
            _guard: None,
        }
    }
}

/// Decrements a session's lease count when its stream ends.
struct LeaseGuard {
    /// The session's lease counter.
    leases: Arc<watch::Sender<usize>>,
}

impl Drop for LeaseGuard {
    /// Drops one lease from the session.
    fn drop(&mut self) {
        self.leases.send_modify(|count| {
            *count = count.saturating_sub(1);
        });
    }
}

/// Tracks how long the lossless download's ETA has exceeded the fast-start
/// file's remaining time.
#[derive(Debug, Default)]
pub(crate) struct HopelessClock {
    /// When the ETA first exceeded the fast-start remaining time.
    over_since: Option<Instant>,
}

impl HopelessClock {
    /// Observes one poll's ETA and remaining fast-start time.
    ///
    /// # Parameters
    ///
    /// - `now`: the current instant.
    /// - `eta`: the lossless download's estimated time left, when known.
    /// - `remaining`: the fast-start file's estimated time left, when known.
    ///
    /// # Returns
    ///
    /// `true` when the ETA has exceeded the remaining time plus
    /// [`HOPELESS_MARGIN`] for at least [`HOPELESS_HOLD`].
    pub(crate) fn observe(
        &mut self,
        now: Instant,
        eta: Option<Duration>,
        remaining: Option<Duration>,
    ) -> bool {
        match (eta, remaining) {
            (Some(eta), Some(remaining)) if eta.saturating_add(HOPELESS_MARGIN) > remaining => {
                let since = *self.over_since.get_or_insert(now);
                now.saturating_duration_since(since) >= HOPELESS_HOLD
            }
            _ => {
                self.over_since = None;
                false
            }
        }
    }
}

/// The state of one live fast-start session.
pub(crate) struct FastStartSession {
    /// The acquisition this session serves.
    id: Uuid,
    /// The track being acquired.
    track_id: EntityId,
    /// The progressive instance serving the session.
    instance: Arc<RegistryInstance>,
    /// The session's own staging directory.
    fast_dir: PathBuf,
    /// The lifecycle state.
    state: Mutex<SessionState>,
    /// The playable file, once one exists.
    playable: watch::Sender<Option<PathBuf>>,
    /// Whether the file may still grow.
    growing: watch::Sender<bool>,
    /// The lossless handoff signal.
    handoff: watch::Sender<HandoffSignal>,
    /// The number of active leases.
    leases: Arc<watch::Sender<usize>>,
    /// Whether the hopeless rule abandoned the lossless download.
    hopeless: AtomicBool,
    /// Whether the fast-start file took over from the lossless download.
    fallback: AtomicBool,
    /// Whether the import stage ran the fast-start handoff hook.
    imported: watch::Sender<bool>,
    /// The alignment task spawned on import, if any.
    handoff_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// The plugin token of the running fast-start download.
    token: Mutex<Option<String>>,
    /// When a stream first marked the file as playing.
    playing: Arc<OnceLock<Instant>>,
    /// The estimated duration of the track or chosen candidate.
    duration: Mutex<Option<Duration>>,
    /// When the session was started, for the timing in its log lines.
    started: Instant,
    /// The result the fallback path waits for.
    finish: watch::Sender<Option<FastStartFinish>>,
}

impl FastStartSession {
    /// Returns the session's lifecycle state.
    fn state(&self) -> SessionState {
        *lock(&self.state)
    }

    /// Replaces the session's lifecycle state.
    fn set_state(&self, state: SessionState) {
        *lock(&self.state) = state;
    }

    /// Returns whether the session can still take over an acquisition.
    fn live(&self) -> bool {
        !matches!(self.state(), SessionState::Failed | SessionState::Skipped)
    }

    /// Marks the session failed and wakes any fallback waiter.
    ///
    /// # Parameters
    ///
    /// - `why`: why the fast-start copy could not be had, in plain words, or
    ///   `None` when the session was stopped and there is nothing to explain.
    fn fail(&self, why: Option<String>) {
        self.set_state(SessionState::Failed);
        self.growing.send_replace(false);
        self.finish.send_replace(Some(FastStartFinish::Failed(why)));
    }

    /// Marks the session skipped and wakes any fallback waiter.
    fn settle_skipped(&self) {
        self.set_state(SessionState::Skipped);
        self.growing.send_replace(false);
        self.finish
            .send_replace(Some(FastStartFinish::Failed(None)));
    }
}

impl AcquisitionOrchestrator {
    /// Returns the fast-start staging directory of one acquisition.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition whose fast-start directory to build.
    ///
    /// # Returns
    ///
    /// `<staging_root>/fast-start/<id>`.
    pub fn fast_start_staging_dir(&self, id: Uuid) -> PathBuf {
        self.staging_root()
            .join(FAST_START_DIR)
            .join(id.to_string())
    }

    /// Returns a lease on an acquisition's playable fast-start file.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition to lease from.
    ///
    /// # Returns
    ///
    /// A lease carrying the fast file's path and signals, or `None` when no
    /// session exists or no file is playable yet.
    pub fn fast_start(&self, id: Uuid) -> Option<FastStartLease> {
        let session = self.fast_start_sessions().get(&id).cloned()?;
        let path = session.playable.borrow().clone()?;
        session.leases.send_modify(|count| {
            *count += 1;
        });
        Some(FastStartLease {
            path,
            growing: session.growing.subscribe(),
            handoff: session.handoff.subscribe(),
            playing: Arc::clone(&session.playing),
            _guard: Some(LeaseGuard {
                leases: Arc::clone(&session.leases),
            }),
        })
    }

    /// Returns the acquisitions whose fast-start file is playable now.
    pub fn playable_fast_starts(&self) -> HashSet<Uuid> {
        self.fast_start_sessions()
            .iter()
            .filter(|(_, session)| session.playable.borrow().is_some())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Returns whether an acquisition has a playable fast-start file.
    pub(crate) fn fast_start_playable(&self, id: Uuid) -> bool {
        self.fast_start_sessions()
            .get(&id)
            .is_some_and(|session| session.playable.borrow().is_some())
    }

    /// Returns the instance id of a live fast-start session.
    pub(crate) fn fast_start_instance(&self, id: Uuid) -> Option<Uuid> {
        let session = self.fast_start_sessions().get(&id).cloned()?;
        session.live().then(|| session.instance.id())
    }

    /// Returns whether a fast-start session can still take over the lossless
    /// download.
    pub(crate) fn fast_start_can_take_over(&self, id: Uuid) -> bool {
        self.fast_start_sessions()
            .get(&id)
            .is_some_and(|session| session.live())
    }

    /// Returns how much of the fast-start file is left to play.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition whose session to read.
    /// - `now`: the current instant.
    ///
    /// # Returns
    ///
    /// The duration left, or `None` until a stream marked the file playing or
    /// when the duration is unknown.
    pub(crate) fn fast_start_remaining(&self, id: Uuid, now: Instant) -> Option<Duration> {
        let session = self.fast_start_sessions().get(&id).cloned()?;
        let duration = (*lock(&session.duration))?;
        let playing = *session.playing.get()?;
        Some(duration.saturating_sub(now.saturating_duration_since(playing)))
    }

    /// Starts a fast-start session for a play request, when enabled.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition to serve.
    /// - `track_id`: the track being acquired.
    pub(crate) fn start_fast_start(&self, id: Uuid, track_id: EntityId) {
        if !self
            .settings()
            .current()
            .get(keys::ACQUISITION_FAST_START_ENABLED)
            .unwrap_or(false)
        {
            return;
        }
        let Some(instance) = self.fast_start_target() else {
            return;
        };
        let fast_dir = self.fast_start_staging_dir(id);
        let (playable, _) = watch::channel(None);
        let (growing, _) = watch::channel(true);
        let (handoff, _) = watch::channel(HandoffSignal::Pending);
        let (leases, _) = watch::channel(0usize);
        let (imported, _) = watch::channel(false);
        let (finish, _) = watch::channel(None);
        let session = Arc::new(FastStartSession {
            id,
            track_id,
            instance,
            fast_dir,
            state: Mutex::new(SessionState::Searching),
            playable,
            growing,
            handoff,
            leases: Arc::new(leases),
            hopeless: AtomicBool::new(false),
            fallback: AtomicBool::new(false),
            imported,
            handoff_task: Mutex::new(None),
            token: Mutex::new(None),
            playing: Arc::new(OnceLock::new()),
            duration: Mutex::new(None),
            started: Instant::now(),
            finish,
        });
        {
            let mut sessions = self.fast_start_sessions();
            if sessions.contains_key(&id) {
                return;
            }
            sessions.insert(id, Arc::clone(&session));
        }
        tracing::info!(
            acquisition = %id,
            track = %track_id,
            instance = session.instance.slug().as_str(),
            "started a fast-start session"
        );
        let this = self.clone();
        tokio::spawn(async move {
            this.run_fast_start(session).await;
        });
    }

    /// Returns the acquisition instance fast starts download through.
    ///
    /// `acquisition.fast_start.instance` names an instance slug or, failing
    /// that, a plugin id, whose first instance in layer order is taken.
    ///
    /// # Returns
    ///
    /// The instance, or `None` (logged) when the acquisition layer has none
    /// the setting names.
    pub(crate) fn fast_start_target(&self) -> Option<Arc<RegistryInstance>> {
        let target = self
            .settings()
            .current()
            .get(keys::ACQUISITION_FAST_START_INSTANCE)
            .unwrap_or_default();
        let instances = self.registry().layers(Layer::Acquisition);
        let instance = instances
            .iter()
            .find(|instance| instance.slug().as_str() == target)
            .cloned()
            .or_else(|| {
                instances
                    .iter()
                    .find(|instance| instance.plugin_id() == target.as_str())
                    .cloned()
            });
        if instance.is_none() {
            tracing::warn!(
                value = target.as_str(),
                "the fast-start instance is not in the acquisition layer"
            );
        }
        instance
    }

    /// Runs one fast-start session to its end and cleans up after it.
    ///
    /// # Parameters
    ///
    /// - `session`: the session to run.
    async fn run_fast_start(self, session: Arc<FastStartSession>) {
        if let Err(error) = self.run_fast_start_inner(&session).await {
            tracing::warn!(
                acquisition = %session.id,
                %error,
                "the fast-start session failed"
            );
            session.fail(Some(format!("An error stopped it: {error}.")));
        }
        self.finish_fast_start(&session).await;
    }

    /// Runs the search, decision and download of a fast-start session.
    ///
    /// # Parameters
    ///
    /// - `session`: the session to run.
    ///
    /// # Errors
    ///
    /// Returns the database, settings or filesystem error that stopped it.
    async fn run_fast_start_inner(
        &self,
        session: &Arc<FastStartSession>,
    ) -> Result<(), AcquireError> {
        let Some(row) = self.repository().get(session.id).await? else {
            session.settle_skipped();
            return Ok(());
        };
        if row.state.is_terminal() {
            session.settle_skipped();
            return Ok(());
        }
        // A prewarm of this track hands over its search: the staging folder it
        // wrote the extraction into becomes this session's staging directory.
        let prewarmed = self
            .take_prewarm(session.track_id, session.instance.id(), &session.fast_dir)
            .await;
        tokio::fs::create_dir_all(&session.fast_dir)
            .await
            .map_err(|source| AcquireError::Io {
                path: session.fast_dir.clone(),
                source,
            })?;
        let context = AcquisitionContext::new(session.fast_dir.clone());
        let Some(provider) = session.instance.acquisition().cloned() else {
            tracing::warn!(
                acquisition = %session.id,
                instance = session.instance.slug().as_str(),
                "the fast-start instance has no acquisition provider"
            );
            session.fail(Some("Its source cannot download.".to_owned()));
            return Ok(());
        };
        match provider.get_capabilities(&context).await {
            Ok(capabilities) if capabilities.progressive => {}
            Ok(_) => {
                tracing::debug!(
                    acquisition = %session.id,
                    instance = session.instance.slug().as_str(),
                    "the fast-start instance is not progressive; skipping fast start"
                );
                session.settle_skipped();
                return Ok(());
            }
            Err(error) => {
                tracing::warn!(
                    acquisition = %session.id,
                    instance = session.instance.slug().as_str(),
                    %error,
                    "the fast-start instance could not report its capabilities"
                );
                session.fail(Some(format!("Its source did not answer: {error}.")));
                return Ok(());
            }
        }

        let mut excluded: HashSet<crate::blocklist::BlockedFile> = HashSet::new();
        let prewarm_used = prewarmed.is_some();
        let (candidates, searched) = match prewarmed {
            Some(candidates) => (candidates, None),
            None => {
                let found = self
                    .search_fast_start(
                        session.track_id,
                        &session.instance,
                        &context,
                        &excluded,
                        self.stop_signal(session.id),
                        false,
                    )
                    .await?;
                (found.candidates, Some(found.summary))
            }
        };
        let Some(best) = candidates.first() else {
            tracing::info!(
                acquisition = %session.id,
                instance = session.instance.slug().as_str(),
                elapsed_ms = session.started.elapsed().as_millis() as u64,
                "the fast-start search found no candidate"
            );
            session.fail(searched);
            return Ok(());
        };
        tracing::info!(
            acquisition = %session.id,
            instance = session.instance.slug().as_str(),
            candidates = candidates.len(),
            best = best.candidate.title.as_str(),
            prewarmed = prewarm_used,
            elapsed_ms = session.started.elapsed().as_millis() as u64,
            "the fast-start search selected candidates"
        );
        let track_duration = self
            .library()
            .get_track(session.track_id)
            .await?
            .and_then(|track| track.duration_ms)
            .map(|ms| Duration::from_millis(ms.max(0) as u64));
        let duration = track_duration.or_else(|| {
            best.candidate
                .files
                .first()
                .and_then(|file| file.duration_ms)
                .map(|ms| Duration::from_millis(u64::from(ms)))
        });
        *lock(&session.duration) = duration;

        session.set_state(SessionState::Deciding);
        let when = self
            .settings()
            .current()
            .get(keys::ACQUISITION_FAST_START_WHEN)
            .unwrap_or_default();
        if when == "if_eta_exceeds" && !session.hopeless.load(Ordering::Acquire) {
            let threshold = self
                .settings()
                .current()
                .get(keys::ACQUISITION_FAST_START_ETA_THRESHOLD_SECS)
                .unwrap_or(20);
            if let Some(mut progress) = self.subscribe(session.id) {
                let snapshot = progress.borrow_and_update().clone();
                if snapshot.is_terminal() {
                    session.settle_skipped();
                    return Ok(());
                }
                if snapshot.state == AcquisitionState::Downloading
                    && snapshot
                        .eta_secs
                        .is_some_and(|eta| i64::from(eta) <= threshold)
                {
                    tracing::info!(
                        acquisition = %session.id,
                        eta_secs = ?snapshot.eta_secs,
                        threshold,
                        "the lossless download is expected soon; skipping fast start"
                    );
                    session.settle_skipped();
                    return Ok(());
                }
            }
        }

        session.set_state(SessionState::Downloading);
        let slots = self.download_budgets().slots(&session.instance);
        let permit = match slots.try_acquire() {
            Some(permit) => permit,
            None => {
                let waiter = slots.queue_interactive();
                let _ = self
                    .download_budgets()
                    .preempt(session.instance.id(), Priority::Play);
                let stop = self.stop_signal(session.id);
                tokio::select! {
                    permit = slots.acquire(Some(waiter)) => permit,
                    () = stop.notified() => {
                        session.fail(None);
                        return Ok(());
                    }
                }
            }
        };
        let _permit = permit;
        self.remember_backend(
            session.id,
            session.instance.slug().as_str().to_owned(),
            Arc::clone(&provider),
        );
        let mut queue: std::collections::VecDeque<crate::select::ScoredCandidate> =
            candidates.into_iter().collect();
        let mut attempt = 0;
        let mut last_failure: Option<String> = None;
        while let Some(scored) = queue.pop_front() {
            attempt += 1;
            match self
                .download_fast_start(session, &provider, &context, &scored, attempt)
                .await?
            {
                FastAttempt::Settled => return Ok(()),
                FastAttempt::Failed { detail, playable } => {
                    let retry = !playable && attempt < FAST_START_ATTEMPTS;
                    tracing::warn!(
                        acquisition = %session.id,
                        instance = session.instance.slug().as_str(),
                        candidate = scored.candidate.title.as_str(),
                        attempt,
                        detail = detail.as_str(),
                        retry,
                        "the fast-start download failed"
                    );
                    if !retry {
                        session.fail(Some(format!("Its download failed: {detail}.")));
                        return Ok(());
                    }
                    // An interactive search stops at its first usable
                    // candidate, so the next one comes from searching again
                    // without the candidates already tried.
                    excluded.extend(
                        scored
                            .candidate
                            .files
                            .iter()
                            .map(|file| (scored.candidate.source.key.clone(), file.name.clone())),
                    );
                    if queue.is_empty() {
                        queue.extend(
                            self.search_fast_start(
                                session.track_id,
                                &session.instance,
                                &context,
                                &excluded,
                                self.stop_signal(session.id),
                                false,
                            )
                            .await?
                            .candidates,
                        );
                        if queue.is_empty() {
                            tracing::info!(
                                acquisition = %session.id,
                                instance = session.instance.slug().as_str(),
                                attempt,
                                "the fast-start search found no other candidate"
                            );
                        }
                    }
                    last_failure = Some(detail);
                }
            }
        }
        session.fail(Some(match last_failure {
            Some(detail) => {
                format!("Its download failed: {detail}; no other upload was close enough.")
            }
            None => "No upload was close enough.".to_owned(),
        }));
        Ok(())
    }

    /// Downloads one fast-start candidate and follows it until it settles.
    ///
    /// The file is announced playable once [`PLAYABLE_BYTES`] of it are on
    /// disk, which is when a waiting stream starts. A completed download
    /// publishes the session's finish for the fallback path.
    ///
    /// # Parameters
    ///
    /// - `session`: the session the download serves.
    /// - `provider`: the fast-start instance's acquisition provider.
    /// - `context`: the session's acquisition context.
    /// - `scored`: the candidate to download.
    /// - `attempt`: the candidate's position among the session's attempts,
    ///   counting from 1, for the log.
    ///
    /// # Returns
    ///
    /// [`FastAttempt::Settled`] when the download completed or the session
    /// ended (the session is then completed or failed), and
    /// [`FastAttempt::Failed`] when the candidate itself failed and was
    /// cancelled, leaving the session to try another one.
    ///
    /// # Errors
    ///
    /// Returns the database or settings error that stopped the poll loop.
    async fn download_fast_start(
        &self,
        session: &Arc<FastStartSession>,
        provider: &Arc<dyn hearthsound_core::providers::AcquisitionProvider>,
        context: &AcquisitionContext,
        scored: &crate::select::ScoredCandidate,
        attempt: usize,
    ) -> Result<FastAttempt, AcquireError> {
        let files: Vec<u32> = (0..scored.candidate.files.len() as u32).collect();
        let token = match provider
            .start_download(context, &scored.candidate.token, &files)
            .await
        {
            Ok(token) => token,
            Err(error) => {
                return Ok(FastAttempt::Failed {
                    detail: format!("the download could not be started: {error}"),
                    playable: false,
                });
            }
        };
        *lock(&session.token) = Some(token.clone());
        let poll_interval = Duration::from_millis(
            self.settings()
                .current()
                .get(keys::ACQUISITION_POLL_INTERVAL_MS_INTERACTIVE)?
                .max(0) as u64,
        );
        let stall_timeout = Duration::from_secs(
            self.settings()
                .current()
                .get(keys::ACQUISITION_STALL_TIMEOUT_SECS)?
                .max(0) as u64,
        );
        let stop = self.stop_signal(session.id);
        let mut poll_errors = 0_u32;
        let mut last_bytes = 0_u64;
        let mut last_progress = Instant::now();
        let mut announced_playable = false;
        loop {
            let current = self.repository().get(session.id).await?;
            let Some(current) = current else {
                provider.cancel_download(context, &token).await;
                session.fail(None);
                return Ok(FastAttempt::Settled);
            };
            if current.state.is_terminal() && !session.fallback.load(Ordering::Acquire) {
                provider.cancel_download(context, &token).await;
                session.fail(None);
                return Ok(FastAttempt::Settled);
            }
            let state = match provider.poll_download(context, &token).await {
                Ok(state) => {
                    poll_errors = 0;
                    state
                }
                Err(hearthsound_core::ProviderError::NotFound) => {
                    return Ok(FastAttempt::Failed {
                        detail: "the instance no longer knows the download".to_owned(),
                        playable: announced_playable,
                    });
                }
                Err(error) if poll_errors < POLL_RETRY_LIMIT => {
                    poll_errors += 1;
                    tracing::warn!(
                        acquisition = %session.id,
                        instance = session.instance.slug().as_str(),
                        attempt = poll_errors,
                        %error,
                        "polling a fast-start download failed; retrying"
                    );
                    tokio::select! {
                        () = tokio::time::sleep(poll_interval) => {}
                        () = stop.notified() => {
                            provider.cancel_download(context, &token).await;
                            session.fail(None);
                            return Ok(FastAttempt::Settled);
                        }
                    }
                    continue;
                }
                Err(error) => {
                    provider.cancel_download(context, &token).await;
                    return Ok(FastAttempt::Failed {
                        detail: format!("polling the download failed: {error}"),
                        playable: announced_playable,
                    });
                }
            };
            match state {
                DownloadState::Queued(_) => {}
                DownloadState::Running {
                    progress,
                    progressive_file,
                } => {
                    if progress.bytes > last_bytes {
                        last_bytes = progress.bytes;
                        last_progress = Instant::now();
                    }
                    if let Some(file) = progressive_file {
                        match resolve_output(&session.instance, context, &file) {
                            Ok(path) => {
                                if let Ok(metadata) = tokio::fs::metadata(&path).await
                                    && metadata.len() >= PLAYABLE_BYTES
                                    && !announced_playable
                                {
                                    session.playable.send_replace(Some(path));
                                    announced_playable = true;
                                    tracing::info!(
                                        acquisition = %session.id,
                                        instance = session.instance.slug().as_str(),
                                        candidate = scored.candidate.title.as_str(),
                                        attempt,
                                        elapsed_ms = session.started.elapsed().as_millis() as u64,
                                        "the fast-start file is playable"
                                    );
                                    self.announce(
                                        &self.progress_of_row(&current, current.priority),
                                    );
                                }
                            }
                            Err(error) => {
                                provider.cancel_download(context, &token).await;
                                return Ok(FastAttempt::Failed {
                                    detail: format!(
                                        "the progressive path could not be resolved: {error}"
                                    ),
                                    playable: announced_playable,
                                });
                            }
                        }
                    }
                    if last_progress.elapsed() >= stall_timeout {
                        provider.cancel_download(context, &token).await;
                        return Ok(FastAttempt::Failed {
                            detail: format!(
                                "the download made no progress for {} s",
                                stall_timeout.as_secs()
                            ),
                            playable: announced_playable,
                        });
                    }
                }
                DownloadState::Complete(files) => {
                    let Some(first) = files.first() else {
                        return Ok(FastAttempt::Failed {
                            detail: "the download completed without a file".to_owned(),
                            playable: announced_playable,
                        });
                    };
                    let absolute = resolve_output(&session.instance, context, first)?;
                    let size = tokio::fs::metadata(&absolute)
                        .await
                        .map(|metadata| metadata.len())
                        .unwrap_or(0);
                    let resolved = ResolvedFile {
                        root: first.root.clone(),
                        path: first.path.clone(),
                        absolute_path: absolute.clone(),
                        size,
                        track_index: first.track_index,
                    };
                    session.playable.send_replace(Some(absolute));
                    if !announced_playable {
                        tracing::info!(
                            acquisition = %session.id,
                            instance = session.instance.slug().as_str(),
                            candidate = scored.candidate.title.as_str(),
                            attempt,
                            elapsed_ms = session.started.elapsed().as_millis() as u64,
                            "the fast-start file is playable"
                        );
                        self.announce(&self.progress_of_row(&current, current.priority));
                    }
                    tracing::info!(
                        acquisition = %session.id,
                        instance = session.instance.slug().as_str(),
                        bytes = size,
                        elapsed_ms = session.started.elapsed().as_millis() as u64,
                        "the fast-start download completed"
                    );
                    session.growing.send_replace(false);
                    session.set_state(SessionState::Complete);
                    session.finish.send_replace(Some(FastStartFinish::Complete {
                        file: resolved,
                        candidate: Box::new(scored.candidate.clone()),
                        token: token.clone(),
                        tier: scored.tier,
                    }));
                    return Ok(FastAttempt::Settled);
                }
                DownloadState::Failed(detail) => {
                    provider.cancel_download(context, &token).await;
                    return Ok(FastAttempt::Failed {
                        detail,
                        playable: announced_playable,
                    });
                }
            }
            let wait = if announced_playable {
                poll_interval
            } else {
                FAST_START_POLL
            };
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = stop.notified() => {
                    provider.cancel_download(context, &token).await;
                    session.fail(None);
                    return Ok(FastAttempt::Settled);
                }
            }
        }
    }

    /// Cleans up a finished fast-start session.
    ///
    /// Waits for the acquisition's row to end, its import hook and any
    /// alignment task to finish, and every lease to be dropped before removing
    /// the session's staging directory.
    ///
    /// # Parameters
    ///
    /// - `session`: the session to clean up.
    async fn finish_fast_start(&self, session: &Arc<FastStartSession>) {
        let terminal = self.wait_for_terminal(session.id).await;
        if terminal == Some(AcquisitionState::Completed) {
            let mut imported = session.imported.subscribe();
            let _ = imported.wait_for(|seen| *seen).await;
        }
        let task = lock(&session.handoff_task).take();
        if let Some(task) = task {
            let _ = task.await;
        }
        let mut leases = session.leases.subscribe();
        let _ = leases.wait_for(|count| *count == 0).await;
        if let Some(provider) = session.instance.acquisition() {
            provider.release_staging(&session.fast_dir).await;
        }
        if let Err(error) = tokio::fs::remove_dir_all(&session.fast_dir).await
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                acquisition = %session.id,
                path = %session.fast_dir.display(),
                %error,
                "a fast-start staging directory could not be removed"
            );
        }
        self.fast_start_sessions().remove(&session.id);
    }

    /// Waits until an acquisition's row reaches a terminal state.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition to wait for.
    ///
    /// # Returns
    ///
    /// The terminal state, or `None` when the ledger cannot be read.
    async fn wait_for_terminal(&self, id: Uuid) -> Option<AcquisitionState> {
        loop {
            match self.repository().get(id).await {
                Ok(Some(row)) if row.state.is_terminal() => return Some(row.state),
                Ok(_) => {}
                Err(error) => {
                    tracing::warn!(
                        acquisition = %id,
                        %error,
                        "reading an acquisition while waiting for its fast-start cleanup failed"
                    );
                    return None;
                }
            }
            let Some(mut receiver) = self.subscribe(id) else {
                tokio::time::sleep(STOP_CHECK).await;
                continue;
            };
            loop {
                if receiver.borrow_and_update().is_terminal() {
                    break;
                }
                if receiver.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    /// Moves the fast-start file into the acquisition's staging and imports it.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition the lossless download was for.
    /// - `reason`: why the lossless download was abandoned.
    /// - `detail`: the backend's own message, when it gave one.
    ///
    /// # Returns
    ///
    /// The download stage outcome: `Ready`, `Stopped` or `Cancelled`.
    ///
    /// # Errors
    ///
    /// Returns the ledger, filesystem or library error that stopped the
    /// fallback.
    pub(crate) async fn fall_back_to_fast_start(
        &self,
        row: &AcquisitionRow,
        reason: FailureReason,
        detail: Option<&str>,
    ) -> Result<DownloadOutcome, AcquireError> {
        let Some(session) = self.fast_start_sessions().get(&row.id).cloned() else {
            self.fail_acquisition(row.id, reason, detail).await?;
            return Ok(DownloadOutcome::Stopped);
        };
        session.hopeless.store(true, Ordering::Release);
        session.fallback.store(true, Ordering::Release);
        self.log_message(
            row.id,
            row.state,
            "the lossless download was abandoned for this play; keeping the fast-start file",
        )
        .await?;
        self.release_slot_early(row.id);

        let mut finish_receiver = session.finish.subscribe();
        let stop = self.stop_signal(row.id);
        let finish = tokio::select! {
            value = finish_receiver.wait_for(|value| value.is_some()) => {
                let value = value.map_err(|_| AcquireError::UnknownAcquisition(row.id))?;
                value.clone()
            }
            () = stop.notified() => {
                return Ok(DownloadOutcome::Cancelled);
            }
        };
        let (file, candidate, token, tier) = match finish {
            Some(FastStartFinish::Complete {
                file,
                candidate,
                token,
                tier,
            }) => (file, candidate, token, tier),
            Some(FastStartFinish::Failed(why)) => {
                let detail = combined_detail(detail, why.as_deref());
                self.fail_acquisition(row.id, reason, detail.as_deref())
                    .await?;
                return Ok(DownloadOutcome::Stopped);
            }
            None => {
                self.fail_acquisition(row.id, reason, detail).await?;
                return Ok(DownloadOutcome::Stopped);
            }
        };

        let staging = self.staging_dir(row.id);
        tokio::fs::create_dir_all(&staging)
            .await
            .map_err(|source| AcquireError::Io {
                path: staging.clone(),
                source,
            })?;
        let relative = file.path.clone();
        let destination = staging.join(&relative);
        if let Some(parent) = destination.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|source| AcquireError::Io {
                    path: parent.to_path_buf(),
                    source,
                })?;
        }
        tokio::fs::rename(&file.absolute_path, &destination)
            .await
            .map_err(|source| AcquireError::Io {
                path: destination.clone(),
                source,
            })?;
        session.playable.send_replace(Some(destination.clone()));
        let resolved = ResolvedFile {
            root: STAGING_ROOT.to_owned(),
            path: relative,
            absolute_path: destination,
            size: file.size,
            track_index: None,
        };

        let current = self
            .repository()
            .get(row.id)
            .await?
            .ok_or(AcquireError::UnknownAcquisition(row.id))?;
        if current.state == AcquisitionState::Searching {
            self.repository()
                .transition(
                    row.id,
                    AcquisitionState::Downloading,
                    Some("the fast-start file takes over the acquisition"),
                )
                .await?;
        }
        self.record_download(row.id, &session.instance, &candidate, &token)
            .await?;
        self.record_resolved(
            row.id,
            &session.instance,
            &token,
            std::slice::from_ref(&resolved),
        )
        .await?;
        match self
            .hand_off_for_verification(
                row.id,
                &session.instance,
                tier,
                std::slice::from_ref(&resolved),
            )
            .await?
        {
            HandoffOutcome::Completed => Ok(DownloadOutcome::Ready),
            HandoffOutcome::ImportFailed => Ok(DownloadOutcome::Stopped),
            HandoffOutcome::Rejected { reason, detail } => {
                self.fail_acquisition(row.id, reason, detail.as_deref())
                    .await?;
                Ok(DownloadOutcome::Stopped)
            }
        }
    }

    /// Runs the import hook that aligns and hands off to the lossless file.
    ///
    /// # Parameters
    ///
    /// - `acquisition_id`: the acquisition whose file was imported.
    /// - `track_id`: the track that was imported.
    /// - `destination`: the lossless file imported.
    /// - `tier`: the quality tier of the imported file, when known.
    pub(crate) async fn fast_start_imported(
        &self,
        acquisition_id: Uuid,
        track_id: EntityId,
        destination: &std::path::Path,
        tier: Option<QualityTier>,
    ) {
        let Some(session) = self.fast_start_sessions().get(&acquisition_id).cloned() else {
            return;
        };
        if session.fallback.load(Ordering::Acquire) {
            session.imported.send_replace(true);
            return;
        }
        let playable = session.playable.borrow().clone();
        let Some(playable) = playable else {
            let token = lock(&session.token).clone();
            if let Some(token) = token
                && let Some(provider) = session.instance.acquisition()
            {
                provider
                    .cancel_download(&AcquisitionContext::new(session.fast_dir.clone()), &token)
                    .await;
            }
            session.growing.send_replace(false);
            session.handoff.send_replace(HandoffSignal::Stay);
            session.imported.send_replace(true);
            return;
        };
        let orchestrator = self.clone();
        let session_clone = Arc::clone(&session);
        let destination = destination.to_path_buf();
        let handle = tokio::spawn(async move {
            let ffmpeg = Arc::clone(orchestrator.ffmpeg());
            match hearthsound_media::align_files(&ffmpeg, &playable, &destination).await {
                Ok(alignment) if alignment.is_confident() => {
                    tracing::info!(
                        acquisition = %acquisition_id,
                        track = %track_id,
                        offset_ms = alignment.offset_ms,
                        peak = alignment.peak,
                        "aligned the fast-start file with the lossless file"
                    );
                    session_clone.handoff.send_replace(HandoffSignal::Switch {
                        path: destination,
                        offset_ms: alignment.offset_ms,
                    });
                    if let Some(tier) = tier {
                        orchestrator
                            .events()
                            .publish(ServerEvent::TrackUpgraded(TrackUpgraded {
                                track_id: track_id.to_string(),
                                quality: tier,
                                align_offset_ms: Some(alignment.offset_ms),
                            }));
                    }
                }
                Ok(alignment) => {
                    tracing::info!(
                        acquisition = %acquisition_id,
                        track = %track_id,
                        offset_ms = alignment.offset_ms,
                        peak = alignment.peak,
                        "the fast-start file did not align confidently with the lossless file"
                    );
                    session_clone.handoff.send_replace(HandoffSignal::Stay);
                }
                Err(error) => {
                    tracing::info!(
                        acquisition = %acquisition_id,
                        track = %track_id,
                        %error,
                        "aligning the fast-start file failed"
                    );
                    session_clone.handoff.send_replace(HandoffSignal::Stay);
                }
            }
        });
        *lock(&session.handoff_task) = Some(handle);
        session.imported.send_replace(true);
    }
}

/// Locks a mutex, ignoring poisoning.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Joins why the lossless chain gave up with why the fast-start copy failed.
///
/// # Parameters
///
/// - `lossless`: what the lossless chain tried, when it recorded it.
/// - `fast_start`: why the fast-start copy could not be had, when it says.
///
/// # Returns
///
/// The failure detail to record, or `None` when neither side said anything.
fn combined_detail(lossless: Option<&str>, fast_start: Option<&str>) -> Option<String> {
    match (lossless, fast_start) {
        (Some(lossless), Some(fast_start)) => Some(format!(
            "{}. The quick-start copy failed too. {fast_start}",
            lossless.trim_end_matches('.')
        )),
        (Some(lossless), None) => Some(lossless.to_owned()),
        (None, Some(fast_start)) => Some(format!("The quick-start copy failed. {fast_start}")),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hopeless_condition_needs_fifteen_seconds() {
        let base = Instant::now();
        let eta = Some(Duration::from_secs(30));
        let remaining = Some(Duration::from_secs(10));
        let mut clock = HopelessClock::default();
        assert!(!clock.observe(base, eta, remaining));
        assert!(!clock.observe(base + Duration::from_millis(14_900), eta, remaining));
        assert!(clock.observe(base + Duration::from_secs(15), eta, remaining));
    }

    #[test]
    fn an_in_margin_observation_resets_the_clock() {
        let base = Instant::now();
        let eta = Some(Duration::from_secs(30));
        let remaining = Some(Duration::from_secs(10));
        let mut clock = HopelessClock::default();
        assert!(!clock.observe(base, eta, remaining));
        assert!(!clock.observe(
            base + Duration::from_secs(14),
            Some(Duration::from_secs(5)),
            Some(Duration::from_secs(20)),
        ));
        assert!(!clock.observe(base + Duration::from_secs(20), eta, remaining));
        assert!(!clock.observe(base + Duration::from_secs(34), eta, remaining));
        assert!(clock.observe(base + Duration::from_secs(35), eta, remaining));
    }

    #[test]
    fn missing_values_reset_the_clock() {
        let base = Instant::now();
        let eta = Some(Duration::from_secs(30));
        let remaining = Some(Duration::from_secs(10));
        let mut clock = HopelessClock::default();
        assert!(!clock.observe(base, eta, remaining));
        assert!(!clock.observe(base + Duration::from_secs(15), None, remaining));
        assert!(!clock.observe(base + Duration::from_secs(20), eta, remaining));
        assert!(clock.observe(base + Duration::from_secs(35), eta, remaining));
    }

    #[test]
    fn the_fast_start_profile_prefers_lossy_tiers() {
        let profile = crate::profile::QualityProfile::fast_start();
        assert_eq!(profile.name, "fast-start");
        assert_eq!(profile.minimum, QualityTier::LossyLow);
        assert_eq!(profile.cutoff, QualityTier::LossyHigh);
        assert_eq!(
            profile.order,
            [
                QualityTier::LossyHigh,
                QualityTier::LossyMid,
                QualityTier::LossyLow,
                QualityTier::Lossless,
                QualityTier::LosslessHires,
            ]
        );
        assert!(crate::profile::QualityProfile::builtin("fast-start").is_none());
    }
}
