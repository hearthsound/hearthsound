-- Per-(user, instance) generated-playlist refresh schedules.
--
-- A row exists only for a link whose plugin declares generatedPlaylists. The
-- composite foreign key cascades the schedule away when the link, instance or
-- user is removed; a re-link uses ON CONFLICT DO UPDATE on
-- provider_user_configs and keeps the schedule.
--
-- hour holds the last daily-style hour while frequency is 'hourly'. minute
-- holds the random minute for an hour-precision plugin and the chosen minute
-- for a minute-precision plugin. chosen = 0 means the frequency follows the
-- plugin's default. precision records the precision the minute was computed
-- for so a precision change in a plugin upgrade is detectable.

CREATE TABLE playlist_schedules (
  instance_id BLOB    NOT NULL,
  user_id     BLOB    NOT NULL,
  frequency   TEXT    NOT NULL CHECK (frequency IN ('hourly', 'daily', 'weekly', 'monthly', 'yearly')),
  hour        INTEGER NOT NULL CHECK (hour BETWEEN 0 AND 23),
  minute      INTEGER NOT NULL CHECK (minute BETWEEN 0 AND 59),
  precision   TEXT    NOT NULL CHECK (precision IN ('minute', 'hour')),
  chosen      INTEGER NOT NULL DEFAULT 0 CHECK (chosen IN (0, 1)),
  next_run_at INTEGER NOT NULL,
  last_run_at INTEGER,
  PRIMARY KEY (instance_id, user_id),
  FOREIGN KEY (instance_id, user_id) REFERENCES provider_user_configs (instance_id, user_id) ON DELETE CASCADE
) STRICT;

CREATE INDEX playlist_schedules_due_idx ON playlist_schedules (next_run_at);

-- Retire the v0.1.7 system-wide daily discovery sync and its queued jobs; the
-- job payload shape changed from empty to {userId, instanceId}.
DELETE FROM schedules WHERE kind = 'discovery.sync' AND owner_user_id IS NULL;

DELETE FROM jobs WHERE kind = 'discovery.sync';
