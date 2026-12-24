//! Adapters for `hearthsound:plugin@0.7.0`, the newest hosted plugin API.
//!
//! Each module converts one interface's WIT types to core types and back; the
//! host imports the guest calls live in [`state`].

pub(crate) mod account_link;
pub(crate) mod acquisition;
pub(crate) mod artwork;
pub(crate) mod bindings;
pub(crate) mod catalog;
pub(crate) mod discovery;
pub(crate) mod lyrics;
pub(crate) mod metadata;
pub(crate) mod scrobble;
pub(crate) mod state;
pub(crate) mod verification;

use crate::api::v7::bindings::hearthsound::plugin::types::ProviderError as WitProviderError;
use crate::error::GuestError;

impl From<WitProviderError> for GuestError {
    /// Converts the 0.7.0 `provider-error` variant to the version-neutral one.
    ///
    /// # Parameters
    ///
    /// - `error`: the error the guest returned.
    fn from(error: WitProviderError) -> GuestError {
        match error {
            WitProviderError::NotFound => GuestError::NotFound,
            WitProviderError::RateLimited(millis) => GuestError::RateLimited(millis),
            WitProviderError::Unauthorized(message) => GuestError::Unauthorized(message),
            WitProviderError::InvalidConfig(message) => GuestError::InvalidConfig(message),
            WitProviderError::Unavailable(message) => GuestError::Unavailable(message),
            WitProviderError::Internal(message) => GuestError::Internal(message),
        }
    }
}
