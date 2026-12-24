//! Automatic quality upgrades.
//!
//! A quality upgrade is an acquisition at priority `upgrade` that targets a
//! stored track whose preferred file sits below the configured quality
//! profile's cutoff. The pass walks the stored tracks in rotation order and
//! admits at most `upgrades.max_per_run` outstanding upgrades at a time.
//!
//! Admission never touches the track's availability: the old file keeps
//! streaming while the replacement downloads. The replacement itself happens
//! at import time (see [`crate::import`]), where the new file takes over the
//! track id.

use std::collections::HashMap;
use std::path::PathBuf;

use hearthsound_config::keys;
use hearthsound_core::{
    AcquisitionState, Availability, EntityId, Granularity, Priority, QualityTier, StorageClass,
    new_uuid_v7,
};
use hearthsound_library::model::MediaFile;
use hearthsound_library::{LibraryError, media_files, tracks};

use crate::error::AcquireError;
use crate::import::{VerifiedFile, quality_tier_of};
use crate::orchestrator::{AcquisitionHandle, AcquisitionOrchestrator, AcquisitionProgress};
use crate::profile::{QualityProfile, media_file_tier, quality_rank};
use crate::repo::{self, NewAcquisition};
use crate::save_folder::SaveTarget;

/// The `acquisitions.reason` literal of a quality upgrade.
pub const UPGRADE_REASON: &str = "upgrade";

/// How many candidate rows are read from the ledger per page.
const CANDIDATE_PAGE: i64 = 200;

/// The result of asking the orchestrator to upgrade one track.
pub enum UpgradeOutcome {
    /// The upgrade was admitted as a new acquisition.
    Started(AcquisitionHandle),
    /// The track already has an active acquisition (of the track or its album).
    Busy,
    /// The track needs no upgrade: it is not stored, has no tiered file, or
    /// already meets the profile's cutoff.
    NotNeeded,
}

/// The stored file a quality upgrade replaces at import time.
pub(crate) struct Replacement {
    /// The stored `media_files` row being replaced.
    pub(crate) old: MediaFile,
    /// The absolute path of the stored file.
    pub(crate) old_path: PathBuf,
    /// The tier of the stored file.
    pub(crate) old_tier: QualityTier,
    /// The alignment offset between the stored file and the replacement, when
    /// the two aligned confidently.
    pub(crate) align_offset_ms: Option<i64>,
}

/// What one quality upgrade pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UpgradeRunReport {
    /// Upgrades already outstanding when the pass started.
    pub outstanding: usize,
    /// Candidate rows that passed the tier filter and were offered to
    /// [`AcquisitionOrchestrator::request_upgrade`].
    pub considered: usize,
    /// Upgrades admitted by this pass.
    pub admitted: usize,
}

impl AcquisitionOrchestrator {
    /// Admits a quality upgrade for a stored track, when one is needed.
    ///
    /// The track must be `local` or `cached`, have no active acquisition of
    /// its own or of its album, have a preferred file with a known tier, and
    /// that tier must sit below the configured quality profile's cutoff. The
    /// track's availability is left untouched, so the old file keeps
    /// streaming while the upgrade runs.
    ///
    /// # Parameters
    ///
    /// - `track_id`: the stored track to upgrade.
    ///
    /// # Returns
    ///
    /// [`UpgradeOutcome::Started`] with the handle of the new acquisition,
    /// [`UpgradeOutcome::Busy`] when the track or its album already has an
    /// active acquisition, or [`UpgradeOutcome::NotNeeded`] when no upgrade is
    /// needed.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::UnknownTrack`] when the track has no row, the
    /// settings error when the profile cannot be read, the database error when
    /// the admission transaction fails, and [`AcquireError::Io`] when the
    /// staging directory cannot be created.
    pub async fn request_upgrade(
        &self,
        track_id: EntityId,
    ) -> Result<UpgradeOutcome, AcquireError> {
        let id = new_uuid_v7();
        let snapshot = self.settings().current();
        let profile = QualityProfile::builtin(&snapshot.get(keys::ACQUISITION_QUALITY_PROFILE)?)
            .unwrap_or_default();

        let mut tx = self.database().writer().begin().await?;
        let Some(track) = tracks::get_track(&mut tx, track_id).await? else {
            tx.rollback().await?;
            return Err(AcquireError::UnknownTrack(track_id));
        };
        if !matches!(
            track.availability,
            Availability::Local | Availability::Cached
        ) {
            tx.rollback().await?;
            return Ok(UpgradeOutcome::NotNeeded);
        }
        if repo::active_for_track(&mut tx, track.id).await?.is_some() {
            tx.rollback().await?;
            return Ok(UpgradeOutcome::Busy);
        }
        if let Some(album_id) = track.album_id
            && repo::active_for_album(&mut tx, album_id).await?.is_some()
        {
            tx.rollback().await?;
            return Ok(UpgradeOutcome::Busy);
        }
        let Some(file) = media_files::preferred_media_file(&mut tx, track.id).await? else {
            tx.rollback().await?;
            return Ok(UpgradeOutcome::NotNeeded);
        };
        let Some(old_tier) = media_file_tier(&file) else {
            tx.rollback().await?;
            return Ok(UpgradeOutcome::NotNeeded);
        };
        if profile.meets_cutoff(old_tier) {
            tx.rollback().await?;
            return Ok(UpgradeOutcome::NotNeeded);
        }

        let new = NewAcquisition {
            id,
            track_id: Some(track.id),
            album_id: None,
            granularity: Granularity::Track,
            priority: Priority::Upgrade,
            reason: UPGRADE_REASON.to_owned(),
            requested_by: None,
        };
        repo::insert(&mut tx, &new).await?;
        let parked = self.park_while_unsourced(&mut tx, &new).await?;
        tx.commit().await?;

        let staging = self.staging_dir(id);
        if let Err(source) = tokio::fs::create_dir_all(&staging).await {
            self.fail_unstageable(id, &[track.id], &staging, &source)
                .await?;
            return Err(AcquireError::Io {
                path: staging,
                source,
            });
        }

        tracing::info!(
            acquisition = %id,
            track = %track.id,
            tier = old_tier.as_str(),
            "admitted a quality upgrade"
        );

        let progress = AcquisitionProgress {
            acquisition_id: id,
            target_id: track.id.to_string(),
            state: AcquisitionState::Queued,
            priority: Priority::Upgrade,
            percent: None,
            eta_secs: None,
            instance: None,
            failure_reason: None,
            failure_detail: None,
            awaiting_source: parked.is_some(),
            park_reason: parked,
            fast_start: false,
            progressive: false,
            file: None,
            requested_by: None,
        };
        let handle = self.attach(
            id,
            Some(track.id),
            Priority::Upgrade,
            AcquisitionState::Queued,
            None,
            None,
        );
        self.stop_signal(id);
        self.announce(&progress);
        self.notify_work();
        Ok(UpgradeOutcome::Started(handle))
    }

    /// Resolves where an upgrade's replacement file goes and what it replaces.
    ///
    /// When the track has no stored file (it was evicted while the upgrade
    /// ran), this falls back to a normal managed import with no replacement.
    /// Otherwise the downloaded file must be strictly better than the stored
    /// one in the absolute quality order; a lateral move or a downgrade is
    /// refused with [`AcquireError::NotAnUpgrade`] so the stored file stays in
    /// place.
    ///
    /// # Parameters
    ///
    /// - `track_id`: the track the replacement is for.
    /// - `verified`: the verified replacement file.
    ///
    /// # Returns
    ///
    /// The save target and the replacement to apply, or `None` as the
    /// replacement when the track has no stored file.
    ///
    /// # Errors
    ///
    /// Returns [`AcquireError::NotAnUpgrade`] when the download is not better
    /// than the stored file, and the library, settings or filesystem error
    /// that stopped the resolution.
    pub(crate) async fn upgrade_target(
        &self,
        track_id: EntityId,
        verified: &VerifiedFile,
    ) -> Result<(SaveTarget, Option<Replacement>), AcquireError> {
        let Some(old) = self.library().preferred_media_file(track_id).await? else {
            return Ok((SaveTarget::Managed, None));
        };
        let old_tier = media_file_tier(&old);
        let new_tier = quality_tier_of(&verified.file.absolute_path, &verified.probe);
        let stored_text = old_tier
            .map(|tier| tier.as_str().to_owned())
            .unwrap_or_else(|| "unknown quality".to_owned());
        let Some(new_tier) = new_tier else {
            return Err(AcquireError::NotAnUpgrade {
                stored: stored_text,
                downloaded: "unknown quality".to_owned(),
            });
        };
        let Some(old_tier) = old_tier else {
            return Err(AcquireError::NotAnUpgrade {
                stored: stored_text,
                downloaded: new_tier.as_str().to_owned(),
            });
        };
        if quality_rank(new_tier) <= quality_rank(old_tier) {
            return Err(AcquireError::NotAnUpgrade {
                stored: stored_text,
                downloaded: new_tier.as_str().to_owned(),
            });
        }

        let (target, old_path) = match old.storage {
            StorageClass::Folder => {
                let folder_id = old.folder_id.ok_or_else(|| {
                    AcquireError::Library(LibraryError::NotFound {
                        kind: "library folder of the stored file",
                        id: old.id.to_string(),
                    })
                })?;
                let folder = self
                    .library()
                    .get_library_folder(folder_id)
                    .await?
                    .ok_or(LibraryError::UnknownFolder { folder_id })?;
                let old_path = old.absolute_path(Some(&folder.path), self.storage_roots());
                (SaveTarget::Folder(folder), old_path)
            }
            _ => (
                SaveTarget::Managed,
                old.absolute_path(None, self.storage_roots()),
            ),
        };

        let align_offset_ms = match hearthsound_media::align_files(
            self.ffmpeg(),
            &old_path,
            &verified.file.absolute_path,
        )
        .await
        {
            Ok(alignment) if alignment.is_confident() => Some(alignment.offset_ms),
            Ok(_) => None,
            Err(error) => {
                tracing::debug!(
                    track = %track_id,
                    %error,
                    "the stored file could not be aligned with its replacement"
                );
                None
            }
        };

        Ok((
            target,
            Some(Replacement {
                old,
                old_path,
                old_tier,
                align_offset_ms,
            }),
        ))
    }

    /// Lists stored tracks whose preferred file is below the profile cutoff.
    ///
    /// The profile is read from `acquisition.quality_profile`. A stored file
    /// whose tier cannot be computed is never listed.
    ///
    /// # Parameters
    ///
    /// - `include_cached`: whether unpinned cached tracks are candidates too.
    /// - `limit`: the most ids to return.
    ///
    /// # Returns
    ///
    /// Candidate track ids in rotation order (never tried first, then least
    /// recently tried).
    ///
    /// # Errors
    ///
    /// Returns the settings error when the profile cannot be read, the database
    /// error when a read fails, and [`AcquireError::Library`] when a media file
    /// row does not decode.
    pub async fn upgrade_candidates(
        &self,
        include_cached: bool,
        limit: usize,
    ) -> Result<Vec<EntityId>, AcquireError> {
        let snapshot = self.settings().current();
        let profile = QualityProfile::builtin(&snapshot.get(keys::ACQUISITION_QUALITY_PROFILE)?)
            .unwrap_or_default();
        let lossy_only = profile.meets_cutoff(QualityTier::Lossless);
        let mut candidates = Vec::new();
        let mut offset = 0i64;
        while candidates.len() < limit {
            let (page, eligible) = self
                .eligible_candidates_page(include_cached, lossy_only, &profile, offset)
                .await?;
            if page.is_empty() {
                break;
            }
            offset += page.len() as i64;
            for id in eligible {
                if candidates.len() == limit {
                    break;
                }
                candidates.push(id);
            }
        }
        Ok(candidates)
    }

    /// Runs one quality upgrade pass.
    ///
    /// Reads `upgrades.max_per_run` and admits at most that many outstanding
    /// upgrades, counting the ones already active, at priority `upgrade`. A
    /// non-positive limit switches upgrades off; a server with no acquisition
    /// source skips the pass.
    ///
    /// # Returns
    ///
    /// What the pass found and admitted.
    ///
    /// # Errors
    ///
    /// Returns the settings error when a setting cannot be read, the database
    /// error when a read or an admission fails, and the remaining admission
    /// errors of [`AcquisitionOrchestrator::request_upgrade`].
    pub async fn run_upgrades(&self) -> Result<UpgradeRunReport, AcquireError> {
        let snapshot = self.settings().current();
        let max_per_run = snapshot.get(keys::UPGRADES_MAX_PER_RUN)?;
        let include_cached = snapshot.get(keys::UPGRADES_INCLUDE_CACHED)?;
        if max_per_run <= 0 {
            tracing::debug!("quality upgrades are switched off");
            return Ok(UpgradeRunReport::default());
        }
        if !self.has_acquisition_source() {
            tracing::info!("no acquisition source, so the quality upgrade pass was skipped");
            return Ok(UpgradeRunReport::default());
        }
        let profile = QualityProfile::builtin(&snapshot.get(keys::ACQUISITION_QUALITY_PROFILE)?)
            .unwrap_or_default();
        let lossy_only = profile.meets_cutoff(QualityTier::Lossless);

        let outstanding = {
            let mut conn = self.database().readers().acquire().await?;
            repo::count_active_upgrades(&mut conn).await?.max(0) as usize
        };
        let remaining = (max_per_run.max(0) as usize).saturating_sub(outstanding);
        if remaining == 0 {
            tracing::info!(outstanding, "the quality upgrade pass has no budget left");
            return Ok(UpgradeRunReport {
                outstanding,
                considered: 0,
                admitted: 0,
            });
        }

        let mut offset = 0i64;
        let mut considered = 0usize;
        let mut admitted = 0usize;
        while admitted < remaining {
            let (page, eligible) = self
                .eligible_candidates_page(include_cached, lossy_only, &profile, offset)
                .await?;
            if page.is_empty() {
                break;
            }
            // Admitted tracks leave the candidate set because they now have an
            // active acquisition, so the next page skips only the rows of this
            // page that are still candidates.
            let mut still_present = page.len() as i64;
            for id in eligible {
                if admitted >= remaining {
                    break;
                }
                considered += 1;
                match self.request_upgrade(id).await? {
                    UpgradeOutcome::Started(_) => {
                        admitted += 1;
                        still_present -= 1;
                    }
                    UpgradeOutcome::Busy | UpgradeOutcome::NotNeeded => {}
                }
            }
            if admitted >= remaining {
                break;
            }
            offset += still_present.max(0);
        }
        tracing::info!(
            outstanding,
            considered,
            admitted,
            "ran the quality upgrade pass"
        );
        Ok(UpgradeRunReport {
            outstanding,
            considered,
            admitted,
        })
    }

    /// Reads one page of candidate rows and the subset whose stored file is
    /// below the profile cutoff.
    ///
    /// # Parameters
    ///
    /// - `include_cached`: whether unpinned cached tracks are candidates too.
    /// - `lossy_only`: whether the cutoff is lossless, so a lossless file needs
    ///   no upgrade.
    /// - `profile`: the quality profile that decides the cutoff.
    /// - `offset`: the row offset within the ordered candidate set.
    ///
    /// # Returns
    ///
    /// The raw page of candidate ids, and the eligible subset in the same
    /// order. The raw page tells the caller how many rows remain in the set.
    ///
    /// # Errors
    ///
    /// Returns the database error when a read fails, and
    /// [`AcquireError::Library`] when a media file row does not decode.
    async fn eligible_candidates_page(
        &self,
        include_cached: bool,
        lossy_only: bool,
        profile: &QualityProfile,
        offset: i64,
    ) -> Result<(Vec<EntityId>, Vec<EntityId>), AcquireError> {
        let mut conn = self.database().readers().acquire().await?;
        let page = repo::upgrade_candidate_page(
            &mut conn,
            include_cached,
            lossy_only,
            CANDIDATE_PAGE,
            offset,
        )
        .await?;
        if page.is_empty() {
            return Ok((page, Vec::new()));
        }
        let files: HashMap<EntityId, MediaFile> =
            media_files::preferred_media_files(&mut conn, &page).await?;
        let eligible = page
            .iter()
            .filter(|id| {
                files
                    .get(id)
                    .and_then(media_file_tier)
                    .is_some_and(|tier| !profile.meets_cutoff(tier))
            })
            .copied()
            .collect();
        Ok((page, eligible))
    }
}
