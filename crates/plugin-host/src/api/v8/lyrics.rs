//! The adapter from the lyrics plugin interface to the core provider traits.
//!
//! This module is the only place where the lyrics world's WIT records become
//! core types and core types become WIT records. Everything above it sees
//! [`LyricsProvider`] and its core types; everything below it sees generated
//! bindings.

use async_trait::async_trait;
use hearthsound_core::providers::{
    LyricsAnswer, LyricsDocument, LyricsFormat, LyricsKind, LyricsProvider, LyricsRequest,
    ProviderLifecycle,
};
use hearthsound_core::{ProviderError, Slug};

use crate::api::v8::bindings;
use crate::api::v8::bindings::hearthsound::plugin::types::ProviderError as WitProviderError;
use crate::api::v8::bindings::lyrics::exports::hearthsound::plugin::lyrics;
use crate::api::v8::catalog::to_wit_id;
use crate::error::map_provider_error;
use crate::pool::StorePool;

/// A lyrics provider backed by one plugin instance.
pub(crate) struct WasmLyricsProvider {
    pool: StorePool<bindings::LyricsProvider>,
    plugin: String,
    slug: Slug,
}

impl WasmLyricsProvider {
    /// Wraps a store pool as a lyrics provider.
    ///
    /// # Parameters
    ///
    /// - `pool`: the instance's store pool.
    /// - `plugin`: the plugin id, used in log fields.
    /// - `slug`: the instance slug.
    pub(crate) fn new(
        pool: StorePool<bindings::LyricsProvider>,
        plugin: String,
        slug: Slug,
    ) -> WasmLyricsProvider {
        WasmLyricsProvider { pool, plugin, slug }
    }

    /// Maps a guest error to the core error, logging the guest's message.
    fn map_error(&self, error: WitProviderError) -> ProviderError {
        map_provider_error(&self.plugin, &self.slug, error.into())
    }
}

#[async_trait]
impl ProviderLifecycle for WasmLyricsProvider {
    async fn validate_config(&self, server_config: &str) -> Result<Vec<String>, ProviderError> {
        let server_config = server_config.to_owned();
        let outcome = self
            .pool
            .call(move |store, instance| {
                Box::pin(async move {
                    instance
                        .hearthsound_plugin_lifecycle()
                        .call_validate_config(store, &server_config)
                        .await
                })
            })
            .await?;

        Ok(match outcome {
            Ok(()) => Vec::new(),
            Err(problems) => problems,
        })
    }

    async fn health(&self) -> Result<String, ProviderError> {
        let outcome = self
            .pool
            .call(|store, instance| {
                Box::pin(async move {
                    instance
                        .hearthsound_plugin_lifecycle()
                        .call_health(store)
                        .await
                })
            })
            .await?;

        outcome.map_err(|error| self.map_error(error))
    }
}

#[async_trait]
impl LyricsProvider for WasmLyricsProvider {
    async fn find_lyrics(
        &self,
        request: &LyricsRequest,
    ) -> Result<Option<LyricsAnswer>, ProviderError> {
        let request = lyrics::LyricsRequest {
            title: request.title.clone(),
            artists: request.artists.clone(),
            album: request.album.clone(),
            duration_ms: request.duration_ms,
            ids: request.ids.iter().map(to_wit_id).collect(),
        };
        let outcome = self
            .pool
            .call(move |store, instance| {
                Box::pin(async move {
                    instance
                        .hearthsound_plugin_lyrics()
                        .call_find_lyrics(store, &request)
                        .await
                })
            })
            .await?;

        outcome
            .map(|answer| answer.map(to_core_lyrics_answer))
            .map_err(|error| self.map_error(error))
    }
}

/// Converts the plugin's answer into a core answer.
///
/// # Parameters
///
/// - `answer`: the answer the provider returned.
///
/// # Returns
///
/// The core answer.
fn to_core_lyrics_answer(answer: lyrics::LyricsAnswer) -> LyricsAnswer {
    LyricsAnswer {
        documents: answer
            .documents
            .into_iter()
            .map(to_core_lyrics_document)
            .collect(),
        instrumental: answer.instrumental,
    }
}

/// Converts the plugin's lyrics document into a core document.
///
/// # Parameters
///
/// - `document`: the document the provider returned.
///
/// # Returns
///
/// The core document.
fn to_core_lyrics_document(document: lyrics::LyricsDocument) -> LyricsDocument {
    LyricsDocument {
        format: match document.format {
            lyrics::LyricsFormat::Lrc => LyricsFormat::Lrc,
            lyrics::LyricsFormat::Plain => LyricsFormat::Plain,
        },
        text: document.text,
        kind: match document.kind {
            lyrics::LyricsKind::Main => LyricsKind::Main,
            lyrics::LyricsKind::Translation => LyricsKind::Translation,
            lyrics::LyricsKind::Pronunciation => LyricsKind::Pronunciation,
        },
        language: document.language,
    }
}
