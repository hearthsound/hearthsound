//! The discovery layer: suggestions, resolved into rows.
//!
//! A discovery provider suggests music - similar artists, similar tracks,
//! recommendations, generated playlists - and never names a row. Every
//! suggestion is resolved here ([`EntityResolver`]) into the row it describes,
//! and the answers are stored in `answer_cache` as ids, so a listener's Home
//! shelf is served from the database and survives a restart or an outage.
//!
//! Nothing in this module calls a provider on the viewer's path when a stored
//! answer exists. The background sync fills the cache; a page reads it.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt};
use hearthsound_core::providers::{
    ArtistSeed, CatalogProvider, CatalogQuery, CatalogTrack, GeneratedPlaylist, ISRC,
    SuggestedArtist, SuggestedTrack, TrackSeed, UserContext,
};
use hearthsound_core::{EntityId, EntityKind, IdPrefix, Layer, ProviderError};
use hearthsound_db::Database;
use hearthsound_plugin_host::ProviderRegistry;
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use uuid::Uuid;

use crate::error::CatalogError;
use crate::normalize::{normalize, same_song, song_title};
use crate::resolve::EntityResolver;

/// How long a discovery answer is reused.
pub const ANSWER_TTL_MS: i64 = 3_600_000;

/// How long a non-empty similar-tracks answer is reused.
///
/// Similar songs change much less often than a listener's generated playlists,
/// so a non-empty answer is kept for a week. An empty answer stays on
/// [`ANSWER_TTL_MS`].
pub const SIMILAR_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// How long one catalog instance has to resolve a suggested track.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long a running resolution is given before the next catalog instance is
/// also asked.
const RESOLVE_HEDGE: Duration = Duration::from_millis(1200);

/// Where a listener's configuration for one instance comes from.
#[async_trait::async_trait]
pub trait UserContextSource: Send + Sync {
    /// Returns the listener's configuration for one instance.
    ///
    /// # Parameters
    ///
    /// - `instance`: the provider instance the call is about.
    /// - `user`: the listener the call is made for.
    ///
    /// # Returns
    ///
    /// The listener's context when they linked the instance, and `None`
    /// otherwise.
    async fn user_context(&self, instance: Uuid, user: Uuid) -> Option<UserContext>;
}

/// The stored account links, as a [`UserContextSource`].
pub struct LinkedUserContexts {
    configs: hearthsound_plugin_host::UserConfigService,
}

impl std::fmt::Debug for LinkedUserContexts {
    /// Reports the adapter without the stored links, whose values are sealed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LinkedUserContexts")
    }
}

impl LinkedUserContexts {
    /// Builds the adapter over the account-linking service.
    ///
    /// # Parameters
    ///
    /// - `configs`: the service that reads `provider_user_configs`.
    pub fn new(configs: hearthsound_plugin_host::UserConfigService) -> LinkedUserContexts {
        LinkedUserContexts { configs }
    }
}

#[async_trait::async_trait]
impl UserContextSource for LinkedUserContexts {
    async fn user_context(&self, instance: Uuid, user: Uuid) -> Option<UserContext> {
        match self.configs.get(instance, user).await {
            Ok(link) => link.map(|link| link.context(user)),
            Err(error) => {
                tracing::debug!(
                    %error,
                    %instance,
                    %user,
                    "a stored provider link could not be opened"
                );
                None
            }
        }
    }
}

/// A [`UserContextSource`] that reports no linked accounts.
pub struct NoUserContexts;

#[async_trait::async_trait]
impl UserContextSource for NoUserContexts {
    async fn user_context(&self, _instance: Uuid, _user: Uuid) -> Option<UserContext> {
        None
    }
}

/// One generated playlist, with the instance that generated it.
#[derive(Debug, Clone, PartialEq)]
pub struct InstancePlaylist {
    /// The instance that generated the playlist.
    pub instance: hearthsound_core::Slug,
    /// The playlist and its suggestions.
    pub playlist: GeneratedPlaylist,
}

/// One stored discovery answer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
enum StoredAnswer {
    /// Similar artists, by name.
    Artists(Vec<SuggestedArtist>),
    /// Suggested tracks.
    Tracks(Vec<SuggestedTrack>),
    /// Resolved ids of an earlier answer.
    Ids(Vec<Uuid>),
}

/// The discovery layer over the provider registry.
pub struct DiscoveryService {
    registry: Arc<ProviderRegistry>,
    database: Arc<Database>,
    users: Arc<dyn UserContextSource>,
    resolver: EntityResolver,
    inflight: Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>,
}

impl DiscoveryService {
    /// Builds the discovery service.
    ///
    /// # Parameters
    ///
    /// - `registry`: the provider registry.
    /// - `database`: the open database, which stores the answers.
    /// - `users`: where a listener's per-instance configuration comes from.
    /// - `resolver`: the resolver suggestions enter through.
    pub fn new(
        registry: Arc<ProviderRegistry>,
        database: Arc<Database>,
        users: Arc<dyn UserContextSource>,
        resolver: EntityResolver,
    ) -> DiscoveryService {
        DiscoveryService {
            registry,
            database,
            users,
            resolver,
            inflight: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the lock serialising one cached discovery request.
    ///
    /// Dead weak entries are pruned on every call, so the map stays bounded by
    /// the requests currently in flight.
    ///
    /// # Parameters
    ///
    /// - `key`: the cache key of the request.
    ///
    /// # Returns
    ///
    /// The mutex the caller holds while it reads the cache and asks the
    /// provider.
    fn cache_lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .inflight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        locks.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(tokio::sync::Mutex::new(()));
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    /// Suggests artists similar to one artist.
    ///
    /// # Parameters
    ///
    /// - `seed`: the artist to find similar artists for.
    /// - `limit`: the most suggestions.
    ///
    /// # Returns
    ///
    /// The first instance's non-empty answer, in its own order.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a stored answer cannot be read.
    pub async fn similar_artists(
        &self,
        seed: &ArtistSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedArtist>, CatalogError> {
        let arguments = format!("{}|{}", normalize(&seed.name), limit);
        for instance in self.registry.layers(Layer::Discovery) {
            let Some(provider) = instance.discovery() else {
                continue;
            };
            let key = format!("similar-artists|{}|{arguments}", instance.slug());
            if let Some(StoredAnswer::Artists(cached)) = self.answer(instance.id(), &key).await? {
                if !cached.is_empty() {
                    return Ok(cached);
                }
                continue;
            }
            match provider.similar_artists(None, seed, limit).await {
                Ok(artists) => {
                    self.store(
                        instance.id(),
                        &key,
                        &StoredAnswer::Artists(artists.clone()),
                        ANSWER_TTL_MS,
                    )
                    .await?;
                    if !artists.is_empty() {
                        return Ok(artists);
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        instance = instance.slug().as_str(),
                        "a discovery instance could not answer a similar-artists query"
                    );
                }
            }
        }
        Ok(Vec::new())
    }

    /// Lists the discovery instance slugs that can suggest similar tracks.
    ///
    /// # Returns
    ///
    /// The slug of every instance in the discovery layer that has a discovery
    /// provider, in layer order.
    pub fn similar_track_sources(&self) -> Vec<String> {
        self.registry
            .layers(Layer::Discovery)
            .into_iter()
            .filter(|instance| instance.discovery().is_some())
            .map(|instance| instance.slug().to_string())
            .collect()
    }

    /// Suggests tracks similar to one track, asking one discovery source.
    ///
    /// The answer is cached per source, first artist and stripped title, so
    /// two songs that share a title but have different artists never share an
    /// answer. A non-empty answer is kept for [`SIMILAR_TTL_MS`], an empty one
    /// for [`ANSWER_TTL_MS`]. Concurrent requests for the same key are
    /// serialised, so the provider is asked once.
    ///
    /// # Parameters
    ///
    /// - `source`: the slug of the discovery instance to ask.
    /// - `seed`: the track to find similar tracks for.
    /// - `limit`: the most suggestions.
    ///
    /// # Returns
    ///
    /// The source's suggestions in its own order, or an empty list when the
    /// slug names no discovery provider or the source has nothing to suggest.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a stored answer cannot be read, or the
    /// source's provider failure ([`CatalogError::from_provider`]).
    pub async fn similar_tracks(
        &self,
        source: &str,
        seed: &TrackSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, CatalogError> {
        let Some(instance) = self
            .registry
            .layers(Layer::Discovery)
            .into_iter()
            .find(|instance| instance.slug().as_str() == source)
        else {
            return Ok(Vec::new());
        };
        let Some(provider) = instance.discovery() else {
            return Ok(Vec::new());
        };
        let artist = seed
            .artists
            .first()
            .map_or_else(String::new, |name| normalize(name));
        let key = format!(
            "similar-tracks|{}|{artist}|{}|{limit}",
            instance.slug(),
            song_title(&seed.title)
        );
        let lock = self.cache_lock(&key);
        let _guard = lock.lock().await;
        if let Some(StoredAnswer::Tracks(cached)) = self.answer(instance.id(), &key).await? {
            return Ok(cached);
        }
        let tracks = provider
            .similar_tracks(None, seed, limit)
            .await
            .map_err(|error| CatalogError::from_provider(instance.slug().as_str(), error))?;
        let ttl = if tracks.is_empty() {
            ANSWER_TTL_MS
        } else {
            SIMILAR_TTL_MS
        };
        self.store(
            instance.id(),
            &key,
            &StoredAnswer::Tracks(tracks.clone()),
            ttl,
        )
        .await?;
        Ok(tracks)
    }

    /// Lists the tracks most popular for a genre or tag.
    ///
    /// # Parameters
    ///
    /// - `genre`: the genre or tag name; folded to lowercase for the query.
    /// - `limit`: the most suggestions.
    ///
    /// # Returns
    ///
    /// The first instance's non-empty answer, in its own order.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a stored answer cannot be read.
    pub async fn genre_top_tracks(
        &self,
        genre: &str,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, CatalogError> {
        let genre = genre.trim().to_lowercase();
        for instance in self.registry.layers(Layer::Discovery) {
            let Some(provider) = instance.discovery() else {
                continue;
            };
            let key = format!("genre-top-tracks|{}|{genre}|{limit}", instance.slug());
            if let Some(StoredAnswer::Tracks(cached)) = self.answer(instance.id(), &key).await? {
                if !cached.is_empty() {
                    return Ok(cached);
                }
                continue;
            }
            match provider.genre_top_tracks(None, &genre, limit).await {
                Ok(tracks) => {
                    self.store(
                        instance.id(),
                        &key,
                        &StoredAnswer::Tracks(tracks.clone()),
                        ANSWER_TTL_MS,
                    )
                    .await?;
                    if !tracks.is_empty() {
                        return Ok(tracks);
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        instance = instance.slug().as_str(),
                        "a discovery instance could not answer a genre top-tracks query"
                    );
                }
            }
        }
        Ok(Vec::new())
    }

    /// Lists the artists most popular for a genre or tag.
    ///
    /// # Parameters
    ///
    /// - `genre`: the genre or tag name; folded to lowercase for the query.
    /// - `limit`: the most suggestions.
    ///
    /// # Returns
    ///
    /// The first instance's non-empty answer, in its own order.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a stored answer cannot be read.
    pub async fn genre_top_artists(
        &self,
        genre: &str,
        limit: u32,
    ) -> Result<Vec<SuggestedArtist>, CatalogError> {
        let genre = genre.trim().to_lowercase();
        for instance in self.registry.layers(Layer::Discovery) {
            let Some(provider) = instance.discovery() else {
                continue;
            };
            let key = format!("genre-top-artists|{}|{genre}|{limit}", instance.slug());
            if let Some(StoredAnswer::Artists(cached)) = self.answer(instance.id(), &key).await? {
                if !cached.is_empty() {
                    return Ok(cached);
                }
                continue;
            }
            match provider.genre_top_artists(None, &genre, limit).await {
                Ok(artists) => {
                    self.store(
                        instance.id(),
                        &key,
                        &StoredAnswer::Artists(artists.clone()),
                        ANSWER_TTL_MS,
                    )
                    .await?;
                    if !artists.is_empty() {
                        return Ok(artists);
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        instance = instance.slug().as_str(),
                        "a discovery instance could not answer a genre top-artists query"
                    );
                }
            }
        }
        Ok(Vec::new())
    }

    /// Reports whether any discovery instance is available to answer.
    ///
    /// # Returns
    ///
    /// `true` when at least one instance in the discovery layer has a
    /// discovery provider.
    pub fn has_discovery(&self) -> bool {
        self.registry
            .layers(Layer::Discovery)
            .into_iter()
            .any(|instance| instance.discovery().is_some())
    }

    /// Lists the generated playlists one discovery instance has for a listener.
    ///
    /// The instance is asked only when its plugin's manifest declares
    /// `generatedPlaylists`; a plugin without the section is never called for
    /// generated playlists. The answer is not cached: scheduled refreshes can
    /// run hourly, and a one-hour answer cache would serve stale playlists to
    /// them.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `instance_id`: the id of the discovery instance to ask.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when the stored answer table cannot be read.
    pub async fn playlists(
        &self,
        user: Uuid,
        instance_id: Uuid,
    ) -> Result<Vec<InstancePlaylist>, CatalogError> {
        let mut playlists = Vec::new();
        for instance in self.registry.layers(Layer::Discovery) {
            if instance.id() != instance_id {
                continue;
            }
            if instance.manifest().generated_playlists.is_none() {
                continue;
            }
            let Some(provider) = instance.discovery() else {
                continue;
            };
            let Some(context) = self.users.user_context(instance.id(), user).await else {
                continue;
            };
            let generated = match provider.playlists(&context).await {
                Ok(generated) => generated,
                Err(error) => {
                    tracing::debug!(
                        %error,
                        instance = instance.slug().as_str(),
                        "a discovery instance could not list its playlists"
                    );
                    continue;
                }
            };
            for playlist in generated {
                playlists.push(InstancePlaylist {
                    instance: instance.slug().clone(),
                    playlist,
                });
            }
        }
        Ok(playlists)
    }

    /// Resolves suggested tracks into stored rows.
    ///
    /// A suggestion that carries a recording identifier resolves by it; one that
    /// carries none is searched for on the catalog layer with its title and
    /// artist, and dropped when no instance names it.
    ///
    /// # Parameters
    ///
    /// - `suggestions`: the suggestions.
    /// - `limit`: the most rows to return.
    ///
    /// # Returns
    ///
    /// One entry per suggestion, in order: the row, or `None` when nothing named
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a write fails.
    pub async fn resolve_tracks(
        &self,
        suggestions: &[SuggestedTrack],
        limit: u32,
    ) -> Result<Vec<Option<EntityId>>, CatalogError> {
        let mut resolved = Vec::with_capacity(suggestions.len());
        for suggestion in suggestions.iter().take(limit as usize) {
            resolved.push(self.resolve_track(suggestion).await?);
        }
        Ok(resolved)
    }

    /// Resolves one suggested track into a stored row.
    ///
    /// A suggestion that carries an identifier resolves by it on a reader
    /// connection. Otherwise the local library is checked by title and artist,
    /// and then every catalog instance is asked - with hedged lookups so the
    /// next instance is also asked when the first is slow or fails - with an
    /// ISRC lookup first when the suggestion carries one and a title search
    /// otherwise. A hit is accepted only when its title and artist match the
    /// suggestion. The writer is acquired only to store the matched row, so no
    /// connection is held across a network call.
    ///
    /// # Parameters
    ///
    /// - `suggestion`: the suggestion to resolve.
    ///
    /// # Returns
    ///
    /// The track id, or `None` when at least one instance answered without a
    /// match and none matched.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a database read or write fails, or when
    /// every catalog instance failed and none answered without a match. The
    /// error is the last instance's failure.
    pub async fn resolve_track(
        &self,
        suggestion: &SuggestedTrack,
    ) -> Result<Option<EntityId>, CatalogError> {
        let mut row = None;
        {
            let mut connection = self.database.readers().acquire().await?;
            for id in &suggestion.ids {
                if let Some(owner) = hearthsound_library::external_ids::owner_of(
                    &mut connection,
                    EntityKind::Track,
                    &id.namespace,
                    &id.value,
                )
                .await
                .map_err(CatalogError::Library)?
                {
                    row = Some(owner);
                    break;
                }
            }
        }
        if let Some(owner) = row {
            return Ok(Some(EntityId::from_uuid(IdPrefix::Track, owner)));
        }

        {
            let mut connection = self.database.readers().acquire().await?;
            let rows: Vec<(Vec<u8>, String)> = sqlx::query_as(
                "SELECT id, title FROM tracks WHERE title = ? COLLATE NOCASE LIMIT 50",
            )
            .bind(&suggestion.title)
            .fetch_all(&mut *connection)
            .await?;
            for (id_bytes, title) in rows {
                let credits: Vec<(String,)> = sqlx::query_as(
                    "SELECT ar.name FROM track_artists ta JOIN artists ar ON ar.id = ta.artist_id \
                     WHERE ta.track_id = ? ORDER BY ta.position",
                )
                .bind(&id_bytes)
                .fetch_all(&mut *connection)
                .await?;
                let artists: Vec<String> = credits.into_iter().map(|(name,)| name).collect();
                if same_song(&suggestion.title, &suggestion.artists, &title, &artists) {
                    let track_id =
                        Uuid::from_slice(&id_bytes).map_err(|_| CatalogError::CorruptId)?;
                    return Ok(Some(EntityId::from_uuid(IdPrefix::Track, track_id)));
                }
            }
        }

        let text = match suggestion.artists.first() {
            Some(artist) => format!("{artist} {}", suggestion.title),
            None => suggestion.title.clone(),
        };
        let instances: Vec<CatalogInstance> = self
            .registry
            .layers(Layer::Catalog)
            .into_iter()
            .filter_map(|instance| {
                instance.catalog().map(|provider| CatalogInstance {
                    id: instance.id(),
                    slug: instance.slug().clone(),
                    provider: Arc::clone(provider),
                })
            })
            .collect();
        if instances.is_empty() {
            return Ok(None);
        }

        let mut running: FuturesUnordered<LookupFuture> = FuturesUnordered::new();
        let mut next = 1usize;
        let mut hedge_deadline = Some(Instant::now() + RESOLVE_HEDGE);
        running.push(Box::pin(lookup_instance(
            0,
            instances[0].clone(),
            suggestion.clone(),
            text.clone(),
        )));

        let mut answered_without_match = false;
        let mut last_error: Option<CatalogError> = None;

        let answer = loop {
            if running.is_empty() && next >= instances.len() {
                break None;
            }
            let hedge = async {
                match hedge_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                completed = running.next(), if !running.is_empty() => {
                    let Some((index, result)) = completed else {
                        break None;
                    };
                    match result {
                        Ok(Some(hit)) => {
                            break Some((hit, instances[index].id, instances[index].slug.clone()));
                        }
                        Ok(None) => {
                            answered_without_match = true;
                            if next < instances.len() {
                                let started = next;
                                next += 1;
                                running.push(Box::pin(lookup_instance(
                                    started,
                                    instances[started].clone(),
                                    suggestion.clone(),
                                    text.clone(),
                                )));
                                hedge_deadline = Some(Instant::now() + RESOLVE_HEDGE);
                            } else if running.is_empty() {
                                break None;
                            }
                        }
                        Err(error) => {
                            last_error = Some(error);
                            if next < instances.len() {
                                let started = next;
                                next += 1;
                                running.push(Box::pin(lookup_instance(
                                    started,
                                    instances[started].clone(),
                                    suggestion.clone(),
                                    text.clone(),
                                )));
                                hedge_deadline = Some(Instant::now() + RESOLVE_HEDGE);
                            } else if running.is_empty() {
                                break None;
                            }
                        }
                    }
                }
                () = hedge, if hedge_deadline.is_some() => {
                    if next < instances.len() {
                        let started = next;
                        next += 1;
                        running.push(Box::pin(lookup_instance(
                            started,
                            instances[started].clone(),
                            suggestion.clone(),
                            text.clone(),
                        )));
                        hedge_deadline = Some(Instant::now() + RESOLVE_HEDGE);
                    } else {
                        hedge_deadline = None;
                    }
                }
            }
        };

        let Some((hit, instance_id, slug)) = answer else {
            if answered_without_match {
                return Ok(None);
            }
            return match last_error {
                Some(error) => Err(error),
                None => Err(CatalogError::Unavailable {
                    instance: instances
                        .last()
                        .map(|instance| instance.slug.to_string())
                        .unwrap_or_default(),
                }),
            };
        };

        let mut connection = self.database.writer().acquire().await?;
        let row_id = self
            .resolver
            .track(&mut connection, instance_id, &slug, &hit)
            .await?;
        Ok(Some(EntityId::from_uuid(IdPrefix::Track, row_id)))
    }

    /// Suggests albums for a listener, resolved into rows.
    ///
    /// A discovery service recommends tracks, so the albums are the distinct
    /// albums of its recommendations, in the order it named them.
    ///
    /// # Parameters
    ///
    /// - `user`: the listener.
    /// - `limit`: the most albums.
    ///
    /// # Returns
    ///
    /// The album rows, in the answering instance's order.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a write fails.
    pub async fn recommended_albums(
        &self,
        user: Uuid,
        limit: u32,
    ) -> Result<Vec<EntityId>, CatalogError> {
        let mut albums: Vec<Uuid> = Vec::new();
        for instance in self.registry.layers(Layer::Discovery) {
            let Some(provider) = instance.discovery() else {
                continue;
            };
            let Some(context) = self.users.user_context(instance.id(), user).await else {
                continue;
            };
            let key = format!("recommended-albums|{}|{user}|{limit}", instance.slug());
            let ids = match self.answer(instance.id(), &key).await? {
                Some(StoredAnswer::Ids(ids)) => ids,
                _ => {
                    let Ok(suggestions) = provider
                        .recommended_tracks(&context, limit.saturating_mul(3))
                        .await
                    else {
                        continue;
                    };
                    let mut resolved: Vec<Uuid> = Vec::new();
                    let mut connection = self.database.writer().acquire().await?;
                    for suggestion in &suggestions {
                        // A suggestion names a track, and the catalog finds it
                        // with its artist; the album is the one the matching
                        // track belongs to.
                        let title = suggestion
                            .album
                            .clone()
                            .unwrap_or_else(|| suggestion.title.clone());
                        let text = match suggestion.artists.first() {
                            Some(artist) => format!("{artist} {title}"),
                            None => title.clone(),
                        };
                        for catalog in self.registry.layers(Layer::Catalog) {
                            let Some(catalog_provider) = catalog.catalog() else {
                                continue;
                            };
                            let query = hearthsound_core::providers::CatalogQuery {
                                text: text.clone(),
                                kinds: vec![EntityKind::Track],
                                limit: 5,
                                offset: 0,
                            };
                            let Ok(results) = catalog_provider.search(&query).await else {
                                continue;
                            };
                            let Some(hit) = results.tracks.first() else {
                                continue;
                            };
                            let track = self
                                .resolver
                                .track(&mut connection, catalog.id(), catalog.slug(), hit)
                                .await?;
                            let album: Option<Option<Vec<u8>>> =
                                sqlx::query_scalar("SELECT album_id FROM tracks WHERE id = ?")
                                    .bind(track.as_bytes().as_slice())
                                    .fetch_optional(&mut *connection)
                                    .await?;
                            let Some(Some(bytes)) = album else {
                                continue;
                            };
                            let Ok(album) = Uuid::from_slice(&bytes) else {
                                continue;
                            };
                            if !resolved.contains(&album) {
                                resolved.push(album);
                            }
                            break;
                        }
                        if resolved.len() >= limit as usize {
                            break;
                        }
                    }
                    drop(connection);
                    self.store(
                        instance.id(),
                        &key,
                        &StoredAnswer::Ids(resolved.clone()),
                        ANSWER_TTL_MS,
                    )
                    .await?;
                    resolved
                }
            };
            albums.extend(ids);
            if !albums.is_empty() {
                break;
            }
        }
        Ok(albums
            .into_iter()
            .map(|album| EntityId::from_uuid(IdPrefix::Album, album))
            .collect())
    }

    /// Walks the discovery layer until one instance answers a popularity query.
    ///
    /// # Parameters
    ///
    /// - `seed`: the artist whose popular tracks are wanted.
    /// - `limit`: the most tracks.
    ///
    /// # Errors
    ///
    /// Returns [`CatalogError`] when a stored answer cannot be read.
    pub async fn artist_top_tracks(
        &self,
        seed: &ArtistSeed,
        limit: u32,
    ) -> Result<Vec<SuggestedTrack>, CatalogError> {
        for instance in self.registry.layers(Layer::Discovery) {
            let Some(provider) = instance.discovery() else {
                continue;
            };
            let key = format!(
                "artist-top-tracks|{}|{}|{limit}",
                instance.slug(),
                normalize(&seed.name)
            );
            if let Some(StoredAnswer::Tracks(cached)) = self.answer(instance.id(), &key).await? {
                if !cached.is_empty() {
                    return Ok(cached);
                }
                continue;
            }
            match provider.artist_top_tracks(None, seed, limit).await {
                Ok(tracks) => {
                    self.store(
                        instance.id(),
                        &key,
                        &StoredAnswer::Tracks(tracks.clone()),
                        ANSWER_TTL_MS,
                    )
                    .await?;
                    if !tracks.is_empty() {
                        return Ok(tracks);
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        %error,
                        instance = instance.slug().as_str(),
                        "a discovery instance could not answer a popularity query"
                    );
                }
            }
        }
        Ok(Vec::new())
    }

    /// Reads a stored answer.
    async fn answer(
        &self,
        instance: Uuid,
        key: &str,
    ) -> Result<Option<StoredAnswer>, CatalogError> {
        let mut connection = self.database.readers().acquire().await?;
        let row: Option<(String, i64)> = sqlx::query_as(
            "SELECT entity_refs, expires_at FROM answer_cache \
             WHERE instance_id = ? AND request_key = ?",
        )
        .bind(instance.as_bytes().as_slice())
        .bind(key)
        .fetch_optional(&mut *connection)
        .await
        .ok()
        .flatten();
        let Some((refs, expires_at)) = row else {
            return Ok(None);
        };
        if expires_at < unix_millis() {
            return Ok(None);
        }
        Ok(serde_json::from_str(&refs).ok())
    }

    /// Stores an answer.
    ///
    /// # Parameters
    ///
    /// - `instance`: the instance the answer came from.
    /// - `key`: the cache key.
    /// - `answer`: the answer to store.
    /// - `ttl_ms`: how long the answer stays valid, in milliseconds.
    async fn store(
        &self,
        instance: Uuid,
        key: &str,
        answer: &StoredAnswer,
        ttl_ms: i64,
    ) -> Result<(), CatalogError> {
        let refs = serde_json::to_string(answer)?;
        let now = unix_millis();
        let mut connection = self.database.writer().acquire().await?;
        let _ = sqlx::query(
            "INSERT INTO answer_cache (instance_id, request_key, entity_refs, fetched_at, expires_at) \
             VALUES (?, ?, ?, ?, ?) \
             ON CONFLICT (instance_id, request_key) DO UPDATE SET \
                 entity_refs = excluded.entity_refs, fetched_at = excluded.fetched_at, \
                 expires_at = excluded.expires_at",
        )
        .bind(instance.as_bytes().as_slice())
        .bind(key)
        .bind(refs)
        .bind(now)
        .bind(now + ttl_ms)
        .execute(&mut *connection)
        .await;
        Ok(())
    }
}

/// One catalog instance a suggested track can be resolved through.
#[derive(Clone)]
struct CatalogInstance {
    /// The instance's id.
    id: Uuid,
    /// The instance's slug.
    slug: hearthsound_core::Slug,
    /// The catalog provider the instance serves.
    provider: Arc<dyn CatalogProvider>,
}

/// The future one catalog instance's lookup produces.
type LookupFuture =
    Pin<Box<dyn Future<Output = (usize, Result<Option<CatalogTrack>, CatalogError>)> + Send>>;

/// Looks one suggested track up on one catalog instance.
///
/// An ISRC lookup is tried first when the suggestion carries one, then a title
/// search. Both accept only a hit matching the suggestion, and the whole
/// lookup is bounded by [`RESOLVE_TIMEOUT`].
///
/// # Parameters
///
/// - `index`: the instance's position in the catalog layer.
/// - `instance`: the instance to ask.
/// - `suggestion`: the suggestion to resolve.
/// - `text`: the search text.
///
/// # Returns
///
/// The instance's position and its answer: the matching track, `None` when the
/// instance answered without a match, or the failure.
async fn lookup_instance(
    index: usize,
    instance: CatalogInstance,
    suggestion: SuggestedTrack,
    text: String,
) -> (usize, Result<Option<CatalogTrack>, CatalogError>) {
    let slug = instance.slug;
    let lookup = async move {
        if let Some(isrc) = suggestion
            .ids
            .iter()
            .find(|id| id.namespace == ISRC)
            .map(|id| id.value.as_str())
        {
            match instance.provider.lookup_isrc(isrc).await {
                Ok(hits) => {
                    if let Some(hit) = best_hit(&suggestion, &hits) {
                        return Ok(Some(hit));
                    }
                }
                Err(ProviderError::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        let query = CatalogQuery {
            text,
            kinds: vec![EntityKind::Track],
            limit: 10,
            offset: 0,
        };
        match instance.provider.search(&query).await {
            Ok(results) => Ok(best_hit(&suggestion, &results.tracks)),
            Err(ProviderError::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    };
    match tokio::time::timeout(RESOLVE_TIMEOUT, lookup).await {
        Ok(Ok(hit)) => (index, Ok(hit)),
        Ok(Err(error)) => (
            index,
            Err(CatalogError::from_provider(slug.as_str(), error)),
        ),
        Err(_) => (
            index,
            Err(CatalogError::from_provider(
                slug.as_str(),
                ProviderError::Unavailable,
            )),
        ),
    }
}

/// Picks the hit that names the suggested song.
///
/// Among matching hits, the one whose duration is closest to the suggestion's
/// wins when both durations are known; otherwise the first match is returned.
///
/// # Parameters
///
/// - `suggestion`: the suggestion to match.
/// - `hits`: the provider's hits.
///
/// # Returns
///
/// The matching hit, or `None` when none has the suggestion's title and
/// artist.
fn best_hit(suggestion: &SuggestedTrack, hits: &[CatalogTrack]) -> Option<CatalogTrack> {
    let mut matches = hits.iter().filter(|hit| {
        let artists: Vec<String> = hit
            .artists
            .iter()
            .map(|credit| credit.name.clone())
            .collect();
        same_song(&suggestion.title, &suggestion.artists, &hit.title, &artists)
    });
    let mut best = matches.next()?;
    let mut best_diff = match (suggestion.duration_ms, best.duration_ms) {
        (Some(wanted), Some(actual)) => Some(wanted.abs_diff(actual)),
        _ => None,
    };
    for hit in matches {
        if let (Some(wanted), Some(actual)) = (suggestion.duration_ms, hit.duration_ms) {
            let diff = wanted.abs_diff(actual);
            if best_diff.is_none_or(|current| diff < current) {
                best = hit;
                best_diff = Some(diff);
            }
        }
    }
    Some(best.clone())
}

/// Returns the current time in unix milliseconds.
fn unix_millis() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}
