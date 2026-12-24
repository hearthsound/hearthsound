-- Cached song lyrics, one row per track and source.
--
-- `source` is `sidecar` (an `.lrc` file beside the audio), `embedded` (lyrics
-- tags in the audio file) or `plugin` (a lyrics-layer instance). `fingerprint`
-- says what the cached row was read from, so a stale row is re-read: the
-- sidecar's `size:mtime`, the preferred media file's `id:size:mtime`, or the
-- plugin instance's slug (empty for a miss that no instance knew).
-- `documents` is a JSON array of parsed documents, empty when the source found
-- no lyrics.

CREATE TABLE lyrics (
  track_id     BLOB    NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
  source       TEXT    NOT NULL CHECK (source IN ('sidecar', 'embedded', 'plugin')),
  fingerprint  TEXT    NOT NULL,
  source_name  TEXT    NOT NULL,
  documents    TEXT    NOT NULL,
  instrumental INTEGER NOT NULL DEFAULT 0 CHECK (instrumental IN (0, 1)),
  fetched_at   INTEGER NOT NULL,
  PRIMARY KEY (track_id, source)
) STRICT;
