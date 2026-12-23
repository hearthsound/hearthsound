-- The acquisition layer the current cooldowns were decided against.
--
-- A change of the layer (its instances, their order, or the plugin versions they
-- run) or of `acquisition.quality_profile` releases every existing cooldown
-- once, so a song that failed against a source that could not meet the profile
-- is tried again. The one row holds the fingerprint of the last seen layer and
-- the time it changed.

CREATE TABLE acquisition_layer (
  id          INTEGER PRIMARY KEY CHECK (id = 1),
  fingerprint TEXT    NOT NULL,
  changed_at  INTEGER NOT NULL
) STRICT;
