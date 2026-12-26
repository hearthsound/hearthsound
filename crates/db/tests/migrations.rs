//! Integration tests for opening and migrating a database file.
//!
//! The baseline replaced every migration of the releases before v0.1.7, so a
//! fresh file migrates through every bundled migration in one pass and a file
//! stamped by an older release is refused with a message that says what to do.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hearthsound_db::{Database, DbError, MIGRATOR};

/// The newest bundled migration version.
fn latest_version() -> i64 {
    MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap()
}

/// Opens a database in a fresh temporary directory.
async fn fresh(dir: &std::path::Path) -> Database {
    Database::open(&dir.join("hearthsound.db")).await.unwrap()
}

#[tokio::test]
async fn a_fresh_database_migrates_to_the_latest() {
    let dir = tempfile::tempdir().unwrap();
    let database = fresh(dir.path()).await;
    let outcome = database
        .migrate(&MIGRATOR, &dir.path().join("backups"))
        .await
        .unwrap();

    let latest = latest_version();
    assert_eq!(outcome.from, 0);
    assert_eq!(outcome.to, latest);
    assert_eq!(database.migration_version().await.unwrap(), latest);
    assert!(
        outcome.backup.is_none(),
        "a fresh file holds nothing to back up"
    );
}

#[tokio::test]
async fn the_recent_items_migration_backfills_album_plays_but_not_station_plays() {
    let dir = tempfile::tempdir().unwrap();
    let database = fresh(dir.path()).await;

    // Apply only the migrations before 0007, as a database created by the
    // previous release holds them.
    let partial_dir = tempfile::tempdir().unwrap();
    let shipped = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for entry in std::fs::read_dir(&shipped).unwrap() {
        let path = entry.unwrap().path();
        let Some(name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(version) = name
            .split('_')
            .next()
            .and_then(|prefix| prefix.parse::<i64>().ok())
        else {
            continue;
        };
        if version <= 6 {
            std::fs::copy(&path, partial_dir.path().join(&name)).unwrap();
        }
    }
    let partial = sqlx::migrate::Migrator::new(partial_dir.path())
        .await
        .unwrap();
    let before = database
        .migrate(&partial, &dir.path().join("backups"))
        .await
        .unwrap();
    assert_eq!(before.to, 6);

    let user = [1u8; 16];
    let album_played = [2u8; 16];
    let album_station = [3u8; 16];
    let track_played = [4u8; 16];
    let track_station = [5u8; 16];
    let session = [6u8; 16];
    let mut conn = database.writer().acquire().await.unwrap();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, created_at, updated_at) \
         VALUES (?, 'listener', 'Listener', 'hash', 0, 0)",
    )
    .bind(user.as_slice())
    .execute(&mut *conn)
    .await
    .unwrap();
    for (album, title) in [(album_played, "Played"), (album_station, "Station")] {
        sqlx::query(
            "INSERT INTO albums (id, title, sort_title, created_at, updated_at) \
             VALUES (?, ?, ?, 0, 0)",
        )
        .bind(album.as_slice())
        .bind(title)
        .bind(title.to_lowercase())
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    for (track, album, title) in [
        (track_played, album_played, "Played Song"),
        (track_station, album_station, "Station Song"),
    ] {
        sqlx::query(
            "INSERT INTO tracks (id, album_id, title, sort_title, availability, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'remote', 0, 0)",
        )
        .bind(track.as_slice())
        .bind(album.as_slice())
        .bind(title)
        .bind(title.to_lowercase())
        .execute(&mut *conn)
        .await
        .unwrap();
    }
    sqlx::query(
        "INSERT INTO plays (id, user_id, track_id, client, started_at, listened_ms, audio_delivered, scrobbled) \
         VALUES (?, ?, ?, NULL, 100, 0, 1, 0)",
    )
    .bind([7u8; 16].as_slice())
    .bind(user.as_slice())
    .bind(track_played.as_slice())
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO radio_sessions (id, user_id, seed_kind, seed_ref, title, pool, created_at, updated_at) \
         VALUES (?, ?, 'genre', '', 'Radio', '[]', 50, 50)",
    )
    .bind(session.as_slice())
    .bind(user.as_slice())
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO radio_session_tracks (session_id, position, track_id, dedupe_key, artist_keys, served_at) \
         VALUES (?, 0, ?, 'song', '[]', 200)",
    )
    .bind(session.as_slice())
    .bind(track_station.as_slice())
    .execute(&mut *conn)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO plays (id, user_id, track_id, client, started_at, listened_ms, audio_delivered, scrobbled) \
         VALUES (?, ?, ?, NULL, 200, 0, 1, 0)",
    )
    .bind([8u8; 16].as_slice())
    .bind(user.as_slice())
    .bind(track_station.as_slice())
    .execute(&mut *conn)
    .await
    .unwrap();
    drop(conn);

    let outcome = database
        .migrate(&MIGRATOR, &dir.path().join("backups"))
        .await
        .unwrap();
    assert_eq!(outcome.from, 6);
    assert_eq!(outcome.to, latest_version());

    let rows: Vec<(String, Vec<u8>, i64)> =
        sqlx::query_as("SELECT kind, ref, played_at FROM recent_items ORDER BY kind, ref")
            .fetch_all(database.readers())
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![("album".to_owned(), album_played.to_vec(), 100)],
        "the ordinary play fills its album and the station play does not"
    );
    database.close().await;
}

#[tokio::test]
async fn migrating_a_current_database_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let database = fresh(dir.path()).await;
    database
        .migrate(&MIGRATOR, &dir.path().join("backups"))
        .await
        .unwrap();
    let again = database
        .migrate(&MIGRATOR, &dir.path().join("backups"))
        .await
        .unwrap();

    let latest = latest_version();
    assert_eq!(again.from, latest);
    assert_eq!(again.to, latest);
    assert!(again.backup.is_none());
}

#[tokio::test]
async fn a_database_from_an_older_release_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let database = fresh(dir.path()).await;
    {
        let mut connection = database.writer().acquire().await.unwrap();
        sqlx::query(
            "CREATE TABLE _sqlx_migrations (version BIGINT PRIMARY KEY, description TEXT NOT NULL, \
             installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP, success BOOLEAN NOT NULL, \
             checksum BLOB NOT NULL, execution_time BIGINT NOT NULL)",
        )
        .execute(&mut *connection)
        .await
        .unwrap();
        for version in 1..=18 {
            sqlx::query(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
                 VALUES (?, 'initial', 1, x'00', 0)",
            )
            .bind(version)
            .execute(&mut *connection)
            .await
            .unwrap();
        }
    }

    let error = database
        .migrate(&MIGRATOR, &dir.path().join("backups"))
        .await
        .unwrap_err();

    assert!(matches!(error, DbError::LegacySchema), "{error}");
    assert!(error.to_string().contains("move the data directory aside"));
}
