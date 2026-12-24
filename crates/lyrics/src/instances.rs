//! The lyrics-layer instances the service may query.
//!
//! The service talks to this seam rather than to [`ProviderRegistry`] directly,
//! so tests can hand it fake providers and the registry implementation is the
//! only code that knows how a registry entry becomes a lyrics provider.

use std::sync::Arc;

use hearthsound_core::Layer;
use hearthsound_core::providers::LyricsProvider;
use hearthsound_plugin_host::ProviderRegistry;

/// One instance assigned to the `lyrics` layer, in layer order.
pub struct LyricsInstance {
    /// The instance slug, used as the cache fingerprint.
    pub slug: String,
    /// The plugin's manifest name, used as the source's display name.
    pub name: String,
    /// The provider the instance is driven through.
    pub provider: Arc<dyn LyricsProvider>,
}

/// Supplies the lyrics-layer instances in layer order.
pub trait LyricsInstances: Send + Sync {
    /// Returns the enabled instances assigned to the `lyrics` layer, in the
    /// administrator's order.
    fn lyrics_instances(&self) -> Vec<LyricsInstance>;
}

impl LyricsInstances for ProviderRegistry {
    /// Returns the registry's lyrics-layer instances in layer order.
    fn lyrics_instances(&self) -> Vec<LyricsInstance> {
        self.layers(Layer::Lyrics)
            .into_iter()
            .filter_map(|instance| {
                let provider = instance.lyrics()?.clone();
                Some(LyricsInstance {
                    slug: instance.slug().as_str().to_owned(),
                    name: instance.manifest().name.clone(),
                    provider,
                })
            })
            .collect()
    }
}
