//! Integration tests for the radio engine.
//!
//! A deterministic [`RadioSource`] supplies the discovery lists, while a
//! temporary database holds the catalog rows, plays and dislikes the engine
//! reads. Assertions cover station order, exclusions, spacing, persistence and
//! the Recommended Stations shelf.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;

use async_trait::async_trait;
use hearthsound_activity::radio::{
    DRIFT_LIMIT, RadioError, RadioOptions, RadioSeed, RadioService, RadioSource, StationSeed,
};
use hearthsound_core::providers::{ArtistSeed, SuggestedArtist, SuggestedTrack, TrackSeed};
use hearthsound_core::{Availability, EntityId, IdPrefix};
use hearthsound_db::Database;
use hearthsound_library::{AlbumInput, ArtistCredit, LibraryRepository, TrackInput};
use uuid::Uuid;

use crate::common::open_database;

/// A deterministic discovery source for engine tests.
#[derive(Default)]
struct FakeRadioSource {
    similar_tracks: HashMap<String, Vec<SuggestedTrack>>,
    similar_artists: HashMap<String, Vec<SuggestedArtist>>,
    artist_top_tracks: HashMap<String, Vec<SuggestedTrack>>,
    genre_top_tracks: HashMap<String, Vec<SuggestedTrack>>,
    genre_top_artists: HashMap<String, Vec<SuggestedArtist>>,
    resolved: HashMap<String, EntityId>,
    available: bool,
}

impl FakeRadioSource {
    fn new() -> FakeRadioSource {
        FakeRadioSource {
            available: true,
            ..FakeRadioSource::default()
        }
    }
}

#[async_trait]
impl RadioSource for FakeRadioSource {
    async fn similar_tracks(
        &self,
        seed: &TrackSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError> {
        if limit == DRIFT_LIMIT {
            return Ok(Vec::new());
        }
        Ok(self
            .similar_tracks
            .get(&seed.title)
            .cloned()
            .unwrap_or_default())
    }

    async fn similar_artists(
        &self,
        seed: &ArtistSeed,
        _limit: u32,
    ) -> Result<Vec<SuggestedArtist>, RadioError> {
        Ok(self
            .similar_artists
            .get(&seed.name)
            .cloned()
            .unwrap_or_default())
    }

    async fn artist_top_tracks(
        &self,
        seed: &ArtistSeed,
        _limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError> {
        Ok(self
            .artist_top_tracks
            .get(&seed.name)
            .cloned()
            .unwrap_or_default())
    }

    async fn genre_top_tracks(
        &self,
        genre: &str,
        _limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError> {
        Ok(self
            .genre_top_tracks
            .get(genre)
            .cloned()
            .unwrap_or_default())
    }

    async fn genre_top_artists(
        &self,
        genre: &str,
        _limit: u32,
    ) -> Result<Vec<SuggestedArtist>, RadioError> {
        Ok(self
            .genre_top_artists
            .get(genre)
            .cloned()
            .unwrap_or_default())
    }

    async fn resolve_track(
        &self,
        suggestion: &SuggestedTrack,
    ) -> Result<Option<EntityId>, RadioError> {
        Ok(self.resolved.get(&suggestion.title).copied())
    }

    fn available(&self) -> bool {
        self.available
    }
}

/// Builds a suggested track.
fn suggestion(title: &str, artist: &str) -> SuggestedTrack {
    SuggestedTrack {
        title: title.to_owned(),
        artists: vec![artist.to_owned()],
        album: None,
        duration_ms: None,
        ids: Vec::new(),
        score: None,
    }
}

/// Inserts a user row and returns its id.
async fn insert_user(database: &Database, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, password_hash, created_at, updated_at) \
         VALUES (?, ?, 'Test User', 'not-a-hash', 0, 0)",
    )
    .bind(id.as_bytes().as_slice())
    .bind(name)
    .execute(database.writer())
    .await
    .unwrap();
    id
}

/// Inserts a remote track with one credited artist and optional genres.
async fn add_track(
    library: &LibraryRepository,
    title: &str,
    artist: &str,
    genres: &[&str],
) -> Uuid {
    let input = TrackInput::new(title, Availability::Remote);
    let genres: Vec<String> = genres.iter().map(|genre| (*genre).to_owned()).collect();
    library
        .insert_track(&input, &[ArtistCredit::new(artist, "main")], &genres)
        .await
        .unwrap()
        .uuid()
}

/// Inserts a remote track in an album.
async fn add_album_track(
    library: &LibraryRepository,
    title: &str,
    artist: &str,
    album_title: &str,
) -> (Uuid, Uuid) {
    let mut album = AlbumInput::new(album_title);
    album.display_artist = Some(artist.to_owned());
    let album_id = library
        .upsert_album(&album, &[ArtistCredit::new(artist, "main")])
        .await
        .unwrap()
        .uuid();
    let mut input = TrackInput::new(title, Availability::Remote);
    input.album_id = Some(EntityId::from_uuid(IdPrefix::Album, album_id));
    let track_id = library
        .insert_track(&input, &[ArtistCredit::new(artist, "main")], &[])
        .await
        .unwrap()
        .uuid();
    (track_id, album_id)
}

/// Reads an artist row id by its display name.
async fn artist_id(database: &Database, name: &str) -> Uuid {
    let bytes: Vec<u8> = sqlx::query_scalar("SELECT id FROM artists WHERE name = ?")
        .bind(name)
        .fetch_one(database.writer())
        .await
        .unwrap();
    Uuid::from_slice(&bytes).unwrap()
}

/// Records a delivered play.
async fn add_play(database: &Database, user: Uuid, track: Uuid, started_at: i64) {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO plays (id, user_id, track_id, client, started_at, listened_ms, \
                            audio_delivered, scrobbled) \
         VALUES (?, ?, ?, 'web', ?, 180000, 1, 1)",
    )
    .bind(id.as_bytes().as_slice())
    .bind(user.as_bytes().as_slice())
    .bind(track.as_bytes().as_slice())
    .bind(started_at)
    .execute(database.writer())
    .await
    .unwrap();
}

/// Adds a like or dislike of an entity.
async fn add_feedback(database: &Database, user: Uuid, kind: &str, id: Uuid, value: &str) {
    sqlx::query(
        "INSERT INTO user_feedback (user_id, entity_kind, entity_id, value, at) \
         VALUES (?, ?, ?, ?, 0)",
    )
    .bind(user.as_bytes().as_slice())
    .bind(kind)
    .bind(id.as_bytes().as_slice())
    .bind(value)
    .execute(database.writer())
    .await
    .unwrap();
}

/// Creates a driver over a temporary database, user and seed track.
async fn setup() -> (tempfile::TempDir, Database, LibraryRepository, Uuid, Uuid) {
    let dir = tempfile::tempdir().unwrap();
    let database = open_database(dir.path()).await;
    let library = LibraryRepository::new(&database);
    let user = insert_user(&database, "radio-user").await;
    let seed = add_track(&library, "Seed Song", "Seed Artist", &[]).await;
    (dir, database, library, user, seed)
}

#[tokio::test]
async fn track_radio_starts_with_the_seed() {
    let (_dir, database, library, user, seed) = setup().await;
    let first = add_track(&library, "First", "Artist A", &[]).await;
    let second = add_track(&library, "Second", "Artist B", &[]).await;
    let mut source = FakeRadioSource::new();
    source.similar_tracks.insert(
        "Seed Song".to_owned(),
        vec![
            suggestion("Seed Song", "Seed Artist"),
            suggestion("First", "Artist A"),
            suggestion("Second", "Artist B"),
        ],
    );
    source.resolved.insert(
        "First".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, first),
    );
    source.resolved.insert(
        "Second".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, second),
    );
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(5),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    assert_eq!(started.tracks[0], seed);
    assert_eq!(started.tracks.len(), 3);
}

#[tokio::test]
async fn dislikes_are_excluded() {
    let (_dir, database, library, user, seed) = setup().await;
    let track_disliked = add_track(&library, "Disliked Track", "Artist A", &[]).await;
    let (album_track, album_id) =
        add_album_track(&library, "Album Track", "Artist B", "Bad Album").await;
    let artist_disliked = add_track(&library, "Artist Disliked", "Bad Artist", &[]).await;
    let allowed = add_track(&library, "Allowed", "Good Artist", &[]).await;
    add_feedback(&database, user, "track", track_disliked, "dislike").await;
    add_feedback(&database, user, "album", album_id, "dislike").await;
    add_feedback(
        &database,
        user,
        "artist",
        artist_id(&database, "Bad Artist").await,
        "dislike",
    )
    .await;
    let mut source = FakeRadioSource::new();
    source.similar_tracks.insert(
        "Seed Song".to_owned(),
        vec![
            suggestion("Disliked Track", "Artist A"),
            suggestion("Album Track", "Artist B"),
            suggestion("Artist Disliked", "Bad Artist"),
            suggestion("Allowed", "Good Artist"),
        ],
    );
    for (title, id) in [
        ("Disliked Track", track_disliked),
        ("Album Track", album_track),
        ("Artist Disliked", artist_disliked),
        ("Allowed", allowed),
    ] {
        source
            .resolved
            .insert(title.to_owned(), EntityId::from_uuid(IdPrefix::Track, id));
    }
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(10),
            RadioOptions::default(),
        )
        .await
        .unwrap();
    let mut all = started.tracks;
    all.extend(
        service
            .next(
                user,
                started.session,
                &[],
                Some(10),
                RadioOptions::default(),
            )
            .await
            .unwrap(),
    );
    all.extend(
        service
            .next(
                user,
                started.session,
                &[],
                Some(10),
                RadioOptions::default(),
            )
            .await
            .unwrap(),
    );

    for excluded in [track_disliked, album_track, artist_disliked] {
        assert!(!all.contains(&excluded));
    }
    assert!(all.contains(&seed));
    assert!(all.contains(&allowed));
}

#[tokio::test]
async fn recent_plays_are_excluded() {
    let (_dir, database, library, user, seed) = setup().await;
    let mut tracks = Vec::new();
    for index in 0..51 {
        let track = add_track(&library, &format!("Recent {index}"), "Recent Artist", &[]).await;
        tracks.push(track);
    }
    let mut suggestions = Vec::new();
    for (index, track) in tracks.iter().enumerate() {
        add_play(&database, user, *track, 1_000 + index as i64).await;
        suggestions.push(suggestion(&format!("Recent {index}"), "Recent Artist"));
    }
    let mut source = FakeRadioSource::new();
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), suggestions);
    for (index, track) in tracks.iter().enumerate() {
        source.resolved.insert(
            format!("Recent {index}"),
            EntityId::from_uuid(IdPrefix::Track, *track),
        );
    }
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(5),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    assert!(
        started.tracks.contains(&tracks[0]),
        "the 51st newest play may serve"
    );
    for track in &tracks[1..] {
        assert!(
            !started.tracks.contains(track),
            "the newest 50 plays never serve"
        );
    }
}

#[tokio::test]
async fn duplicates_are_excluded() {
    let (_dir, database, library, user, seed) = setup().await;
    let first = add_track(&library, "Same", "Dup Artist", &[]).await;
    let second = add_track(&library, "Same", "Dup Artist", &[]).await;
    let other = add_track(&library, "Other", "Other Artist", &[]).await;
    let excluded = add_track(&library, "Excluded", "Excluded Artist", &[]).await;
    let mut source = FakeRadioSource::new();
    source.similar_tracks.insert(
        "Seed Song".to_owned(),
        vec![
            suggestion("Same", "Dup Artist"),
            suggestion("Same", "Dup Artist"),
            suggestion("Other", "Other Artist"),
            suggestion("Excluded", "Excluded Artist"),
        ],
    );
    source.resolved.insert(
        "Same".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, first),
    );
    source.resolved.insert(
        "Other".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, other),
    );
    source.resolved.insert(
        "Excluded".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, excluded),
    );
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[excluded],
            Some(10),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    assert!(started.tracks.contains(&other));
    assert!(!started.tracks.contains(&excluded));
    assert_eq!(started.tracks.iter().filter(|id| **id == first).count(), 1);
    assert!(!started.tracks.contains(&second));
}

#[tokio::test]
async fn artist_spacing_holds() {
    let (_dir, database, library, user, seed) = setup().await;
    let mut suggestions = Vec::new();
    let mut by_id: HashMap<Uuid, String> = HashMap::new();
    let mut source = FakeRadioSource::new();
    for artist in ["A", "B", "C", "D", "E", "F"] {
        for number in 0..10 {
            let title = format!("{artist}{number}");
            let track = add_track(&library, &title, artist, &[]).await;
            by_id.insert(track, artist.to_owned());
            suggestions.push(suggestion(&title, artist));
            source
                .resolved
                .insert(title, EntityId::from_uuid(IdPrefix::Track, track));
        }
    }
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), suggestions);
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(25),
            RadioOptions { artist_spacing: 4 },
        )
        .await
        .unwrap();
    let mut served = started.tracks;
    served.extend(
        service
            .next(
                user,
                started.session,
                &[],
                Some(6),
                RadioOptions { artist_spacing: 4 },
            )
            .await
            .unwrap(),
    );
    let candidates: Vec<String> = served
        .into_iter()
        .filter(|id| *id != seed)
        .filter_map(|id| by_id.get(&id).cloned())
        .collect();
    assert_eq!(candidates.len(), 30);
    for window in candidates.windows(5) {
        let mut set = std::collections::HashSet::new();
        for artist in window {
            assert!(
                set.insert(artist),
                "an artist repeated inside five songs: {window:?}"
            );
        }
    }
}

#[tokio::test]
async fn spacing_relaxes_when_one_artist_remains() {
    let (_dir, database, library, user, seed) = setup().await;
    let mut source = FakeRadioSource::new();
    let mut suggestions = Vec::new();
    for index in 0..3 {
        let title = format!("Solo {index}");
        let track = add_track(&library, &title, "Solo Artist", &[]).await;
        suggestions.push(suggestion(&title, "Solo Artist"));
        source
            .resolved
            .insert(title, EntityId::from_uuid(IdPrefix::Track, track));
    }
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), suggestions);
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(5),
            RadioOptions { artist_spacing: 4 },
        )
        .await
        .unwrap();

    assert_eq!(started.tracks.len(), 4);
}

#[tokio::test]
async fn playlist_vibe_ranks_consensus_first() {
    let (_dir, database, library, user, seed) = setup().await;
    let seed1 = add_track(&library, "Seed1", "A", &[]).await;
    let seed2 = add_track(&library, "Seed2", "B", &[]).await;
    let seed3 = add_track(&library, "Seed3", "C", &[]).await;
    let consensus = add_track(&library, "Consensus", "D", &[]).await;
    let unique1 = add_track(&library, "U1", "E", &[]).await;
    let playlist_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO playlists (id, owner_user_id, name, is_public, is_temporary, created_at, \
                                updated_at) VALUES (?, ?, 'Vibe', 0, 0, 0, 0)",
    )
    .bind(playlist_id.as_bytes().as_slice())
    .bind(user.as_bytes().as_slice())
    .execute(database.writer())
    .await
    .unwrap();
    for (position, track) in [seed1, seed2, seed3].iter().enumerate() {
        sqlx::query(
            "INSERT INTO playlist_tracks (playlist_id, position, track_id, added_at) \
             VALUES (?, ?, ?, 0)",
        )
        .bind(playlist_id.as_bytes().as_slice())
        .bind(position as i64)
        .bind(track.as_bytes().as_slice())
        .execute(database.writer())
        .await
        .unwrap();
    }
    let mut source = FakeRadioSource::new();
    for title in ["Seed1", "Seed2", "Seed3"] {
        source.similar_tracks.insert(
            title.to_owned(),
            vec![
                suggestion("Consensus", "D"),
                suggestion("U1", "E"),
                suggestion("Seed1", "A"),
            ],
        );
    }
    source.resolved.insert(
        "Consensus".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, consensus),
    );
    source.resolved.insert(
        "U1".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, unique1),
    );
    source.resolved.insert(
        "Seed1".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, seed1),
    );
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Playlist(playlist_id),
            &[],
            Some(10),
            RadioOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(started.tracks.first(), Some(&consensus));
    let mut all = started.tracks;
    all.extend(
        service
            .next(
                user,
                started.session,
                &[],
                Some(10),
                RadioOptions::default(),
            )
            .await
            .unwrap(),
    );
    for own in [seed, seed1, seed2, seed3] {
        assert!(!all.contains(&own));
    }
}

#[tokio::test]
async fn library_membership_has_no_influence() {
    let (_dir, database, library, user, seed) = setup().await;
    let database = std::sync::Arc::new(database);
    let first = add_track(&library, "First", "Artist One", &[]).await;
    let second = add_track(&library, "Second", "Artist Two", &[]).await;
    let mut source = FakeRadioSource::new();
    source.similar_tracks.insert(
        "Seed Song".to_owned(),
        vec![
            suggestion("First", "Artist One"),
            suggestion("Second", "Artist Two"),
        ],
    );
    source.resolved.insert(
        "First".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, first),
    );
    source.resolved.insert(
        "Second".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, second),
    );
    let service = RadioService::new(
        std::sync::Arc::clone(&database),
        std::sync::Arc::new(source),
    );

    let before = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(5),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    sqlx::query("UPDATE tracks SET availability = 'local' WHERE id IN (?, ?)")
        .bind(first.as_bytes().as_slice())
        .bind(second.as_bytes().as_slice())
        .execute(database.writer())
        .await
        .unwrap();
    for track in [first, second] {
        sqlx::query(
            "INSERT INTO user_library (user_id, entity_kind, entity_id, origin, added_at) \
             VALUES (?, 'track', ?, 'saved', 0)",
        )
        .bind(user.as_bytes().as_slice())
        .bind(track.as_bytes().as_slice())
        .execute(database.writer())
        .await
        .unwrap();
    }

    let after = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(5),
            RadioOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(before.tracks, after.tracks);
}

#[tokio::test]
async fn exhausted_station_answers_empty() {
    let (_dir, database, library, user, seed) = setup().await;
    let only = add_track(&library, "Only", "Solo", &[]).await;
    let mut source = FakeRadioSource::new();
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), vec![suggestion("Only", "Solo")]);
    source.resolved.insert(
        "Only".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, only),
    );
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(5),
            RadioOptions::default(),
        )
        .await
        .unwrap();
    let next = service
        .next(user, started.session, &[], Some(5), RadioOptions::default())
        .await
        .unwrap();

    assert!(next.is_empty());
}

#[tokio::test]
async fn foreign_session_is_not_found() {
    let (_dir, database, library, _user, seed) = setup().await;
    let owner = insert_user(&database, "owner").await;
    let other = insert_user(&database, "other").await;
    let only = add_track(&library, "Only", "Solo", &[]).await;
    let mut source = FakeRadioSource::new();
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), vec![suggestion("Only", "Solo")]);
    source.resolved.insert(
        "Only".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, only),
    );
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let started = service
        .start(
            owner,
            RadioSeed::Track(seed),
            &[],
            Some(5),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    assert!(matches!(
        service
            .next(
                other,
                started.session,
                &[],
                Some(5),
                RadioOptions::default()
            )
            .await,
        Err(RadioError::NotFound)
    ));
}

#[tokio::test]
async fn sessions_are_pruned() {
    let (_dir, database, library, user, seed) = setup().await;
    let database = std::sync::Arc::new(database);
    let only = add_track(&library, "Only", "Solo", &[]).await;
    let mut source = FakeRadioSource::new();
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), vec![suggestion("Only", "Solo")]);
    source.resolved.insert(
        "Only".to_owned(),
        EntityId::from_uuid(IdPrefix::Track, only),
    );
    let service = RadioService::new(
        std::sync::Arc::clone(&database),
        std::sync::Arc::new(source),
    );

    let mut first_session = None;
    for _ in 0..21 {
        let started = service
            .start(
                user,
                RadioSeed::Track(seed),
                &[],
                Some(5),
                RadioOptions::default(),
            )
            .await
            .unwrap();
        if first_session.is_none() {
            first_session = Some(started.session);
        }
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM radio_sessions WHERE user_id = ?")
        .bind(user.as_bytes().as_slice())
        .fetch_one(database.writer())
        .await
        .unwrap();
    assert_eq!(count, 20);
    let first_session = first_session.unwrap();
    assert!(matches!(
        service
            .next(user, first_session, &[], Some(5), RadioOptions::default())
            .await,
        Err(RadioError::NotFound)
    ));
}

#[tokio::test]
async fn stations_interleave_artists_and_genres() {
    let (_dir, database, library, user, _seed) = setup().await;
    let now = 1_700_000_000_000_i64;
    let alice = add_track(&library, "Alice Song", "Alice", &["rock"]).await;
    let bob = add_track(&library, "Bob Song", "Bob", &["jazz"]).await;
    let cara = add_track(&library, "Cara Song", "Cara", &["rock"]).await;
    let dan = add_track(&library, "Dan Song", "Dan", &["unknown"]).await;
    let old = add_track(&library, "Old Song", "Old", &["rock"]).await;
    for offset in 0..4 {
        add_play(&database, user, alice, now - 1000 - offset).await;
    }
    for offset in 0..3 {
        add_play(&database, user, bob, now - 2000 - offset).await;
    }
    for offset in 0..2 {
        add_play(&database, user, cara, now - 3000 - offset).await;
    }
    for offset in 0..3 {
        add_play(&database, user, dan, now - 4000 - offset).await;
    }
    for offset in 0..3 {
        add_play(&database, user, old, now - 40 * 86_400_000 - offset).await;
    }
    add_feedback(
        &database,
        user,
        "artist",
        artist_id(&database, "Bob").await,
        "dislike",
    )
    .await;
    let source = FakeRadioSource::new();
    let service = RadioService::new(std::sync::Arc::new(database), std::sync::Arc::new(source));

    let stations = service.stations(user, now, 30, 10).await.unwrap();

    assert_eq!(stations.len(), 4);
    assert!(matches!(stations[0].seed, StationSeed::Artist(_)));
    assert!(matches!(stations[1].seed, StationSeed::Genre(_)));
    assert!(matches!(stations[2].seed, StationSeed::Artist(_)));
    assert!(matches!(stations[3].seed, StationSeed::Genre(_)));
    let artist_names: Vec<String> = stations
        .iter()
        .filter(|station| matches!(station.seed, StationSeed::Artist(_)))
        .map(|station| station.name.clone())
        .collect();
    assert_eq!(artist_names, vec!["Alice".to_owned(), "Dan".to_owned()]);
    let genre_names: Vec<String> = stations
        .iter()
        .filter(|station| matches!(station.seed, StationSeed::Genre(_)))
        .map(|station| station.name.clone())
        .collect();
    assert_eq!(genre_names, vec!["rock".to_owned(), "jazz".to_owned()]);
    assert!(stations[0].title().ends_with(" Radio"));
    assert_eq!(stations[1].title(), "Rock Radio");
}
