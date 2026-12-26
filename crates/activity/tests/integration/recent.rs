//! Integration tests for the recently-played table.
//!
//! Every test runs against a temporary migrated database. The rows the table
//! references are created directly, because the table stores the ids of albums,
//! artists and playlists without foreign keys to them.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use hearthsound_activity::radio::StationSeed;
use hearthsound_activity::{RECENT_ITEMS_MAX, RecentItem, RecentItems};
use hearthsound_core::EntityId;
use hearthsound_library::LibraryRepository;
use uuid::Uuid;

use crate::common::{insert_album, insert_user, open_database};

#[tokio::test]
async fn a_second_pick_keeps_one_row_with_the_newer_time() {
    let dir = tempfile::tempdir().unwrap();
    let database = open_database(dir.path()).await;
    let user = insert_user(&database).await;
    let recent = RecentItems::new(&database);
    let album = Uuid::now_v7();
    let artist = Uuid::now_v7();

    recent
        .record(user, &RecentItem::Album(album), 100)
        .await
        .unwrap();
    recent
        .record(user, &RecentItem::Artist(artist), 200)
        .await
        .unwrap();
    recent
        .record(user, &RecentItem::Album(album), 300)
        .await
        .unwrap();

    let items = recent.list(user, 10).await.unwrap();
    assert_eq!(
        items,
        vec![
            (RecentItem::Album(album), 300),
            (RecentItem::Artist(artist), 200),
        ]
    );

    // An older pick of the same item leaves its newer time in place.
    recent
        .record(user, &RecentItem::Album(album), 50)
        .await
        .unwrap();
    let items = recent.list(user, 10).await.unwrap();
    assert_eq!(
        items,
        vec![
            (RecentItem::Album(album), 300),
            (RecentItem::Artist(artist), 200),
        ]
    );
}

#[tokio::test]
async fn the_oldest_item_is_dropped_after_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let database = open_database(dir.path()).await;
    let user = insert_user(&database).await;
    let recent = RecentItems::new(&database);

    let mut ids = Vec::new();
    for step in 0..RECENT_ITEMS_MAX {
        let id = Uuid::now_v7();
        ids.push(id);
        recent
            .record(user, &RecentItem::Album(id), step + 1)
            .await
            .unwrap();
    }
    let newest = Uuid::now_v7();
    recent
        .record(user, &RecentItem::Album(newest), RECENT_ITEMS_MAX + 1)
        .await
        .unwrap();

    let items = recent
        .list(user, u32::try_from(RECENT_ITEMS_MAX).unwrap())
        .await
        .unwrap();
    assert_eq!(items.len(), usize::try_from(RECENT_ITEMS_MAX).unwrap());
    assert_eq!(items[0], (RecentItem::Album(newest), RECENT_ITEMS_MAX + 1));
    assert!(
        !items
            .iter()
            .any(|(item, _)| *item == RecentItem::Album(ids[0])),
        "the oldest item must be dropped"
    );
    assert!(
        items
            .iter()
            .any(|(item, _)| *item == RecentItem::Album(ids[1])),
        "the second oldest item must stay"
    );
}

#[tokio::test]
async fn every_station_seed_round_trips_through_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let database = open_database(dir.path()).await;
    let user = insert_user(&database).await;
    let recent = RecentItems::new(&database);

    let seeds = [
        StationSeed::Track(Uuid::now_v7()),
        StationSeed::Artist(Uuid::now_v7()),
        StationSeed::Album(Uuid::now_v7()),
        StationSeed::Playlist(Uuid::now_v7()),
        StationSeed::Genre("hip-hop".to_owned()),
    ];
    for (index, seed) in seeds.iter().enumerate() {
        recent
            .record(
                user,
                &RecentItem::Station(seed.clone()),
                i64::try_from(index).unwrap() + 1,
            )
            .await
            .unwrap();
    }
    let items = recent.list(user, 10).await.unwrap();
    let stored: Vec<RecentItem> = items.into_iter().map(|(item, _)| item).collect();
    for seed in seeds.into_iter().rev() {
        assert!(
            stored.contains(&RecentItem::Station(seed.clone())),
            "missing {seed:?} in {stored:?}"
        );
    }
}

#[tokio::test]
async fn recording_a_track_album_records_the_album_and_skips_tracks_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let database = open_database(dir.path()).await;
    let user = insert_user(&database).await;
    let library = LibraryRepository::new(&database);
    let (album, tracks) = insert_album(&library).await;
    let recent = RecentItems::new(&database);

    recent
        .record_track_album(user, tracks[0], 100)
        .await
        .unwrap();
    let items = recent.list(user, 10).await.unwrap();
    assert_eq!(items, vec![(RecentItem::Album(album), 100)]);

    let loose = Uuid::now_v7();
    let now = 0;
    sqlx::query(
        "INSERT INTO tracks (id, title, sort_title, availability, created_at, updated_at) \
         VALUES (?, 'Loose', 'loose', 'remote', ?, ?)",
    )
    .bind(loose.as_bytes().as_slice())
    .bind(now)
    .bind(now)
    .execute(database.writer())
    .await
    .unwrap();
    recent.record_track_album(user, loose, 200).await.unwrap();
    let items = recent.list(user, 10).await.unwrap();
    assert_eq!(items, vec![(RecentItem::Album(album), 100)]);

    let unknown = EntityId::from_uuid(hearthsound_core::IdPrefix::Track, Uuid::now_v7());
    recent
        .record_track_album(user, unknown.uuid(), 300)
        .await
        .unwrap();
    let items = recent.list(user, 10).await.unwrap();
    assert_eq!(items, vec![(RecentItem::Album(album), 100)]);
}
