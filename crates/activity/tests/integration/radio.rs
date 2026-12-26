//! Integration tests for the radio engine.
//!
//! A deterministic [`RadioSource`] supplies the discovery lists, while a
//! temporary database holds the catalog rows, plays and dislikes the engine
//! reads. Assertions cover song seeding, reciprocal rank fusion, exclusions,
//! spacing, last-resort similar artists, unavailable lookups, persistence and
//! the Recommended Stations shelf.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hearthsound_activity::radio::{
    RadioError, RadioOptions, RadioSeed, RadioService, RadioSource, StationSeed,
};
use hearthsound_core::providers::{ArtistSeed, SuggestedArtist, SuggestedTrack, TrackSeed};
use hearthsound_core::{Availability, EntityId, IdPrefix};
use hearthsound_db::Database;
use hearthsound_library::{AlbumInput, ArtistCredit, LibraryRepository, TrackInput};
use uuid::Uuid;

use crate::common::open_database;

/// A deterministic discovery source for engine tests.
struct FakeRadioSource {
    sources: Vec<String>,
    similar_tracks: HashMap<String, Vec<SuggestedTrack>>,
    by_source: HashMap<String, HashMap<String, Vec<SuggestedTrack>>>,
    similar_artists: HashMap<String, Vec<SuggestedArtist>>,
    artist_top_tracks: HashMap<String, Vec<SuggestedTrack>>,
    genre_top_tracks: HashMap<String, Vec<SuggestedTrack>>,
    resolved: HashMap<String, EntityId>,
    requests: Mutex<Vec<(String, String)>>,
    fail_resolve: AtomicBool,
    hanging_source: Option<String>,
    available: bool,
}

impl Default for FakeRadioSource {
    fn default() -> Self {
        FakeRadioSource {
            sources: vec!["one".to_owned()],
            similar_tracks: HashMap::new(),
            by_source: HashMap::new(),
            similar_artists: HashMap::new(),
            artist_top_tracks: HashMap::new(),
            genre_top_tracks: HashMap::new(),
            resolved: HashMap::new(),
            requests: Mutex::new(Vec::new()),
            fail_resolve: AtomicBool::new(false),
            hanging_source: None,
            available: false,
        }
    }
}

impl FakeRadioSource {
    fn new() -> FakeRadioSource {
        FakeRadioSource {
            available: true,
            ..FakeRadioSource::default()
        }
    }

    /// Returns the seed titles asked so far, in request order.
    fn asked_titles(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|(_, title)| title.clone())
            .collect()
    }
}

#[async_trait]
impl RadioSource for FakeRadioSource {
    fn similar_track_sources(&self) -> Vec<String> {
        self.sources.clone()
    }

    async fn similar_tracks(
        &self,
        source: &str,
        seed: &TrackSeed,
        _limit: u32,
    ) -> Result<Vec<SuggestedTrack>, RadioError> {
        if self.hanging_source.as_deref() == Some(source) {
            std::future::pending::<()>().await;
        }
        self.requests
            .lock()
            .unwrap()
            .push((source.to_owned(), seed.title.clone()));
        if let Some(by_seed) = self.by_source.get(source)
            && let Some(list) = by_seed.get(&seed.title)
        {
            return Ok(list.clone());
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

    async fn resolve_track(
        &self,
        suggestion: &SuggestedTrack,
    ) -> Result<Option<EntityId>, RadioError> {
        if self.fail_resolve.load(Ordering::SeqCst) {
            return Err(RadioError::Unavailable);
        }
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

/// Builds a suggested artist.
fn suggested_artist(name: &str) -> SuggestedArtist {
    SuggestedArtist {
        name: name.to_owned(),
        ids: Vec::new(),
        score: None,
    }
}

/// Builds a track entity id.
fn entity(track: Uuid) -> EntityId {
    EntityId::from_uuid(IdPrefix::Track, track)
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
    source.resolved.insert("First".to_owned(), entity(first));
    source.resolved.insert("Second".to_owned(), entity(second));
    let service = RadioService::new(Arc::new(database), Arc::new(source));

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
        source.resolved.insert(title.to_owned(), entity(id));
    }
    let service = RadioService::new(Arc::new(database), Arc::new(source));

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
    for _ in 0..3 {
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
    }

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
        source
            .resolved
            .insert(format!("Recent {index}"), entity(*track));
    }
    let service = RadioService::new(Arc::new(database), Arc::new(source));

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
    source.resolved.insert("Same".to_owned(), entity(first));
    source.resolved.insert("Other".to_owned(), entity(other));
    source
        .resolved
        .insert("Excluded".to_owned(), entity(excluded));
    let service = RadioService::new(Arc::new(database), Arc::new(source));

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
            source.resolved.insert(title, entity(track));
        }
    }
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), suggestions);
    let service = RadioService::new(Arc::new(database), Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(25),
            RadioOptions {
                artist_spacing: 4,
                ..RadioOptions::default()
            },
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
                RadioOptions {
                    artist_spacing: 4,
                    ..RadioOptions::default()
                },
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
        let mut set = HashSet::new();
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
        source.resolved.insert(title, entity(track));
    }
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), suggestions);
    let service = RadioService::new(Arc::new(database), Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(5),
            RadioOptions {
                artist_spacing: 4,
                ..RadioOptions::default()
            },
        )
        .await
        .unwrap();

    assert_eq!(started.tracks.len(), 4);
}

#[tokio::test]
async fn artist_radio_uses_similar_songs_not_popular_songs() {
    let (_dir, database, library, user, _seed) = setup().await;
    let now = hearthsound_activity::now_millis();
    let mut source = FakeRadioSource::new();
    let mut similar_ids = HashSet::new();
    let mut popular_ids = HashSet::new();
    for index in 0..5 {
        let title = format!("Artist Song {index}");
        let track = add_track(&library, &title, "Artist X", &[]).await;
        add_play(&database, user, track, now - 1_000 - index).await;
    }
    for index in 0..5 {
        let title = format!("Similar {index}");
        let track = add_track(&library, &title, &format!("Sim Artist {index}"), &[]).await;
        similar_ids.insert(track);
        source.resolved.insert(title.clone(), entity(track));
    }
    for index in 0..2 {
        let title = format!("Popular {index}");
        let track = add_track(&library, &title, "Popular Artist", &[]).await;
        popular_ids.insert(track);
        source.resolved.insert(title.clone(), entity(track));
    }
    let similar_list: Vec<SuggestedTrack> = (0..5)
        .map(|index| suggestion(&format!("Similar {index}"), &format!("Sim Artist {index}")))
        .collect();
    for index in 0..5 {
        source
            .similar_tracks
            .insert(format!("Artist Song {index}"), similar_list.clone());
    }
    source.similar_artists.insert(
        "Artist X".to_owned(),
        vec![suggested_artist("Popular Artist")],
    );
    source.artist_top_tracks.insert(
        "Popular Artist".to_owned(),
        vec![
            suggestion("Popular 0", "Popular Artist"),
            suggestion("Popular 1", "Popular Artist"),
        ],
    );
    let artist = artist_id(&database, "Artist X").await;
    let service = RadioService::new(Arc::new(database), Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Artist(artist),
            &[],
            Some(5),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    assert!(
        !started.tracks.is_empty(),
        "the artist station serves songs"
    );
    for track in &started.tracks {
        assert!(
            similar_ids.contains(track),
            "every served song is a similar song"
        );
        assert!(
            !popular_ids.contains(track),
            "a similar artist's popular song is not served"
        );
    }
}

#[tokio::test]
async fn genre_radio_is_seeded_by_the_listeners_songs() {
    let (_dir, database, library, user, _seed) = setup().await;
    let now = hearthsound_activity::now_millis();
    let a_one = add_track(&library, "A One", "Genre Artist A", &["electronic"]).await;
    let a_two = add_track(&library, "A Two", "Genre Artist A", &["electronic"]).await;
    let b_one = add_track(&library, "B One", "Genre Artist B", &["electronic"]).await;
    for offset in 0..3 {
        add_play(&database, user, a_one, now - 1_000 - offset).await;
    }
    add_play(&database, user, a_two, now - 2_000).await;
    for offset in 0..3 {
        add_play(&database, user, b_one, now - 3_000 - offset).await;
    }
    let mut source = FakeRadioSource::new();
    source.genre_top_tracks.insert(
        "electronic".to_owned(),
        vec![suggestion("Genre Top", "Genre Artist")],
    );
    let shared = Arc::new(source);
    let source: Arc<dyn RadioSource> = shared.clone();
    let service = RadioService::new(Arc::new(database), source);

    let started = service
        .start(
            user,
            RadioSeed::Genre("electronic".to_owned()),
            &[],
            Some(5),
            RadioOptions::default(),
        )
        .await;

    assert!(matches!(started, Err(RadioError::Empty)));
    let asked = shared.asked_titles();
    assert_eq!(asked.len(), 3, "third seed is the second song of artist A");
    let first_two: HashSet<&str> = asked[..2].iter().map(String::as_str).collect();
    assert_eq!(
        first_two,
        HashSet::from(["A One", "B One"]),
        "the first two seeds are songs by the two artists on the card"
    );
    assert!(
        !asked.iter().any(|title| title == "Genre Top"),
        "genre top tracks are not used when the listener has plays"
    );
}

#[tokio::test]
async fn playlist_radio_covers_the_whole_playlist() {
    let (_dir, database, library, user, _seed) = setup().await;
    let mut source = FakeRadioSource::new();
    let mut playlist_tracks = Vec::new();
    let mut seed_of_track: HashMap<Uuid, usize> = HashMap::new();
    for index in 0..12 {
        let title = format!("Playlist Song {index}");
        let artist = format!("Playlist Artist {index}");
        let track = add_track(&library, &title, &artist, &[]).await;
        playlist_tracks.push(track);
        let mut list = Vec::new();
        for rank in 0..3 {
            let sim_title = format!("Sim {index} {rank}");
            let sim_track = add_track(
                &library,
                &sim_title,
                &format!("Sim Artist {index} {rank}"),
                &[],
            )
            .await;
            seed_of_track.insert(sim_track, index);
            source.resolved.insert(sim_title.clone(), entity(sim_track));
            list.push(suggestion(
                &sim_title,
                &format!("Sim Artist {index} {rank}"),
            ));
        }
        source.similar_tracks.insert(title, list);
    }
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
    for (position, track) in playlist_tracks.iter().enumerate() {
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
    let service = RadioService::new(Arc::new(database), Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Playlist(playlist_id),
            &[],
            Some(24),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    for own in &playlist_tracks {
        assert!(!started.tracks.contains(own));
    }
    let seeds: HashSet<usize> = started
        .tracks
        .iter()
        .filter_map(|id| seed_of_track.get(id).copied())
        .collect();
    assert!(
        seeds.len() >= 10,
        "24 served songs came from only {} seeds",
        seeds.len()
    );
}

#[tokio::test]
async fn sources_that_agree_rank_first() {
    let (_dir, database, library, user, seed) = setup().await;
    let solo = add_track(&library, "Solo", "Artist S", &[]).await;
    let solo_two = add_track(&library, "Solo Two", "Artist T", &[]).await;
    let shared = add_track(&library, "Shared", "Artist U", &[]).await;
    let mut source = FakeRadioSource::new();
    source.sources = vec!["one".to_owned(), "two".to_owned()];
    let mut one = HashMap::new();
    one.insert(
        "Seed Song".to_owned(),
        vec![
            suggestion("Solo", "Artist S"),
            suggestion("Shared", "Artist U"),
        ],
    );
    let mut two = HashMap::new();
    two.insert(
        "Seed Song".to_owned(),
        vec![
            suggestion("Solo Two", "Artist T"),
            suggestion("Shared", "Artist U"),
        ],
    );
    source.by_source.insert("one".to_owned(), one);
    source.by_source.insert("two".to_owned(), two);
    source.resolved.insert("Solo".to_owned(), entity(solo));
    source
        .resolved
        .insert("Solo Two".to_owned(), entity(solo_two));
    source.resolved.insert("Shared".to_owned(), entity(shared));
    let service = RadioService::new(Arc::new(database), Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(2),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    assert_eq!(started.tracks[0], seed);
    assert_eq!(
        started.tracks[1], shared,
        "the song both sources name outranks each source's unique song"
    );
}

#[tokio::test]
async fn similar_artists_are_only_a_last_resort() {
    let (_dir, database, library, user, seed) = setup().await;
    let similar = add_track(&library, "Only Similar", "Similar Artist", &[]).await;
    let popular_one = add_track(&library, "Popular One", "Popular Artist", &[]).await;
    let popular_two = add_track(&library, "Popular Two", "Popular Artist", &[]).await;
    let mut source = FakeRadioSource::new();
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), Vec::new());
    source.similar_artists.insert(
        "Seed Artist".to_owned(),
        vec![suggested_artist("Popular Artist")],
    );
    source.artist_top_tracks.insert(
        "Popular Artist".to_owned(),
        vec![
            suggestion("Popular One", "Popular Artist"),
            suggestion("Popular Two", "Popular Artist"),
        ],
    );
    source
        .resolved
        .insert("Only Similar".to_owned(), entity(similar));
    source
        .resolved
        .insert("Popular One".to_owned(), entity(popular_one));
    source
        .resolved
        .insert("Popular Two".to_owned(), entity(popular_two));
    let service = RadioService::new(Arc::new(database), Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(2),
            RadioOptions::default(),
        )
        .await
        .unwrap();
    assert!(
        started.tracks[1] == popular_one || started.tracks[1] == popular_two,
        "with no similar songs, a similar artist's popular song fills the station"
    );
}

#[tokio::test]
async fn similar_artists_are_not_mixed_into_a_station_with_similar_songs() {
    let (_dir, database, library, user, seed) = setup().await;
    let similar = add_track(&library, "Only Similar", "Similar Artist", &[]).await;
    let popular_one = add_track(&library, "Popular One", "Popular Artist", &[]).await;
    let mut source = FakeRadioSource::new();
    source.similar_tracks.insert(
        "Seed Song".to_owned(),
        vec![suggestion("Only Similar", "Similar Artist")],
    );
    source.similar_artists.insert(
        "Seed Artist".to_owned(),
        vec![suggested_artist("Popular Artist")],
    );
    source.artist_top_tracks.insert(
        "Popular Artist".to_owned(),
        vec![suggestion("Popular One", "Popular Artist")],
    );
    source
        .resolved
        .insert("Only Similar".to_owned(), entity(similar));
    source
        .resolved
        .insert("Popular One".to_owned(), entity(popular_one));
    let service = RadioService::new(Arc::new(database), Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(3),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    assert_eq!(started.tracks, vec![seed, similar]);
    assert!(!started.tracks.contains(&popular_one));
}

#[tokio::test]
async fn failed_lookups_are_unavailable_and_retried() {
    let (_dir, database, library, user, seed) = setup().await;
    let first = add_track(&library, "First", "Artist A", &[]).await;
    let second = add_track(&library, "Second", "Artist B", &[]).await;
    let mut source = FakeRadioSource::new();
    source.similar_tracks.insert(
        "Seed Song".to_owned(),
        vec![
            suggestion("First", "Artist A"),
            suggestion("Second", "Artist B"),
        ],
    );
    source.resolved.insert("First".to_owned(), entity(first));
    source.resolved.insert("Second".to_owned(), entity(second));
    let shared = Arc::new(source);
    let source: Arc<dyn RadioSource> = shared.clone();
    let service = RadioService::new(Arc::new(database), source);

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(1),
            RadioOptions::default(),
        )
        .await
        .unwrap();
    assert_eq!(started.tracks, vec![seed]);

    shared.fail_resolve.store(true, Ordering::SeqCst);
    let failed = service
        .next(user, started.session, &[], Some(5), RadioOptions::default())
        .await;
    assert!(
        matches!(failed, Err(RadioError::Unavailable)),
        "failing lookups map to unavailable, not an empty batch"
    );

    shared.fail_resolve.store(false, Ordering::SeqCst);
    let served = service
        .next(user, started.session, &[], Some(5), RadioOptions::default())
        .await
        .unwrap();
    assert!(served.contains(&first));
    assert!(served.contains(&second));
}

/// A source that never answers does not block a start past its soft deadline
/// and stays unmarked so a later batch retries it.
#[tokio::test]
async fn a_slow_source_does_not_block_the_start() {
    let (_dir, database, library, user, seed) = setup().await;
    let database = Arc::new(database);
    let mut fast_tracks = Vec::new();
    for index in 0..3 {
        let title = format!("Fast Song {index}");
        let track = add_track(&library, &title, &format!("Fast Artist {index}"), &[]).await;
        fast_tracks.push(track);
    }
    let mut source = FakeRadioSource::new();
    source.sources = vec!["fast".to_owned(), "slow".to_owned()];
    source.hanging_source = Some("slow".to_owned());
    let mut fast_map = HashMap::new();
    fast_map.insert(
        "Seed Song".to_owned(),
        (0..3)
            .map(|index| {
                suggestion(
                    &format!("Fast Song {index}"),
                    &format!("Fast Artist {index}"),
                )
            })
            .collect(),
    );
    source.by_source.insert("fast".to_owned(), fast_map);
    for (index, track) in fast_tracks.iter().enumerate() {
        source
            .resolved
            .insert(format!("Fast Song {index}"), entity(*track));
    }
    let service = RadioService::new(Arc::clone(&database), Arc::new(source));

    let started = service
        .start(
            user,
            RadioSeed::Track(seed),
            &[],
            Some(2),
            RadioOptions::default(),
        )
        .await
        .unwrap();

    assert_eq!(started.tracks.len(), 2);
    assert!(
        fast_tracks.contains(&started.tracks[1]),
        "the answering source filled the batch while the other never answered"
    );
    let expanded: String = sqlx::query_scalar("SELECT expanded FROM radio_sessions WHERE id = ?")
        .bind(started.session.as_bytes().as_slice())
        .fetch_one(database.writer())
        .await
        .unwrap();
    let markers: Vec<String> = serde_json::from_str(&expanded).unwrap();
    assert!(
        markers.iter().any(|marker| marker.ends_with("\u{1f}fast")),
        "the fast source's answer is marked"
    );
    assert!(
        !markers.iter().any(|marker| marker.ends_with("\u{1f}slow")),
        "an unfinished source is not marked"
    );
}

#[tokio::test]
async fn library_membership_has_no_influence() {
    let (_dir, database, library, user, seed) = setup().await;
    let database = Arc::new(database);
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
    source.resolved.insert("First".to_owned(), entity(first));
    source.resolved.insert("Second".to_owned(), entity(second));
    let service = RadioService::new(Arc::clone(&database), Arc::new(source));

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
    let before_set: HashSet<Uuid> = before.tracks.into_iter().collect();
    let after_set: HashSet<Uuid> = after.tracks.into_iter().collect();
    assert_eq!(before_set, after_set);
}

#[tokio::test]
async fn exhausted_station_answers_empty() {
    let (_dir, database, library, user, seed) = setup().await;
    let only = add_track(&library, "Only", "Solo", &[]).await;
    let mut source = FakeRadioSource::new();
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), vec![suggestion("Only", "Solo")]);
    source.resolved.insert("Only".to_owned(), entity(only));
    let service = RadioService::new(Arc::new(database), Arc::new(source));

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
    source.resolved.insert("Only".to_owned(), entity(only));
    let service = RadioService::new(Arc::new(database), Arc::new(source));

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
    let database = Arc::new(database);
    let only = add_track(&library, "Only", "Solo", &[]).await;
    let mut source = FakeRadioSource::new();
    source
        .similar_tracks
        .insert("Seed Song".to_owned(), vec![suggestion("Only", "Solo")]);
    source.resolved.insert("Only".to_owned(), entity(only));
    let service = RadioService::new(Arc::clone(&database), Arc::new(source));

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
    let service = RadioService::new(Arc::new(database), Arc::new(source));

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
