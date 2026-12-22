//! Integration tests for upgrading a database of a released version in place.
//!
//! Every `fixtures/release-v*.sql` file is a `sqlite3 .dump` of a database that
//! release created and indexed a small library into. From v0.1.7 on, every
//! release upgrades the previous one in place: a fixture loads into a fresh
//! file and the bundled migrator takes it to the latest version without
//! complaint, and a migration arriving after the release applies on top of it
//! instead of being mistaken for a legacy schema.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use hearthsound_db::{Database, MIGRATOR};

/// The dump files of released databases, sorted by name.
///
/// # Panics
///
/// Panics when the fixture directory cannot be read or holds no dump, which
/// would make every test below vacuous.
fn release_dumps() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut dumps: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|source| panic!("cannot read {}: {source}", dir.display()))
        .filter_map(|entry| {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            (name.starts_with("release-v") && name.ends_with(".sql")).then_some(path)
        })
        .collect();
    dumps.sort();
    assert!(
        !dumps.is_empty(),
        "no release-v*.sql dump in {}",
        dir.display()
    );
    dumps
}

/// Loads one dump into a fresh database file through the writer connection.
///
/// # Panics
///
/// Panics when the temporary directory or the dump cannot be created or read,
/// or when the dump cannot be executed.
async fn load_dump(dump: &Path) -> (Database, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let database = Database::open(&dir.path().join("hearthsound.db"))
        .await
        .unwrap();
    // The dump is a fixture of this repository, generated from a throwaway
    // local database, so it holds no untrusted data.
    let sql = std::fs::read_to_string(dump).unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(database.writer())
        .await
        .unwrap();
    (database, dir)
}

#[tokio::test]
async fn a_release_database_migrates_in_place() {
    let latest = MIGRATOR
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap();
    for dump in release_dumps() {
        let (database, dir) = load_dump(&dump).await;
        let outcome = database
            .migrate(&MIGRATOR, &dir.path().join("backups"))
            .await
            .unwrap();

        assert_eq!(outcome.to, latest, "{}", dump.display());
        assert_eq!(database.migration_version().await.unwrap(), latest);
        let users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(database.readers())
            .await
            .unwrap();
        let files: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_files")
            .fetch_one(database.readers())
            .await
            .unwrap();
        assert_eq!(users, 1, "{}", dump.display());
        assert_eq!(files, 2, "{}", dump.display());
        database.close().await;
    }
}

#[tokio::test]
async fn a_release_database_takes_a_later_migration() {
    let dump = release_dumps().remove(0);
    let (database, dir) = load_dump(&dump).await;

    // The shipped migrations plus a probe, standing in for the next release's
    // migration set.
    let probe_dir = tempfile::tempdir().unwrap();
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    let mut latest = 0_i64;
    for entry in std::fs::read_dir(shipped).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "sql") {
            let file_name = path.file_name().unwrap();
            if let Some(prefix) = file_name.to_str().and_then(|name| name.split('_').next())
                && let Ok(version) = prefix.parse::<i64>()
            {
                latest = latest.max(version);
            }
            std::fs::copy(&path, probe_dir.path().join(file_name)).unwrap();
        }
    }
    let probe_version = latest + 1;
    std::fs::write(
        probe_dir
            .path()
            .join(format!("{probe_version:04}_probe.sql")),
        "CREATE TABLE release_probe (id INTEGER PRIMARY KEY);\n",
    )
    .unwrap();
    let migrator = sqlx::migrate::Migrator::new(probe_dir.path())
        .await
        .unwrap();

    let outcome = database
        .migrate(&migrator, &dir.path().join("backups"))
        .await
        .unwrap();
    assert_eq!(outcome.to, probe_version, "{}", dump.display());
    assert_eq!(database.migration_version().await.unwrap(), probe_version);

    // A second pass over the migrated database must not mistake the new
    // version for a legacy schema: every release migrates at startup.
    let again = database
        .migrate(&migrator, &dir.path().join("backups"))
        .await
        .unwrap();
    assert_eq!(again.from, probe_version);
    assert_eq!(again.to, probe_version);
    database.close().await;
}
