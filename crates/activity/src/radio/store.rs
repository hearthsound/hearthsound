//! Persistence of radio sessions and their served tracks.
//!
//! A session stores its seed kind, seed reference, title, candidate pool and
//! drift-expansion keys. Each served track is a row ordered by position, which
//! gives the station its history for spacing and duplicate checks.

use serde_json::json;
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::radio::pool::{Candidate, ServedRow};
use crate::radio::seed::SeedSong;
use crate::radio::{RadioError, RadioSeedKind};

/// One loaded radio session.
#[derive(Debug, Clone)]
pub(crate) struct SessionRow {
    /// The seed kind.
    pub kind: RadioSeedKind,
    /// The seed reference.
    pub seed_ref: String,
    /// The seed songs the station expands from.
    pub seeds: Vec<SeedSong>,
    /// The candidate pool.
    pub pool: Vec<Candidate>,
    /// Expansion keys already answered by a source.
    pub expanded: Vec<String>,
}

/// A session together with its served rows.
#[derive(Debug, Clone)]
pub(crate) struct LoadedSession {
    /// The session row.
    pub row: SessionRow,
    /// The served rows, oldest first.
    pub served: Vec<ServedRow>,
}

/// Prunes a listener's older sessions and keeps the newest 20.
///
/// # Parameters
///
/// - `conn`: the connection to write on.
/// - `user`: the listener.
/// - `cutoff`: sessions updated before this instant are pruned.
///
/// # Errors
///
/// Returns [`RadioError::Database`] when a statement fails.
pub(crate) async fn prune_sessions(
    conn: &mut SqliteConnection,
    user: Uuid,
    cutoff: i64,
) -> Result<(), RadioError> {
    sqlx::query(
        "DELETE FROM radio_sessions WHERE user_id = ? AND (updated_at < ? \
         OR id NOT IN (SELECT id FROM radio_sessions WHERE user_id = ? \
                       ORDER BY updated_at DESC, id DESC LIMIT ?))",
    )
    .bind(user.as_bytes().as_slice())
    .bind(cutoff)
    .bind(user.as_bytes().as_slice())
    .bind(crate::radio::SESSIONS_PER_USER as i64)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Inserts a new radio session.
///
/// # Parameters
///
/// - `conn`: the connection to write on.
/// - `id`: the session id.
/// - `user`: the listener.
/// - `kind`: the seed kind.
/// - `seed_ref`: the seed reference.
/// - `title`: the station title.
/// - `seeds`: the seed songs the station expands from.
/// - `pool`: the initial candidate pool.
/// - `now`: the current time in unix milliseconds.
///
/// # Errors
///
/// Returns [`RadioError`] when serialization or the insert fails.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn insert_session(
    conn: &mut SqliteConnection,
    id: Uuid,
    user: Uuid,
    kind: RadioSeedKind,
    seed_ref: &str,
    title: &str,
    seeds: &[SeedSong],
    pool: &[Candidate],
    now: i64,
) -> Result<(), RadioError> {
    let pool =
        serde_json::to_string(pool).map_err(|error| RadioError::Corrupt(error.to_string()))?;
    let seeds =
        serde_json::to_string(seeds).map_err(|error| RadioError::Corrupt(error.to_string()))?;
    sqlx::query(
        "INSERT INTO radio_sessions (id, user_id, seed_kind, seed_ref, title, seeds, pool, \
                                     expanded, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, '[]', ?, ?)",
    )
    .bind(id.as_bytes().as_slice())
    .bind(user.as_bytes().as_slice())
    .bind(kind.as_str())
    .bind(seed_ref)
    .bind(title)
    .bind(seeds)
    .bind(pool)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The stored columns of one radio session row.
type StoredSessionRow = (Vec<u8>, String, String, String, String, String, i64);

/// Loads one session owned by a listener.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `user`: the listener.
/// - `session`: the session id.
/// - `now`: the current time in unix milliseconds.
///
/// # Returns
///
/// The session and its served rows, or [`RadioError::NotFound`] when it does
/// not exist, belongs to another listener, or has expired.
///
/// # Errors
///
/// Returns [`RadioError`] when a read or decoding fails.
pub(crate) async fn load_session(
    conn: &mut SqliteConnection,
    user: Uuid,
    session: Uuid,
    now: i64,
) -> Result<LoadedSession, RadioError> {
    let row: Option<StoredSessionRow> = sqlx::query_as(
        "SELECT user_id, seed_kind, seed_ref, seeds, pool, expanded, updated_at \
         FROM radio_sessions WHERE id = ?",
    )
    .bind(session.as_bytes().as_slice())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((user_bytes, kind_text, seed_ref, seeds_text, pool_text, expanded_text, updated_at)) =
        row
    else {
        return Err(RadioError::NotFound);
    };
    let owner = super::seed::decode_blob(&user_bytes)?;
    if owner != user {
        return Err(RadioError::NotFound);
    }
    if updated_at < now - crate::radio::SESSION_TTL_MS {
        return Err(RadioError::NotFound);
    }
    let kind = RadioSeedKind::parse(&kind_text)
        .ok_or_else(|| RadioError::Corrupt(format!("unknown radio seed kind `{kind_text}`")))?;
    let seeds: Vec<SeedSong> = serde_json::from_str(&seeds_text)
        .map_err(|error| RadioError::Corrupt(error.to_string()))?;
    let pool: Vec<Candidate> =
        serde_json::from_str(&pool_text).map_err(|error| RadioError::Corrupt(error.to_string()))?;
    let expanded: Vec<String> = serde_json::from_str(&expanded_text)
        .map_err(|error| RadioError::Corrupt(error.to_string()))?;

    let rows: Vec<(Vec<u8>, String, String)> = sqlx::query_as(
        "SELECT track_id, dedupe_key, artist_keys FROM radio_session_tracks \
         WHERE session_id = ? ORDER BY position ASC",
    )
    .bind(session.as_bytes().as_slice())
    .fetch_all(&mut *conn)
    .await?;
    let mut served = Vec::with_capacity(rows.len());
    for (track_bytes, dedupe_key, artist_text) in rows {
        let track_id = super::seed::decode_blob(&track_bytes)?;
        let artist_keys: Vec<String> = serde_json::from_str(&artist_text)
            .map_err(|error| RadioError::Corrupt(error.to_string()))?;
        served.push(ServedRow {
            track_id,
            dedupe_key,
            artist_keys,
        });
    }

    Ok(LoadedSession {
        row: SessionRow {
            kind,
            seed_ref,
            seeds,
            pool,
            expanded,
        },
        served,
    })
}

/// Persists one selection call's served rows, pool and expanded keys.
///
/// # Parameters
///
/// - `conn`: the connection to write on.
/// - `session`: the session id.
/// - `served`: the new served rows in order.
/// - `start_position`: the position of the first new row.
/// - `pool`: the updated candidate pool.
/// - `expanded`: the updated drift-expansion keys.
/// - `now`: the current time in unix milliseconds.
///
/// # Errors
///
/// Returns [`RadioError`] when serialization or a statement fails.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_selection(
    conn: &mut SqliteConnection,
    session: Uuid,
    served: &[ServedRow],
    start_position: i64,
    pool: &[Candidate],
    expanded: &[String],
    now: i64,
) -> Result<(), RadioError> {
    let pool_text =
        serde_json::to_string(pool).map_err(|error| RadioError::Corrupt(error.to_string()))?;
    let expanded_text =
        serde_json::to_string(expanded).map_err(|error| RadioError::Corrupt(error.to_string()))?;
    sqlx::query("UPDATE radio_sessions SET pool = ?, expanded = ?, updated_at = ? WHERE id = ?")
        .bind(pool_text)
        .bind(expanded_text)
        .bind(now)
        .bind(session.as_bytes().as_slice())
        .execute(&mut *conn)
        .await?;
    for (offset, row) in served.iter().enumerate() {
        let artist_keys = json!(row.artist_keys).to_string();
        sqlx::query(
            "INSERT INTO radio_session_tracks \
                 (session_id, position, track_id, dedupe_key, artist_keys, served_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(session.as_bytes().as_slice())
        .bind(start_position + offset as i64)
        .bind(row.track_id.as_bytes().as_slice())
        .bind(&row.dedupe_key)
        .bind(artist_keys)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

/// Deletes one radio session and its served rows.
///
/// # Parameters
///
/// - `conn`: the connection to write on.
/// - `session`: the session id.
///
/// # Errors
///
/// Returns [`RadioError::Database`] when the delete fails.
pub(crate) async fn delete_session(
    conn: &mut SqliteConnection,
    session: Uuid,
) -> Result<(), RadioError> {
    sqlx::query("DELETE FROM radio_sessions WHERE id = ?")
        .bind(session.as_bytes().as_slice())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Returns the next position of a session's served rows.
///
/// # Parameters
///
/// - `conn`: the connection to read on.
/// - `session`: the session id.
///
/// # Returns
///
/// One more than the largest stored position, or zero for an empty session.
///
/// # Errors
///
/// Returns [`RadioError::Database`] when the read fails.
pub(crate) async fn next_position(
    conn: &mut SqliteConnection,
    session: Uuid,
) -> Result<i64, RadioError> {
    let next: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(position) + 1, 0) FROM radio_session_tracks WHERE session_id = ?",
    )
    .bind(session.as_bytes().as_slice())
    .fetch_one(&mut *conn)
    .await?;
    Ok(next)
}
