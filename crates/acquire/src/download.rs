//! Monitoring a download to completion, and handing the files on.
//!
//! Once the search has selected candidates, this stage downloads them one after
//! another until a candidate produces a complete, stable file. It holds the
//! instance's download slot for the whole attempt, persists the attempt in the
//! ledger (`instance_id`, `candidate`, `plugin_token`, `progress`, `attempts`)
//! so a restart can tell what was in flight, and publishes
//! `acquisition.updated` with the percentage and the ETA as the bytes advance.
//!
//! Two limits end an attempt early: a candidate that makes no progress for
//! `acquisition.stall_timeout_secs` counts as stalled, and one that sits queued
//! for longer than `acquisition.queue_timeout_secs.interactive` or
//! `.background` is abandoned. Both cancel the download and move to the next
//! candidate, and the acquisition fails only when every candidate is spent. A
//! third wake-up ends the attempt differently: the acquisition being cancelled,
//! here or in another process, cancels the download and abandons the attempt
//! without trying anything else.
//!
//! A backend that reports `complete` may not have flushed the file yet, so the
//! completion rule waits for each reported file's size to hold across two checks
//! a second apart, with a 30 second ceiling. Only then are the resolved files
//! handed to [`AcquisitionOrchestrator::hand_off_for_verification`], which
//! verifies them and, when they pass, moves the acquisition on; a candidate that
//! fails verification is a failed candidate like any other, and the loop tries
//! the next one.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use hearthsound_config::keys;
use hearthsound_core::providers::{
    AcquisitionContext, AcquisitionProvider, Candidate, CandidateFile, DownloadState, OutputFile,
    Progress, SourceInfo,
};
use hearthsound_core::{AcquisitionState, FailureReason, ProviderError, QualityTier};
use hearthsound_library::Track;
use hearthsound_plugin_host::RegistryInstance;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::time::Instant;
use uuid::Uuid;

use crate::announce::ANNOUNCE_INTERVAL;
use crate::budget::SlotPermit;
use crate::error::AcquireError;
use crate::fast_start::{HOPELESS_FAILED_CANDIDATES, HopelessClock};
use crate::import::HandoffOutcome;
use crate::orchestrator::AcquisitionOrchestrator;
use crate::repo::AcquisitionRow;
use crate::score::candidate_name;
use crate::search::SearchOutcome;
use crate::select::{
    AlbumAttemptPlan, AlbumCandidate, AlbumFileMapping, AttemptPlan, RequestClass,
};

/// How long the completion rule waits for a file to stop growing.
const COMPLETION_MAX_WAIT: Duration = Duration::from_secs(30);

/// How many consecutive backend errors one candidate's polling survives.
///
/// A transient backend error is retried this many times before the candidate is
/// abandoned; the poll interval separates the attempts. Three failures in a row
/// - the retries and the original - mean the backend is gone rather than busy.
pub(crate) const POLL_RETRY_LIMIT: u32 = 2;

/// The root name that addresses an acquisition's own staging directory.
pub(crate) const STAGING_ROOT: &str = "staging";

/// What the download stage did with an acquisition.
pub(crate) enum DownloadOutcome {
    /// A candidate's files were resolved and passed verification, so the
    /// acquisition has moved on past the download stage.
    Ready,
    /// The backend lost the download token, so the acquisition has to be
    /// searched again from the beginning.
    RestartSearch,
    /// The acquisition was failed, or is otherwise finished.
    Stopped,
    /// The acquisition was cancelled, here or in another process, so its
    /// download was cancelled too and the ledger row already says `cancelled`.
    Cancelled,
}

/// One file a completed download produced, resolved to an absolute path.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedFile {
    /// The host root the plugin named, `staging` or an import root id.
    pub(crate) root: String,
    /// The path relative to that root.
    pub(crate) path: String,
    /// The absolute path the two resolve to.
    pub(crate) absolute_path: PathBuf,
    /// The file's size in bytes, as the last check saw it.
    pub(crate) size: u64,
    /// The track index the backend reported for the file, when it did.
    pub(crate) track_index: Option<u32>,
}

/// What one candidate's download attempt produced.
enum CandidateAttempt {
    /// The download completed and reported these files.
    Downloaded {
        /// The plugin's token for the finished download.
        token: String,
        /// The files the backend reported.
        files: Vec<OutputFile>,
    },
    /// A `play` request took this attempt's download slot.
    Preempted,
    /// The acquisition was cancelled, so the attempt was abandoned.
    Cancelled,
    /// The attempt failed; the acquisition may try the next candidate.
    Failed {
        /// Why the attempt failed.
        reason: FailureReason,
        /// The backend's own message, when it gave one.
        detail: Option<String>,
    },
    /// The backend no longer knows the download token.
    LostToken,
    /// The instance serving the attempt left the acquisition layer.
    Abandoned,
    /// The lossless download cannot finish before the fast-start file ends, so
    /// the fast-start file takes over.
    Hopeless,
}

/// What one candidate's attempt leaves to do.
pub(crate) enum AttemptVerdict {
    /// The download stage is over with this outcome.
    Done(DownloadOutcome),
    /// The candidate was rejected; the caller may try the next one, and fails
    /// the acquisition with the reason when none is left.
    Next(Option<(FailureReason, Option<String>)>),
}

/// What one album candidate's attempt leaves to do.
enum AlbumVerdict {
    /// The candidate imported this many tracks; the album acquisition is done.
    Imported(usize),
    /// The candidate imported nothing; the caller may try the next one.
    Next(Option<(FailureReason, Option<String>)>),
    /// The candidate's files verified but none could be imported, which leaves
    /// no way to try another candidate and ends the stage.
    Abort(Option<(FailureReason, Option<String>)>),
    /// The acquisition was cancelled.
    Cancelled,
    /// The instance serving the attempt left the layer, so the plan cannot be
    /// continued and the album has to be searched again.
    Abandoned,
}

/// Lines a completed album download's files up with the candidate's mapping.
///
/// A file the backend reports with a track index is placed at that mapping;
/// the rest fill the free slots in the order the backend reported them, which is
/// the order the mapped files were requested in for a backend that keeps it.
///
/// # Parameters
///
/// - `mappings`: the candidate's mapping, in track order.
/// - `resolved`: the files the completion rule accepted, in the backend's order.
///
/// # Returns
///
/// One slot per mapping, in track order, holding the file when one was reported
/// for it.
fn order_album_files(
    mappings: &[AlbumFileMapping],
    resolved: Vec<ResolvedFile>,
) -> Vec<Option<ResolvedFile>> {
    let mut slots: Vec<Option<ResolvedFile>> = mappings.iter().map(|_| None).collect();
    let mut unmatched = Vec::new();
    for file in resolved {
        let by_index = file.track_index.and_then(|index| {
            mappings
                .iter()
                .position(|mapping| mapping.file_index == index)
        });
        if let Some(index) = by_index.filter(|index| slots[*index].is_none()) {
            slots[index] = Some(file);
        } else {
            unmatched.push(file);
        }
    }
    for file in unmatched {
        if let Some(index) = slots.iter().position(Option::is_none) {
            slots[index] = Some(file);
        }
    }
    slots
}

/// How long one candidate's attempt may take and how often it is polled.
///
/// The three limits cover one candidate's polling run: the queue timeout while
/// the source holds the transfer, the stall timeout while it makes no progress,
/// and the total deadline for the whole attempt, which is what stops a transfer
/// that trickles from holding an instance's slot forever. The deadline starts
/// when the transfer starts - not when the search started - and a candidate
/// retried after a preemption gets a fresh clock, because the `play` request
/// that interrupted it is a new attempt.
#[derive(Debug, Clone, Copy)]
struct AttemptLimits {
    /// How long to wait between two polls.
    poll_interval: Duration,
    /// How long the download may make no progress.
    stall_timeout: Duration,
    /// How long the download may sit queued.
    queue_timeout: Duration,
    /// How long the whole attempt may run; [`None`] when there is no limit.
    total: Option<Duration>,
}

/// What the completion rule decided about a finished download.
enum Stability {
    /// Every file's size held across two checks.
    Stable(Vec<ResolvedFile>),
    /// The ceiling passed with a file still growing, but the backend still
    /// reports the download as complete.
    StillComplete(Vec<ResolvedFile>),
    /// The backend no longer reports the download as complete.
    Failed {
        /// Why the completion was rejected.
        reason: FailureReason,
        /// The backend's own message, when it gave one.
        detail: Option<String>,
    },
}

/// The candidate as it is stored in `acquisitions.candidate`.
///
/// The ledger keeps the candidate as JSON so a restart can tell which files a
/// persisted download token is fetching. The shape mirrors the provider's
/// candidate, which is not itself serializable; `resolved` is added once the
/// backend reports the download complete, and is what lets a process that starts
/// later verify and import the files without asking the backend again.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredCandidate {
    /// The provider's token that addresses the candidate.
    pub(crate) token: String,
    /// The candidate's title, as the backend reported it.
    pub(crate) title: String,
    /// The backend's path for the candidate.
    pub(crate) path: String,
    /// The files the candidate offers.
    pub(crate) files: Vec<StoredCandidateFile>,
    /// What the backend knows about the source.
    pub(crate) source: StoredSource,
    /// The files the download produced, once its completion was accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) resolved: Option<Vec<StoredResolvedFile>>,
    /// The album track each resolved file belongs to, for an album download.
    ///
    /// The two lists are written together and in the same order, so
    /// `resolved[i]` is the file of `album[i]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) album: Option<Vec<StoredAlbumMapping>>,
}

/// One resolved file's place in an album download.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredAlbumMapping {
    /// The position of the file in the candidate's file list.
    pub(crate) file_index: u32,
    /// The position of the track in the album's playing order.
    pub(crate) track_index: u32,
}

/// One file of a [`StoredCandidate`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredCandidateFile {
    /// The file name as the backend reports it.
    pub(crate) name: String,
    /// The file size in bytes, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) size: Option<u64>,
    /// The container format, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) format: Option<String>,
    /// The bitrate in kbps, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bitrate_kbps: Option<u32>,
    /// The sample rate in Hz, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sample_rate: Option<u32>,
    /// The bit depth, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bit_depth: Option<u8>,
    /// The duration in milliseconds, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) duration_ms: Option<u32>,
}

impl StoredCandidateFile {
    /// Stores one of a candidate's files.
    ///
    /// # Parameters
    ///
    /// - `file`: the file the provider reported.
    pub(crate) fn from_candidate_file(file: &CandidateFile) -> StoredCandidateFile {
        StoredCandidateFile {
            name: file.name.clone(),
            size: file.size,
            format: file.format.clone(),
            bitrate_kbps: file.bitrate_kbps,
            sample_rate: file.sample_rate,
            bit_depth: file.bit_depth,
            duration_ms: file.duration_ms,
        }
    }

    /// Returns the provider file this stored form was built from.
    ///
    /// The track index the provider may carry is not stored, so the returned file
    /// has none; nothing in the pipeline reads it after selection.
    pub(crate) fn to_candidate_file(&self) -> CandidateFile {
        CandidateFile {
            name: self.name.clone(),
            size: self.size,
            format: self.format.clone(),
            bitrate_kbps: self.bitrate_kbps,
            sample_rate: self.sample_rate,
            bit_depth: self.bit_depth,
            duration_ms: self.duration_ms,
            track_index: None,
        }
    }
}

/// The source of a [`StoredCandidate`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredSource {
    /// The backend's own identifier for the source.
    pub(crate) key: String,
    /// The source's upload speed in bytes per second, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) speed_bps: Option<u64>,
    /// The source's queue length, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) queue_length: Option<u32>,
    /// Whether the source has a free upload slot, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) free_slot: Option<bool>,
}

impl StoredCandidate {
    /// Converts a provider candidate into its stored form.
    ///
    /// # Parameters
    ///
    /// - `candidate`: the candidate the provider reported.
    pub(crate) fn from_candidate(candidate: &Candidate) -> StoredCandidate {
        StoredCandidate {
            token: candidate.token.clone(),
            title: candidate.title.clone(),
            path: candidate.path.clone(),
            files: candidate
                .files
                .iter()
                .map(StoredCandidateFile::from_candidate_file)
                .collect(),
            source: StoredSource {
                key: candidate.source.key.clone(),
                speed_bps: candidate.source.speed_bps,
                queue_length: candidate.source.queue_length,
                free_slot: candidate.source.free_slot,
            },
            resolved: None,
            album: None,
        }
    }

    /// Returns the provider candidate this stored form was built from.
    ///
    /// The two forms carry the same fields, because the provider's candidate is
    /// what the pipeline reasons about: a resume needs the candidate's tier,
    /// which is derived from its files.
    ///
    /// # Returns
    ///
    /// The candidate, without the track index of a file, which the stored form
    /// does not keep.
    pub(crate) fn to_candidate(&self) -> Candidate {
        Candidate {
            token: self.token.clone(),
            title: self.title.clone(),
            path: self.path.clone(),
            files: self
                .files
                .iter()
                .map(StoredCandidateFile::to_candidate_file)
                .collect(),
            source: SourceInfo {
                key: self.source.key.clone(),
                speed_bps: self.source.speed_bps,
                queue_length: self.source.queue_length,
                free_slot: self.source.free_slot,
            },
        }
    }
}

/// One file a completed download produced, as it is stored in
/// `acquisitions.candidate`.
///
/// The absolute path is stored rather than recomputed, because resolving it needs
/// the instance's import roots and a path the backend may have reported relative
/// to one of them; keeping what the download resolved is what makes a restart
/// able to import the same file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredResolvedFile {
    /// The host root the plugin named, `staging` or an import root id.
    pub(crate) root: String,
    /// The path relative to that root.
    pub(crate) path: String,
    /// The absolute path the two resolve to.
    pub(crate) absolute_path: String,
    /// The file's size in bytes, as the last check saw it.
    pub(crate) size: u64,
}

impl StoredResolvedFile {
    /// Stores a resolved file.
    ///
    /// # Parameters
    ///
    /// - `file`: the file the download resolved.
    pub(crate) fn from_resolved(file: &ResolvedFile) -> StoredResolvedFile {
        StoredResolvedFile {
            root: file.root.clone(),
            path: file.path.clone(),
            absolute_path: file.absolute_path.to_string_lossy().into_owned(),
            size: file.size,
        }
    }

    /// Returns the resolved file this stored form was built from.
    pub(crate) fn to_resolved(&self) -> ResolvedFile {
        ResolvedFile {
            root: self.root.clone(),
            path: self.path.clone(),
            absolute_path: PathBuf::from(&self.absolute_path),
            size: self.size,
            track_index: None,
        }
    }
}

/// The download progress as it is stored in `acquisitions.progress`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredProgress {
    /// The bytes written so far.
    pub(crate) bytes: u64,
    /// The total bytes expected, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) total_bytes: Option<u64>,
    /// The transfer speed in bytes per second, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) speed_bps: Option<u64>,
}

impl StoredProgress {
    /// Returns the progress of a download as a whole percentage.
    ///
    /// # Returns
    ///
    /// The percentage, or `None` when the total size is unknown or zero.
    pub(crate) fn percent(&self) -> Option<u8> {
        let total = self.total_bytes?;
        if total == 0 {
            return None;
        }
        Some(((self.bytes.saturating_mul(100) / total).min(100)) as u8)
    }

    /// Returns the estimated seconds left.
    ///
    /// # Returns
    ///
    /// The estimate, or `None` when the total size or the speed is unknown.
    pub(crate) fn eta_secs(&self) -> Option<u32> {
        let total = self.total_bytes?;
        let speed = self.speed_bps.filter(|speed| *speed > 0)?;
        let remaining = total.saturating_sub(self.bytes);
        Some((remaining / speed).min(u64::from(u32::MAX)) as u32)
    }
}

/// Parses a stored progress snapshot.
///
/// # Parameters
///
/// - `text`: the JSON text of `acquisitions.progress`, when it has one.
///
/// # Returns
///
/// The snapshot, or `None` when the column is empty or unreadable.
pub(crate) fn stored_progress(text: Option<&str>) -> Option<StoredProgress> {
    serde_json::from_str(text?).ok()
}

/// Parses the candidate a download is working on.
///
/// # Parameters
///
/// - `text`: the JSON text of `acquisitions.candidate`, when it has one.
///
/// # Returns
///
/// The candidate, or `None` when the column is empty or unreadable.
pub(crate) fn stored_candidate(text: Option<&str>) -> Option<StoredCandidate> {
    serde_json::from_str(text?).ok()
}

impl AcquisitionOrchestrator {
    /// Runs the download stage of one acquisition.
    ///
    /// The candidates are tried in the order the search selected them, which
    /// already interleaves the instances the way the request class requires, so
    /// "the next candidate" is also "the next instance" once an instance's
    /// candidates are spent.
    ///
    /// # Parameters
    ///
    /// - `acquisition_id`: the acquisition to download, whose row is read again
    ///   here so the attempt count and the state are the ones the ledger holds.
    /// - `instances`: the instances the search walked, in layer order.
    /// - `plan`: the candidates to try, best first.
    ///
    /// # Returns
    ///
    /// [`DownloadOutcome::Ready`] when the files are resolved and passed
    /// verification, [`DownloadOutcome::RestartSearch`] when the backend lost
    /// the token and the acquisition has to be searched again,
    /// [`DownloadOutcome::Stopped`] when the acquisition was failed, and
    /// [`DownloadOutcome::Cancelled`] when it was cancelled.
    ///
    /// # Errors
    ///
    /// Returns the settings, ledger or filesystem error that stopped the stage.
    pub(crate) async fn download(
        &self,
        acquisition_id: Uuid,
        instances: &[Arc<RegistryInstance>],
        plan: &AttemptPlan,
    ) -> Result<DownloadOutcome, AcquireError> {
        self.run_download_plan(acquisition_id, instances, plan, true)
            .await
    }

    /// Runs a selected plan, optionally searching once more when it is spent.
    ///
    /// A plan whose candidates all failed verification earns one fresh search,
    /// because the quarantine the failures wrote keeps the files the search
    /// selected from being offered again; every other failure fails the
    /// acquisition once the plan is spent.
    ///
    /// # Parameters
    ///
    /// - `acquisition_id`: the acquisition to download.
    /// - `instances`: the instances the search walked, in layer order.
    /// - `plan`: the candidates to try, best first.
    /// - `allow_fresh_search`: whether a plan spent entirely on verification
    ///   failures may be followed by one more search.
    ///
    /// # Errors
    ///
    /// Returns the settings, ledger or filesystem error that stopped the stage.
    async fn run_download_plan(
        &self,
        acquisition_id: Uuid,
        instances: &[Arc<RegistryInstance>],
        plan: &AttemptPlan,
        allow_fresh_search: bool,
    ) -> Result<DownloadOutcome, AcquireError> {
        let Some(row) = self.repository().get(acquisition_id).await? else {
            return Err(AcquireError::UnknownAcquisition(acquisition_id));
        };
        let row = &row;
        let max_candidates = self
            .settings()
            .current()
            .get(keys::ACQUISITION_MAX_CANDIDATES)?
            .max(0) as usize;
        let limits = self.attempt_limits(row)?;

        let mut attempts = row.attempts;
        let mut failures = AttemptFailures::default();
        let mut failed_candidates = 0usize;
        for attempt in plan.attempts.iter().take(max_candidates) {
            let Some(instance) = instances.get(attempt.instance_index) else {
                continue;
            };
            let Some(provider) = instance.acquisition().cloned() else {
                continue;
            };
            // The plan was built from a snapshot: an instance that left the
            // layer since must not be given work any more.
            if self.instance_by_id(instance.id()).is_none() {
                tracing::debug!(
                    acquisition = %row.id,
                    instance = instance.slug().as_str(),
                    "skipping an instance that left the acquisition layer"
                );
                continue;
            }
            if attempts == row.attempts {
                self.repository()
                    .transition(
                        row.id,
                        AcquisitionState::Downloading,
                        Some(&format!(
                            "downloading `{}`",
                            candidate_name(&attempt.candidate)
                        )),
                    )
                    .await?;
            }
            attempts += 1;
            self.repository().set_attempts(row.id, attempts).await?;
            tracing::info!(
                acquisition = %row.id,
                instance = instance.slug().as_str(),
                candidate = candidate_name(&attempt.candidate),
                attempt = attempts,
                "starting a candidate download"
            );

            let mut must_wait = false;
            let files: Vec<u32> = (0..attempt.candidate.files.len() as u32).collect();
            let outcome = loop {
                match self
                    .run_candidate(
                        row,
                        instance,
                        provider.as_ref(),
                        CandidateAttemptInput {
                            candidate: &attempt.candidate,
                            files: &files,
                            limits,
                            must_wait,
                        },
                    )
                    .await?
                {
                    CandidateAttempt::Preempted => {
                        tracing::info!(
                            acquisition = %row.id,
                            instance = instance.slug().as_str(),
                            "a play request preempted this download"
                        );
                        self.log_message(
                            row.id,
                            AcquisitionState::Downloading,
                            "preempted by an interactive request",
                        )
                        .await?;
                        // The retry waits for a slot instead of taking one, so
                        // the request that preempted this attempt keeps the slot
                        // it asked for.
                        must_wait = true;
                        continue;
                    }
                    other => break other,
                }
            };

            match self
                .settle_attempt(row, instance, provider.as_ref(), attempt.tier, outcome)
                .await?
            {
                AttemptVerdict::Done(outcome) => return Ok(outcome),
                AttemptVerdict::Next(reason) => {
                    failures.record(reason);
                    // Whatever the rejected candidate left behind must not be
                    // found by the next one.
                    self.clear_staging(row.id).await;
                    failed_candidates += 1;
                    if failed_candidates >= HOPELESS_FAILED_CANDIDATES
                        && self.fast_start_can_take_over(row.id)
                    {
                        let (fallback_reason, fallback_detail) = failures.outcome();
                        return self
                            .fall_back_to_fast_start(
                                row,
                                fallback_reason,
                                fallback_detail.as_deref(),
                            )
                            .await;
                    }
                }
            }
        }

        let (reason, detail) = failures.outcome();
        if self.fast_start_can_take_over(row.id) {
            return self
                .fall_back_to_fast_start(row, reason, detail.as_deref())
                .await;
        }
        // A copy rejected by its fingerprint quarantined its source, so a
        // fresh search can find other copies, even when a later copy failed
        // for another reason.
        if allow_fresh_search && failures.fingerprint_rejected {
            return self
                .search_again_after_rejection(row.id, detail.as_deref())
                .await;
        }
        self.fail_acquisition(row.id, reason, detail.as_deref())
            .await?;
        Ok(DownloadOutcome::Stopped)
    }

    /// Searches once more after every candidate of a plan failed verification.
    ///
    /// The failed candidates wrote their files to `source_blocklist`, so the
    /// fresh search cannot select them again; when it finds nothing, the
    /// acquisition fails with `verification-failed` and the detail of the last
    /// rejection instead of with the search's own reason, because verification
    /// is what left nothing to try.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition to search again.
    /// - `detail`: the last rejection's detail, when there was one.
    ///
    /// # Returns
    ///
    /// What the second plan produced, or [`DownloadOutcome::Stopped`] when the
    /// acquisition was failed.
    ///
    /// # Errors
    ///
    /// Returns the ledger, settings or plugin error that stopped the search or
    /// the download.
    async fn search_again_after_rejection(
        &self,
        id: Uuid,
        detail: Option<&str>,
    ) -> Result<DownloadOutcome, AcquireError> {
        let Some(row) = self.repository().get(id).await? else {
            return Err(AcquireError::UnknownAcquisition(id));
        };
        if row.state.is_terminal() {
            return Ok(DownloadOutcome::Stopped);
        }
        self.restart_search(
            &row,
            "every candidate was rejected; searching once more without them",
        )
        .await?;
        let Some(row) = self.repository().get(id).await? else {
            return Err(AcquireError::UnknownAcquisition(id));
        };
        match self.search_without_failing(&row).await? {
            SearchOutcome::Planned { instances, plan } => {
                Box::pin(self.run_download_plan(id, &instances, &plan, false)).await
            }
            SearchOutcome::AwaitingSource => {
                self.park(&row, "no acquisition source is configured")
                    .await?;
                Ok(DownloadOutcome::Stopped)
            }
            SearchOutcome::Failed(_)
            | SearchOutcome::Hopeless(..)
            | SearchOutcome::Cancelled
            | SearchOutcome::AlbumPlanned { .. } => {
                let detail =
                    detail.unwrap_or("no candidate passed verification after a fresh search");
                self.fail_acquisition(id, FailureReason::VerificationFailed, Some(detail))
                    .await?;
                Ok(DownloadOutcome::Stopped)
            }
        }
    }

    /// Resumes a download that was already started.
    ///
    /// The ledger names the instance, the candidate and the token of the attempt
    /// that was in flight when the previous process stopped, so the download is
    /// picked up where it stopped: the same backend token is polled on the same
    /// instance, and the files it reports when it completes are verified and
    /// imported like any other candidate's. A row that cannot be resumed
    /// continues as the ledger allows instead of failing: a download that is
    /// missing its instance, candidate or token, whose candidate has no usable
    /// tier, or whose instance the registry no longer serves goes back to
    /// `searching`, where the search either picks the remaining instances or
    /// parks because the layer is empty.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row, in `downloading`.
    ///
    /// # Returns
    ///
    /// The same outcomes [`AcquisitionOrchestrator::download`] returns.
    ///
    /// # Errors
    ///
    /// Returns the settings, ledger or filesystem error that stopped the resume.
    pub(crate) async fn resume_download(
        &self,
        row: &AcquisitionRow,
    ) -> Result<DownloadOutcome, AcquireError> {
        let Some(instance_id) = row.instance_id else {
            return self
                .restart_search(row, "the ledger does not name the instance to resume from")
                .await;
        };
        let Some(stored) = stored_candidate(row.candidate.as_deref()) else {
            return self
                .restart_search(row, "the ledger does not hold the candidate to resume")
                .await;
        };
        let Some(token) = row.plugin_token.as_deref() else {
            return self
                .restart_search(row, "the ledger does not hold the token to resume")
                .await;
        };
        let Some(tier) = stored
            .to_candidate()
            .files
            .first()
            .and_then(crate::profile::quality_tier)
        else {
            return self
                .restart_search(row, "the resumed candidate has no usable quality tier")
                .await;
        };
        let Some(instance) = self.instance_by_id(instance_id) else {
            tracing::warn!(
                acquisition = %row.id,
                instance = %instance_id,
                "the instance that served a download is gone"
            );
            // A restart is not a failure of the song: the search picks the
            // remaining instances, or parks when the layer is empty.
            return self
                .restart_search(row, "the instance that served the download is gone")
                .await;
        };
        let Some(provider) = instance.acquisition().cloned() else {
            tracing::warn!(
                acquisition = %row.id,
                instance = instance.slug().as_str(),
                "the instance can no longer download"
            );
            return self
                .restart_search(
                    row,
                    "the instance that served the download can no longer download",
                )
                .await;
        };
        let limits = self.attempt_limits(row)?;
        tracing::info!(
            acquisition = %row.id,
            instance = instance.slug().as_str(),
            "resuming a download"
        );

        let outcome = self
            .run_resumed_candidate(row, &instance, provider.as_ref(), token, limits)
            .await?;
        match self
            .settle_attempt(row, &instance, provider.as_ref(), tier, outcome)
            .await?
        {
            AttemptVerdict::Done(outcome) => Ok(outcome),
            // The plan the previous process selected is gone with it, so a
            // rejected candidate sends the acquisition back to a fresh search
            // instead of to a next candidate that is no longer known.
            AttemptVerdict::Next(_) => {
                self.restart_search(row, "the resumed candidate was rejected")
                    .await
            }
        }
    }

    /// Moves a downloading acquisition back to `searching`.
    ///
    /// The retry edge of the state machine is `downloading -> searching`, which
    /// is what a lost or unusable download uses: the row's instance, candidate,
    /// token and progress describe an attempt that no longer exists, so they are
    /// cleared and the pipeline searches again.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `message`: why the search is restarted, for the log.
    ///
    /// # Returns
    ///
    /// [`DownloadOutcome::RestartSearch`], so a caller can return it directly.
    ///
    /// # Errors
    ///
    /// Returns the ledger error when the transition or a write fails.
    async fn restart_search(
        &self,
        row: &AcquisitionRow,
        message: &str,
    ) -> Result<DownloadOutcome, AcquireError> {
        self.repository()
            .transition(row.id, AcquisitionState::Searching, Some(message))
            .await?;
        self.repository().set_progress(row.id, None).await?;
        self.repository()
            .set_download(row.id, None, None, None)
            .await?;
        tracing::info!(acquisition = %row.id, reason = message, "restarting a download as a search");
        Ok(DownloadOutcome::RestartSearch)
    }

    /// Acts on one finished candidate attempt.
    ///
    /// The download of the candidate is over, so the acquisition either moves
    /// past the download stage, has to search again, or may try the next
    /// candidate. The files a completed download resolved are written to the
    /// ledger before verification runs, which is what lets a process that stops
    /// in the middle of verification or import finish the job later.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `instance`: the instance that served the attempt.
    /// - `provider`: the instance's acquisition provider.
    /// - `tier`: the quality tier the candidate claimed.
    /// - `outcome`: what the attempt produced.
    ///
    /// # Returns
    ///
    /// [`AttemptVerdict::Done`] when the download stage is over, and
    /// [`AttemptVerdict::Next`] when the caller should try the next candidate.
    ///
    /// # Errors
    ///
    /// Returns the ledger or filesystem error that stopped the stage.
    async fn settle_attempt(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        provider: &dyn AcquisitionProvider,
        tier: QualityTier,
        outcome: CandidateAttempt,
    ) -> Result<AttemptVerdict, AcquireError> {
        let context = AcquisitionContext::new(self.staging_dir(row.id));
        match outcome {
            CandidateAttempt::Downloaded { token, files } => {
                match self
                    .stabilize_download(instance, &context, provider, &token, &files)
                    .await?
                {
                    Stability::Stable(resolved) | Stability::StillComplete(resolved) => {
                        self.record_resolved(row.id, instance, &token, &resolved)
                            .await?;
                        match self
                            .hand_off_for_verification(row.id, instance, tier, &resolved)
                            .await?
                        {
                            HandoffOutcome::Completed => {
                                Ok(AttemptVerdict::Done(DownloadOutcome::Ready))
                            }
                            // The import failed the acquisition, so there is no
                            // candidate left to try and nothing more to do.
                            HandoffOutcome::ImportFailed => {
                                Ok(AttemptVerdict::Done(DownloadOutcome::Stopped))
                            }
                            HandoffOutcome::Rejected { reason, detail } => {
                                Ok(AttemptVerdict::Next(Some((reason, detail))))
                            }
                        }
                    }
                    Stability::Failed { reason, detail } => {
                        Ok(AttemptVerdict::Next(Some((reason, detail))))
                    }
                }
            }
            CandidateAttempt::Failed { reason, detail } => {
                Ok(AttemptVerdict::Next(Some((reason, detail))))
            }
            CandidateAttempt::Cancelled => {
                // The acquisition was cancelled while this candidate was
                // downloading; the row already says so.
                Ok(AttemptVerdict::Done(DownloadOutcome::Cancelled))
            }
            CandidateAttempt::LostToken => {
                let outcome = self
                    .restart_search(row, "the backend lost the download token; searching again")
                    .await?;
                Ok(AttemptVerdict::Done(outcome))
            }
            CandidateAttempt::Abandoned => {
                let outcome = self
                    .restart_search(
                        row,
                        "the instance that served the download was disabled or removed",
                    )
                    .await?;
                Ok(AttemptVerdict::Done(outcome))
            }
            CandidateAttempt::Hopeless => {
                let outcome = self
                    .fall_back_to_fast_start(
                        row,
                        FailureReason::Timeout,
                        Some("the lossless download could not finish before the fast-start file ends"),
                    )
                    .await?;
                Ok(AttemptVerdict::Done(outcome))
            }
            CandidateAttempt::Preempted => unreachable!("the preemption loop retries"),
        }
    }

    /// Runs the download stage of an album-granular acquisition.
    ///
    /// Each candidate is downloaded as a folder: only the mapped files are
    /// requested, the backend's output is lined up with the mapping, and every
    /// file is verified and imported against its own track. The first candidate
    /// that imports at least one track ends the stage with the acquisition
    /// completed; a candidate that imports nothing is a failed candidate like
    /// any other. When every candidate is spent the acquisition fails with the
    /// last reason, and in both outcomes the tracks that did not get a file are
    /// handed to the per-track fan-out.
    ///
    /// # Parameters
    ///
    /// - `acquisition_id`: the album acquisition to download.
    /// - `instances`: the instances the search walked, in layer order.
    /// - `plan`: the album candidates to try, best first.
    /// - `tracks`: the album's tracks, in playing order.
    ///
    /// # Returns
    ///
    /// `Ok(())` once the acquisition is completed, failed or cancelled.
    ///
    /// # Errors
    ///
    /// Returns the settings, ledger or filesystem error that stopped the stage.
    pub(crate) async fn download_album(
        &self,
        acquisition_id: Uuid,
        instances: &[Arc<RegistryInstance>],
        plan: &AlbumAttemptPlan,
        tracks: &[Track],
    ) -> Result<(), AcquireError> {
        self.run_album_plan(acquisition_id, instances, plan, tracks, true)
            .await
    }

    /// Runs a selected album plan, optionally searching once more when it is
    /// spent on verification failures.
    ///
    /// # Parameters
    ///
    /// - `acquisition_id`: the album acquisition to download.
    /// - `instances`: the instances the search walked, in layer order.
    /// - `plan`: the album candidates to try, best first.
    /// - `tracks`: the album's tracks, in playing order.
    /// - `allow_fresh_search`: whether a plan spent entirely on verification
    ///   failures may be followed by one more search.
    ///
    /// # Errors
    ///
    /// Returns the settings, ledger or filesystem error that stopped the stage.
    async fn run_album_plan(
        &self,
        acquisition_id: Uuid,
        instances: &[Arc<RegistryInstance>],
        plan: &AlbumAttemptPlan,
        tracks: &[Track],
        allow_fresh_search: bool,
    ) -> Result<(), AcquireError> {
        let Some(row) = self.repository().get(acquisition_id).await? else {
            return Err(AcquireError::UnknownAcquisition(acquisition_id));
        };
        let row = &row;
        let max_candidates = self
            .settings()
            .current()
            .get(keys::ACQUISITION_MAX_CANDIDATES)?
            .max(0) as usize;
        let limits = self.attempt_limits(row)?;

        let mut attempts = row.attempts;
        let mut failure: Option<(FailureReason, Option<String>)> = None;
        for attempt in plan.attempts.iter().take(max_candidates) {
            let Some(instance) = instances.get(attempt.instance_index) else {
                continue;
            };
            let Some(provider) = instance.acquisition().cloned() else {
                continue;
            };
            // The plan was built from a snapshot: an instance that left the
            // layer since must not be given work any more.
            if self.instance_by_id(instance.id()).is_none() {
                tracing::debug!(
                    acquisition = %row.id,
                    instance = instance.slug().as_str(),
                    "skipping an instance that left the acquisition layer"
                );
                continue;
            }
            if attempts == row.attempts {
                self.repository()
                    .transition(
                        row.id,
                        AcquisitionState::Downloading,
                        Some(&format!(
                            "downloading the album folder `{}`",
                            candidate_name(&attempt.candidate)
                        )),
                    )
                    .await?;
            }
            attempts += 1;
            self.repository().set_attempts(row.id, attempts).await?;
            tracing::info!(
                acquisition = %row.id,
                instance = instance.slug().as_str(),
                candidate = candidate_name(&attempt.candidate),
                files = attempt.mappings.len(),
                attempt = attempts,
                "starting an album folder download"
            );

            let files: Vec<u32> = attempt
                .mappings
                .iter()
                .map(|mapping| mapping.file_index)
                .collect();
            let mut must_wait = false;
            let outcome = loop {
                match self
                    .run_candidate(
                        row,
                        instance,
                        provider.as_ref(),
                        CandidateAttemptInput {
                            candidate: &attempt.candidate,
                            files: &files,
                            limits,
                            must_wait,
                        },
                    )
                    .await?
                {
                    CandidateAttempt::Preempted => {
                        self.log_message(
                            row.id,
                            AcquisitionState::Downloading,
                            "preempted by an interactive request",
                        )
                        .await?;
                        must_wait = true;
                        continue;
                    }
                    other => break other,
                }
            };

            match self
                .settle_album_attempt(row, instance, provider.as_ref(), attempt, tracks, outcome)
                .await?
            {
                AlbumVerdict::Imported(imported) => {
                    self.complete_album_acquisition(row, imported).await?;
                    return Ok(());
                }
                AlbumVerdict::Next(reason) => {
                    if reason.is_some() {
                        failure = reason;
                    }
                    self.clear_staging(row.id).await;
                }
                AlbumVerdict::Abort(reason) => {
                    failure = reason;
                    break;
                }
                AlbumVerdict::Cancelled => return Ok(()),
                AlbumVerdict::Abandoned => {
                    self.restart_search(
                        row,
                        "the instance that served the download was disabled or removed",
                    )
                    .await?;
                    return Ok(());
                }
            }
        }

        let (reason, detail) = failure.unwrap_or((FailureReason::AllCandidatesFailed, None));
        let quarantined = reason == FailureReason::VerificationFailed
            && detail
                .as_deref()
                .is_some_and(|detail| detail.starts_with("fingerprint mismatch:"));
        if allow_fresh_search && quarantined {
            return self
                .search_album_again_after_rejection(row, detail.as_deref())
                .await;
        }
        self.fail_album_acquisition(row, reason, detail.as_deref())
            .await
    }

    /// Searches the album layer once more after every folder failed verification.
    ///
    /// The rejected files are blocklisted, so the second search cannot select
    /// them again. When it finds no folder either, the album acquisition fails
    /// with `verification-failed` and the remaining tracks go to the per-track
    /// fan-out as for every other album failure.
    ///
    /// # Parameters
    ///
    /// - `row`: the album acquisition's ledger row.
    /// - `detail`: the last rejection's detail, when there was one.
    ///
    /// # Errors
    ///
    /// Returns the ledger, settings or plugin error that stopped the search or
    /// the download.
    async fn search_album_again_after_rejection(
        &self,
        row: &AcquisitionRow,
        detail: Option<&str>,
    ) -> Result<(), AcquireError> {
        if row.state.is_terminal() {
            return Ok(());
        }
        let id = row.id;
        self.restart_search(
            row,
            "every album folder was rejected; searching once more without them",
        )
        .await?;
        let Some(row) = self.repository().get(id).await? else {
            return Err(AcquireError::UnknownAcquisition(id));
        };
        match self.search_album(&row).await? {
            SearchOutcome::AlbumPlanned {
                instances,
                plan,
                tracks,
            } => Box::pin(self.run_album_plan(id, &instances, &plan, &tracks, false)).await,
            SearchOutcome::AwaitingSource => {
                self.park(&row, "no acquisition source is configured").await
            }
            _ => {
                let detail =
                    detail.unwrap_or("no album folder passed verification after a fresh search");
                self.fail_album_acquisition(&row, FailureReason::VerificationFailed, Some(detail))
                    .await
            }
        }
    }

    /// Acts on one finished album candidate attempt.
    ///
    /// # Parameters
    ///
    /// - `row`: the album acquisition's ledger row.
    /// - `instance`: the instance that served the attempt.
    /// - `provider`: the instance's acquisition provider.
    /// - `attempt`: the candidate that was attempted.
    /// - `tracks`: the album's tracks, in playing order.
    /// - `outcome`: what the attempt produced.
    ///
    /// # Returns
    ///
    /// [`AlbumVerdict::Imported`] with the number of tracks it imported,
    /// [`AlbumVerdict::Next`] when the caller should try the next candidate, and
    /// [`AlbumVerdict::Cancelled`] when the acquisition was cancelled.
    ///
    /// # Errors
    ///
    /// Returns the ledger or filesystem error that stopped the stage.
    async fn settle_album_attempt(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        provider: &dyn AcquisitionProvider,
        attempt: &AlbumCandidate,
        tracks: &[Track],
        outcome: CandidateAttempt,
    ) -> Result<AlbumVerdict, AcquireError> {
        let context = AcquisitionContext::new(self.staging_dir(row.id));
        match outcome {
            CandidateAttempt::Downloaded { token, files } => {
                match self
                    .stabilize_download(instance, &context, provider, &token, &files)
                    .await?
                {
                    Stability::Stable(resolved) | Stability::StillComplete(resolved) => {
                        let ordered = order_album_files(&attempt.mappings, resolved);
                        let (verified, detail) = self
                            .verify_album_files(
                                row,
                                instance,
                                &attempt.candidate,
                                tracks,
                                &attempt.mappings,
                                &ordered,
                            )
                            .await;
                        if verified.iter().all(Option::is_none) {
                            return Ok(AlbumVerdict::Next(Some((
                                FailureReason::VerificationFailed,
                                detail,
                            ))));
                        }
                        self.record_album_resolved(
                            row.id,
                            instance,
                            &token,
                            &attempt.mappings,
                            &ordered,
                        )
                        .await?;
                        let summary = self
                            .import_album_files(
                                row.id,
                                instance,
                                &attempt.candidate,
                                tracks,
                                &attempt.mappings,
                                &verified,
                            )
                            .await?;
                        if summary.imported > 0 {
                            Ok(AlbumVerdict::Imported(summary.imported))
                        } else {
                            Ok(AlbumVerdict::Abort(Some((
                                FailureReason::VerificationFailed,
                                summary.detail,
                            ))))
                        }
                    }
                    Stability::Failed { reason, detail } => {
                        Ok(AlbumVerdict::Next(Some((reason, detail))))
                    }
                }
            }
            CandidateAttempt::Failed { reason, detail } => {
                Ok(AlbumVerdict::Next(Some((reason, detail))))
            }
            CandidateAttempt::Cancelled => Ok(AlbumVerdict::Cancelled),
            CandidateAttempt::LostToken => Ok(AlbumVerdict::Next(Some((
                FailureReason::BackendUnavailable,
                Some("the backend lost the download token".to_owned()),
            )))),
            CandidateAttempt::Abandoned => Ok(AlbumVerdict::Abandoned),
            CandidateAttempt::Hopeless => Ok(AlbumVerdict::Next(Some((
                FailureReason::Timeout,
                Some("the download could not finish before the fast-start file ends".to_owned()),
            )))),
            CandidateAttempt::Preempted => unreachable!("the preemption loop retries"),
        }
    }

    /// Records the files of a completed album download and their tracks.
    ///
    /// # Parameters
    ///
    /// - `id`: the album acquisition being downloaded.
    /// - `instance`: the instance that served the download.
    /// - `token`: the download token the backend issued.
    /// - `mappings`: the candidate's mapping, in track order.
    /// - `ordered`: the resolved files aligned with the mapping.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::Json`] when the candidate cannot be serialized
    /// and the ledger error when the row cannot be written.
    async fn record_album_resolved(
        &self,
        id: Uuid,
        instance: &RegistryInstance,
        token: &str,
        mappings: &[AlbumFileMapping],
        ordered: &[Option<ResolvedFile>],
    ) -> Result<(), AcquireError> {
        let Some(mut stored) = self
            .repository()
            .get(id)
            .await?
            .and_then(|row| stored_candidate(row.candidate.as_deref()))
        else {
            return Ok(());
        };
        let mut resolved = Vec::new();
        let mut album = Vec::new();
        for (mapping, file) in mappings.iter().zip(ordered) {
            let Some(file) = file else {
                continue;
            };
            resolved.push(StoredResolvedFile::from_resolved(file));
            album.push(StoredAlbumMapping {
                file_index: mapping.file_index,
                track_index: u32::try_from(mapping.track_index).unwrap_or(u32::MAX),
            });
        }
        stored.resolved = Some(resolved);
        stored.album = Some(album);
        let text = serde_json::to_string(&stored)?;
        self.repository()
            .set_download(id, Some(instance.id()), Some(&text), Some(token))
            .await?;
        Ok(())
    }

    /// Reads the limits one download attempt obeys.
    ///
    /// The poll interval and the queue timeout follow the request's class: a user
    /// is waiting for a `play` or `next` acquisition, so it is polled often and
    /// abandoned sooner. The total deadline is the same for every class, because
    /// a slot held by a trickling transfer is lost to everyone.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    ///
    /// # Returns
    ///
    /// The limits the attempt's stages use.
    ///
    /// # Errors
    ///
    /// Returns the settings error when a key cannot be read.
    fn attempt_limits(&self, row: &AcquisitionRow) -> Result<AttemptLimits, AcquireError> {
        let snapshot = self.settings().current();
        let interactive = RequestClass::from_priority(row.priority).is_interactive();
        Ok(AttemptLimits {
            poll_interval: Duration::from_millis(
                if interactive {
                    snapshot.get(keys::ACQUISITION_POLL_INTERVAL_MS_INTERACTIVE)?
                } else {
                    snapshot.get(keys::ACQUISITION_POLL_INTERVAL_MS_BACKGROUND)?
                }
                .max(0) as u64,
            ),
            stall_timeout: Duration::from_secs(
                snapshot.get(keys::ACQUISITION_STALL_TIMEOUT_SECS)?.max(0) as u64,
            ),
            queue_timeout: Duration::from_secs(
                if interactive {
                    snapshot.get(keys::ACQUISITION_QUEUE_TIMEOUT_SECS_INTERACTIVE)?
                } else {
                    snapshot.get(keys::ACQUISITION_QUEUE_TIMEOUT_SECS_BACKGROUND)?
                }
                .max(0) as u64,
            ),
            total: match snapshot.get(keys::ACQUISITION_ATTEMPT_TIMEOUT_SECS)?.max(0) {
                0 => None,
                secs => Some(Duration::from_secs(secs as u64)),
            },
        })
    }
}

/// What one candidate download attempt is given.
struct CandidateAttemptInput<'a> {
    /// The candidate to download.
    candidate: &'a Candidate,
    /// The positions of the candidate's files to fetch.
    files: &'a [u32],
    /// How long the attempt may take and how often it is polled.
    limits: AttemptLimits,
    /// Whether the slot has to be waited for, which is set for the retry that
    /// follows a preemption.
    must_wait: bool,
}

impl AcquisitionOrchestrator {
    /// Downloads one candidate, holding an instance download slot for the whole
    /// attempt.
    ///
    /// The slot is taken without waiting when one is free. When none is, an
    /// interactive request preempts the instance's least urgent bulk download
    /// and then waits for the slot, which the preempted download releases as
    /// soon as it is woken; the waiters are served in order, so the interactive
    /// request takes the slot first.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `instance`: the instance the candidate came from.
    /// - `provider`: the instance's acquisition provider.
    /// - `input`: the candidate, the files to fetch and how the attempt is run.
    ///
    /// # Errors
    ///
    /// Returns the ledger or filesystem error that stopped the attempt.
    async fn run_candidate(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        provider: &dyn AcquisitionProvider,
        input: CandidateAttemptInput<'_>,
    ) -> Result<CandidateAttempt, AcquireError> {
        let permit = self
            .take_download_slot(row, instance, input.must_wait)
            .await;
        if let Some(handle) = instance.acquisition() {
            self.remember_backend(
                row.id,
                instance.slug().as_str().to_owned(),
                Arc::clone(handle),
            );
        }
        let preempted = self
            .download_budgets()
            .register(row.id, instance.id(), row.priority);
        let outcome = self
            .poll_candidate(row, instance, provider, input, &preempted)
            .await;
        self.download_budgets().unregister(row.id);
        drop(permit);
        outcome
    }

    /// Polls a download that was already started, holding an instance slot.
    ///
    /// This is [`AcquisitionOrchestrator::run_candidate`] without the start: the
    /// attempt's download is already in flight at the backend, so it takes a
    /// download slot, registers for preemption like any other attempt, and polls
    /// the token the ledger holds.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `instance`: the instance serving the download.
    /// - `provider`: the instance's acquisition provider.
    /// - `token`: the download token the previous process received.
    /// - `limits`: how long the attempt may take and how often it is polled.
    ///
    /// # Errors
    ///
    /// Returns the ledger or filesystem error that stopped the attempt.
    async fn run_resumed_candidate(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        provider: &dyn AcquisitionProvider,
        token: &str,
        limits: AttemptLimits,
    ) -> Result<CandidateAttempt, AcquireError> {
        let permit = self.take_download_slot(row, instance, true).await;
        if let Some(handle) = instance.acquisition() {
            self.remember_backend(
                row.id,
                instance.slug().as_str().to_owned(),
                Arc::clone(handle),
            );
        }
        let preempted = self
            .download_budgets()
            .register(row.id, instance.id(), row.priority);
        let outcome = self
            .watch_download(row, instance, provider, token, limits, &preempted)
            .await;
        self.download_budgets().unregister(row.id);
        drop(permit);
        outcome
    }

    /// Takes one of an instance's download slots for an attempt.
    ///
    /// The slot is taken without waiting when one is free and no interactive
    /// request waits for it. When none is, an interactive request queues as a
    /// waiter, preempts the instance's least urgent bulk download - each
    /// in-flight download at most once per attempt, so two interactive requests
    /// preempt two different ones - and then waits for the slot, which the
    /// preempted download releases as soon as it is woken and which no bulk
    /// caller may take while the request waits.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `instance`: the instance the attempt runs on.
    /// - `must_wait`: whether the slot has to be waited for, which is set for the
    ///   retry that follows a preemption.
    ///
    /// # Returns
    ///
    /// The permit, which the caller must hold for the whole attempt.
    async fn take_download_slot(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        must_wait: bool,
    ) -> SlotPermit {
        let slots = self.download_budgets().slots(instance);
        if !must_wait && let Some(permit) = slots.try_acquire() {
            return permit;
        }
        if !RequestClass::from_priority(row.priority).is_interactive() {
            return slots.acquire(None).await;
        }
        // The request queues first, so the slot the victim gives back is its.
        let waiter = slots.queue_interactive();
        if let Some(victim) = self.download_budgets().preempt(instance.id(), row.priority) {
            tracing::info!(
                acquisition = %victim,
                instance = instance.slug().as_str(),
                requester = %row.id,
                "preempted a bulk download for an interactive request"
            );
        }
        slots.acquire(Some(waiter)).await
    }

    /// Starts a candidate's download and polls it until it ends.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `instance`: the instance serving the download.
    /// - `provider`: the instance's acquisition provider.
    /// - `attempt`: the candidate to download.
    /// - `files`: the positions of the candidate's files to fetch.
    /// - `limits`: how long the attempt may take and how often it is polled.
    /// - `preempted`: the notifier a `play` request wakes to take the slot.
    ///
    /// # Errors
    ///
    /// Returns the ledger or filesystem error that stopped the attempt.
    async fn poll_candidate(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        provider: &dyn AcquisitionProvider,
        input: CandidateAttemptInput<'_>,
        preempted: &Notify,
    ) -> Result<CandidateAttempt, AcquireError> {
        let CandidateAttemptInput {
            candidate,
            files,
            limits,
            ..
        } = input;
        let context = AcquisitionContext::new(self.staging_dir(row.id));
        let token = match provider
            .start_download(&context, &candidate.token, files)
            .await
        {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(
                    instance = instance.slug().as_str(),
                    %error,
                    "a download could not be started"
                );
                return Ok(CandidateAttempt::Failed {
                    reason: FailureReason::BackendUnavailable,
                    detail: Some(error.to_string()),
                });
            }
        };
        self.record_download(row.id, instance, candidate, &token)
            .await?;
        self.watch_download(row, instance, provider, &token, limits, preempted)
            .await
    }

    /// Resolves when an attempt's deadline passes, or never when it has none.
    ///
    /// It is a select arm rather than a check between polls, so a transfer that
    /// is stuck in one long poll still ends when its deadline passes.
    ///
    /// # Parameters
    ///
    /// - `deadline`: the instant the attempt has to end, or `None` for no limit.
    async fn wait_for_deadline(deadline: Option<Instant>) {
        match deadline {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending::<()>().await,
        }
    }

    /// Polls a running download until it ends.
    ///
    /// The token is polled every `limits.poll_interval` until the backend
    /// reports the transfer complete, a failure, or a state the limits reject. A
    /// `play` request that needs the download's slot wakes the task through
    /// `preempted` and the attempt is abandoned so the slot is free at once; a
    /// cancellation - from [`AcquisitionOrchestrator::cancel`] or from
    /// [`AcquisitionOrchestrator::reconcile`] noticing another process's write -
    /// wakes it the same way and abandons the attempt as cancelled; and a
    /// provider registry change that took the instance away wakes it through the
    /// abort signal, so the acquisition re-searches instead of polling an
    /// instance nobody serves.
    ///
    /// A backend error while polling is retried [`POLL_RETRY_LIMIT`] times,
    /// separated by the poll interval, before the candidate is abandoned: a
    /// single transient failure must not throw away a live transfer. A transfer
    /// past its `limits.total` deadline is abandoned at once, and a transfer the
    /// backend reports as failed is cancelled there before the candidate is
    /// given up, so the backend does not keep a record nobody will finish.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `instance`: the instance serving the download.
    /// - `provider`: the instance's acquisition provider.
    /// - `token`: the download token the backend issued.
    /// - `limits`: how long the attempt may take and how often it is polled.
    /// - `preempted`: the notifier a `play` request wakes to take the slot.
    ///
    /// # Errors
    ///
    /// Returns the ledger error when a progress snapshot cannot be written.
    async fn watch_download(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        provider: &dyn AcquisitionProvider,
        token: &str,
        limits: AttemptLimits,
        preempted: &Notify,
    ) -> Result<CandidateAttempt, AcquireError> {
        self.drop_progressive(row.id);
        let outcome = self
            .watch_download_attempt(row, instance, provider, token, limits, preempted)
            .await;
        if !matches!(outcome, Ok(CandidateAttempt::Downloaded { .. })) {
            self.drop_progressive(row.id);
        }
        outcome
    }

    /// Polls one download attempt until it ends, announcing its growing file
    /// when the backend reports one.
    ///
    /// A progressive download's file is resolved and announced playable once
    /// it holds [`crate::fast_start::PLAYABLE_BYTES`]; until then the attempt is
    /// polled at the fast-start interval so the first audio is not delayed by
    /// the interactive polling interval. Once announced, the hopeless rule no
    /// longer abandons the attempt, because a stream may already be playing the
    /// file. A completed download hands its final path to the progressive
    /// entry; [`AcquisitionOrchestrator::watch_download`] drops the entry when
    /// the attempt ends any other way.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `instance`: the instance serving the download.
    /// - `provider`: the instance's acquisition provider.
    /// - `token`: the download token the backend issued.
    /// - `limits`: how long the attempt may take and how often it is polled.
    /// - `preempted`: the notifier a `play` request wakes to take the slot.
    ///
    /// # Errors
    ///
    /// Returns the ledger error when a progress snapshot cannot be written.
    async fn watch_download_attempt(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        provider: &dyn AcquisitionProvider,
        token: &str,
        limits: AttemptLimits,
        preempted: &Notify,
    ) -> Result<CandidateAttempt, AcquireError> {
        let context = AcquisitionContext::new(self.staging_dir(row.id));
        let stop = self.stop_signal(row.id);
        let abandon = self.abandon_signal(row.id);
        let deadline = limits.total.map(|total| Instant::now() + total);
        let mut last_bytes = 0_u64;
        let mut last_progress = Instant::now();
        let mut poll_errors = 0_u32;
        let mut queued_since: Option<Instant> = None;
        let mut hopeless = HopelessClock::default();
        let mut progressive_announced = false;
        let mut progressive_pending = false;
        let mut progressive_ignored = false;
        let mut next_poll = Instant::now() + limits.poll_interval;
        let mut heartbeat =
            tokio::time::interval_at(Instant::now() + ANNOUNCE_INTERVAL, ANNOUNCE_INTERVAL);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(next_poll) => {}
                _ = heartbeat.tick() => {
                    self.heartbeat(row.id);
                    continue;
                }
                () = preempted.notified() => {
                    provider.cancel_download(&context, token).await;
                    return Ok(CandidateAttempt::Preempted);
                }
                () = stop.notified() => {
                    provider.cancel_download(&context, token).await;
                    tracing::info!(
                        acquisition = %row.id,
                        instance = instance.slug().as_str(),
                        "abandoned the download of a cancelled acquisition"
                    );
                    return Ok(CandidateAttempt::Cancelled);
                }
                () = abandon.notified() => {
                    provider.cancel_download(&context, token).await;
                    tracing::info!(
                        acquisition = %row.id,
                        instance = instance.slug().as_str(),
                        "abandoned a download whose instance left the acquisition layer"
                    );
                    return Ok(CandidateAttempt::Abandoned);
                }
                () = Self::wait_for_deadline(deadline) => {
                    tracing::warn!(
                        acquisition = %row.id,
                        instance = instance.slug().as_str(),
                        "a download ran past its deadline"
                    );
                    provider.cancel_download(&context, token).await;
                    return Ok(CandidateAttempt::Failed {
                        reason: FailureReason::Timeout,
                        detail: Some("the transfer ran past its deadline".to_owned()),
                    });
                }
            }
            next_poll = Instant::now()
                + if progressive_pending && !progressive_announced {
                    crate::fast_start::FAST_START_POLL
                } else {
                    limits.poll_interval
                };

            let state = match provider.poll_download(&context, token).await {
                Ok(state) => {
                    poll_errors = 0;
                    state
                }
                Err(ProviderError::NotFound) => {
                    tracing::warn!(
                        instance = instance.slug().as_str(),
                        acquisition = %row.id,
                        "the backend lost the download token"
                    );
                    provider.cancel_download(&context, token).await;
                    return Ok(CandidateAttempt::LostToken);
                }
                Err(error) if poll_errors < POLL_RETRY_LIMIT => {
                    poll_errors += 1;
                    tracing::warn!(
                        instance = instance.slug().as_str(),
                        acquisition = %row.id,
                        attempt = poll_errors,
                        %error,
                        "polling a download failed; retrying"
                    );
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        instance = instance.slug().as_str(),
                        %error,
                        "polling a download failed"
                    );
                    provider.cancel_download(&context, token).await;
                    return Ok(CandidateAttempt::Failed {
                        reason: FailureReason::BackendUnavailable,
                        detail: Some(error.to_string()),
                    });
                }
            };

            match state {
                DownloadState::Queued(position) => {
                    let since = *queued_since.get_or_insert_with(Instant::now);
                    hopeless.observe(Instant::now(), None, None);
                    self.announce_download(row, instance, Some(0), None);
                    if since.elapsed() >= limits.queue_timeout {
                        tracing::warn!(
                            acquisition = %row.id,
                            position = ?position,
                            "a download sat queued for too long"
                        );
                        provider.cancel_download(&context, token).await;
                        return Ok(CandidateAttempt::Failed {
                            reason: FailureReason::Timeout,
                            detail: Some("the transfer stayed queued".to_owned()),
                        });
                    }
                }
                DownloadState::Running {
                    progress,
                    progressive_file,
                } => {
                    queued_since = None;
                    if progress.bytes > last_bytes {
                        last_bytes = progress.bytes;
                        last_progress = Instant::now();
                    }
                    self.record_progress(row.id, &progress).await?;
                    if !progressive_announced
                        && !progressive_ignored
                        && let Some(file) = progressive_file.as_ref()
                    {
                        match resolve_output(instance, &context, file) {
                            Ok(path) => match tokio::fs::metadata(&path).await {
                                Ok(metadata)
                                    if metadata.len() >= crate::fast_start::PLAYABLE_BYTES =>
                                {
                                    self.announce_progressive(row.id, path);
                                    progressive_announced = true;
                                    tracing::info!(
                                        acquisition = %row.id,
                                        instance = instance.slug().as_str(),
                                        bytes = progress.bytes,
                                        "the progressive download is playable"
                                    );
                                }
                                Ok(_) => progressive_pending = true,
                                Err(_) => progressive_pending = true,
                            },
                            Err(error) => {
                                progressive_ignored = true;
                                progressive_pending = false;
                                tracing::warn!(
                                    acquisition = %row.id,
                                    instance = instance.slug().as_str(),
                                    %error,
                                    "the progressive path could not be resolved"
                                );
                            }
                        }
                    }
                    let stored = StoredProgress {
                        bytes: progress.bytes,
                        total_bytes: progress.total_bytes,
                        speed_bps: progress.speed_bps,
                    };
                    self.announce_download(row, instance, stored.percent(), stored.eta_secs());
                    if !progressive_announced && self.fast_start_can_take_over(row.id) {
                        let now = Instant::now();
                        let eta = stored
                            .eta_secs()
                            .map(|secs| Duration::from_secs(u64::from(secs)));
                        let remaining = self.fast_start_remaining(row.id, now);
                        if hopeless.observe(now, eta, remaining) {
                            tracing::info!(
                                acquisition = %row.id,
                                instance = instance.slug().as_str(),
                                "the lossless download cannot arrive before the fast-start file ends"
                            );
                            provider.cancel_download(&context, token).await;
                            return Ok(CandidateAttempt::Hopeless);
                        }
                    }
                    if last_progress.elapsed() >= limits.stall_timeout {
                        tracing::warn!(
                            acquisition = %row.id,
                            bytes = progress.bytes,
                            "a download stopped making progress"
                        );
                        provider.cancel_download(&context, token).await;
                        return Ok(CandidateAttempt::Failed {
                            reason: FailureReason::Timeout,
                            detail: Some("the transfer stalled".to_owned()),
                        });
                    }
                }
                DownloadState::Complete(files) => {
                    self.complete_progressive(
                        row.id,
                        files
                            .first()
                            .and_then(|first| resolve_output(instance, &context, first).ok()),
                    );
                    return Ok(CandidateAttempt::Downloaded {
                        token: token.to_owned(),
                        files,
                    });
                }
                DownloadState::Failed(detail) => {
                    tracing::warn!(
                        acquisition = %row.id,
                        instance = instance.slug().as_str(),
                        detail = detail.as_str(),
                        "the backend reported a failed download"
                    );
                    // The backend keeps a record of a transfer nobody will
                    // finish - slskd keeps its files, Lidarr its queue item -
                    // until it is told to drop it.
                    provider.cancel_download(&context, token).await;
                    return Ok(CandidateAttempt::Failed {
                        reason: FailureReason::AllCandidatesFailed,
                        detail: Some(detail),
                    });
                }
            }
        }
    }

    /// Waits for a completed download's files to stop growing.
    ///
    /// Each reported file is resolved to an absolute path and checked until its
    /// size holds across two checks a second apart. When the 30 second ceiling
    /// passes with a file still growing, the backend is polled once more: if it
    /// still reports the download as complete the files are handed on anyway,
    /// because verification is what rejects a truncated file.
    ///
    /// # Parameters
    ///
    /// - `instance`: the instance that served the download, for its import
    ///   roots.
    /// - `context`: the job context.
    /// - `provider`: the instance's acquisition provider.
    /// - `token`: the finished download's token.
    /// - `files`: the files the backend reported.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::UnknownRoot`] or
    /// [`AcquireError::UnsafeOutputPath`] when a reported path cannot be
    /// resolved, and the filesystem error of a failed stat.
    async fn stabilize_download(
        &self,
        instance: &RegistryInstance,
        context: &AcquisitionContext,
        provider: &dyn AcquisitionProvider,
        token: &str,
        files: &[OutputFile],
    ) -> Result<Stability, AcquireError> {
        let mut resolved = Vec::with_capacity(files.len());
        let mut all_stable = true;
        for file in files {
            let absolute = resolve_output(instance, context, file)?;
            let (size, stable) = self.wait_for_stable_size(&absolute).await?;
            all_stable &= stable;
            resolved.push(ResolvedFile {
                root: file.root.clone(),
                path: file.path.clone(),
                absolute_path: absolute,
                size,
                track_index: file.track_index,
            });
        }
        if all_stable {
            return Ok(Stability::Stable(resolved));
        }
        match provider.poll_download(context, token).await {
            Ok(DownloadState::Complete(_)) => {
                tracing::warn!("a file kept growing past the completion window");
                Ok(Stability::StillComplete(resolved))
            }
            Ok(DownloadState::Failed(detail)) => Ok(Stability::Failed {
                reason: FailureReason::AllCandidatesFailed,
                detail: Some(detail),
            }),
            Ok(DownloadState::Queued(_) | DownloadState::Running { .. }) => Ok(Stability::Failed {
                reason: FailureReason::Timeout,
                detail: Some("the transfer did not finish within the completion window".to_owned()),
            }),
            Err(error) => Ok(Stability::Failed {
                reason: FailureReason::BackendUnavailable,
                detail: Some(error.to_string()),
            }),
        }
    }

    /// Waits until a file's size stops changing.
    ///
    /// The size is checked every `acquisition.completion_check_interval_ms`. The
    /// import stage runs the same check after a resume, which is why it is
    /// shared.
    ///
    /// # Parameters
    ///
    /// - `path`: the absolute path of the file.
    ///
    /// # Returns
    ///
    /// The last size seen and whether it held across two checks.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::Io`] when the file cannot be stat-ed, which
    /// includes a file the backend reported but never wrote, and the settings
    /// error when the check interval cannot be read.
    pub(crate) async fn wait_for_stable_size(
        &self,
        path: &Path,
    ) -> Result<(u64, bool), AcquireError> {
        let interval = Duration::from_millis(
            self.settings()
                .current()
                .get(keys::ACQUISITION_COMPLETION_CHECK_INTERVAL_MS)?
                .max(0) as u64,
        );
        let mut previous = file_size(path).await?;
        let deadline = Instant::now() + COMPLETION_MAX_WAIT;
        loop {
            tokio::time::sleep(interval).await;
            let current = file_size(path).await?;
            if current == previous {
                return Ok((current, true));
            }
            previous = current;
            if Instant::now() >= deadline {
                return Ok((current, false));
            }
        }
    }

    /// Appends a message to an acquisition's log without changing its state.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition the message belongs to.
    /// - `state`: the state the acquisition is in.
    /// - `message`: the message to append.
    ///
    /// # Errors
    ///
    /// Returns the database error when the entry cannot be written.
    pub(crate) async fn log_message(
        &self,
        id: Uuid,
        state: AcquisitionState,
        message: &str,
    ) -> Result<(), AcquireError> {
        let mut tx = self.database().writer().begin().await?;
        crate::repo::write_log(&mut tx, id, state, Some(message)).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Records the instance, candidate and token of a download that started.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition being downloaded.
    /// - `instance`: the instance serving the download.
    /// - `candidate`: the candidate being downloaded.
    /// - `token`: the plugin's token for the download.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::Json`] when the candidate cannot be serialized
    /// and the ledger error when the row cannot be written.
    pub(crate) async fn record_download(
        &self,
        id: Uuid,
        instance: &RegistryInstance,
        candidate: &Candidate,
        token: &str,
    ) -> Result<(), AcquireError> {
        let stored = serde_json::to_string(&StoredCandidate::from_candidate(candidate))?;
        self.repository()
            .set_download(id, Some(instance.id()), Some(&stored), Some(token))
            .await?;
        Ok(())
    }

    /// Records a download's latest progress snapshot.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition being downloaded.
    /// - `progress`: the progress the backend reported.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::Json`] when the progress cannot be serialized and
    /// the ledger error when the row cannot be written.
    pub(crate) async fn record_progress(
        &self,
        id: Uuid,
        progress: &Progress,
    ) -> Result<(), AcquireError> {
        let stored = serde_json::to_string(&StoredProgress {
            bytes: progress.bytes,
            total_bytes: progress.total_bytes,
            speed_bps: progress.speed_bps,
        })?;
        self.repository().set_progress(id, Some(&stored)).await?;
        Ok(())
    }

    /// Records the files a completed download resolved.
    ///
    /// The candidate column already says which candidate the token fetched; this
    /// adds the absolute paths the backend reported, so a process that starts
    /// after a crash can verify and import the same files without asking the
    /// backend again. The instance and the token are written with them, because
    /// they are what a resumed attempt polls.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition being downloaded.
    /// - `instance`: the instance that served the download.
    /// - `token`: the download token the backend issued.
    /// - `resolved`: the files the completion rule accepted.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::Json`] when the candidate cannot be serialized and
    /// the ledger error when the row cannot be written.
    pub(crate) async fn record_resolved(
        &self,
        id: Uuid,
        instance: &RegistryInstance,
        token: &str,
        resolved: &[ResolvedFile],
    ) -> Result<(), AcquireError> {
        let Some(mut stored) = self
            .repository()
            .get(id)
            .await?
            .and_then(|row| stored_candidate(row.candidate.as_deref()))
        else {
            // A candidate the ledger cannot parse is one a resume will search
            // again; recording its files would not make it resumable.
            return Ok(());
        };
        stored.resolved = Some(
            resolved
                .iter()
                .map(StoredResolvedFile::from_resolved)
                .collect(),
        );
        let text = serde_json::to_string(&stored)?;
        self.repository()
            .set_download(id, Some(instance.id()), Some(&text), Some(token))
            .await?;
        Ok(())
    }

    /// Publishes a download progress snapshot.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row.
    /// - `instance`: the instance serving the download.
    /// - `percent`: the progress as a whole percentage, when known.
    /// - `eta_secs`: the estimated seconds left, when known.
    fn announce_download(
        &self,
        row: &AcquisitionRow,
        instance: &RegistryInstance,
        percent: Option<u8>,
        eta_secs: Option<u32>,
    ) {
        let mut progress = self.progress_of_row(row, row.priority);
        progress.state = AcquisitionState::Downloading;
        progress.instance = Some(instance.slug().as_str().to_owned());
        progress.percent = percent;
        progress.eta_secs = eta_secs;
        self.announce(&progress);
    }
}

/// Returns the size of a file.
///
/// # Parameters
///
/// - `path`: the absolute path of the file.
///
/// # Errors
///
/// Returns [`AcquireError::Io`] when the file cannot be stat-ed.
async fn file_size(path: &Path) -> Result<u64, AcquireError> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|source| AcquireError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    Ok(metadata.len())
}

/// Resolves one reported output file to an absolute path.
///
/// The root name the plugin used is either `staging`, which addresses the
/// acquisition's own staging directory, or the id of an import root the
/// administrator granted the instance.
///
/// # Parameters
///
/// - `instance`: the instance that served the download.
/// - `context`: the job context, which names the staging root.
/// - `file`: the file the backend reported.
///
/// # Errors
///
/// Returns [`AcquireError::UnknownRoot`] when the file names a root the instance
/// does not grant, and [`AcquireError::UnsafeOutputPath`] when the path leaves
/// that root.
pub(crate) fn resolve_output(
    instance: &RegistryInstance,
    context: &AcquisitionContext,
    file: &OutputFile,
) -> Result<PathBuf, AcquireError> {
    if file.root == STAGING_ROOT {
        return safe_join(context.staging_root(), file);
    }
    let Some(root) = instance.host_config().import_root(&file.root) else {
        return Err(AcquireError::UnknownRoot {
            instance: instance.slug().as_str().to_owned(),
            root: file.root.clone(),
        });
    };
    safe_join(&root.path, file)
}

/// Joins a reported relative path onto the root it belongs to.
///
/// The path a plugin reports is data, not a host import, so it is checked here:
/// an absolute path, a drive or root component, or any `..` component is
/// refused, which keeps a download from naming a file outside the root it was
/// granted.
///
/// # Parameters
///
/// - `root`: the absolute directory of the root.
/// - `file`: the file the backend reported.
///
/// # Errors
///
/// Returns [`AcquireError::UnsafeOutputPath`] when the path leaves the root.
fn safe_join(root: &Path, file: &OutputFile) -> Result<PathBuf, AcquireError> {
    let reported = Path::new(&file.path);
    let unsafe_path = reported.is_absolute()
        || reported.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        });
    if unsafe_path {
        return Err(AcquireError::UnsafeOutputPath {
            root: file.root.clone(),
            path: file.path.clone(),
        });
    }
    Ok(root.join(reported))
}

/// What the failed copies of one download plan came to.
///
/// A plan tries its copies one after another, and each that does not work out
/// either was rejected as not being the wanted song (verification) or failed
/// for another reason (the transfer, the import, a timeout). The failure the
/// acquisition ends with names both counts, so a run of false rejections is
/// not hidden behind the last copy's transfer error.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct AttemptFailures {
    /// How many copies verification rejected.
    rejected: usize,
    /// The detail of the last rejection.
    last_rejection: Option<String>,
    /// Whether a rejection was a fingerprint mismatch, which quarantined its
    /// source and makes a fresh search worthwhile.
    pub(crate) fingerprint_rejected: bool,
    /// How many copies failed for another reason.
    failed: usize,
    /// The reason and detail of the last other failure.
    last_failure: Option<(FailureReason, Option<String>)>,
}

impl AttemptFailures {
    /// Records how one copy ended.
    ///
    /// # Parameters
    ///
    /// - `failure`: the copy's failure reason and detail, or `None` when it
    ///   ended without one (it still counts as failed).
    pub(crate) fn record(&mut self, failure: Option<(FailureReason, Option<String>)>) {
        match failure {
            Some((FailureReason::VerificationFailed, detail)) => {
                self.rejected += 1;
                if detail
                    .as_deref()
                    .is_some_and(|detail| detail.starts_with("fingerprint mismatch:"))
                {
                    self.fingerprint_rejected = true;
                }
                self.last_rejection = detail;
            }
            Some(failure) => {
                self.failed += 1;
                self.last_failure = Some(failure);
            }
            None => self.failed += 1,
        }
    }

    /// Returns the failure the acquisition ends with.
    ///
    /// # Returns
    ///
    /// - Only rejections: `verification-failed` with the last rejection's
    ///   detail, followed by how many copies did not match when more than one.
    /// - Only other failures: the last one's reason and detail, followed by
    ///   how many copies failed when more than one.
    /// - Both: `all-candidates-failed`, with a detail that names both counts
    ///   and the last detail of each.
    /// - Nothing recorded: `all-candidates-failed` without a detail.
    pub(crate) fn outcome(&self) -> (FailureReason, Option<String>) {
        let count_suffix = |detail: Option<&String>, count: usize, what: &str| match detail {
            Some(detail) if count > 1 => Some(format!("{detail} ({count} copies {what})")),
            Some(detail) => Some(detail.clone()),
            None if count > 1 => Some(format!("{count} copies {what}")),
            None => None,
        };
        match (self.rejected, self.failed) {
            (0, 0) => (FailureReason::AllCandidatesFailed, None),
            (rejected, 0) => (
                FailureReason::VerificationFailed,
                count_suffix(
                    self.last_rejection.as_ref(),
                    rejected,
                    "did not match the song",
                ),
            ),
            (0, failed) => {
                let (reason, detail) = self
                    .last_failure
                    .clone()
                    .unwrap_or((FailureReason::AllCandidatesFailed, None));
                (reason, count_suffix(detail.as_ref(), failed, "failed"))
            }
            (rejected, failed) => {
                let rejection = self
                    .last_rejection
                    .as_deref()
                    .map_or_else(String::new, |detail| format!(" (last: {detail})"));
                let failure = match &self.last_failure {
                    Some((_, Some(detail))) => format!(" (last: {detail})"),
                    Some((reason, None)) => format!(" (last: {})", reason.as_str()),
                    None => String::new(),
                };
                (
                    FailureReason::AllCandidatesFailed,
                    Some(format!(
                        "Tried {} copies: {rejected} did not match the song{rejection}; \
                         {failed} failed{failure}.",
                        rejected + failed
                    )),
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a fingerprint rejection of a named song.
    fn mismatch(title: &str) -> Option<(FailureReason, Option<String>)> {
        Some((
            FailureReason::VerificationFailed,
            Some(format!(
                "fingerprint mismatch: identified `{title}` by Sonic Youth"
            )),
        ))
    }

    /// Builds a transfer failure.
    fn transfer(detail: &str) -> Option<(FailureReason, Option<String>)> {
        Some((FailureReason::AllCandidatesFailed, Some(detail.to_owned())))
    }

    #[test]
    fn a_single_rejection_keeps_its_detail() {
        let mut failures = AttemptFailures::default();
        failures.record(mismatch("Teen Age Riot"));
        assert_eq!(
            failures.outcome(),
            (
                FailureReason::VerificationFailed,
                Some("fingerprint mismatch: identified `Teen Age Riot` by Sonic Youth".to_owned())
            )
        );
        assert!(failures.fingerprint_rejected);
    }

    #[test]
    fn several_rejections_say_how_many_did_not_match() {
        let mut failures = AttemptFailures::default();
        for _ in 0..3 {
            failures.record(mismatch("Teen Age Riot"));
        }
        let (reason, detail) = failures.outcome();
        assert_eq!(reason, FailureReason::VerificationFailed);
        assert_eq!(
            detail.as_deref(),
            Some(
                "fingerprint mismatch: identified `Teen Age Riot` by Sonic Youth \
                 (3 copies did not match the song)"
            )
        );
    }

    #[test]
    fn rejections_followed_by_a_transfer_error_name_both() {
        let mut failures = AttemptFailures::default();
        failures.record(mismatch("Teen Age Riot"));
        failures.record(mismatch("Teen Age Riot"));
        failures.record(transfer("Transfer rejected: File not shared."));
        let (reason, detail) = failures.outcome();
        assert_eq!(reason, FailureReason::AllCandidatesFailed);
        assert_eq!(
            detail.as_deref(),
            Some(
                "Tried 3 copies: 2 did not match the song (last: fingerprint mismatch: \
                 identified `Teen Age Riot` by Sonic Youth); 1 failed (last: Transfer \
                 rejected: File not shared.)."
            )
        );
        assert!(
            failures.fingerprint_rejected,
            "a fresh search still follows the quarantining rejections"
        );
    }

    #[test]
    fn transfer_errors_alone_keep_their_reason_and_count() {
        let mut failures = AttemptFailures::default();
        failures.record(transfer("Transfer rejected: File not shared."));
        failures.record(None);
        let (reason, detail) = failures.outcome();
        assert_eq!(reason, FailureReason::AllCandidatesFailed);
        assert_eq!(
            detail.as_deref(),
            Some("Transfer rejected: File not shared. (2 copies failed)")
        );
        assert!(!failures.fingerprint_rejected);
    }
}
