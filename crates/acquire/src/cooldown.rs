//! Releasing acquisition cooldowns when the layer that fell short of them changes.
//!
//! A track whose acquisition failed with a reason that cools down is held until
//! `tracks.unavailable_until` passes. That hold is decided against the
//! acquisition layer and the quality profile of the moment, so when either of
//! them changes - an instance is added, removed, reordered or replaced by a new
//! plugin version, or `acquisition.quality_profile` is edited - the hold may no
//! longer be true. This module fingerprints that layer, stores the fingerprint
//! in `acquisition_layer`, and, when it differs from the stored one, clears the
//! hold on every cooling track once. Nothing is searched here: the tracks are
//! only retryable again, and the next request for one starts its search.

use std::sync::Arc;

use hearthsound_config::keys;
use hearthsound_core::Layer;
use hearthsound_plugin_host::RegistryInstance;

use crate::error::AcquireError;
use crate::orchestrator::AcquisitionOrchestrator;

/// Builds the fingerprint of an acquisition layer and quality profile.
///
/// The fingerprint is the plain text of the profile and of every instance in
/// the layer's order, one per line: `<id> <plugin id> <plugin version>`. It is
/// a value to compare, never a secret.
///
/// # Parameters
///
/// - `instances`: the instances of the acquisition layer, in layer order.
/// - `profile`: the configured `acquisition.quality_profile`.
///
/// # Returns
///
/// A string that changes exactly when one of those named values changes.
pub(crate) fn layer_fingerprint(instances: &[Arc<RegistryInstance>], profile: &str) -> String {
    let mut lines = Vec::with_capacity(instances.len() + 1);
    lines.push(format!("profile={profile}"));
    for instance in instances {
        lines.push(format!(
            "{} {} {}",
            instance.id(),
            instance.plugin_id(),
            instance.plugin_version()
        ));
    }
    lines.join("\n")
}

impl AcquisitionOrchestrator {
    /// Releases every cooldown when the acquisition layer changed since the
    /// fingerprint was recorded.
    ///
    /// Reads the current layer and quality profile, compares them against the
    /// fingerprint cached in memory and then the one stored in
    /// `acquisition_layer`. The first call ever only records the current
    /// fingerprint: with no stored row there is nothing to prove the layer
    /// changed, so nothing is released. A change clears `unavailable_until` on
    /// every unavailable track and stores the new fingerprint in the same
    /// transaction. Tracks are not searched here; only their hold ends, so the
    /// next request retries them.
    ///
    /// # Returns
    ///
    /// `Ok(true)` when cooldowns were released, `Ok(false)` when the layer was
    /// unchanged or only recorded.
    ///
    /// # Errors
    ///
    /// Returns the settings error when the quality profile cannot be read, and
    /// the database error when the fingerprint or the cooldown rows cannot be
    /// read or written.
    pub async fn release_cooldowns_if_layer_changed(&self) -> Result<bool, AcquireError> {
        let instances = self.registry().layers(Layer::Acquisition);
        let profile = self
            .settings()
            .current()
            .get(keys::ACQUISITION_QUALITY_PROFILE)?;
        let current = layer_fingerprint(&instances, &profile);
        if self.cached_layer_fingerprint().as_deref() == Some(current.as_str()) {
            return Ok(false);
        }

        let now = crate::now_millis();
        let mut tx = self.database().writer().begin().await?;
        let stored = sqlx::query!("SELECT fingerprint FROM acquisition_layer WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await?
            .map(|row| row.fingerprint);
        let released = match stored {
            None => {
                sqlx::query!(
                    "INSERT INTO acquisition_layer (id, fingerprint, changed_at) VALUES (1, ?, ?)",
                    current,
                    now
                )
                .execute(&mut *tx)
                .await?;
                false
            }
            Some(stored) if stored == current => false,
            Some(_) => {
                let cleared = sqlx::query!(
                    "UPDATE tracks SET unavailable_until = NULL, updated_at = ? \
                     WHERE availability = 'unavailable' AND unavailable_until IS NOT NULL",
                    now
                )
                .execute(&mut *tx)
                .await?;
                sqlx::query!(
                    "UPDATE acquisition_layer SET fingerprint = ?, changed_at = ? WHERE id = 1",
                    current,
                    now
                )
                .execute(&mut *tx)
                .await?;
                tracing::info!(
                    tracks = cleared.rows_affected(),
                    "released cooldowns after the acquisition layer changed"
                );
                true
            }
        };
        tx.commit().await?;
        self.store_layer_fingerprint(current);
        Ok(released)
    }
}
