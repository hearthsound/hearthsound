CREATE TABLE recent_items (
  user_id   BLOB    NOT NULL REFERENCES users (id) ON DELETE CASCADE,
  kind      TEXT    NOT NULL CHECK (kind IN ('album', 'artist', 'playlist', 'track-station',
              'artist-station', 'album-station', 'playlist-station', 'genre-station')),
  ref       BLOB    NOT NULL,
  played_at INTEGER NOT NULL,
  PRIMARY KEY (user_id, kind, ref)
) STRICT;

CREATE INDEX recent_items_user_idx ON recent_items (user_id, played_at);

INSERT INTO recent_items (user_id, kind, ref, played_at)
SELECT p.user_id, 'album', t.album_id, MAX(p.started_at)
FROM plays p
JOIN tracks t ON t.id = p.track_id
WHERE t.album_id IS NOT NULL
  AND NOT EXISTS (
    SELECT 1
    FROM radio_session_tracks rst
    JOIN radio_sessions rs ON rs.id = rst.session_id
    WHERE rs.user_id = p.user_id
      AND rst.track_id = p.track_id
      AND rs.created_at <= p.started_at
  )
GROUP BY p.user_id, t.album_id;
