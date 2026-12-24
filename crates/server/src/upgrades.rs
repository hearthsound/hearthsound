//! Background job and schedule for automatic quality upgrades.
//!
//! The job runs the pass in
//! [`AcquisitionOrchestrator::run_upgrades`](hearthsound_acquire::orchestrator::AcquisitionOrchestrator::run_upgrades).
//! Its cron expression lives in the `upgrades.schedule` setting, so the
//! composition root upserts the schedule at startup and again whenever the
//! setting changes.

use std::sync::Arc;

use async_trait::async_trait;
use hearthsound_acquire::orchestrator::AcquisitionOrchestrator;
use hearthsound_config::SettingsStore;
use hearthsound_config::keys;
use hearthsound_jobs::{Job, JobError, JobHandler, ScheduleSpec, Scheduler};

/// The job kind that runs the quality upgrade pass.
pub const UPGRADE_JOB_KIND: &str = "upgrades.run";

/// Runs one quality upgrade pass.
pub struct UpgradeJobHandler {
    /// The orchestrator whose upgrade pass the job runs.
    orchestrator: Arc<AcquisitionOrchestrator>,
}

impl UpgradeJobHandler {
    /// Builds the handler over the acquisition orchestrator.
    ///
    /// # Parameters
    ///
    /// - `orchestrator`: the orchestrator that admits the upgrades.
    pub fn new(orchestrator: Arc<AcquisitionOrchestrator>) -> Self {
        Self { orchestrator }
    }
}

#[async_trait]
impl JobHandler for UpgradeJobHandler {
    /// Runs one quality upgrade pass.
    ///
    /// # Parameters
    ///
    /// - `job`: the claimed job, used for its kind in the log line.
    ///
    /// # Errors
    ///
    /// Returns [`JobError`] when the pass fails, which the queue then retries
    /// on its retry schedule.
    async fn handle(&self, job: Job) -> Result<(), JobError> {
        match self.orchestrator.run_upgrades().await {
            Ok(report) => {
                tracing::debug!(
                    kind = %job.kind,
                    admitted = report.admitted,
                    "finished the quality upgrade job"
                );
                Ok(())
            }
            Err(error) => Err(JobError::new(error.to_string())),
        }
    }
}

/// Applies `upgrades.schedule` to the scheduler.
///
/// An invalid cron expression is logged and leaves the previous schedule in
/// place, so a bad setting never stops the server from starting or reloading.
///
/// # Parameters
///
/// - `scheduler`: the cron scheduler.
/// - `settings`: the current settings snapshot.
pub(crate) async fn sync_upgrade_schedule(scheduler: &Scheduler, settings: &SettingsStore) {
    let cron = match settings.get(keys::UPGRADES_SCHEDULE) {
        Ok(cron) => cron,
        Err(error) => {
            tracing::warn!(
                %error,
                "upgrades.schedule could not be read; the previous schedule stays"
            );
            return;
        }
    };
    if let Err(error) = scheduler
        .upsert(ScheduleSpec::system(UPGRADE_JOB_KIND, cron.clone()))
        .await
    {
        tracing::warn!(
            cron = %cron,
            %error,
            "upgrades.schedule is not a valid cron expression; the previous schedule stays"
        );
    }
}
