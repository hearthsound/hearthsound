//! Per-(user, instance) generated-playlist refresh schedules.
//!
//! A discovery plugin whose manifest declares `generatedPlaylists` lets each
//! linked listener choose how often the server refreshes that service's
//! generated playlists, and at what server-local time. One row of
//! `playlist_schedules` holds the choice of one link; a link without a row
//! follows the plugin's default frequency at 04:00.
//!
//! The system job `discovery.schedule` ticks once a minute. Each tick
//! reconciles the table with the current links and plugin policies - adding a
//! default row for a new link, moving a choice the plugin no longer allows to
//! the plugin's default, and redrawing the random minute when a plugin's time
//! precision changed in an upgrade - and then enqueues `discovery.sync` for
//! every row that is due. A row is advanced with a compare-and-set on its old
//! fire time, so two racing ticks never enqueue the same run twice.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use hearthsound_db::Database;
use hearthsound_jobs::{Job, JobError, JobHandler, JobQueue, NewJob, next_cron_run};
use hearthsound_plugin_host::ProviderRegistry;
use hearthsound_plugin_host::manifest::{PlaylistFrequency, PlaylistPolicy, TimePrecision};
use rand::RngExt;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::discovery_sync::{DISCOVERY_SYNC_JOB_KIND, DiscoverySyncPayload};
use crate::error::ActivityError;
use crate::now_millis;

/// The job kind of the minute tick that fires due playlist schedules.
pub const PLAYLIST_SCHEDULE_JOB_KIND: &str = "discovery.schedule";

/// The cron expression of the minute tick: every minute.
pub const PLAYLIST_SCHEDULE_TICK: &str = "* * * * *";

/// The server-local hour a link without a chosen schedule refreshes at.
pub const DEFAULT_SCHEDULE_HOUR: u8 = 4;

/// One link's playlist refresh choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaylistSchedule {
    /// How often the playlists refresh.
    pub frequency: PlaylistFrequency,
    /// The server-local hour (0-23) a non-hourly refresh runs at, and the
    /// stored hour an hourly refresh keeps while switched away.
    pub hour: u8,
    /// The stored minute: the chosen minute for a minute-precision plugin, or
    /// the drawn random minute for an hour-precision plugin.
    pub minute: u8,
    /// The time precision the stored minute was computed for.
    pub precision: TimePrecision,
    /// Whether the listener chose the frequency; `false` follows the plugin
    /// default.
    pub chosen: bool,
}

/// Returns the playlist refresh policy of an instance, when it has one.
///
/// A service has a policy only when it provides discovery and its plugin's
/// manifest declares `generatedPlaylists`. This is the single capability check
/// used by the sync, the reconciler, the firing tick and the API.
///
/// # Parameters
///
/// - `instance`: the registry entry of the instance.
///
/// # Returns
///
/// The resolved policy, or `None` when the instance never gets a schedule.
pub fn schedule_policy(
    instance: &hearthsound_plugin_host::RegistryInstance,
) -> Option<PlaylistPolicy> {
    instance.discovery()?;
    instance
        .manifest()
        .generated_playlists
        .as_ref()
        .map(hearthsound_plugin_host::manifest::GeneratedPlaylists::policy)
}

/// Draws a random minute within an hour, 0 to 59 inclusive.
///
/// # Returns
///
/// A random minute for an hour-precision schedule.
pub fn random_minute() -> u8 {
    rand::rng().random_range(0..60)
}

impl PlaylistSchedule {
    /// Builds the schedule of a link that has not chosen one.
    ///
    /// # Parameters
    ///
    /// - `policy`: the plugin's resolved playlist policy.
    /// - `random_minute`: the minute to use when the plugin has hour precision.
    ///
    /// # Returns
    ///
    /// The plugin's default frequency at [`DEFAULT_SCHEDULE_HOUR`], with an
    /// unchosen frequency.
    pub fn default_for(policy: &PlaylistPolicy, random_minute: u8) -> PlaylistSchedule {
        let minute = match policy.time_precision {
            TimePrecision::Hour => random_minute,
            TimePrecision::Minute => 0,
        };
        PlaylistSchedule {
            frequency: policy.default,
            hour: DEFAULT_SCHEDULE_HOUR,
            minute,
            precision: policy.time_precision,
            chosen: false,
        }
    }

    /// Applies a plugin policy to a stored schedule.
    ///
    /// An unchosen frequency follows the plugin default, and a chosen
    /// frequency the plugin no longer allows moves to the default while its
    /// hour and minute are kept. A precision change keeps the hour and redraws
    /// the minute: `minute` becomes `random_minute` when the plugin moved from
    /// minute to hour precision, and zero when it moved from hour to minute
    /// precision.
    ///
    /// # Parameters
    ///
    /// - `policy`: the plugin's current resolved playlist policy.
    /// - `random_minute`: the minute to use when the plugin now has hour
    ///   precision.
    ///
    /// # Returns
    ///
    /// The normalized schedule.
    pub fn normalized(self, policy: &PlaylistPolicy, random_minute: u8) -> PlaylistSchedule {
        let mut next = self;
        if !next.chosen || !policy.frequencies.contains(&next.frequency) {
            next.frequency = policy.default;
        }
        if next.precision != policy.time_precision {
            next.minute = match policy.time_precision {
                TimePrecision::Hour => random_minute,
                TimePrecision::Minute => 0,
            };
            next.precision = policy.time_precision;
        }
        next
    }

    /// Returns the minute the cron expression runs at.
    ///
    /// Hourly schedules of a minute-precision plugin run on the hour (`:00`).
    /// Hourly schedules of an hour-precision plugin, and every non-hourly
    /// schedule, run at the stored minute.
    ///
    /// # Returns
    ///
    /// The minute within the hour, 0 to 59.
    pub fn run_minute(&self) -> u8 {
        if self.frequency == PlaylistFrequency::Hourly && self.precision == TimePrecision::Minute {
            0
        } else {
            self.minute
        }
    }

    /// Builds the cron expression of this schedule in server-local time.
    ///
    /// Daily runs at the hour and minute; weekly on Monday, monthly on the
    /// 1st and yearly on January 1, each at the same time; hourly runs at the
    /// run minute of every hour.
    ///
    /// # Returns
    ///
    /// The five-field cron expression.
    pub fn cron(&self) -> String {
        let minute = self.run_minute();
        let hour = self.hour;
        match self.frequency {
            PlaylistFrequency::Hourly => format!("{minute} * * * *"),
            PlaylistFrequency::Daily => format!("{minute} {hour} * * *"),
            PlaylistFrequency::Weekly => format!("{minute} {hour} * * 1"),
            PlaylistFrequency::Monthly => format!("{minute} {hour} 1 * *"),
            PlaylistFrequency::Yearly => format!("{minute} {hour} 1 1 *"),
        }
    }

    /// Returns the next fire time strictly after `after_ms`.
    ///
    /// The cron expression is evaluated in the server's local time zone, see
    /// [`hearthsound_jobs::next_cron_run`].
    ///
    /// # Parameters
    ///
    /// - `after_ms`: the time to search from, in unix milliseconds.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError::Jobs`] when the expression cannot be evaluated
    /// or the search leaves the range croner can represent.
    pub fn next_run_after(&self, after_ms: i64) -> Result<i64, ActivityError> {
        Ok(next_cron_run(&self.cron(), after_ms)?)
    }

    /// Returns the `HH:MM` time to show a listener, or `None` for hourly.
    ///
    /// An hour-precision schedule shows the whole hour (`:00`) so the drawn
    /// random minute is never exposed.
    ///
    /// # Returns
    ///
    /// `Some("HH:MM")` for a non-hourly schedule, and `None` for hourly.
    pub fn display_time(&self) -> Option<String> {
        if self.frequency == PlaylistFrequency::Hourly {
            return None;
        }
        let minute = match self.precision {
            TimePrecision::Minute => self.minute,
            TimePrecision::Hour => 0,
        };
        Some(format!("{:02}:{:02}", self.hour, minute))
    }
}

/// Parses a time of day of the form `HH:MM`.
///
/// # Parameters
///
/// - `text`: the time text to parse.
///
/// # Returns
///
/// The hour (0-23) and minute (0-59), or `None` when the text is not exactly
/// two digits, a colon and two digits, or names a time that does not exist.
///
/// # Example
///
/// ```
/// use hearthsound_activity::parse_time;
///
/// assert_eq!(parse_time("07:45"), Some((7, 45)));
/// assert_eq!(parse_time("24:00"), None);
/// ```
pub fn parse_time(text: &str) -> Option<(u8, u8)> {
    let bytes = text.as_bytes();
    if bytes.len() != 5
        || bytes[2] != b':'
        || !bytes[..2].iter().all(u8::is_ascii_digit)
        || !bytes[3..].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let hour = text[0..2].parse::<u8>().ok()?;
    let minute = text[3..5].parse::<u8>().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// Why a listener's playlist schedule choice was refused.
#[derive(Debug, thiserror::Error)]
pub enum ScheduleError {
    /// The service's plugin does not declare generated playlists.
    #[error("this service has no playlist schedule")]
    NoSchedule,
    /// The caller has not linked this service.
    #[error("the caller has not linked this service")]
    NotLinked,
    /// The plugin does not allow the chosen frequency.
    #[error("this service does not offer {0} updates")]
    FrequencyNotAllowed(&'static str),
    /// A non-hourly frequency was chosen without a time.
    #[error("a time is required for this frequency")]
    TimeRequired,
    /// The time is not a valid `HH:MM` value.
    #[error("expected a time of the form HH:MM")]
    InvalidTime,
    /// An hour-precision plugin was given a minute other than `00`.
    #[error(
        "this service runs at a random minute within the chosen hour; choose a whole hour (HH:00)"
    )]
    MinuteNotAllowed,
    /// The activity layer or the job queue failed.
    #[error(transparent)]
    Activity(#[from] ActivityError),
}

/// The stored playlist schedules.
#[derive(Clone)]
pub struct PlaylistSchedules {
    writer: SqlitePool,
    readers: SqlitePool,
    registry: Arc<ProviderRegistry>,
    queue: Arc<JobQueue>,
}

impl std::fmt::Debug for PlaylistSchedules {
    /// Reports the schedules without the registry, which holds plugin
    /// configuration.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlaylistSchedules")
    }
}

impl PlaylistSchedules {
    /// Builds the playlist schedule repository.
    ///
    /// # Parameters
    ///
    /// - `db`: the open database.
    /// - `registry`: the provider registry whose instances carry the playlist
    ///   policies.
    /// - `queue`: the job queue a due schedule enqueues `discovery.sync` on.
    ///
    /// # Returns
    ///
    /// The repository.
    pub fn new(
        db: &Database,
        registry: Arc<ProviderRegistry>,
        queue: Arc<JobQueue>,
    ) -> PlaylistSchedules {
        PlaylistSchedules {
            writer: db.writer().clone(),
            readers: db.readers().clone(),
            registry,
            queue,
        }
    }

    /// Returns the effective schedule of one link and its plugin policy.
    ///
    /// A link without a stored row answers the plugin's default schedule at
    /// [`DEFAULT_SCHEDULE_HOUR`]. A stored row is normalized against the current
    /// policy without writing anything, with zero as the stand-in random minute
    /// for a pending precision change.
    ///
    /// # Parameters
    ///
    /// - `instance`: the registry entry of the instance.
    /// - `user`: the listener.
    ///
    /// # Returns
    ///
    /// `None` when the instance has no playlist schedule policy; otherwise the
    /// effective schedule and the policy.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError`] when the stored row cannot be read or decoded.
    pub async fn effective(
        &self,
        instance: &hearthsound_plugin_host::RegistryInstance,
        user: Uuid,
    ) -> Result<Option<(PlaylistSchedule, PlaylistPolicy)>, ActivityError> {
        let Some(policy) = schedule_policy(instance) else {
            return Ok(None);
        };
        let stored = self.load(instance.id(), user).await?;
        let schedule = match stored {
            Some(schedule) => schedule.normalized(&policy, 0),
            None => PlaylistSchedule::default_for(&policy, 0),
        };
        Ok(Some((schedule, policy)))
    }

    /// Stores a listener's choice for one link.
    ///
    /// The frequency must be one the plugin allows. A non-hourly choice needs
    /// a valid `HH:MM` time, and with hour precision its minute must be `00`;
    /// the server then draws a fresh random minute. For an hourly choice the
    /// time is ignored, the stored hour is kept and the minute is `00` for a
    /// minute-precision plugin or freshly random for an hour-precision plugin.
    ///
    /// # Parameters
    ///
    /// - `instance`: the registry entry of the instance.
    /// - `user`: the listener.
    /// - `frequency`: the chosen frequency.
    /// - `time`: the chosen `HH:MM` time, ignored for hourly.
    /// - `now_ms`: the time the next fire time is computed from, in unix
    ///   milliseconds.
    ///
    /// # Returns
    ///
    /// The saved schedule and the plugin policy.
    ///
    /// # Errors
    ///
    /// Returns [`ScheduleError`] when the service has no schedule
    /// ([`ScheduleError::NoSchedule`]), the caller has not linked it
    /// ([`ScheduleError::NotLinked`]), the frequency is not allowed
    /// ([`ScheduleError::FrequencyNotAllowed`]), the time is missing or
    /// malformed ([`ScheduleError::TimeRequired`], [`ScheduleError::InvalidTime`]),
    /// or an hour-precision service was given a non-zero minute
    /// ([`ScheduleError::MinuteNotAllowed`]).
    pub async fn choose(
        &self,
        instance: &hearthsound_plugin_host::RegistryInstance,
        user: Uuid,
        frequency: PlaylistFrequency,
        time: Option<&str>,
        now_ms: i64,
    ) -> Result<(PlaylistSchedule, PlaylistPolicy), ScheduleError> {
        let Some(policy) = schedule_policy(instance) else {
            return Err(ScheduleError::NoSchedule);
        };
        let instance_id = instance.id();
        let linked = sqlx::query_scalar!(
            "SELECT COUNT(*) FROM provider_user_configs \
             WHERE instance_id = ? AND user_id = ? AND config IS NOT NULL",
            instance_id.as_bytes().as_slice(),
            user.as_bytes().as_slice(),
        )
        .fetch_one(&self.readers)
        .await
        .map_err(ActivityError::from)?;
        if linked == 0 {
            return Err(ScheduleError::NotLinked);
        }
        if !policy.frequencies.contains(&frequency) {
            return Err(ScheduleError::FrequencyNotAllowed(frequency.as_str()));
        }
        let stored = self.load(instance_id, user).await?;
        let (hour, minute) = match frequency {
            PlaylistFrequency::Hourly => {
                let hour = stored
                    .map(|schedule| schedule.hour)
                    .unwrap_or(DEFAULT_SCHEDULE_HOUR);
                let minute = match policy.time_precision {
                    TimePrecision::Hour => random_minute(),
                    TimePrecision::Minute => 0,
                };
                (hour, minute)
            }
            _ => {
                let Some(text) = time else {
                    return Err(ScheduleError::TimeRequired);
                };
                let Some((hour, minute)) = parse_time(text) else {
                    return Err(ScheduleError::InvalidTime);
                };
                match policy.time_precision {
                    TimePrecision::Hour => {
                        if minute != 0 {
                            return Err(ScheduleError::MinuteNotAllowed);
                        }
                        (hour, random_minute())
                    }
                    TimePrecision::Minute => (hour, minute),
                }
            }
        };
        let schedule = PlaylistSchedule {
            frequency,
            hour,
            minute,
            precision: policy.time_precision,
            chosen: true,
        };
        let next_run_at = schedule.next_run_after(now_ms)?;
        sqlx::query!(
            "INSERT INTO playlist_schedules \
             (instance_id, user_id, frequency, hour, minute, precision, chosen, next_run_at) \
             VALUES (?, ?, ?, ?, ?, ?, 1, ?) \
             ON CONFLICT (instance_id, user_id) DO UPDATE SET \
             frequency = excluded.frequency, hour = excluded.hour, \
             minute = excluded.minute, precision = excluded.precision, \
             chosen = 1, next_run_at = excluded.next_run_at",
            instance_id.as_bytes().as_slice(),
            user.as_bytes().as_slice(),
            frequency.as_str(),
            i64::from(hour),
            i64::from(minute),
            policy.time_precision.as_str(),
            next_run_at,
        )
        .execute(&self.writer)
        .await
        .map_err(ActivityError::from)?;
        Ok((schedule, policy))
    }

    /// Reconciles the stored schedules with the current links and policies.
    ///
    /// Every link of an instance with a policy gets a default row when it has
    /// none; every stored row is normalized against the current policy and
    /// rewritten with a fresh next fire time when applying the policy changed
    /// it. Instances without a policy are skipped and their rows are left
    /// untouched.
    ///
    /// # Parameters
    ///
    /// - `now_ms`: the time the next fire times are computed from, in unix
    ///   milliseconds.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError`] when a query fails or a stored row cannot be
    /// decoded.
    pub async fn reconcile(&self, now_ms: i64) -> Result<(), ActivityError> {
        for instance in self.registry.instances() {
            let Some(policy) = schedule_policy(&instance) else {
                continue;
            };
            let instance_id = instance.id();
            let missing = sqlx::query_scalar!(
                "SELECT c.user_id FROM provider_user_configs c \
                 LEFT JOIN playlist_schedules s \
                 ON s.instance_id = c.instance_id AND s.user_id = c.user_id \
                 WHERE c.instance_id = ? AND c.config IS NOT NULL AND s.user_id IS NULL",
                instance_id.as_bytes().as_slice(),
            )
            .fetch_all(&self.readers)
            .await?;
            for bytes in missing {
                let user = Uuid::from_slice(&bytes)?;
                let schedule = PlaylistSchedule::default_for(&policy, random_minute());
                let next_run_at = schedule.next_run_after(now_ms)?;
                sqlx::query!(
                    "INSERT INTO playlist_schedules \
                     (instance_id, user_id, frequency, hour, minute, precision, chosen, next_run_at) \
                     VALUES (?, ?, ?, ?, ?, ?, 0, ?) \
                     ON CONFLICT (instance_id, user_id) DO NOTHING",
                    instance_id.as_bytes().as_slice(),
                    user.as_bytes().as_slice(),
                    schedule.frequency.as_str(),
                    i64::from(schedule.hour),
                    i64::from(schedule.minute),
                    schedule.precision.as_str(),
                    next_run_at,
                )
                .execute(&self.writer)
                .await?;
            }
            let rows = sqlx::query!(
                "SELECT user_id, frequency, hour, minute, precision, chosen \
                 FROM playlist_schedules WHERE instance_id = ?",
                instance_id.as_bytes().as_slice(),
            )
            .fetch_all(&self.readers)
            .await?;
            for row in rows {
                let stored = decode_schedule(
                    &row.frequency,
                    row.hour,
                    row.minute,
                    &row.precision,
                    row.chosen,
                )?;
                let normalized = stored.normalized(&policy, random_minute());
                if normalized == stored {
                    continue;
                }
                let next_run_at = normalized.next_run_after(now_ms)?;
                sqlx::query!(
                    "UPDATE playlist_schedules \
                     SET frequency = ?, minute = ?, precision = ?, next_run_at = ? \
                     WHERE instance_id = ? AND user_id = ?",
                    normalized.frequency.as_str(),
                    i64::from(normalized.minute),
                    normalized.precision.as_str(),
                    next_run_at,
                    instance_id.as_bytes().as_slice(),
                    row.user_id,
                )
                .execute(&self.writer)
                .await?;
            }
        }
        Ok(())
    }

    /// Fires every due schedule whose instance is capable.
    ///
    /// Each fired row advances its next fire time with a compare-and-set on
    /// the old value and enqueues a `discovery.sync` job for that user and
    /// instance in the same short transaction. A row whose instance has no
    /// policy is left due so it fires once the capability returns.
    ///
    /// # Parameters
    ///
    /// - `now_ms`: the current time, in unix milliseconds.
    ///
    /// # Returns
    ///
    /// How many schedules fired.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError`] when a query fails or the job queue rejects
    /// the write.
    pub async fn fire_due(&self, now_ms: i64) -> Result<usize, ActivityError> {
        let mut capable = HashMap::new();
        for instance in self.registry.instances() {
            if schedule_policy(&instance).is_some() {
                capable.insert(instance.id(), ());
            }
        }
        let due = sqlx::query!(
            "SELECT instance_id, user_id, frequency, hour, minute, precision, chosen, next_run_at \
             FROM playlist_schedules WHERE next_run_at <= ? ORDER BY next_run_at ASC",
            now_ms,
        )
        .fetch_all(&self.readers)
        .await?;
        let mut fired = 0;
        for row in due {
            let instance_id = Uuid::from_slice(&row.instance_id)?;
            if !capable.contains_key(&instance_id) {
                continue;
            }
            let stored = decode_schedule(
                &row.frequency,
                row.hour,
                row.minute,
                &row.precision,
                row.chosen,
            )?;
            let next_run_at = stored.next_run_after(now_ms)?;
            let user = Uuid::from_slice(&row.user_id)?;
            let previous_run_at = row.next_run_at;
            let mut transaction = self.writer.begin_with(crate::READ_THEN_WRITE).await?;
            let advanced = sqlx::query!(
                "UPDATE playlist_schedules SET next_run_at = ?, last_run_at = ? \
                 WHERE instance_id = ? AND user_id = ? AND next_run_at = ?",
                next_run_at,
                previous_run_at,
                instance_id.as_bytes().as_slice(),
                row.user_id,
                previous_run_at,
            )
            .execute(&mut *transaction)
            .await?;
            if advanced.rows_affected() == 0 {
                transaction.rollback().await?;
                continue;
            }
            let payload = DiscoverySyncPayload {
                user_id: user,
                instance_id,
            };
            let job = NewJob::new(DISCOVERY_SYNC_JOB_KIND).payload(&payload)?;
            self.queue.enqueue_tx(&mut transaction, job).await?;
            transaction.commit().await?;
            fired += 1;
            tracing::info!(
                %user,
                %instance_id,
                frequency = stored.frequency.as_str(),
                "scheduled generated-playlist refresh enqueued",
            );
        }
        self.queue.wake();
        Ok(fired)
    }

    /// Reads one stored schedule row.
    ///
    /// # Parameters
    ///
    /// - `instance_id`: the instance the link belongs to.
    /// - `user`: the linked listener.
    ///
    /// # Errors
    ///
    /// Returns [`ActivityError`] when the row cannot be read or decoded.
    async fn load(
        &self,
        instance_id: Uuid,
        user: Uuid,
    ) -> Result<Option<PlaylistSchedule>, ActivityError> {
        let row = sqlx::query!(
            "SELECT frequency, hour, minute, precision, chosen \
             FROM playlist_schedules WHERE instance_id = ? AND user_id = ?",
            instance_id.as_bytes().as_slice(),
            user.as_bytes().as_slice(),
        )
        .fetch_optional(&self.readers)
        .await?;
        row.map(|row| {
            decode_schedule(
                &row.frequency,
                row.hour,
                row.minute,
                &row.precision,
                row.chosen,
            )
        })
        .transpose()
    }
}

/// Decodes a stored schedule row into a [`PlaylistSchedule`].
///
/// # Parameters
///
/// - `frequency`, `precision`: the stored lowercase names.
/// - `hour`, `minute`, `chosen`: the stored integer columns.
///
/// # Errors
///
/// Returns [`ActivityError::CorruptSchedule`] when a stored value is outside
/// the table's constraints.
fn decode_schedule(
    frequency: &str,
    hour: i64,
    minute: i64,
    precision: &str,
    chosen: i64,
) -> Result<PlaylistSchedule, ActivityError> {
    let frequency =
        PlaylistFrequency::from_str(frequency).map_err(|()| ActivityError::CorruptSchedule {
            value: frequency.to_owned(),
        })?;
    let precision = match precision {
        "minute" => TimePrecision::Minute,
        "hour" => TimePrecision::Hour,
        other => {
            return Err(ActivityError::CorruptSchedule {
                value: other.to_owned(),
            });
        }
    };
    let hour = u8::try_from(hour).map_err(|_| ActivityError::CorruptSchedule {
        value: hour.to_string(),
    })?;
    let minute = u8::try_from(minute).map_err(|_| ActivityError::CorruptSchedule {
        value: minute.to_string(),
    })?;
    if hour > 23 || minute > 59 {
        return Err(ActivityError::CorruptSchedule {
            value: format!("{hour:02}:{minute:02}"),
        });
    }
    Ok(PlaylistSchedule {
        frequency,
        hour,
        minute,
        precision,
        chosen: chosen != 0,
    })
}

/// The `discovery.schedule` job handler.
///
/// One handler is built by the composition root and registered for the job
/// kind; every tick reconciles the schedules and fires the due ones.
pub struct PlaylistScheduleJobHandler {
    schedules: Arc<PlaylistSchedules>,
}

impl PlaylistScheduleJobHandler {
    /// Builds the handler.
    ///
    /// # Parameters
    ///
    /// - `schedules`: the playlist schedule repository.
    ///
    /// # Returns
    ///
    /// The handler.
    pub fn new(schedules: Arc<PlaylistSchedules>) -> PlaylistScheduleJobHandler {
        PlaylistScheduleJobHandler { schedules }
    }
}

#[async_trait]
impl JobHandler for PlaylistScheduleJobHandler {
    /// Reconciles the schedules and enqueues every due `discovery.sync`.
    ///
    /// # Parameters
    ///
    /// - `_job`: the claimed tick job, whose payload is ignored.
    ///
    /// # Errors
    ///
    /// Returns [`JobError`] when reconciling or firing a due schedule fails, so
    /// the queue retries it on its retry schedule.
    async fn handle(&self, _job: Job) -> Result<(), JobError> {
        let now = now_millis();
        self.schedules
            .reconcile(now)
            .await
            .map_err(|error| JobError::new(error.to_string()))?;
        self.schedules
            .fire_due(now)
            .await
            .map_err(|error| JobError::new(error.to_string()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Datelike, Local, TimeZone, Timelike};

    use super::*;

    /// Converts a local wall-clock time to unix milliseconds.
    fn local_ms(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("a valid local time")
            .timestamp_millis()
    }

    /// Splits a unix millisecond timestamp into local date and time parts.
    fn parts(ms: i64) -> (i32, u32, u32, u32, u32) {
        let time = Local
            .timestamp_millis_opt(ms)
            .single()
            .expect("a valid local time");
        (
            time.year(),
            time.month(),
            time.day(),
            time.hour(),
            time.minute(),
        )
    }

    /// Wednesday 13 January 2027, 10:30 local time.
    fn base() -> i64 {
        local_ms(2027, 1, 13, 10, 30)
    }

    fn schedule(
        frequency: PlaylistFrequency,
        hour: u8,
        minute: u8,
        precision: TimePrecision,
        chosen: bool,
    ) -> PlaylistSchedule {
        PlaylistSchedule {
            frequency,
            hour,
            minute,
            precision,
            chosen,
        }
    }

    #[test]
    fn minute_precision_frequencies_run_at_their_expected_times() {
        let cases = [
            (
                schedule(PlaylistFrequency::Daily, 7, 45, TimePrecision::Minute, true),
                (2027, 1, 14, 7, 45),
            ),
            (
                schedule(
                    PlaylistFrequency::Hourly,
                    7,
                    45,
                    TimePrecision::Minute,
                    true,
                ),
                (2027, 1, 13, 11, 0),
            ),
            (
                schedule(
                    PlaylistFrequency::Weekly,
                    7,
                    45,
                    TimePrecision::Minute,
                    true,
                ),
                (2027, 1, 18, 7, 45),
            ),
            (
                schedule(
                    PlaylistFrequency::Monthly,
                    7,
                    45,
                    TimePrecision::Minute,
                    true,
                ),
                (2027, 2, 1, 7, 45),
            ),
            (
                schedule(
                    PlaylistFrequency::Yearly,
                    7,
                    45,
                    TimePrecision::Minute,
                    true,
                ),
                (2028, 1, 1, 7, 45),
            ),
        ];
        for (schedule, expected) in cases {
            let next = schedule.next_run_after(base()).expect("a next run");
            assert_eq!(parts(next), expected, "{:?}", schedule.cron());
        }
    }

    #[test]
    fn hour_precision_frequencies_run_at_the_stored_random_minute() {
        let cases = [
            (
                schedule(PlaylistFrequency::Hourly, 7, 17, TimePrecision::Hour, true),
                (2027, 1, 13, 11, 17),
            ),
            (
                schedule(PlaylistFrequency::Daily, 7, 17, TimePrecision::Hour, true),
                (2027, 1, 14, 7, 17),
            ),
            (
                schedule(PlaylistFrequency::Weekly, 7, 17, TimePrecision::Hour, true),
                (2027, 1, 18, 7, 17),
            ),
            (
                schedule(PlaylistFrequency::Monthly, 7, 17, TimePrecision::Hour, true),
                (2027, 2, 1, 7, 17),
            ),
            (
                schedule(PlaylistFrequency::Yearly, 7, 17, TimePrecision::Hour, true),
                (2028, 1, 1, 7, 17),
            ),
        ];
        for (schedule, expected) in cases {
            let next = schedule.next_run_after(base()).expect("a next run");
            assert_eq!(parts(next), expected, "{:?}", schedule.cron());
        }
    }

    #[test]
    fn normalizing_follows_the_plugin_policy() {
        let policy = PlaylistPolicy {
            frequencies: vec![PlaylistFrequency::Daily, PlaylistFrequency::Weekly],
            default: PlaylistFrequency::Daily,
            time_precision: TimePrecision::Hour,
        };
        let unchosen = schedule(PlaylistFrequency::Weekly, 4, 0, TimePrecision::Hour, false);
        assert_eq!(
            unchosen.normalized(&policy, 23).frequency,
            PlaylistFrequency::Daily
        );

        let removed = schedule(PlaylistFrequency::Hourly, 9, 15, TimePrecision::Hour, true);
        let normalized = removed.normalized(&policy, 23);
        assert_eq!(normalized.frequency, PlaylistFrequency::Daily);
        assert_eq!((normalized.hour, normalized.minute), (9, 15));

        let minute_to_hour = schedule(PlaylistFrequency::Daily, 9, 15, TimePrecision::Minute, true);
        let normalized = minute_to_hour.normalized(&policy, 23);
        assert_eq!(normalized.precision, TimePrecision::Hour);
        assert_eq!(normalized.minute, 23);

        let minute_policy = PlaylistPolicy {
            frequencies: vec![PlaylistFrequency::Daily],
            default: PlaylistFrequency::Daily,
            time_precision: TimePrecision::Minute,
        };
        let hour_to_minute = schedule(PlaylistFrequency::Daily, 9, 23, TimePrecision::Hour, true);
        let normalized = hour_to_minute.normalized(&minute_policy, 42);
        assert_eq!(normalized.precision, TimePrecision::Minute);
        assert_eq!(normalized.minute, 0);
        assert_eq!(normalized.hour, 9);
    }

    #[test]
    fn the_display_time_hides_the_random_minute() {
        let daily = schedule(PlaylistFrequency::Daily, 7, 23, TimePrecision::Hour, true);
        assert_eq!(daily.display_time().as_deref(), Some("07:00"));
        let exact = schedule(PlaylistFrequency::Daily, 7, 23, TimePrecision::Minute, true);
        assert_eq!(exact.display_time().as_deref(), Some("07:23"));
        let hourly = schedule(PlaylistFrequency::Hourly, 7, 23, TimePrecision::Hour, true);
        assert_eq!(hourly.display_time(), None);
    }

    #[test]
    fn a_time_is_exactly_two_digits_a_colon_and_two_digits() {
        assert_eq!(parse_time("00:00"), Some((0, 0)));
        assert_eq!(parse_time("23:59"), Some((23, 59)));
        assert_eq!(parse_time("24:00"), None);
        assert_eq!(parse_time("7:00"), None);
        assert_eq!(parse_time("07:60"), None);
        assert_eq!(parse_time("0700"), None);
    }

    #[test]
    fn default_schedule_follows_the_plugin_default_at_four() {
        let policy = PlaylistPolicy {
            frequencies: vec![PlaylistFrequency::Daily, PlaylistFrequency::Weekly],
            default: PlaylistFrequency::Daily,
            time_precision: TimePrecision::Hour,
        };
        let default = PlaylistSchedule::default_for(&policy, 37);
        assert_eq!(default.frequency, PlaylistFrequency::Daily);
        assert_eq!(default.hour, DEFAULT_SCHEDULE_HOUR);
        assert_eq!(default.minute, 37);
        assert!(!default.chosen);
    }
}
