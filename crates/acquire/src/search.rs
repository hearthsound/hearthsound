//! Searching the acquisition instances within their slot and rate budgets.
//!
//! The search stage turns a `searching` acquisition into the ordered list of
//! candidates its download stage should try. It walks the acquisition layer in
//! the order the administrator assigned, skips an instance that does not
//! advertise the `track` granularity, waits for that instance's search slot and,
//! for bulk work, for its hourly token, and then polls the search until it
//! completes, the plugin call deadline passes, or an interactive request already
//! has a candidate it can use.
//!
//! Candidates are scored and ordered here, in the core: a plugin reports raw
//! candidates and never ranks them. When nothing can be tried the acquisition
//! fails through
//! [`AcquisitionOrchestrator::fail_acquisition`](crate::orchestrator::AcquisitionOrchestrator::fail_acquisition),
//! which puts the track into cooldown, so a track nobody can find does not make
//! every client retry hit the backends again. A search that is still running
//! when the acquisition is cancelled is cancelled on the backend instead and
//! ends the stage without a failure.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use hearthsound_config::keys;
use hearthsound_core::providers::{
    AcquisitionContext, AcquisitionProvider, AcquisitionQuery, Candidate, ExternalId, ISRC,
    MB_RELEASE, MB_RELEASE_GROUP, SearchState, UPC, WantedTrack,
};
use hearthsound_core::{
    AcquisitionState, EntityId, EntityKind, FailureReason, Granularity, Layer, Priority,
    ProviderError, QualityTier,
};
use hearthsound_library::Track;
use hearthsound_plugin_host::RegistryInstance;
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::blocklist::BlockedFile;
use crate::error::AcquireError;
use crate::orchestrator::AcquisitionOrchestrator;
use crate::profile::QualityProfile;
use crate::repo::{self, AcquisitionRow};
use crate::score::{MatchOutcome, MatchTarget, candidate_name, score_candidate};
use crate::select::{
    AlbumAttemptPlan, AlbumSelectionRequest, AttemptPlan, CandidateSlot, RequestClass,
    ScoredCandidate, SelectionRequest, select_album_candidates, select_candidates,
};

/// What one search produced.
pub(crate) enum SearchOutcome {
    /// Candidates to try, best first, and the instances that were searched in
    /// layer order, so an attempt's `instance_index` addresses
    /// [`SearchOutcome::Planned::instances`].
    Planned {
        /// The instances that were searched, in layer order.
        instances: Vec<Arc<RegistryInstance>>,
        /// The candidates to try, best first.
        plan: AttemptPlan,
    },
    /// Album candidates to try, best first, with the album's tracks in playing
    /// order so a mapping's `track_index` addresses them.
    AlbumPlanned {
        /// The instances that were searched, in layer order.
        instances: Vec<Arc<RegistryInstance>>,
        /// The candidates to try, best first.
        plan: AlbumAttemptPlan,
        /// The album's tracks, in playing order.
        tracks: Vec<Track>,
    },
    /// The acquisition layer serves no instance, so nothing could be searched
    /// and the acquisition has to wait for a source.
    AwaitingSource,
    /// Nothing could be tried and the acquisition was failed.
    Failed(FailureReason),
    /// Nothing could be tried, but a fast-start session can keep the file it
    /// already downloaded. The text says what the search found, in plain
    /// words, for the failure detail if the fast-start file does not arrive.
    Hopeless(FailureReason, String),
    /// The acquisition was cancelled while the search ran, so the backend
    /// searches were abandoned and the ledger row already says `cancelled`.
    Cancelled,
}

/// What a fast-start search found.
pub(crate) struct FastSearch {
    /// The candidates to try, best first; empty when none passed selection.
    pub(crate) candidates: Vec<ScoredCandidate>,
    /// What the search found, in plain words, for a failure detail.
    pub(crate) summary: String,
    /// Whether the instance could not be searched at all, as opposed to
    /// answering without a usable candidate.
    pub(crate) backend_failed: bool,
}

impl AcquisitionOrchestrator {
    /// Runs the search stage of one acquisition.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row, in `searching`.
    ///
    /// # Returns
    ///
    /// The plan to download, the reason the acquisition was failed, or
    /// [`SearchOutcome::AwaitingSource`] when the acquisition layer serves no
    /// instance. A failure is recorded before it is returned: the row is
    /// `failed`, the track is `unavailable` until the cooldown elapses, and both
    /// events have been published.
    ///
    /// # Errors
    ///
    /// Returns the library, settings or database error that stopped the search.
    /// A plugin that cannot be reached is not an error: it is remembered as a
    /// failed instance and reported as `backend-unavailable` when no candidate
    /// comes out of the whole layer.
    pub(crate) async fn search(&self, row: &AcquisitionRow) -> Result<SearchOutcome, AcquireError> {
        self.run_search(row, true).await
    }

    /// Runs the track search stage and reports an empty result without failing.
    ///
    /// This is what a caller that has already decided what an empty search means
    /// uses, for example the second search after every candidate failed
    /// fingerprint verification.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row, in `searching`.
    ///
    /// # Returns
    ///
    /// The same outcomes as [`AcquisitionOrchestrator::search`], except that an
    /// empty plan is only reported as [`SearchOutcome::Failed`].
    ///
    /// # Errors
    ///
    /// Returns the library, settings or database error that stopped the search.
    pub(crate) async fn search_without_failing(
        &self,
        row: &AcquisitionRow,
    ) -> Result<SearchOutcome, AcquireError> {
        self.run_search(row, false).await
    }

    /// Runs one track search and decides whether an empty plan fails the job.
    ///
    /// # Parameters
    ///
    /// - `row`: the acquisition's ledger row, in `searching`.
    /// - `fail_when_empty`: whether an empty plan marks the acquisition failed.
    ///
    /// # Returns
    ///
    /// The plan, the reason nothing came out of the layer, or the cancellation.
    ///
    /// # Errors
    ///
    /// Returns the library, settings or database error that stopped the search.
    async fn run_search(
        &self,
        row: &AcquisitionRow,
        fail_when_empty: bool,
    ) -> Result<SearchOutcome, AcquireError> {
        let track_id = row
            .track_id
            .ok_or(AcquireError::UnknownAcquisition(row.id))?;
        let snapshot = self.settings().current();
        let profile = QualityProfile::builtin(&snapshot.get(keys::ACQUISITION_QUALITY_PROFILE)?)
            .unwrap_or_default();
        let (selection, query, poll_interval) = self
            .track_search_inputs(track_id, row.priority, profile)
            .await?;

        // With no instance there is nothing to ask, and failing would cool the
        // track down over a configuration that is about to change.
        if !self.has_acquisition_source() {
            tracing::info!(
                acquisition = %row.id,
                "a search found no acquisition source; waiting for one"
            );
            return Ok(SearchOutcome::AwaitingSource);
        }
        let mut run = LayerSearch {
            orchestrator: self,
            context: AcquisitionContext::new(self.staging_dir(row.id)),
            query,
            granularity: Granularity::Track,
            selection,
            album_tracks: Vec::new(),
            poll_interval,
            instances: Vec::new(),
            slots: Vec::new(),
            reported: HashSet::new(),
            excluded: HashSet::new(),
            backend_failed: false,
            cancelled: false,
            stop: self.stop_signal(row.id),
        };
        for instance in self.registry().layers(Layer::Acquisition) {
            if self.fast_start_instance(row.id) == Some(instance.id()) {
                tracing::debug!(
                    acquisition = %row.id,
                    instance = instance.slug().as_str(),
                    "skipped the fast-start instance in the quality search"
                );
                continue;
            }
            run.run_instance(&instance).await;
            if run.cancelled {
                break;
            }
            // A user is waiting: a usable candidate from one instance is
            // enough, and the rest of the layer is not worth the wait. Bulk
            // work searches every instance to maximize the choice of quality.
            if run.interactive() && run.has_usable_candidate() {
                break;
            }
        }

        if run.cancelled {
            tracing::info!(acquisition = %row.id, "abandoned the search of a cancelled acquisition");
            return Ok(SearchOutcome::Cancelled);
        }

        let plan = run.plan();
        if plan.is_empty() {
            let reason = if run.backend_failed {
                FailureReason::BackendUnavailable
            } else {
                plan.failure().unwrap_or(FailureReason::NoCandidates)
            };
            let summary = run.summary();
            if fail_when_empty && self.fast_start_can_take_over(row.id) {
                return Ok(SearchOutcome::Hopeless(reason, summary));
            }
            if fail_when_empty {
                self.fail_acquisition(row.id, reason, Some(&summary))
                    .await?;
            } else {
                tracing::info!(
                    acquisition = %row.id,
                    reason = reason.as_str(),
                    summary = summary.as_str(),
                    "a search found no candidate"
                );
            }
            return Ok(SearchOutcome::Failed(reason));
        }

        self.log_search_result(row.id, &plan).await?;
        tracing::info!(
            acquisition = %row.id,
            track = %track_id,
            candidates = plan.len(),
            "the search selected candidates"
        );
        let SearchPlan::Track(plan) = plan else {
            // A track run only ever builds a track plan.
            return Err(AcquireError::UnknownAcquisition(row.id));
        };
        Ok(SearchOutcome::Planned {
            instances: run.instances,
            plan,
        })
    }

    /// Builds the search inputs of one track acquisition with a profile.
    ///
    /// # Parameters
    ///
    /// - `track_id`: the track being acquired.
    /// - `priority`: the acquisition's priority, which decides the selection
    ///   rules.
    /// - `profile`: the quality profile candidates are judged by.
    ///
    /// # Returns
    ///
    /// The selection request, the provider query and the poll interval.
    ///
    /// # Errors
    ///
    /// Returns the library, settings or database error that stopped the
    /// read.
    async fn track_search_inputs(
        &self,
        track_id: EntityId,
        priority: Priority,
        profile: QualityProfile,
    ) -> Result<(Selection, AcquisitionQuery, Duration), AcquireError> {
        let track = self
            .library()
            .get_track(track_id)
            .await?
            .ok_or(AcquireError::UnknownTrack(track_id))?;
        let artists = self
            .library()
            .list_track_artists(track_id)
            .await?
            .into_iter()
            .map(|artist| artist.name)
            .collect::<Vec<_>>();
        let album = match track.album_id {
            Some(album_id) => self.library().get_album(album_id).await?,
            None => None,
        };
        let album_artist = match album.as_ref() {
            Some(album) => match album.display_artist.clone() {
                Some(name) => Some(name),
                // A release without a display artist is credited to its album
                // artists; the first one is the one the search names.
                None => match track.album_id {
                    Some(album_id) => self
                        .library()
                        .list_album_artists(album_id)
                        .await?
                        .into_iter()
                        .next()
                        .map(|artist| artist.name),
                    None => None,
                },
            },
            None => None,
        };
        let wanted = wanted_track(
            &track,
            &artists,
            &self.stored_ids(EntityKind::Track, track_id).await?,
        );

        let snapshot = self.settings().current();
        let selection = Selection::Track(SelectionRequest {
            class: RequestClass::from_priority(priority),
            target: MatchTarget::from_track(
                &wanted,
                album.as_ref().map(|album| album.title.as_str()),
            ),
            profile: profile.clone(),
            min_match_score: snapshot.get(keys::ACQUISITION_MIN_MATCH_SCORE)?,
            interactive_eta_target: Duration::from_secs(
                snapshot
                    .get(keys::ACQUISITION_INTERACTIVE_ETA_TARGET_SECS)?
                    .max(0) as u64,
            ),
            max_candidates: snapshot.get(keys::ACQUISITION_MAX_CANDIDATES)?.max(0) as usize,
            accept_exact_names: false,
        });
        let poll_interval = Duration::from_millis(
            snapshot
                .get(keys::ACQUISITION_SEARCH_POLL_INTERVAL_MS)?
                .max(0) as u64,
        );
        let query = AcquisitionQuery {
            granularity: Granularity::Track,
            album: album.as_ref().map(|album| album.title.clone()),
            album_artist,
            year: album
                .as_ref()
                .and_then(|album| album.year)
                .and_then(|year| u16::try_from(year).ok()),
            tracks: vec![wanted],
            preferred_formats: preferred_formats(&profile),
        };
        Ok((selection, query, poll_interval))
    }

    /// Searches only the fast-start instance for one track.
    ///
    /// This uses the fast-start profile, so a lossy candidate that can be
    /// played quickly wins over a lossless one, and it does not log a search
    /// result to an acquisition's row. The search is polled every
    /// [`FAST_START_POLL`](crate::fast_start::FAST_START_POLL), because a
    /// listener is waiting for its first candidate.
    ///
    /// # Parameters
    ///
    /// - `track_id`: the track to search for.
    /// - `instance`: the fast-start instance to ask.
    /// - `context`: the fast-start job's context.
    /// - `excluded`: source keys and file names of candidates the session
    ///   already tried, which the search drops like quarantined files.
    /// - `stop`: the signal that cancels the search.
    ///
    /// # Returns
    ///
    /// The candidates in the order to try them, best first; empty when the
    /// search found nothing or was cancelled.
    ///
    /// # Errors
    ///
    /// Returns the library, settings or database error that stopped the
    /// search.
    pub(crate) async fn search_fast_start(
        &self,
        track_id: EntityId,
        instance: &Arc<RegistryInstance>,
        context: &AcquisitionContext,
        excluded: &HashSet<BlockedFile>,
        stop: Arc<Notify>,
    ) -> Result<FastSearch, AcquireError> {
        let profile = QualityProfile::fast_start();
        let (selection, query, _) = self
            .track_search_inputs(track_id, Priority::Play, profile.clone())
            .await?;
        let mut selection = selection;
        if let Selection::Track(request) = &mut selection {
            request.class = RequestClass::Interactive;
            request.profile = profile;
            // The fast-start file only stands in until the lossless one
            // arrives, so another edit of the same song is accepted.
            request.accept_exact_names = true;
        }
        let mut run = LayerSearch {
            orchestrator: self,
            context: context.clone(),
            query,
            granularity: Granularity::Track,
            selection,
            album_tracks: Vec::new(),
            poll_interval: crate::fast_start::FAST_START_POLL,
            instances: Vec::new(),
            slots: Vec::new(),
            reported: HashSet::new(),
            excluded: excluded.clone(),
            backend_failed: false,
            cancelled: false,
            stop,
        };
        run.run_instance(instance).await;
        if run.cancelled {
            return Ok(FastSearch {
                candidates: Vec::new(),
                summary: String::new(),
                backend_failed: false,
            });
        }
        let candidates = match run.plan() {
            SearchPlan::Track(plan) => plan.attempts,
            SearchPlan::Album(_) => Vec::new(),
        };
        let summary = if candidates.is_empty() {
            run.summary()
        } else {
            String::new()
        };
        Ok(FastSearch {
            candidates,
            summary,
            backend_failed: run.backend_failed,
        })
    }

    /// Runs the search stage of an album-granular acquisition.
    ///
    /// The query asks the instances for the whole album: every album track is a
    /// wanted track, and each wanted track also carries the album-level ids the
    /// server knows - the MusicBrainz release group and release and the UPC - so
    /// a provider that looks albums up by release group can.
    ///
    /// # Parameters
    ///
    /// - `row`: the album acquisition's ledger row, in `searching`.
    ///
    /// # Returns
    ///
    /// The album plan to download, the reason nothing could be tried, the
    /// cancellation, or [`SearchOutcome::AwaitingSource`] when the acquisition
    /// layer serves no instance. Unlike a track search, an empty plan does not
    /// fail the acquisition here: the caller falls back to one acquisition per
    /// track.
    ///
    /// # Errors
    ///
    /// Returns the library, settings or database error that stopped the search.
    pub(crate) async fn search_album(
        &self,
        row: &AcquisitionRow,
    ) -> Result<SearchOutcome, AcquireError> {
        let album_id = row
            .album_id
            .ok_or(AcquireError::UnknownAcquisition(row.id))?;
        let album = self.library().get_album(album_id).await?;
        let album_ids = self.stored_ids(EntityKind::Album, album_id).await?;
        let tracks = self.library().list_tracks_for_album(album_id).await?;
        if tracks.is_empty() {
            return Err(AcquireError::UnknownAlbum(album_id));
        }
        let album_artist = match album.as_ref() {
            Some(album) => match album.display_artist.clone() {
                Some(name) => Some(name),
                None => self
                    .library()
                    .list_album_artists(album_id)
                    .await?
                    .into_iter()
                    .next()
                    .map(|artist| artist.name),
            },
            None => None,
        };
        let mut wanted = Vec::with_capacity(tracks.len());
        for track in &tracks {
            let artists = self
                .library()
                .list_track_artists(track.id)
                .await?
                .into_iter()
                .map(|artist| artist.name)
                .collect::<Vec<_>>();
            let mut wanted_track = wanted_track(
                track,
                &artists,
                &self.stored_ids(EntityKind::Track, track.id).await?,
            );
            if album.is_some() {
                wanted_track.ids.extend(album_external_ids(&album_ids));
            }
            wanted.push(wanted_track);
        }

        let snapshot = self.settings().current();
        let profile = QualityProfile::builtin(&snapshot.get(keys::ACQUISITION_QUALITY_PROFILE)?)
            .unwrap_or_default();
        let mut request = AlbumSelectionRequest::new(
            RequestClass::from_priority(row.priority),
            profile.clone(),
            album.as_ref().map(|album| album.title.clone()),
        );
        request.min_match_score = snapshot.get(keys::ACQUISITION_MIN_MATCH_SCORE)?;
        request.interactive_eta_target = Duration::from_secs(
            snapshot
                .get(keys::ACQUISITION_INTERACTIVE_ETA_TARGET_SECS)?
                .max(0) as u64,
        );
        request.max_candidates = snapshot.get(keys::ACQUISITION_MAX_CANDIDATES)?.max(0) as usize;
        let poll_interval = Duration::from_millis(
            snapshot
                .get(keys::ACQUISITION_SEARCH_POLL_INTERVAL_MS)?
                .max(0) as u64,
        );
        let query = AcquisitionQuery {
            granularity: Granularity::Album,
            album: album.as_ref().map(|album| album.title.clone()),
            album_artist,
            year: album
                .as_ref()
                .and_then(|album| album.year)
                .and_then(|year| u16::try_from(year).ok()),
            tracks: wanted,
            preferred_formats: preferred_formats(&profile),
        };

        if !self.has_acquisition_source() {
            tracing::info!(
                acquisition = %row.id,
                "an album search found no acquisition source; waiting for one"
            );
            return Ok(SearchOutcome::AwaitingSource);
        }
        let mut run = LayerSearch {
            orchestrator: self,
            context: AcquisitionContext::new(self.staging_dir(row.id)),
            query,
            granularity: Granularity::Album,
            selection: Selection::Album(Box::new(request)),
            album_tracks: tracks,
            poll_interval,
            instances: Vec::new(),
            slots: Vec::new(),
            reported: HashSet::new(),
            excluded: HashSet::new(),
            backend_failed: false,
            cancelled: false,
            stop: self.stop_signal(row.id),
        };
        for instance in self.registry().layers(Layer::Acquisition) {
            run.run_instance(&instance).await;
            if run.cancelled {
                break;
            }
            if run.interactive() && run.has_usable_candidate() {
                break;
            }
        }

        if run.cancelled {
            tracing::info!(acquisition = %row.id, "abandoned the album search of a cancelled acquisition");
            return Ok(SearchOutcome::Cancelled);
        }

        let plan = run.plan();
        if plan.is_empty() {
            let reason = if run.backend_failed {
                FailureReason::BackendUnavailable
            } else {
                plan.failure().unwrap_or(FailureReason::NoCandidates)
            };
            return Ok(SearchOutcome::Failed(reason));
        }

        self.log_search_result(row.id, &plan).await?;
        tracing::info!(
            acquisition = %row.id,
            album = %album_id,
            candidates = plan.len(),
            "the album search selected candidates"
        );
        let SearchPlan::Album(plan) = plan else {
            // An album run only ever builds an album plan.
            return Err(AcquireError::UnknownAlbum(album_id));
        };
        Ok(SearchOutcome::AlbumPlanned {
            instances: run.instances,
            plan,
            tracks: run.album_tracks,
        })
    }

    /// Appends the search result to the acquisition's log.
    ///
    /// # Parameters
    ///
    /// - `id`: the acquisition the search belongs to.
    /// - `plan`: the candidates that were selected.
    ///
    /// # Errors
    ///
    /// Returns the database error when the log entry cannot be written.
    async fn log_search_result(
        &self,
        id: uuid::Uuid,
        plan: &SearchPlan,
    ) -> Result<(), AcquireError> {
        let best = match plan {
            SearchPlan::Track(plan) => plan
                .attempts
                .first()
                .map(|attempt| candidate_name(&attempt.candidate)),
            SearchPlan::Album(plan) => plan
                .attempts
                .first()
                .map(|attempt| candidate_name(&attempt.candidate)),
        }
        .unwrap_or_default();
        let message = format!(
            "the search selected {} candidate(s); the best is `{best}`",
            plan.len()
        );
        let mut tx = self.database().writer().begin().await?;
        repo::write_log(
            &mut tx,
            id,
            AcquisitionState::Searching,
            Some(message.as_str()),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
}

/// One run over the acquisition layer.
///
/// The run holds everything the instances share: the query, the selection
/// thresholds, the job context, the instances that were searched, and the
/// candidates accumulated so far. A track run and an album run differ only in
/// the granularity they ask for and in the rules that turn the candidates into
/// a plan.
struct LayerSearch<'a> {
    /// The orchestrator, for the instance budgets.
    orchestrator: &'a AcquisitionOrchestrator,
    /// The job context, which names the staging root.
    context: AcquisitionContext,
    /// The search text and the wanted tracks.
    query: AcquisitionQuery,
    /// The granularity the instances have to advertise.
    granularity: Granularity,
    /// The thresholds and the profile the candidates are judged by.
    selection: Selection,
    /// The album's tracks, in playing order; empty for a track run.
    album_tracks: Vec<Track>,
    /// How long to wait between two polls of a running search
    /// (`acquisition.search_poll_interval_ms`).
    poll_interval: Duration,
    /// The instances that were searched, in layer order.
    instances: Vec<Arc<RegistryInstance>>,
    /// The candidates accumulated so far.
    slots: Vec<CandidateSlot>,
    /// The instance index and token of every candidate an instance has
    /// reported, so a poll that repeats earlier candidates adds nothing.
    reported: HashSet<(usize, String)>,
    /// Source keys and file names this run drops on top of the quarantined
    /// ones: the candidates a fast-start session already tried.
    excluded: HashSet<BlockedFile>,
    /// Whether an instance could not be searched at all.
    backend_failed: bool,
    /// Whether the acquisition was cancelled, which ends the run.
    cancelled: bool,
    /// Wakes the run when the acquisition is cancelled.
    stop: Arc<Notify>,
}

/// Which selection rules a layer search applies.
enum Selection {
    /// One wanted track.
    Track(SelectionRequest),
    /// A whole album.
    Album(Box<AlbumSelectionRequest>),
}

/// The plan a layer search produced.
enum SearchPlan {
    /// The track candidates to try.
    Track(AttemptPlan),
    /// The album candidates to try.
    Album(AlbumAttemptPlan),
}

impl SearchPlan {
    /// Returns whether the plan has nothing to try.
    fn is_empty(&self) -> bool {
        match self {
            SearchPlan::Track(plan) => plan.attempts.is_empty(),
            SearchPlan::Album(plan) => plan.attempts.is_empty(),
        }
    }

    /// Returns why the plan has nothing to try.
    fn failure(&self) -> Option<FailureReason> {
        match self {
            SearchPlan::Track(plan) => plan.failure,
            SearchPlan::Album(plan) => plan.failure,
        }
    }

    /// Returns the number of candidates the plan holds.
    fn len(&self) -> usize {
        match self {
            SearchPlan::Track(plan) => plan.attempts.len(),
            SearchPlan::Album(plan) => plan.attempts.len(),
        }
    }
}

impl LayerSearch<'_> {
    /// Returns the plan the accumulated candidates produce.
    fn plan(&self) -> SearchPlan {
        match &self.selection {
            Selection::Track(request) => {
                SearchPlan::Track(select_candidates(request, self.slots.clone()))
            }
            Selection::Album(request) => SearchPlan::Album(select_album_candidates(
                request,
                &self.query.tracks,
                self.slots.clone(),
            )),
        }
    }

    /// Describes, in plain words, what each searched instance offered.
    ///
    /// A search that ends without a candidate to try records this as the
    /// failure detail, so the listener learns where the server looked and how
    /// close the nearest result came. An instance with results whose best
    /// match was good enough was held back by the quality profile or by an
    /// earlier failed copy, and says so.
    ///
    /// # Returns
    ///
    /// One sentence, such as
    /// `Searched yt-dlp: found 5, none close enough (closest: "A - B", 72% alike).`
    fn summary(&self) -> String {
        if self.instances.is_empty() {
            return "No source could be searched.".to_owned();
        }
        let request = match &self.selection {
            Selection::Track(request) => Some(request),
            Selection::Album(_) => None,
        };
        let parts: Vec<String> = self
            .instances
            .iter()
            .enumerate()
            .map(|(index, instance)| {
                let name = instance.manifest().name.as_str();
                let offered: Vec<&Candidate> = self
                    .slots
                    .iter()
                    .filter(|slot| slot.instance_index == index)
                    .map(|slot| &slot.candidate)
                    .collect();
                let count = offered.len();
                if count == 0 {
                    return format!("{name}: found nothing");
                }
                let Some(request) = request else {
                    return format!("{name}: found {count}, none usable");
                };
                let closest = offered
                    .iter()
                    .filter_map(
                        |candidate| match score_candidate(&request.target, candidate) {
                            MatchOutcome::Matched(score) => Some((score.total, *candidate)),
                            MatchOutcome::DurationMismatch => None,
                        },
                    )
                    .max_by(|left, right| left.0.total_cmp(&right.0));
                match closest {
                    None => format!("{name}: found {count}, none of the right length"),
                    Some((total, candidate)) if total >= request.min_match_score => format!(
                        "{name}: found {count}, but the best match, \"{}\", was ruled out by \
                         the quality profile or an earlier failed copy",
                        shown_name(candidate)
                    ),
                    Some((total, candidate)) => format!(
                        "{name}: found {count}, none close enough (closest: \"{}\", {:.0}% \
                         alike)",
                        shown_name(candidate),
                        // Rounded down, so a near miss never reads as the
                        // threshold it missed.
                        (total * 100.0).floor()
                    ),
                }
            })
            .collect();
        format!("Searched {}.", parts.join("; "))
    }

    /// Returns whether the run serves an interactive request.
    fn interactive(&self) -> bool {
        match &self.selection {
            Selection::Track(request) => request.class.is_interactive(),
            Selection::Album(request) => request.class.is_interactive(),
        }
    }

    /// Returns whether a usable candidate has been found.
    ///
    /// This runs after every poll, so the selection here stays quiet; the
    /// final [`LayerSearch::plan`] logs what it dropped.
    fn has_usable_candidate(&self) -> bool {
        match &self.selection {
            Selection::Track(request) => {
                !crate::select::select_candidates_quietly(request, self.slots.clone())
                    .attempts
                    .is_empty()
            }
            Selection::Album(_) => !self.plan().is_empty(),
        }
    }

    /// Searches one instance of the layer, if it can search the granularity.
    ///
    /// An instance that does not advertise the run's granularity is skipped.
    /// Bulk work waits for the instance's hourly token before it takes a search
    /// slot, so a throttled search can never block an interactive one that is
    /// waiting for the same slot.
    ///
    /// # Parameters
    ///
    /// - `instance`: the instance to search.
    async fn run_instance(&mut self, instance: &Arc<RegistryInstance>) {
        if self.cancelled {
            return;
        }
        let Some(provider) = instance.acquisition().cloned() else {
            return;
        };
        match provider.get_capabilities(&self.context).await {
            Ok(capabilities) => {
                if !capabilities.granularities.contains(&self.granularity) {
                    tracing::debug!(
                        instance = instance.slug().as_str(),
                        granularity = self.granularity.as_str(),
                        "skipped an instance that cannot search this granularity"
                    );
                    return;
                }
            }
            Err(error) => {
                tracing::warn!(
                    instance = instance.slug().as_str(),
                    %error,
                    "an acquisition instance could not report its capabilities"
                );
                self.backend_failed = true;
                return;
            }
        }

        let budget = self.orchestrator.search_budgets().search_budget(instance);
        if !self.interactive() {
            budget.hourly.until_ready().await;
        }
        let Ok(_search_slot) = Arc::clone(&budget.searches).acquire_owned().await else {
            // The semaphore is never closed; this arm exists so a closed budget
            // cannot panic the pipeline.
            self.backend_failed = true;
            return;
        };

        let index = self.instances.len();
        let mut blocked = self.orchestrator.blocked_files(instance.id()).await;
        blocked.extend(self.excluded.iter().cloned());
        self.instances.push(Arc::clone(instance));
        match self
            .poll(provider.as_ref(), instance, index, &blocked)
            .await
        {
            Ok(()) => {}
            Err(failure) => {
                if failure {
                    self.backend_failed = true;
                }
            }
        }
    }

    /// Starts and polls one instance's search.
    ///
    /// # Parameters
    ///
    /// - `provider`: the instance's acquisition provider.
    /// - `instance`: the instance, for its manifest and its slug in logs.
    /// - `index`: the position of the instance in the searched list.
    /// - `blocked`: the source keys and file names the instance may not offer
    ///   again.
    ///
    /// # Returns
    ///
    /// `Ok(())` when the instance answered, whether or not it found anything.
    /// `Err(true)` when the instance could not be searched at all, and
    /// `Err(false)` when the search was abandoned after it had started, which is
    /// a normal end: the deadline passed, or the token was lost.
    async fn poll(
        &mut self,
        provider: &dyn AcquisitionProvider,
        instance: &RegistryInstance,
        index: usize,
        blocked: &HashSet<BlockedFile>,
    ) -> Result<(), bool> {
        let deadline = Instant::now()
            + Duration::from_millis(u64::from(instance.manifest().resources.call_timeout_ms));
        let token = match provider.start_search(&self.context, &self.query).await {
            Ok(token) => token,
            Err(error) => {
                tracing::warn!(
                    instance = instance.slug().as_str(),
                    %error,
                    "an acquisition instance could not start a search"
                );
                return Err(true);
            }
        };

        let stop = Arc::clone(&self.stop);
        loop {
            match provider.poll_search(&self.context, &token).await {
                Ok(SearchState::Running(candidates)) => {
                    self.accumulate(index, candidates, blocked);
                }
                Ok(SearchState::Complete(candidates)) => {
                    self.accumulate(index, candidates, blocked);
                    return Ok(());
                }
                Err(ProviderError::NotFound) => {
                    tracing::warn!(
                        instance = instance.slug().as_str(),
                        "the backend lost the search token"
                    );
                    return Err(false);
                }
                Err(error) => {
                    tracing::warn!(
                        instance = instance.slug().as_str(),
                        %error,
                        "polling a search failed"
                    );
                    provider.cancel_search(&self.context, &token).await;
                    return Err(true);
                }
            }

            // A user is waiting: as soon as the candidates collected so far
            // contain one this request would download, the rest of this
            // instance's search is not worth the wait.
            if self.interactive() && self.has_usable_candidate() {
                provider.cancel_search(&self.context, &token).await;
                return Ok(());
            }

            if Instant::now() + self.poll_interval >= deadline {
                tracing::warn!(
                    instance = instance.slug().as_str(),
                    "the search deadline passed"
                );
                provider.cancel_search(&self.context, &token).await;
                return Ok(());
            }
            tokio::select! {
                () = tokio::time::sleep(self.poll_interval) => {}
                () = stop.notified() => {
                    // The acquisition was cancelled: the search is no longer
                    // wanted, and the backend should hear about it.
                    provider.cancel_search(&self.context, &token).await;
                    self.cancelled = true;
                    return Ok(());
                }
            }
        }
    }

    /// Appends one poll's new candidates to the accumulator.
    ///
    /// A poll may report the candidates an earlier poll already returned - a
    /// backend that answers with everything found so far does - so a candidate
    /// whose token the instance has reported before is skipped. A candidate
    /// file whose source and file name are quarantined is dropped before the
    /// candidate is scored, and a candidate whose files are all dropped is not
    /// accumulated at all: the backend offered nothing this server may
    /// download.
    ///
    /// # Parameters
    ///
    /// - `index`: the position of the instance that reported the candidates.
    /// - `candidates`: the candidates the poll returned.
    /// - `blocked`: the source keys and file names that are quarantined.
    fn accumulate(
        &mut self,
        index: usize,
        candidates: Vec<Candidate>,
        blocked: &HashSet<BlockedFile>,
    ) {
        for mut candidate in candidates {
            if !self.reported.insert((index, candidate.token.clone())) {
                continue;
            }
            if !blocked.is_empty() {
                let source_key = candidate.source.key.clone();
                let offered = candidate.files.len();
                candidate
                    .files
                    .retain(|file| !blocked.contains(&(source_key.clone(), file.name.clone())));
                if offered > 0 && candidate.files.is_empty() {
                    tracing::info!(
                        source = candidate.source.key.as_str(),
                        candidate = candidate_name(&candidate),
                        "dropped a candidate whose every file is quarantined"
                    );
                    continue;
                }
            }
            let candidate_index = self
                .slots
                .iter()
                .filter(|slot| slot.instance_index == index)
                .count();
            self.slots
                .push(CandidateSlot::new(index, candidate_index, candidate));
        }
    }
}

/// The wanted track the query and the scoring target are built from.
///
/// The identifiers come from `external_ids`, so the recording's ISRC and its
/// canonical ids are whatever the server has stored for the row.
///
/// # Parameters
///
/// - `track`: the library track being acquired.
/// - `artists`: the credited artist names, in credit order.
/// - `ids`: the identifiers stored for the track.
fn wanted_track(track: &Track, artists: &[String], ids: &[ExternalId]) -> WantedTrack {
    WantedTrack {
        title: track.title.clone(),
        artists: artists.to_vec(),
        track_number: track
            .track_number
            .and_then(|value| u16::try_from(value).ok()),
        disc_number: track
            .disc_number
            .and_then(|value| u16::try_from(value).ok()),
        duration_ms: track
            .duration_ms
            .and_then(|value| u32::try_from(value).ok()),
        isrc: isrc_of(ids),
        ids: ids
            .iter()
            .filter(|id| id.namespace != ISRC)
            .cloned()
            .collect(),
    }
}

/// Returns a track's ISRC from its stored identifiers.
///
/// # Parameters
///
/// - `ids`: the identifiers stored for the track.
///
/// # Returns
///
/// The ISRC, when one is stored.
fn isrc_of(ids: &[ExternalId]) -> Option<String> {
    ids.iter()
        .find(|id| id.namespace == ISRC)
        .map(|id| id.value.clone())
}

/// The file extensions a quality profile prefers, best first.
///
/// The profile orders tiers, not formats, so each tier contributes the
/// extensions its formats are stored as, in the order the profile prefers the
/// tiers and with the first occurrence winning. A search passes these to the
/// provider, which may use them to widen or narrow its query.
///
/// # Parameters
///
/// - `profile`: the server-wide quality profile.
///
/// # Returns
///
/// The extension names, without a leading dot, best first.
///
/// # Examples
///
/// ```
/// use hearthsound_acquire::profile::QualityProfile;
/// use hearthsound_acquire::search::preferred_formats;
///
/// let formats = preferred_formats(&QualityProfile::lossless_preferred());
/// assert_eq!(formats.first().map(String::as_str), Some("flac"));
/// assert!(formats.contains(&"mp3".to_owned()));
/// ```
pub fn preferred_formats(profile: &QualityProfile) -> Vec<String> {
    let mut formats: Vec<String> = Vec::new();
    for tier in &profile.order {
        for format in formats_for(*tier) {
            if !formats.iter().any(|known| known == format) {
                formats.push((*format).to_owned());
            }
        }
    }
    formats
}

/// The album-level ids an album search repeats on every wanted track.
///
/// A track's own ids name the recording; an album folder is looked up by its
/// release, so the release group, the release and the UPC the album's
/// `external_ids` rows hold are carried on each wanted track.
///
/// # Parameters
///
/// - `ids`: the identifiers stored for the album.
///
/// # Returns
///
/// The album-level ids, in a fixed order, with the namespaces an acquisition
/// query does not use left out.
fn album_external_ids(ids: &[ExternalId]) -> Vec<ExternalId> {
    let mut picked = Vec::new();
    for namespace in [MB_RELEASE_GROUP, MB_RELEASE, UPC] {
        for id in ids.iter().filter(|id| id.namespace == namespace) {
            picked.push(id.clone());
        }
    }
    picked
}

/// The canonical extensions of one quality tier.
///
/// # Parameters
///
/// - `tier`: the tier whose formats are wanted.
fn formats_for(tier: QualityTier) -> &'static [&'static str] {
    match tier {
        QualityTier::Lossless | QualityTier::LosslessHires => {
            &["flac", "alac", "wav", "aiff", "wv"]
        }
        QualityTier::LossyHigh | QualityTier::LossyMid | QualityTier::LossyLow => {
            &["mp3", "m4a", "opus", "ogg"]
        }
    }
}

/// Returns the name a listener recognizes a candidate by: its title, or its
/// path or file name when it has none.
fn shown_name(candidate: &Candidate) -> &str {
    if candidate.title.trim().is_empty() {
        candidate_name(candidate)
    } else {
        candidate.title.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds one stored identifier.
    ///
    /// # Parameters
    ///
    /// - `namespace`: the identifier's namespace.
    /// - `value`: the identifier's value.
    fn id(namespace: &str, value: &str) -> ExternalId {
        ExternalId {
            namespace: namespace.to_owned(),
            value: value.to_owned(),
        }
    }

    #[test]
    fn an_album_search_carries_the_album_level_ids() {
        let stored = [
            id("mb-release", "release-1"),
            id("mb-artist", "artist-1"),
            id("upc", "upc-1"),
            id("mb-release-group", "group-1"),
        ];
        assert_eq!(
            album_external_ids(&stored),
            [
                id("mb-release-group", "group-1"),
                id("mb-release", "release-1"),
                id("upc", "upc-1"),
            ]
        );
    }

    #[test]
    fn an_album_without_ids_contributes_none() {
        assert!(album_external_ids(&[]).is_empty());
        assert!(album_external_ids(&[id("mb-artist", "artist-1")]).is_empty());
    }

    #[test]
    fn a_track_carries_its_isrc_and_its_canonical_ids() {
        let stored = [id(ISRC, "USRC17607839"), id("mb-recording", "recording-1")];
        assert_eq!(isrc_of(&stored).as_deref(), Some("USRC17607839"));
        assert_eq!(
            stored
                .iter()
                .filter(|id| id.namespace != ISRC)
                .cloned()
                .collect::<Vec<_>>(),
            [id("mb-recording", "recording-1")]
        );
        assert_eq!(isrc_of(&[]), None);
    }
}
