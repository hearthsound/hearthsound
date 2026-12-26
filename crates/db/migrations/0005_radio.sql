CREATE TABLE radio_sessions (
  id         BLOB    PRIMARY KEY,
  user_id    BLOB    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  seed_kind  TEXT    NOT NULL CHECK (seed_kind IN ('track', 'artist', 'album', 'playlist', 'genre', 'queue')),
  seed_ref   TEXT    NOT NULL,
  title      TEXT    NOT NULL,
  pool       TEXT    NOT NULL,
  expanded   TEXT    NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
) STRICT;
CREATE INDEX radio_sessions_user_idx ON radio_sessions (user_id, updated_at);
CREATE TABLE radio_session_tracks (
  session_id  BLOB    NOT NULL REFERENCES radio_sessions (id) ON DELETE CASCADE,
  position    INTEGER NOT NULL,
  track_id    BLOB    NOT NULL REFERENCES tracks (id) ON DELETE CASCADE,
  dedupe_key  TEXT    NOT NULL,
  artist_keys TEXT    NOT NULL,
  served_at   INTEGER NOT NULL,
  PRIMARY KEY (session_id, position)
) STRICT;
