//! The settings registry and resolution.
//!
//! Settings have four layers, resolved with a fixed precedence: environment
//! variables, then values from the configuration file, then values from the
//! database, then the built-in default. This crate owns the registry of known
//! settings, the typed keys used to read them, and the resolution rules; the
//! [`bootstrap`] module loads the bootstrap keys and hands the file's
//! `[settings]` table over as the file layer, [`settings`] owns the database
//! layer and the change notification, [`secret`] owns the AES-256-GCM key
//! material, and [`reference`] renders the runtime settings reference.
#![forbid(unsafe_code)]

pub mod bootstrap;
pub mod reference;
pub mod secret;
pub mod settings;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::marker::PhantomData;

/// The prefix every settings environment variable carries.
const ENV_PREFIX: &str = "HEARTHSOUND__";

/// The literal value of a setting.
///
/// Values are untyped at rest; a [`SettingKind`] says which variant is
/// acceptable for a given setting.
///
/// The JSON representation derived here is the one stored in the `settings`
/// table: a boolean, a number, a string, or an array of strings.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
#[serde(untagged)]
pub enum SettingValue {
    /// A boolean value.
    Bool(bool),
    /// A 64-bit signed integer value.
    Integer(i64),
    /// A floating point value.
    Float(f64),
    /// A string value.
    String(String),
    /// A list of strings, such as a set of permission names.
    StringList(Vec<String>),
}

impl SettingValue {
    /// Parses an environment variable value.
    ///
    /// `true` and `false` become [`SettingValue::Bool`], anything that parses as
    /// a 64-bit signed integer becomes [`SettingValue::Integer`], anything that
    /// parses as a finite floating point number becomes [`SettingValue::Float`],
    /// and everything else stays a raw [`SettingValue::String`]. The result is
    /// validated against the setting's kind afterwards, which is also where a
    /// comma-separated value becomes a [`SettingValue::StringList`].
    ///
    /// # Parameters
    ///
    /// - `raw`: the raw environment variable value.
    ///
    /// # Returns
    ///
    /// The parsed value.
    ///
    /// This is a guess from the text alone, which is why a setting's environment
    /// value is read with the setting's declared type instead of with this:
    /// `2` for a string setting is the string `2`, not the integer.
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_config::SettingValue;
    ///
    /// assert_eq!(SettingValue::parse_env("true"), SettingValue::Bool(true));
    /// assert_eq!(SettingValue::parse_env("320"), SettingValue::Integer(320));
    /// assert_eq!(SettingValue::parse_env("0.8"), SettingValue::Float(0.8));
    /// assert_eq!(SettingValue::parse_env("library"), SettingValue::String("library".to_owned()));
    /// assert_eq!(SettingValue::parse_env("nan"), SettingValue::String("nan".to_owned()));
    /// ```
    pub fn parse_env(raw: &str) -> SettingValue {
        match raw {
            "true" => SettingValue::Bool(true),
            "false" => SettingValue::Bool(false),
            _ => match raw.parse::<i64>() {
                Ok(number) => SettingValue::Integer(number),
                Err(_) => match raw.parse::<f64>() {
                    Ok(number) if number.is_finite() => SettingValue::Float(number),
                    _ => SettingValue::String(raw.to_owned()),
                },
            },
        }
    }
    /// Renders the value as the JSON text stored in the `settings` table.
    ///
    /// # Returns
    ///
    /// A JSON document: `true`, a number, a string, or an array of strings. The
    /// representation round-trips through [`SettingValue::from_json`].
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_config::SettingValue;
    ///
    /// assert_eq!(SettingValue::Bool(false).to_json(), "false");
    /// assert_eq!(SettingValue::Float(0.8).to_json(), "0.8");
    /// assert_eq!(
    ///     SettingValue::StringList(vec!["acquire".to_owned()]).to_json(),
    ///     r#"["acquire"]"#
    /// );
    /// ```
    pub fn to_json(&self) -> String {
        match self {
            SettingValue::Bool(value) => value.to_string(),
            SettingValue::Integer(value) => value.to_string(),
            SettingValue::Float(value) => serde_json::Value::from(*value).to_string(),
            SettingValue::String(value) => serde_json::Value::String(value.clone()).to_string(),
            SettingValue::StringList(values) => serde_json::Value::from(values.clone()).to_string(),
        }
    }

    /// Parses a value from the JSON text stored in the `settings` table.
    ///
    /// # Parameters
    ///
    /// - `key`: the dotted setting key, used in the error.
    /// - `text`: the stored JSON document.
    ///
    /// # Returns
    ///
    /// The parsed value.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidValue`] with the database origin when the
    /// text is not valid JSON, or holds something other than a boolean, number,
    /// string, or array of strings.
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_config::SettingValue;
    ///
    /// let value = SettingValue::from_json("subsonic.token_auth", "true").unwrap();
    /// assert_eq!(value, SettingValue::Bool(true));
    /// assert!(SettingValue::from_json("subsonic.token_auth", "{}").is_err());
    /// ```
    pub fn from_json(key: &str, text: &str) -> Result<SettingValue, ConfigError> {
        serde_json::from_str(text).map_err(|error| ConfigError::InvalidValue {
            key: key.to_owned(),
            origin: SettingSource::Database,
            value: text.to_owned(),
            reason: format!("expected a boolean, number, string, or list of strings: {error}"),
        })
    }
}

impl fmt::Display for SettingValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingValue::Bool(value) => write!(f, "{value}"),
            SettingValue::Integer(value) => write!(f, "{value}"),
            SettingValue::Float(value) => write!(f, "{value}"),
            SettingValue::String(value) => f.write_str(value),
            SettingValue::StringList(values) => f.write_str(&values.join(", ")),
        }
    }
}

/// The type a setting must have, and any constraint on its value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SettingKind {
    /// A boolean.
    Bool,
    /// An integer within an inclusive range.
    Integer {
        /// The smallest accepted value.
        min: i64,
        /// The largest accepted value.
        max: i64,
    },
    /// A floating point number within an inclusive range.
    Float {
        /// The smallest accepted value.
        min: f64,
        /// The largest accepted value.
        max: f64,
    },
    /// A string, optionally restricted to a fixed set of values.
    String {
        /// The accepted values; an empty slice accepts any string.
        allowed: &'static [&'static str],
    },
    /// A list of distinct strings, each of which must be in the fixed set when
    /// one is given.
    StringList {
        /// The accepted values; an empty slice accepts any string.
        allowed: &'static [&'static str],
    },
}

impl SettingKind {
    /// Describes the kind in a phrase suitable for an error message.
    fn expected(self) -> &'static str {
        match self {
            SettingKind::Bool => "expected a boolean",
            SettingKind::Integer { .. } => "expected an integer",
            SettingKind::Float { .. } => "expected a number",
            SettingKind::String { .. } => "expected a string",
            SettingKind::StringList { .. } => "expected a list of strings",
        }
    }
}

/// The definition of one known setting.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingDef {
    /// The dotted setting key, for example `plugins.max_memory_mb`.
    pub key: &'static str,
    /// The type and constraints of the value.
    pub kind: SettingKind,
    /// The value used when neither the environment, the file, nor the database
    /// supplies one.
    pub default: SettingValue,
    /// A one-line human readable description.
    pub description: &'static str,
    /// The unit of the value when it is a size, for example `bytes`; `None`
    /// when the value carries no unit of its own.
    pub unit: Option<&'static str>,
    /// Whether a user may override this setting for themselves.
    ///
    /// A user override lives in the `user_settings` table, shadows the server
    /// value for that user only, and is read by the API layer rather than by
    /// [`SettingsStore`].
    pub user_overridable: bool,
}

impl SettingDef {
    /// Checks a value against this setting's kind.
    ///
    /// This is the check [`SettingsStore::resolve`] runs on every layer, made
    /// available on its own so a caller that stores a value outside the
    /// `settings` table - a per-user override in `user_settings`, for example -
    /// can reject a value the store would later refuse to resolve.
    ///
    /// # Parameters
    ///
    /// - `value`: the value to check.
    ///
    /// # Returns
    ///
    /// `Ok(())` when the value satisfies the kind.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidValue`] with [`SettingSource::Database`]
    /// as the origin when the type does not match, a number is outside its
    /// range, a string is not in its fixed set, or a list repeats a value.
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_config::{SettingValue, SettingsRegistry, keys};
    ///
    /// let registry = SettingsRegistry::builtin();
    /// let def = registry.def(keys::SUBSONIC_TOKEN_AUTH.name()).unwrap();
    /// assert!(def.validate(&SettingValue::Bool(false)).is_ok());
    /// assert!(def.validate(&SettingValue::String("nope".to_owned())).is_err());
    /// ```
    pub fn validate(&self, value: &SettingValue) -> Result<(), ConfigError> {
        validate(self, value, SettingSource::Database)
    }
}

/// A typed handle to a setting.
///
/// The type parameter is the Rust type the setting is read as. It is part of the
/// key's type so a caller cannot read an integer setting as a string: the
/// compiler rejects the mismatch, and [`SettingsStore::get`] only has to handle
/// a registry that disagrees with the key.
pub struct SettingKey<T> {
    name: &'static str,
    marker: PhantomData<fn() -> T>,
}

impl<T> SettingKey<T> {
    /// Creates a key for the setting named `name`.
    ///
    /// # Parameters
    ///
    /// - `name`: the dotted setting key. It must match a registered setting.
    pub const fn new(name: &'static str) -> SettingKey<T> {
        SettingKey {
            name,
            marker: PhantomData,
        }
    }

    /// Returns the dotted setting key.
    pub const fn name(&self) -> &'static str {
        self.name
    }
}

impl<T> fmt::Debug for SettingKey<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettingKey")
            .field("name", &self.name)
            .finish()
    }
}

impl<T> Clone for SettingKey<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for SettingKey<T> {}

impl<T> PartialEq for SettingKey<T> {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl<T> Eq for SettingKey<T> {}

/// The Rust types a setting value can be read as.
pub trait SettingType: Sized {
    /// Converts a stored value into this type.
    ///
    /// # Parameters
    ///
    /// - `value`: the stored value.
    ///
    /// # Returns
    ///
    /// `Some` when the value is representable as this type, `None` otherwise.
    fn from_value(value: &SettingValue) -> Option<Self>;
}

impl SettingType for bool {
    fn from_value(value: &SettingValue) -> Option<Self> {
        match value {
            SettingValue::Bool(value) => Some(*value),
            _ => None,
        }
    }
}

impl SettingType for i64 {
    fn from_value(value: &SettingValue) -> Option<Self> {
        match value {
            SettingValue::Integer(value) => Some(*value),
            _ => None,
        }
    }
}

impl SettingType for f64 {
    fn from_value(value: &SettingValue) -> Option<Self> {
        match value {
            SettingValue::Float(value) => Some(*value),
            _ => None,
        }
    }
}

impl SettingType for u32 {
    fn from_value(value: &SettingValue) -> Option<Self> {
        match value {
            SettingValue::Integer(value) if *value >= 0 && *value <= i64::from(u32::MAX) => {
                Some(*value as u32)
            }
            _ => None,
        }
    }
}

impl SettingType for String {
    fn from_value(value: &SettingValue) -> Option<Self> {
        match value {
            SettingValue::String(value) => Some(value.clone()),
            _ => None,
        }
    }
}

impl SettingType for Vec<String> {
    fn from_value(value: &SettingValue) -> Option<Self> {
        match value {
            SettingValue::StringList(values) => Some(values.clone()),
            _ => None,
        }
    }
}

/// The typed keys for the built-in settings.
///
/// Every key registered by [`SettingsRegistry::builtin`] has a constant here;
/// read a value with [`SettingsStore::get`], which checks the type at compile
/// time.
pub mod keys {
    use super::SettingKey;

    /// Import path template for acquired and uploaded files.
    pub const LIBRARY_NAMING_TEMPLATE: SettingKey<String> =
        SettingKey::new("library.naming_template");
    /// Filename of the cover saved beside an imported file.
    pub const LIBRARY_COVER_FILENAME: SettingKey<String> =
        SettingKey::new("library.cover_filename");
    /// Whether to embed cover art into tags on import.
    pub const LIBRARY_TAGS_EMBED_COVER: SettingKey<bool> =
        SettingKey::new("library.tags.embed_cover");
    /// Whether saving a remote item acquires it.
    pub const LIBRARY_ACQUIRE_ON_SAVE: SettingKey<bool> =
        SettingKey::new("library.acquire_on_save");
    /// Whether adding a remote item to a permanent playlist acquires it.
    pub const LIBRARY_ACQUIRE_ON_PLAYLIST_ADD: SettingKey<bool> =
        SettingKey::new("library.acquire_on_playlist_add");
    /// Separators that split a single-valued artist tag into several artists.
    pub const LIBRARY_SCAN_ARTIST_SEPARATORS: SettingKey<Vec<String>> =
        SettingKey::new("library.scan.artist_separators");
    /// How many files a scan probes at once.
    pub const LIBRARY_SCAN_CONCURRENCY: SettingKey<i64> =
        SettingKey::new("library.scan.concurrency");
    /// Quiet period after a filesystem change, in milliseconds.
    pub const LIBRARY_WATCH_DEBOUNCE_MS: SettingKey<i64> =
        SettingKey::new("library.watch.debounce_ms");
    /// Whether removing a music folder asks for confirmation first.
    pub const LIBRARY_CONFIRM_FOLDER_REMOVAL: SettingKey<bool> =
        SettingKey::new("library.confirm_folder_removal");
    /// The scanned folder a user's saves are written into; empty keeps them in
    /// the managed library.
    ///
    /// The value is the client id of a `library_folders` row the user owns, so
    /// a folder that was removed, unmounted or reassigned falls back to the
    /// managed library instead of failing a save.
    pub const LIBRARY_SAVE_FOLDER: SettingKey<String> = SettingKey::new("library.save_folder");

    /// Whether a queue that ends keeps playing with a station built from it.
    pub const RADIO_AUTOPLAY: SettingKey<bool> = SettingKey::new("radio.autoplay");
    /// Songs that play on a radio station before the same artist comes back.
    pub const RADIO_ARTIST_SPACING: SettingKey<i64> = SettingKey::new("radio.artist_spacing");
    /// Days of listening the Recommended Stations shelf is built from.
    pub const RADIO_RECENT_DAYS: SettingKey<i64> = SettingKey::new("radio.recent_days");

    /// Upper bound on the total size of the cache directory, in bytes.
    pub const STORAGE_CACHE_MAX_BYTES: SettingKey<i64> = SettingKey::new("storage.cache.max_bytes");
    /// Free-space floor below which cache eviction runs, in bytes.
    pub const STORAGE_CACHE_MIN_FREE_BYTES: SettingKey<i64> =
        SettingKey::new("storage.cache.min_free_bytes");
    /// Cache eviction order: `lru`, `lfu`, or `fifo`.
    pub const STORAGE_CACHE_EVICTION: SettingKey<String> =
        SettingKey::new("storage.cache.eviction");
    /// Age in days above which a cached file is evicted; 0 disables the limit.
    pub const STORAGE_CACHE_MAX_AGE_DAYS: SettingKey<i64> =
        SettingKey::new("storage.cache.max_age_days");
    /// What happens to a file when its last pin is removed: `demote` or
    /// `delete`.
    pub const STORAGE_UNPIN_ACTION: SettingKey<String> = SettingKey::new("storage.unpin_action");
    /// Play count after which a track is pinned automatically; 0 disables it.
    pub const STORAGE_AUTOPIN_PLAY_COUNT: SettingKey<i64> =
        SettingKey::new("storage.autopin.play_count");

    /// Server-wide acquisition quality profile.
    pub const ACQUISITION_QUALITY_PROFILE: SettingKey<String> =
        SettingKey::new("acquisition.quality_profile");
    /// Minimum score for a candidate to be acceptable.
    pub const ACQUISITION_MIN_MATCH_SCORE: SettingKey<f64> =
        SettingKey::new("acquisition.min_match_score");
    /// ETA ceiling in seconds for interactive candidate selection.
    pub const ACQUISITION_INTERACTIVE_ETA_TARGET_SECS: SettingKey<i64> =
        SettingKey::new("acquisition.interactive_eta_target_secs");
    /// No-progress window in seconds before a download is considered stalled.
    pub const ACQUISITION_STALL_TIMEOUT_SECS: SettingKey<i64> =
        SettingKey::new("acquisition.stall_timeout_secs");
    /// Seconds an interactive transfer may sit queued.
    pub const ACQUISITION_QUEUE_TIMEOUT_SECS_INTERACTIVE: SettingKey<i64> =
        SettingKey::new("acquisition.queue_timeout_secs.interactive");
    /// Seconds a background transfer may sit queued.
    pub const ACQUISITION_QUEUE_TIMEOUT_SECS_BACKGROUND: SettingKey<i64> =
        SettingKey::new("acquisition.queue_timeout_secs.background");
    /// Milliseconds between two polls of an interactive download.
    pub const ACQUISITION_POLL_INTERVAL_MS_INTERACTIVE: SettingKey<i64> =
        SettingKey::new("acquisition.poll_interval_ms.interactive");
    /// Milliseconds between two polls of a background download.
    pub const ACQUISITION_POLL_INTERVAL_MS_BACKGROUND: SettingKey<i64> =
        SettingKey::new("acquisition.poll_interval_ms.background");
    /// Milliseconds between two polls of a running search.
    pub const ACQUISITION_SEARCH_POLL_INTERVAL_MS: SettingKey<i64> =
        SettingKey::new("acquisition.search_poll_interval_ms");
    /// Longest one acquisition instance's search may run, in seconds, before
    /// the server uses what it found so far.
    pub const ACQUISITION_SEARCH_TIMEOUT_SECS: SettingKey<i64> =
        SettingKey::new("acquisition.search_timeout_secs");
    /// Milliseconds between two size checks of a downloaded file before import.
    pub const ACQUISITION_COMPLETION_CHECK_INTERVAL_MS: SettingKey<i64> =
        SettingKey::new("acquisition.completion_check_interval_ms");
    /// Candidates tried before moving to the next instance.
    pub const ACQUISITION_MAX_CANDIDATES: SettingKey<i64> =
        SettingKey::new("acquisition.max_candidates");
    /// Global acquisition slots.
    pub const ACQUISITION_MAX_CONCURRENT: SettingKey<i64> =
        SettingKey::new("acquisition.max_concurrent");
    /// Cooldown in hours before an unavailable track is retried.
    pub const ACQUISITION_UNAVAILABLE_COOLDOWN_HOURS: SettingKey<i64> =
        SettingKey::new("acquisition.unavailable_cooldown_hours");
    /// Longest one download attempt may run before it is abandoned.
    pub const ACQUISITION_ATTEMPT_TIMEOUT_SECS: SettingKey<i64> =
        SettingKey::new("acquisition.attempt_timeout_secs");
    /// How long a source that failed fingerprint verification is skipped.
    pub const ACQUISITION_VERIFY_QUARANTINE_DAYS: SettingKey<i64> =
        SettingKey::new("acquisition.verify.quarantine_days");
    /// Whether a play request also starts a progressive fast-start download.
    pub const ACQUISITION_FAST_START_ENABLED: SettingKey<bool> =
        SettingKey::new("acquisition.fast_start.enabled");
    /// Slug or plugin id of the instance a fast start downloads through.
    pub const ACQUISITION_FAST_START_INSTANCE: SettingKey<String> =
        SettingKey::new("acquisition.fast_start.instance");
    /// When a fast start runs: `always` or `if_eta_exceeds`.
    pub const ACQUISITION_FAST_START_WHEN: SettingKey<String> =
        SettingKey::new("acquisition.fast_start.when");
    /// Expected lossless wait in seconds above which a fast start runs under
    /// `if_eta_exceeds`.
    pub const ACQUISITION_FAST_START_ETA_THRESHOLD_SECS: SettingKey<i64> =
        SettingKey::new("acquisition.fast_start.eta_threshold_secs");
    /// Whether the song a listener points at has its fast-start video resolved
    /// before play is pressed.
    pub const ACQUISITION_FAST_START_PREWARM: SettingKey<bool> =
        SettingKey::new("acquisition.fast_start.prewarm");
    /// Whether every song shown in a list is prewarmed, not only the one the
    /// listener points at; a user may set it for themselves.
    pub const ACQUISITION_FAST_START_PREWARM_LISTS: SettingKey<bool> =
        SettingKey::new("acquisition.fast_start.prewarm_lists");

    /// Whether upcoming queue items are prefetched.
    pub const PREFETCH_ENABLED: SettingKey<bool> = SettingKey::new("prefetch.enabled");
    /// Number of upcoming queue items prefetched.
    pub const PREFETCH_LOOKAHEAD: SettingKey<i64> = SettingKey::new("prefetch.lookahead");

    /// Cron expression, in server local time, of the nightly quality upgrade
    /// pass.
    pub const UPGRADES_SCHEDULE: SettingKey<String> = SettingKey::new("upgrades.schedule");
    /// Most quality upgrades outstanding after one pass; `0` switches upgrades
    /// off.
    pub const UPGRADES_MAX_PER_RUN: SettingKey<i64> = SettingKey::new("upgrades.max_per_run");
    /// Whether unpinned cached tracks are upgraded too.
    pub const UPGRADES_INCLUDE_CACHED: SettingKey<bool> =
        SettingKey::new("upgrades.include_cached");

    /// Deadline for one lyrics-layer lookup, in milliseconds.
    pub const LYRICS_TIMEOUT_MS: SettingKey<i64> = SettingKey::new("lyrics.timeout_ms");
    /// Hours before a track no lyrics instance knew is asked about again.
    pub const LYRICS_RETRY_AFTER_HOURS: SettingKey<i64> =
        SettingKey::new("lyrics.retry_after_hours");

    /// Cap on concurrent ffmpeg transcode processes.
    pub const STREAM_MAX_CONCURRENT_TRANSCODES: SettingKey<i64> =
        SettingKey::new("stream.max_concurrent_transcodes");
    /// Behavior of a stream for a track that is still being acquired: `hold` or
    /// `fail`.
    pub const STREAM_PENDING_MODE: SettingKey<String> = SettingKey::new("stream.pending.mode");
    /// Seconds a pending stream is held before it ends without a file.
    pub const STREAM_PENDING_MAX_WAIT_SECS: SettingKey<i64> =
        SettingKey::new("stream.pending.max_wait_secs");

    /// Whether catalog-layer results are included in searches.
    pub const SEARCH_CATALOG_ENABLED: SettingKey<bool> = SettingKey::new("search.catalog.enabled");
    /// Catalog fan-out deadline in milliseconds.
    pub const SEARCH_CATALOG_TIMEOUT_MS: SettingKey<i64> =
        SettingKey::new("search.catalog.timeout_ms");
    /// Maximum number of catalog results per search.
    pub const SEARCH_CATALOG_MAX_RESULTS: SettingKey<i64> =
        SettingKey::new("search.catalog.max_results");

    /// Whether the account password is accepted on `/rest`.
    pub const SUBSONIC_ALLOW_ACCOUNT_PASSWORD: SettingKey<bool> =
        SettingKey::new("subsonic.allow_account_password");
    /// Whether legacy `t`/`s` token authentication is accepted.
    pub const SUBSONIC_TOKEN_AUTH: SettingKey<bool> = SettingKey::new("subsonic.token_auth");
    /// Default browse scope for users without an override: `library` or
    /// `server`.
    pub const SUBSONIC_DEFAULT_SCOPE: SettingKey<String> =
        SettingKey::new("subsonic.default_scope");
    /// Whether a rating of 1 means a dislike.
    /// The deadline for one artwork-layer lookup, in milliseconds.
    pub const ARTWORK_TIMEOUT_MS: SettingKey<i64> = SettingKey::new("artwork.timeout_ms");

    /// The deadline for one artist-info lookup, in milliseconds.
    pub const METADATA_ARTIST_INFO_TIMEOUT_MS: SettingKey<i64> =
        SettingKey::new("metadata.artist_info.timeout_ms");

    /// Whether file tags or plugin metadata win a field both state.
    pub const METADATA_PRECEDENCE: SettingKey<String> = SettingKey::new("metadata.precedence");

    /// Days after which a library entity's stored provider data is refreshed.
    pub const INDEX_REFRESH_DAYS: SettingKey<i64> = SettingKey::new("index.refresh_days");
    /// How many index walks run at once.
    pub const INDEX_WORKERS: SettingKey<i64> = SettingKey::new("index.workers");
    /// Days after which heavy data of an unviewed remote entity is pruned.
    pub const INDEX_PRUNE_AFTER_DAYS: SettingKey<i64> = SettingKey::new("index.prune_after_days");
    /// Days after which an unreferenced remote entity is deleted; 0 keeps them.
    pub const INDEX_DELETE_UNREFERENCED_AFTER_DAYS: SettingKey<i64> =
        SettingKey::new("index.delete_unreferenced_after_days");

    /// Whether a rating of one also counts as a dislike.
    pub const SUBSONIC_RATING_ONE_IS_DISLIKE: SettingKey<bool> =
        SettingKey::new("subsonic.rating_one_is_dislike");
    /// Suffix appended to catalog entity titles.
    pub const SUBSONIC_CATALOG_TITLE_SUFFIX: SettingKey<String> =
        SettingKey::new("subsonic.catalog_title_suffix");

    /// Whether a user's now-playing activity is visible to others.
    pub const PRIVACY_NOW_PLAYING_VISIBLE: SettingKey<bool> =
        SettingKey::new("privacy.now_playing_visible");

    /// Hours between plugin update checks; 0 disables them.
    pub const PLUGINS_UPDATE_CHECK_HOURS: SettingKey<i64> =
        SettingKey::new("plugins.update_check_hours");
    /// Minutes between automatic provider instance health checks; 0 disables the
    /// periodic checks, and creating or enabling an instance still checks it.
    pub const PLUGINS_HEALTH_CHECK_MINUTES: SettingKey<i64> =
        SettingKey::new("plugins.health_check_minutes");
    /// Whether plugin updates are installed automatically.
    pub const PLUGINS_AUTO_UPDATE: SettingKey<bool> = SettingKey::new("plugins.auto_update");
    /// Whether the client asks for confirmation, with the plugin's permissions, before installing
    /// a plugin from an index. The server never reads it.
    pub const PLUGINS_CONFIRM_INSTALL: SettingKey<bool> =
        SettingKey::new("plugins.confirm_install");
    /// Whether a plugin may be installed by uploading a `.hsplugin` file.
    pub const PLUGINS_ALLOW_SIDELOAD: SettingKey<bool> = SettingKey::new("plugins.allow_sideload");
    /// Whether third-party plugin repositories may be added.
    pub const PLUGINS_ALLOW_THIRD_PARTY_REPOSITORIES: SettingKey<bool> =
        SettingKey::new("plugins.allow_third_party_repositories");
    /// The ceiling an instance may request for `resources.memoryMb`.
    pub const PLUGINS_MAX_MEMORY_MB: SettingKey<u32> = SettingKey::new("plugins.max_memory_mb");

    /// Absolute path of the yt-dlp executable; empty means not configured.
    pub const TOOLS_YT_DLP_PATH: SettingKey<String> = SettingKey::new("tools.yt-dlp.path");
    /// Server environment variables passed to yt-dlp; every other variable is
    /// cleared.
    pub const TOOLS_YT_DLP_ENV_ALLOWLIST: SettingKey<Vec<String>> =
        SettingKey::new("tools.yt-dlp.env_allowlist");

    /// Whether user uploads are allowed.
    pub const UPLOADS_ENABLED: SettingKey<bool> = SettingKey::new("uploads.enabled");
    /// Maximum size in bytes of a single uploaded file.
    pub const UPLOADS_MAX_FILE_BYTES: SettingKey<i64> = SettingKey::new("uploads.max_file_bytes");

    /// Permissions granted to a newly created user.
    pub const USERS_DEFAULT_PERMISSIONS: SettingKey<Vec<String>> =
        SettingKey::new("users.default_permissions");

    /// Lifetime in days of a web session cookie.
    pub const AUTH_SESSION_TTL_DAYS: SettingKey<i64> = SettingKey::new("auth.session_ttl_days");
    /// Failed login attempts per minute per IP and username.
    pub const AUTH_LOGIN_RATE_LIMIT_PER_MINUTE: SettingKey<i64> =
        SettingKey::new("auth.login_rate_limit_per_minute");
}

/// The default import path template.
const DEFAULT_NAMING_TEMPLATE: &str =
    "{album_artist}/{album}[ ({year})]/{disc_prefix}[{track:02} - ]{title}.{ext}";

/// Bytes in a gibibyte, used to spell out size defaults.
const GIB: i64 = 1024 * 1024 * 1024;

/// The unit of the byte-valued settings.
const BYTES_UNIT: &str = "bytes";

/// The quality profiles an operator can select.
const QUALITY_PROFILES: &[&str] = &["lossless-preferred", "compact"];

/// When a fast start runs: always, or only when the lossless download is
/// expected to wait longer than the threshold.
const FAST_START_WHEN: &[&str] = &["always", "if_eta_exceeds"];

/// The cache eviction orders an operator can select.
const EVICTION_ORDERS: &[&str] = &["lru", "lfu", "fifo"];

/// The actions taken when a track's last pin is removed.
const UNPIN_ACTIONS: &[&str] = &["demote", "delete"];

/// The behaviors of a stream for a track that is still being acquired.
const PENDING_MODES: &[&str] = &["hold", "fail"];

/// The browse scopes a user can select.
const BROWSE_SCOPES: &[&str] = &["library", "server"];

/// The permission names a user can hold.
const PERMISSION_NAMES: &[&str] = &["acquire", "upload", "download"];

/// Builds a definition for a server-wide setting.
///
/// # Parameters
///
/// - `key`: the typed key, whose name becomes the definition's key.
/// - `kind`: the accepted type and constraints.
/// - `default`: the built-in default.
/// - `description`: the one-line description.
///
/// # Returns
///
/// The definition, not user overridable.
fn def<T>(
    key: SettingKey<T>,
    kind: SettingKind,
    default: SettingValue,
    description: &'static str,
) -> SettingDef {
    SettingDef {
        key: key.name(),
        kind,
        default,
        description,
        unit: None,
        user_overridable: false,
    }
}

/// Builds a definition for a setting whose value is a size.
///
/// # Parameters
///
/// Same as [`def`], plus `unit`, the unit the value is expressed in.
///
/// # Returns
///
/// The definition, carrying the unit and not user overridable.
fn unit_def<T>(
    key: SettingKey<T>,
    kind: SettingKind,
    default: SettingValue,
    unit: &'static str,
    description: &'static str,
) -> SettingDef {
    SettingDef {
        unit: Some(unit),
        ..def(key, kind, default, description)
    }
}

/// Builds a definition for a setting a user may override for themselves.
///
/// # Parameters
///
/// Same as [`def`].
///
/// # Returns
///
/// The definition, marked user overridable.
fn user_def<T>(
    key: SettingKey<T>,
    kind: SettingKind,
    default: SettingValue,
    description: &'static str,
) -> SettingDef {
    SettingDef {
        user_overridable: true,
        ..def(key, kind, default, description)
    }
}

/// The registry of known settings.
#[derive(Debug, Clone)]
pub struct SettingsRegistry {
    defs: Vec<SettingDef>,
}

impl SettingsRegistry {
    /// Builds the registry of every setting the server knows.
    ///
    /// The registry carries the built-in defaults and the constraint of each
    /// setting. Keys of features that have not landed yet (scheduled
    /// pre-acquisition) and the `tools.<name>.*` keys of tools
    /// no built-in feature runs are not registered.
    ///
    /// # Returns
    ///
    /// A registry containing the built-in settings.
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_config::{SettingsRegistry, keys};
    ///
    /// let registry = SettingsRegistry::builtin();
    /// let def = registry.def(keys::STREAM_PENDING_MODE.name()).unwrap();
    /// assert!(def.user_overridable == false);
    /// assert_eq!(registry.def("preacquire.max_tracks_per_run"), None);
    /// ```
    pub fn builtin() -> SettingsRegistry {
        SettingsRegistry {
            defs: vec![
                def(
                    keys::LIBRARY_NAMING_TEMPLATE,
                    SettingKind::String { allowed: &[] },
                    SettingValue::String(DEFAULT_NAMING_TEMPLATE.to_owned()),
                    "Import path template; `[...]` is omitted when a token inside it is empty",
                ),
                def(
                    keys::LIBRARY_COVER_FILENAME,
                    SettingKind::String { allowed: &[] },
                    SettingValue::String("cover.jpg".to_owned()),
                    "Filename of the cover saved beside an imported file",
                ),
                def(
                    keys::LIBRARY_TAGS_EMBED_COVER,
                    SettingKind::Bool,
                    SettingValue::Bool(false),
                    "Whether to embed cover art into tags on import",
                ),
                def(
                    keys::LIBRARY_ACQUIRE_ON_SAVE,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether saving a remote item acquires it",
                ),
                def(
                    keys::LIBRARY_ACQUIRE_ON_PLAYLIST_ADD,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether adding a remote item to a permanent playlist acquires it",
                ),
                def(
                    keys::LIBRARY_SCAN_ARTIST_SEPARATORS,
                    SettingKind::StringList { allowed: &[] },
                    SettingValue::StringList(
                        [";", "/", "feat.", "ft.", "featuring"]
                            .iter()
                            .map(|separator| (*separator).to_owned())
                            .collect(),
                    ),
                    "Separators that split a single-valued artist tag into several artists; \
                     applies to files indexed after the change, run a full scan to re-split",
                ),
                def(
                    keys::LIBRARY_SCAN_CONCURRENCY,
                    SettingKind::Integer { min: 1, max: 64 },
                    SettingValue::Integer(8),
                    "Files probed at once during a scan",
                ),
                def(
                    keys::LIBRARY_WATCH_DEBOUNCE_MS,
                    SettingKind::Integer {
                        min: 200,
                        max: 60_000,
                    },
                    SettingValue::Integer(2_000),
                    "Quiet period after a filesystem change before a watched folder is rescanned",
                ),
                def(
                    keys::LIBRARY_CONFIRM_FOLDER_REMOVAL,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether removing a music folder asks first and names the likes and playlist \
                     entries it takes with it",
                ),
                user_def(
                    keys::LIBRARY_SAVE_FOLDER,
                    SettingKind::String { allowed: &[] },
                    SettingValue::String(String::new()),
                    "Scanned folder saved music is written into; empty keeps it in the managed \
                     library",
                ),
                user_def(
                    keys::RADIO_AUTOPLAY,
                    SettingKind::Bool,
                    SettingValue::Bool(false),
                    "Whether a queue that ends keeps playing with a station built from it",
                ),
                user_def(
                    keys::RADIO_ARTIST_SPACING,
                    SettingKind::Integer { min: 1, max: 10 },
                    SettingValue::Integer(4),
                    "Songs that play on a radio station before the same artist comes back",
                ),
                def(
                    keys::RADIO_RECENT_DAYS,
                    SettingKind::Integer { min: 1, max: 365 },
                    SettingValue::Integer(30),
                    "Days of listening the Recommended Stations shelf is built from",
                ),
                unit_def(
                    keys::STORAGE_CACHE_MAX_BYTES,
                    SettingKind::Integer {
                        min: 0,
                        max: i64::MAX,
                    },
                    SettingValue::Integer(20 * GIB),
                    BYTES_UNIT,
                    "Upper bound on the total size of the cache directory",
                ),
                unit_def(
                    keys::STORAGE_CACHE_MIN_FREE_BYTES,
                    SettingKind::Integer {
                        min: 0,
                        max: i64::MAX,
                    },
                    SettingValue::Integer(5 * GIB),
                    BYTES_UNIT,
                    "Free-space floor below which cache eviction runs",
                ),
                def(
                    keys::STORAGE_CACHE_EVICTION,
                    SettingKind::String {
                        allowed: EVICTION_ORDERS,
                    },
                    SettingValue::String("lru".to_owned()),
                    "Cache eviction order",
                ),
                def(
                    keys::STORAGE_CACHE_MAX_AGE_DAYS,
                    SettingKind::Integer {
                        min: 0,
                        max: 36_500,
                    },
                    SettingValue::Integer(0),
                    "Age in days above which a cached file is evicted; 0 disables the limit",
                ),
                def(
                    keys::STORAGE_UNPIN_ACTION,
                    SettingKind::String {
                        allowed: UNPIN_ACTIONS,
                    },
                    SettingValue::String("demote".to_owned()),
                    "What happens to a file when its last pin is removed",
                ),
                def(
                    keys::STORAGE_AUTOPIN_PLAY_COUNT,
                    SettingKind::Integer {
                        min: 0,
                        max: 1_000_000,
                    },
                    SettingValue::Integer(0),
                    "Play count after which a track is pinned automatically; 0 disables it",
                ),
                def(
                    keys::ACQUISITION_QUALITY_PROFILE,
                    SettingKind::String {
                        allowed: QUALITY_PROFILES,
                    },
                    SettingValue::String("lossless-preferred".to_owned()),
                    "Server-wide acquisition quality profile",
                ),
                def(
                    keys::ACQUISITION_MIN_MATCH_SCORE,
                    SettingKind::Float { min: 0.0, max: 1.0 },
                    SettingValue::Float(0.80),
                    "Minimum score for a candidate to be acceptable",
                ),
                def(
                    keys::ACQUISITION_INTERACTIVE_ETA_TARGET_SECS,
                    SettingKind::Integer {
                        min: 1,
                        max: 86_400,
                    },
                    SettingValue::Integer(60),
                    "ETA ceiling in seconds for interactive candidate selection",
                ),
                def(
                    keys::ACQUISITION_STALL_TIMEOUT_SECS,
                    SettingKind::Integer { min: 1, max: 3_600 },
                    SettingValue::Integer(45),
                    "No-progress window in seconds before a download is considered stalled",
                ),
                def(
                    keys::ACQUISITION_QUEUE_TIMEOUT_SECS_INTERACTIVE,
                    SettingKind::Integer {
                        min: 1,
                        max: 86_400,
                    },
                    SettingValue::Integer(90),
                    "Seconds an interactive transfer may sit queued",
                ),
                def(
                    keys::ACQUISITION_QUEUE_TIMEOUT_SECS_BACKGROUND,
                    SettingKind::Integer {
                        min: 1,
                        max: 604_800,
                    },
                    SettingValue::Integer(1_800),
                    "Seconds a background transfer may sit queued",
                ),
                def(
                    keys::ACQUISITION_POLL_INTERVAL_MS_INTERACTIVE,
                    SettingKind::Integer {
                        min: 10,
                        max: 600_000,
                    },
                    SettingValue::Integer(2_000),
                    "Milliseconds between two polls of an interactive download",
                ),
                def(
                    keys::ACQUISITION_POLL_INTERVAL_MS_BACKGROUND,
                    SettingKind::Integer {
                        min: 10,
                        max: 600_000,
                    },
                    SettingValue::Integer(10_000),
                    "Milliseconds between two polls of a background download",
                ),
                def(
                    keys::ACQUISITION_SEARCH_POLL_INTERVAL_MS,
                    SettingKind::Integer {
                        min: 10,
                        max: 600_000,
                    },
                    SettingValue::Integer(1_000),
                    "Milliseconds between two polls of a running search",
                ),
                def(
                    keys::ACQUISITION_SEARCH_TIMEOUT_SECS,
                    SettingKind::Integer { min: 1, max: 600 },
                    SettingValue::Integer(60),
                    "Longest one source's search may run, in seconds, before the results found so far are used",
                ),
                def(
                    keys::ACQUISITION_COMPLETION_CHECK_INTERVAL_MS,
                    SettingKind::Integer {
                        min: 10,
                        max: 600_000,
                    },
                    SettingValue::Integer(1_000),
                    "Milliseconds between two size checks of a downloaded file",
                ),
                def(
                    keys::ACQUISITION_MAX_CANDIDATES,
                    SettingKind::Integer { min: 1, max: 100 },
                    SettingValue::Integer(5),
                    "Candidates tried before moving to the next instance",
                ),
                def(
                    keys::ACQUISITION_MAX_CONCURRENT,
                    SettingKind::Integer { min: 1, max: 256 },
                    SettingValue::Integer(4),
                    "Global acquisition slots",
                ),
                def(
                    keys::ACQUISITION_UNAVAILABLE_COOLDOWN_HOURS,
                    SettingKind::Integer { min: 0, max: 8_760 },
                    SettingValue::Integer(6),
                    "Cooldown in hours before an unavailable track is retried",
                ),
                def(
                    keys::ACQUISITION_ATTEMPT_TIMEOUT_SECS,
                    SettingKind::Integer {
                        min: 0,
                        max: 604_800,
                    },
                    SettingValue::Integer(21_600),
                    "Longest a download attempt may run before it is abandoned; 0 disables the limit",
                ),
                def(
                    keys::ACQUISITION_VERIFY_QUARANTINE_DAYS,
                    SettingKind::Integer { min: 1, max: 365 },
                    SettingValue::Integer(30),
                    "How long a source that failed fingerprint verification is skipped",
                ),
                def(
                    keys::ACQUISITION_FAST_START_ENABLED,
                    SettingKind::Bool,
                    SettingValue::Bool(false),
                    "Whether a play request also starts a progressive fast-start download",
                ),
                def(
                    keys::ACQUISITION_FAST_START_INSTANCE,
                    SettingKind::String { allowed: &[] },
                    SettingValue::String("app.hearthsound.ytdlp".to_owned()),
                    "Slug or plugin id of the progressive acquisition instance a fast start downloads through",
                ),
                def(
                    keys::ACQUISITION_FAST_START_WHEN,
                    SettingKind::String {
                        allowed: FAST_START_WHEN,
                    },
                    SettingValue::String("if_eta_exceeds".to_owned()),
                    "When a fast start runs: always, or only when the lossless download is not expected within the threshold",
                ),
                def(
                    keys::ACQUISITION_FAST_START_ETA_THRESHOLD_SECS,
                    SettingKind::Integer { min: 0, max: 3_600 },
                    SettingValue::Integer(20),
                    "Expected lossless wait in seconds above which a fast start runs under `if_eta_exceeds`",
                ),
                def(
                    keys::ACQUISITION_FAST_START_PREWARM,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether the fast-start video of the song a listener points at is resolved before they press play, so playback starts in under a second; applies only while fast start is enabled",
                ),
                user_def(
                    keys::ACQUISITION_FAST_START_PREWARM_LISTS,
                    SettingKind::Bool,
                    SettingValue::Bool(false),
                    "Whether every song shown in a list is prewarmed, not only the one the listener points at; each prewarm spends one of the source's hourly searches",
                ),
                def(
                    keys::TOOLS_YT_DLP_PATH,
                    SettingKind::String { allowed: &[] },
                    SettingValue::String(String::new()),
                    "Absolute path of the yt-dlp executable; empty means not configured",
                ),
                def(
                    keys::TOOLS_YT_DLP_ENV_ALLOWLIST,
                    SettingKind::StringList { allowed: &[] },
                    SettingValue::StringList(
                        ["PATH", "HOME"]
                            .iter()
                            .map(|name| (*name).to_owned())
                            .collect(),
                    ),
                    "Server environment variables passed to yt-dlp; every other variable is cleared",
                ),
                def(
                    keys::PREFETCH_ENABLED,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether upcoming queue items are prefetched",
                ),
                def(
                    keys::PREFETCH_LOOKAHEAD,
                    SettingKind::Integer { min: 0, max: 100 },
                    SettingValue::Integer(3),
                    "Number of upcoming queue items prefetched",
                ),
                def(
                    keys::UPGRADES_SCHEDULE,
                    SettingKind::String { allowed: &[] },
                    SettingValue::String("0 2 * * *".to_owned()),
                    "Cron expression, in server local time, of the nightly quality upgrade pass",
                ),
                def(
                    keys::UPGRADES_MAX_PER_RUN,
                    SettingKind::Integer {
                        min: 0,
                        max: 10_000,
                    },
                    SettingValue::Integer(50),
                    "Most quality upgrades outstanding after one pass; 0 switches upgrades off",
                ),
                def(
                    keys::UPGRADES_INCLUDE_CACHED,
                    SettingKind::Bool,
                    SettingValue::Bool(false),
                    "Whether unpinned cached tracks are upgraded too",
                ),
                def(
                    keys::LYRICS_TIMEOUT_MS,
                    SettingKind::Integer {
                        min: 500,
                        max: 60_000,
                    },
                    SettingValue::Integer(5_000),
                    "Deadline for one lyrics-layer lookup, in milliseconds",
                ),
                def(
                    keys::LYRICS_RETRY_AFTER_HOURS,
                    SettingKind::Integer { min: 1, max: 8_760 },
                    SettingValue::Integer(168),
                    "Hours before a track no lyrics instance knew is asked about again",
                ),
                def(
                    keys::STREAM_MAX_CONCURRENT_TRANSCODES,
                    SettingKind::Integer { min: 1, max: 1_024 },
                    SettingValue::Integer(8),
                    "Cap on concurrent ffmpeg transcode processes",
                ),
                def(
                    keys::STREAM_PENDING_MODE,
                    SettingKind::String {
                        allowed: PENDING_MODES,
                    },
                    SettingValue::String("hold".to_owned()),
                    "Behavior of a stream for a track that is still being acquired",
                ),
                def(
                    keys::STREAM_PENDING_MAX_WAIT_SECS,
                    SettingKind::Integer { min: 1, max: 3_600 },
                    SettingValue::Integer(180),
                    "Seconds a pending stream is held before it ends without a file",
                ),
                def(
                    keys::SEARCH_CATALOG_ENABLED,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether catalog-layer results are included in searches",
                ),
                def(
                    keys::SEARCH_CATALOG_TIMEOUT_MS,
                    SettingKind::Integer {
                        min: 1,
                        max: 60_000,
                    },
                    SettingValue::Integer(10_000),
                    "Catalog fan-out deadline in milliseconds",
                ),
                def(
                    keys::SEARCH_CATALOG_MAX_RESULTS,
                    SettingKind::Integer { min: 0, max: 500 },
                    SettingValue::Integer(20),
                    "Maximum number of catalog results per search",
                ),
                def(
                    keys::SUBSONIC_ALLOW_ACCOUNT_PASSWORD,
                    SettingKind::Bool,
                    SettingValue::Bool(false),
                    "Whether the account password is accepted on /rest",
                ),
                def(
                    keys::SUBSONIC_TOKEN_AUTH,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether legacy t/s token authentication is accepted",
                ),
                user_def(
                    keys::SUBSONIC_DEFAULT_SCOPE,
                    SettingKind::String {
                        allowed: BROWSE_SCOPES,
                    },
                    SettingValue::String("library".to_owned()),
                    "Default browse scope for users without an override",
                ),
                def(
                    keys::ARTWORK_TIMEOUT_MS,
                    SettingKind::Integer {
                        min: 500,
                        max: 60_000,
                    },
                    SettingValue::Integer(5_000),
                    "Deadline for one artwork-layer lookup, in milliseconds",
                ),
                def(
                    keys::METADATA_ARTIST_INFO_TIMEOUT_MS,
                    SettingKind::Integer {
                        min: 500,
                        max: 60_000,
                    },
                    SettingValue::Integer(5_000),
                    "Deadline for one artist-info lookup, in milliseconds",
                ),
                def(
                    keys::METADATA_PRECEDENCE,
                    SettingKind::String {
                        allowed: &["tags", "plugins"],
                    },
                    SettingValue::String("tags".to_owned()),
                    "Whether file tags or plugin metadata win when both state a value",
                ),
                def(
                    keys::INDEX_REFRESH_DAYS,
                    SettingKind::Integer { min: 1, max: 3_650 },
                    SettingValue::Integer(30),
                    "Days after which a library entity's stored provider data is refreshed",
                ),
                def(
                    keys::INDEX_WORKERS,
                    SettingKind::Integer { min: 1, max: 16 },
                    SettingValue::Integer(8),
                    "How many index walks run at once; raising it spends provider rate limits in parallel",
                ),
                def(
                    keys::INDEX_PRUNE_AFTER_DAYS,
                    SettingKind::Integer { min: 0, max: 3_650 },
                    SettingValue::Integer(90),
                    "Days after which an unviewed remote entity's stored images and provider answers are pruned; 0 keeps them",
                ),
                def(
                    keys::INDEX_DELETE_UNREFERENCED_AFTER_DAYS,
                    SettingKind::Integer { min: 0, max: 3_650 },
                    SettingValue::Integer(0),
                    "Days after which an unreferenced remote entity is deleted; 0 keeps it",
                ),
                def(
                    keys::SUBSONIC_RATING_ONE_IS_DISLIKE,
                    SettingKind::Bool,
                    SettingValue::Bool(false),
                    "Whether a rating of 1 means a dislike",
                ),
                def(
                    keys::SUBSONIC_CATALOG_TITLE_SUFFIX,
                    SettingKind::String { allowed: &[] },
                    SettingValue::String(String::new()),
                    "Suffix appended to catalog entity titles",
                ),
                user_def(
                    keys::PRIVACY_NOW_PLAYING_VISIBLE,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether a user's now-playing activity is visible to others",
                ),
                def(
                    keys::PLUGINS_UPDATE_CHECK_HOURS,
                    SettingKind::Integer { min: 0, max: 8_760 },
                    SettingValue::Integer(24),
                    "Hours between plugin update checks; 0 disables them",
                ),
                def(
                    keys::PLUGINS_HEALTH_CHECK_MINUTES,
                    SettingKind::Integer { min: 0, max: 1_440 },
                    SettingValue::Integer(15),
                    "Minutes between provider instance health checks; 0 disables the periodic checks",
                ),
                def(
                    keys::PLUGINS_AUTO_UPDATE,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether plugin updates are installed automatically",
                ),
                def(
                    keys::PLUGINS_CONFIRM_INSTALL,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether installing a plugin from an index asks for confirmation with its permissions first",
                ),
                def(
                    keys::PLUGINS_ALLOW_SIDELOAD,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether a plugin may be installed by uploading a .hsplugin file",
                ),
                def(
                    keys::PLUGINS_ALLOW_THIRD_PARTY_REPOSITORIES,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether third-party plugin repositories may be added",
                ),
                def(
                    keys::PLUGINS_MAX_MEMORY_MB,
                    SettingKind::Integer { min: 1, max: 4096 },
                    SettingValue::Integer(1024),
                    "Ceiling an instance may request for resources.memoryMb",
                ),
                def(
                    keys::UPLOADS_ENABLED,
                    SettingKind::Bool,
                    SettingValue::Bool(true),
                    "Whether user uploads are allowed",
                ),
                unit_def(
                    keys::UPLOADS_MAX_FILE_BYTES,
                    SettingKind::Integer {
                        min: 0,
                        max: i64::MAX,
                    },
                    SettingValue::Integer(2 * GIB),
                    BYTES_UNIT,
                    "Maximum size of a single uploaded file",
                ),
                def(
                    keys::USERS_DEFAULT_PERMISSIONS,
                    SettingKind::StringList {
                        allowed: PERMISSION_NAMES,
                    },
                    SettingValue::StringList(
                        PERMISSION_NAMES
                            .iter()
                            .map(|name| (*name).to_owned())
                            .collect(),
                    ),
                    "Permissions granted to a newly created user",
                ),
                def(
                    keys::AUTH_SESSION_TTL_DAYS,
                    SettingKind::Integer { min: 1, max: 3_650 },
                    SettingValue::Integer(30),
                    "Lifetime in days of a web session cookie",
                ),
                def(
                    keys::AUTH_LOGIN_RATE_LIMIT_PER_MINUTE,
                    SettingKind::Integer {
                        min: 1,
                        max: 10_000,
                    },
                    SettingValue::Integer(10),
                    "Failed login attempts per minute per IP and username",
                ),
            ],
        }
    }

    /// Looks up a setting definition by key.
    ///
    /// # Parameters
    ///
    /// - `key`: the dotted setting key.
    ///
    /// # Returns
    ///
    /// The definition, or `None` when the key is not registered.
    pub fn def(&self, key: &str) -> Option<&SettingDef> {
        self.defs.iter().find(|def| def.key == key)
    }

    /// Iterates over every registered setting.
    pub fn iter(&self) -> impl Iterator<Item = &SettingDef> {
        self.defs.iter()
    }
}

/// Where a resolved setting value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingSource {
    /// An `HEARTHSOUND__` environment variable.
    Environment,
    /// The configuration file's settings table.
    File,
    /// The `settings` table of the database.
    Database,
    /// The built-in default.
    Default,
}

impl fmt::Display for SettingSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SettingSource::Environment => f.write_str("the environment"),
            SettingSource::File => f.write_str("the config file"),
            SettingSource::Database => f.write_str("the database"),
            SettingSource::Default => f.write_str("the built-in default"),
        }
    }
}

/// The raw sources resolution reads from.
///
/// The precedence is environment, then file, then database, then built-in
/// default.
#[derive(Debug, Clone, Default)]
pub struct SettingSources {
    /// Environment variables, keyed by their full name.
    pub env: BTreeMap<String, String>,
    /// Configuration file values, keyed by dotted setting key.
    pub file: BTreeMap<String, toml::Value>,
    /// Database values, keyed by dotted setting key.
    pub database: BTreeMap<String, SettingValue>,
}

impl SettingSources {
    /// Builds sources from an already read environment and file.
    ///
    /// # Parameters
    ///
    /// - `env`: environment variables keyed by their full name. Names outside
    ///   the `HEARTHSOUND__` namespace are ignored during resolution.
    /// - `file`: configuration file values keyed by dotted setting key, as
    ///   produced by [`bootstrap::BootstrapConfig::settings`].
    ///
    /// # Returns
    ///
    /// The sources, with an empty database layer: the [`settings::Settings`]
    /// service reads that layer from the `settings` table.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::collections::BTreeMap;
    /// use hearthsound_config::{SettingSources, SettingsRegistry, SettingsStore, keys};
    ///
    /// let mut file = BTreeMap::new();
    /// file.insert("plugins.max_memory_mb".to_owned(), toml::Value::Integer(512));
    /// let sources = SettingSources::new(BTreeMap::new(), file);
    /// let store = SettingsStore::resolve(&SettingsRegistry::builtin(), &sources).unwrap();
    /// assert_eq!(store.get(keys::PLUGINS_MAX_MEMORY_MB).unwrap(), 512);
    /// ```
    pub fn new(
        env: BTreeMap<String, String>,
        file: BTreeMap<String, toml::Value>,
    ) -> SettingSources {
        SettingSources {
            env,
            file,
            database: BTreeMap::new(),
        }
    }

    /// Collects the process environment.
    ///
    /// Only variables starting with `HEARTHSOUND__` are read; this is the only
    /// place the settings layer touches the process environment.
    ///
    /// # Returns
    ///
    /// Sources holding the matching environment variables and no file values.
    pub fn from_process_env() -> SettingSources {
        let env = std::env::vars()
            .filter(|(name, _)| name.starts_with(ENV_PREFIX))
            .collect();
        SettingSources {
            env,
            file: BTreeMap::new(),
            database: BTreeMap::new(),
        }
    }
}

/// A resolved set of settings.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsStore {
    values: BTreeMap<&'static str, StoredSetting>,
}

#[derive(Debug, Clone, PartialEq)]
struct StoredSetting {
    value: SettingValue,
    source: SettingSource,
}

impl SettingsStore {
    /// Resolves every registered setting from the given sources.
    ///
    /// The precedence is environment, then file, then default. Environment
    /// values are parsed leniently and then validated; file values must already
    /// be a boolean, integer, float, string, or array of strings.
    ///
    /// # Parameters
    ///
    /// - `registry`: the settings to resolve.
    /// - `sources`: the environment and file values.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::UnknownSetting`] when the file contains a key the
    /// registry does not know, and [`ConfigError::InvalidValue`] when a value is
    /// out of range, of the wrong type, or not in a fixed set. Unknown
    /// environment variables are ignored.
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_config::{SettingSources, SettingsRegistry, SettingsStore, keys};
    ///
    /// let registry = SettingsRegistry::builtin();
    /// let sources = SettingSources::default();
    /// let store = SettingsStore::resolve(&registry, &sources).unwrap();
    /// assert_eq!(store.get(keys::PLUGINS_MAX_MEMORY_MB).unwrap(), 1024);
    /// assert_eq!(store.get(keys::STREAM_PENDING_MODE).unwrap(), "hold");
    /// assert_eq!(store.get(keys::ACQUISITION_MIN_MATCH_SCORE).unwrap(), 0.80);
    /// ```
    pub fn resolve(
        registry: &SettingsRegistry,
        sources: &SettingSources,
    ) -> Result<SettingsStore, ConfigError> {
        for key in sources.file.keys() {
            if registry.def(key).is_none() {
                return Err(ConfigError::UnknownSetting { key: key.clone() });
            }
        }

        let mut values = BTreeMap::new();
        for def in registry.iter() {
            let (value, source) = if let Some(raw) = sources.env.get(&env_name_for(def.key)) {
                (value_from_env(def, raw), SettingSource::Environment)
            } else if let Some(raw) = sources.file.get(def.key) {
                (value_from_toml(def.key, raw)?, SettingSource::File)
            } else if let Some(value) = sources.database.get(def.key) {
                (value.clone(), SettingSource::Database)
            } else {
                (def.default.clone(), SettingSource::Default)
            };
            validate(def, &value, source)?;
            values.insert(def.key, StoredSetting { value, source });
        }
        Ok(SettingsStore { values })
    }

    /// Builds a store holding only built-in defaults.
    ///
    /// # Parameters
    ///
    /// - `registry`: the settings to include.
    ///
    /// # Returns
    ///
    /// A store in which every registered setting reports
    /// [`SettingSource::Default`].
    pub fn defaults(registry: &SettingsRegistry) -> SettingsStore {
        let values = registry
            .iter()
            .map(|def| {
                (
                    def.key,
                    StoredSetting {
                        value: def.default.clone(),
                        source: SettingSource::Default,
                    },
                )
            })
            .collect();
        SettingsStore { values }
    }

    /// Reads a setting as its declared type.
    ///
    /// # Parameters
    ///
    /// - `key`: the typed key to read.
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::UnregisteredKey`] when the key is absent from this
    /// store, and [`ConfigError::TypeMismatch`] when the stored value is not
    /// representable as `T`. Both indicate a bug in the caller rather than
    /// bad input.
    pub fn get<T: SettingType>(&self, key: SettingKey<T>) -> Result<T, ConfigError> {
        let name = key.name();
        let stored = self
            .values
            .get(name)
            .ok_or_else(|| ConfigError::UnregisteredKey {
                key: name.to_owned(),
            })?;
        T::from_value(&stored.value).ok_or_else(|| ConfigError::TypeMismatch {
            key: name.to_owned(),
        })
    }

    /// Reports where a setting's value came from.
    ///
    /// # Parameters
    ///
    /// - `key`: the dotted setting key.
    ///
    /// # Returns
    ///
    /// The source, or `None` when the key is not in this store.
    pub fn source(&self, key: &str) -> Option<SettingSource> {
        self.values.get(key).map(|stored| stored.source)
    }

    /// Returns the effective value of a setting.
    ///
    /// This is the untyped view used by admin listings; feature code reads typed
    /// values through [`SettingsStore::get`].
    ///
    /// # Parameters
    ///
    /// - `key`: the dotted setting key.
    ///
    /// # Returns
    ///
    /// The resolved value, or `None` when the key is not in this store.
    ///
    /// # Examples
    ///
    /// ```
    /// use hearthsound_config::{SettingSources, SettingsRegistry, SettingsStore, SettingValue, keys};
    ///
    /// let store = SettingsStore::resolve(&SettingsRegistry::builtin(), &SettingSources::default()).unwrap();
    /// assert_eq!(
    ///     store.value(keys::STREAM_PENDING_MODE.name()),
    ///     Some(&SettingValue::String("hold".to_owned()))
    /// );
    /// ```
    pub fn value(&self, key: &str) -> Option<&SettingValue> {
        self.values.get(key).map(|stored| &stored.value)
    }
}

/// Returns the environment variable name for a setting key.
fn env_name_for(key: &str) -> String {
    let mut name = String::from(ENV_PREFIX);
    for ch in key.chars() {
        if ch == '.' {
            name.push_str("__");
        } else {
            name.push(ch.to_ascii_uppercase());
        }
    }
    name
}

/// Converts a file value into a [`SettingValue`].
///
/// # Parameters
///
/// - `key`: the dotted setting key, used in the error.
/// - `value`: the parsed TOML value.
///
/// # Errors
///
/// Returns [`ConfigError::InvalidValue`] when the value is not a boolean,
/// integer, float, string, or array of strings.
fn value_from_toml(key: &str, value: &toml::Value) -> Result<SettingValue, ConfigError> {
    let invalid = |reason: &str| ConfigError::InvalidValue {
        key: key.to_owned(),
        origin: SettingSource::File,
        value: value.to_string(),
        reason: reason.to_owned(),
    };

    match value {
        toml::Value::Boolean(value) => Ok(SettingValue::Bool(*value)),
        toml::Value::Integer(value) => Ok(SettingValue::Integer(*value)),
        toml::Value::Float(value) => Ok(SettingValue::Float(*value)),
        toml::Value::String(value) => Ok(SettingValue::String(value.clone())),
        toml::Value::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    toml::Value::String(text) => values.push(text.clone()),
                    other => {
                        return Err(invalid(&format!(
                            "expected a list of strings, found {other}"
                        )));
                    }
                }
            }
            Ok(SettingValue::StringList(values))
        }
        other => Err(invalid(&format!(
            "expected a boolean, integer, float, string, or list of strings, found {other}"
        ))),
    }
}

/// Converts an environment value into a [`SettingValue`] for a given setting.
///
/// The conversion follows the setting's declared type, which
/// [`SettingValue::parse_env`] cannot know: `HEARTHSOUND__SUBSONIC__CATALOG_TITLE_SUFFIX=2`
/// is the string `2`, `HEARTHSOUND__LIBRARY__COVER_FILENAME=true` is the string
/// `true`, and a list setting splits on commas. A value that does not fit the
/// declared type stays a string, so [`validate`] reports it in the setting's own
/// words ("expected an integer", "expected a boolean") instead of as a type
/// mismatch.
///
/// # Parameters
///
/// - `def`: the definition of the setting the value is for.
/// - `raw`: the raw environment variable value.
///
/// # Returns
///
/// The parsed value, which still has to pass [`validate`].
fn value_from_env(def: &SettingDef, raw: &str) -> SettingValue {
    match def.kind {
        SettingKind::Bool => match raw.trim() {
            "true" => SettingValue::Bool(true),
            "false" => SettingValue::Bool(false),
            _ => SettingValue::String(raw.to_owned()),
        },
        SettingKind::Integer { .. } => raw
            .trim()
            .parse::<i64>()
            .map(SettingValue::Integer)
            .unwrap_or_else(|_| SettingValue::String(raw.to_owned())),
        SettingKind::Float { .. } => raw
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(SettingValue::Float)
            .unwrap_or_else(|| SettingValue::String(raw.to_owned())),
        SettingKind::String { .. } => SettingValue::String(raw.to_owned()),
        SettingKind::StringList { .. } => SettingValue::StringList(split_list(raw)),
    }
}

/// Splits a comma-separated list, trimming whitespace and dropping empty
/// entries, so `a, b,` yields `["a", "b"]`.
pub(crate) fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Checks a value against its setting's kind.
///
/// # Parameters
///
/// - `def`: the definition to check against.
/// - `value`: the value to check.
/// - `source`: where the value came from, used in the error.
///
/// # Errors
///
/// Returns [`ConfigError::InvalidValue`] when the type does not match, a number
/// is outside its range, a string is not in its fixed set, or a list repeats a
/// value or holds one outside its fixed set.
fn validate(
    def: &SettingDef,
    value: &SettingValue,
    source: SettingSource,
) -> Result<(), ConfigError> {
    let invalid = |reason: String| ConfigError::InvalidValue {
        key: def.key.to_owned(),
        origin: source,
        value: value.to_string(),
        reason,
    };

    match (&def.kind, value) {
        (SettingKind::Bool, SettingValue::Bool(_)) => Ok(()),
        (SettingKind::Integer { min, max }, SettingValue::Integer(number))
            if number >= min && number <= max =>
        {
            Ok(())
        }
        (SettingKind::Integer { min, max }, SettingValue::Integer(_)) => {
            Err(invalid(format!("must be between {min} and {max}")))
        }
        (SettingKind::Float { min, max }, SettingValue::Float(number))
            if number >= min && number <= max =>
        {
            Ok(())
        }
        (SettingKind::Float { min, max }, SettingValue::Float(_)) => {
            Err(invalid(format!("must be between {min} and {max}")))
        }
        (SettingKind::String { allowed }, SettingValue::String(text))
            if allowed.is_empty() || allowed.contains(&text.as_str()) =>
        {
            Ok(())
        }
        (SettingKind::String { allowed }, SettingValue::String(_)) => {
            Err(invalid(format!("must be one of: {}", allowed.join(", "))))
        }
        (SettingKind::StringList { allowed }, SettingValue::StringList(values)) => {
            validate_list(allowed, values).map_err(invalid)
        }
        (kind, _) => Err(invalid(kind.expected().to_owned())),
    }
}

/// Checks that every list entry is distinct and inside the fixed set.
///
/// # Parameters
///
/// - `allowed`: the accepted values; an empty slice accepts any string.
/// - `values`: the list to check.
///
/// # Returns
///
/// `Ok(())` when the list is acceptable.
///
/// # Errors
///
/// Returns the reason as a string when an entry is not allowed or repeats.
fn validate_list(allowed: &[&str], values: &[String]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for value in values {
        if !allowed.is_empty() && !allowed.contains(&value.as_str()) {
            return Err(format!("must only contain: {}", allowed.join(", ")));
        }
        if !seen.insert(value.as_str()) {
            return Err(format!("must not repeat `{value}`"));
        }
    }
    Ok(())
}

/// An error from registering, resolving, or reading a setting.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// A value did not satisfy its setting's kind.
    #[error("setting `{key}` = {value} from {origin} is invalid: {reason}")]
    InvalidValue {
        /// The dotted setting key.
        key: String,
        /// Where the rejected value came from.
        origin: SettingSource,
        /// The rejected value, rendered as text.
        value: String,
        /// Why the value was rejected.
        reason: String,
    },
    /// The configuration file contained a key the registry does not know.
    #[error("unknown setting `{key}`")]
    UnknownSetting {
        /// The unrecognized key.
        key: String,
    },
    /// A key was read through a store that does not hold it.
    #[error("setting `{key}` is not registered")]
    UnregisteredKey {
        /// The key that was not found.
        key: String,
    },
    /// A key was read as a type the registry does not store.
    #[error("setting `{key}` does not have the requested type")]
    TypeMismatch {
        /// The key whose type did not match.
        key: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_value(value: toml::Value) -> SettingSources {
        let mut sources = SettingSources::default();
        sources
            .file
            .insert(keys::PLUGINS_MAX_MEMORY_MB.name().to_owned(), value);
        sources
    }

    #[test]
    fn an_environment_value_is_read_as_its_setting_type() {
        let registry = SettingsRegistry::builtin();
        let mut sources = SettingSources::default();
        for (key, raw) in [
            (keys::SUBSONIC_CATALOG_TITLE_SUFFIX.name(), "2"),
            (keys::LIBRARY_COVER_FILENAME.name(), "true"),
            (keys::ACQUISITION_MIN_MATCH_SCORE.name(), "1"),
        ] {
            sources.env.insert(env_name_for(key), raw.to_owned());
        }
        let store = SettingsStore::resolve(&registry, &sources).unwrap();

        assert_eq!(
            store.get(keys::SUBSONIC_CATALOG_TITLE_SUFFIX).unwrap(),
            "2",
            "a string setting reads the digit as text"
        );
        assert_eq!(
            store.get(keys::LIBRARY_COVER_FILENAME).unwrap(),
            "true",
            "a string setting reads the word as text"
        );
        assert_eq!(
            store.get(keys::ACQUISITION_MIN_MATCH_SCORE).unwrap(),
            1.0,
            "a whole number is a float for a float setting"
        );
    }

    #[test]
    fn an_environment_value_that_does_not_fit_its_type_is_refused() {
        let registry = SettingsRegistry::builtin();

        let mut sources = SettingSources::default();
        sources.env.insert(
            env_name_for(keys::PLUGINS_MAX_MEMORY_MB.name()),
            "abc".to_owned(),
        );
        let error = SettingsStore::resolve(&registry, &sources).unwrap_err();
        assert!(
            matches!(error, ConfigError::InvalidValue { ref key, .. } if key == keys::PLUGINS_MAX_MEMORY_MB.name()),
            "{error}"
        );

        let mut sources = SettingSources::default();
        sources.env.insert(
            env_name_for(keys::PLUGINS_AUTO_UPDATE.name()),
            "yes".to_owned(),
        );
        let error = SettingsStore::resolve(&registry, &sources).unwrap_err();
        assert!(
            matches!(error, ConfigError::InvalidValue { ref key, .. } if key == keys::PLUGINS_AUTO_UPDATE.name()),
            "{error}"
        );
    }

    #[test]
    fn environment_beats_file_beats_default() {
        let registry = SettingsRegistry::builtin();

        let mut sources = file_value(toml::Value::Integer(512));
        sources.env.insert(
            "HEARTHSOUND__PLUGINS__MAX_MEMORY_MB".to_owned(),
            "256".to_owned(),
        );
        let store = SettingsStore::resolve(&registry, &sources).unwrap();
        assert_eq!(store.get(keys::PLUGINS_MAX_MEMORY_MB).unwrap(), 256);
        assert_eq!(
            store.source(keys::PLUGINS_MAX_MEMORY_MB.name()),
            Some(SettingSource::Environment)
        );

        let store =
            SettingsStore::resolve(&registry, &file_value(toml::Value::Integer(512))).unwrap();
        assert_eq!(store.get(keys::PLUGINS_MAX_MEMORY_MB).unwrap(), 512);
        assert_eq!(
            store.source(keys::PLUGINS_MAX_MEMORY_MB.name()),
            Some(SettingSource::File)
        );

        let store = SettingsStore::resolve(&registry, &SettingSources::default()).unwrap();
        assert_eq!(store.get(keys::PLUGINS_MAX_MEMORY_MB).unwrap(), 1024);
        assert_eq!(
            store.source(keys::PLUGINS_MAX_MEMORY_MB.name()),
            Some(SettingSource::Default)
        );
    }

    /// The folder-removal confirmation is a boolean that defaults to asking.
    #[test]
    fn the_folder_removal_confirmation_is_a_builtin_boolean() {
        let registry = SettingsRegistry::builtin();
        let def = registry
            .def(keys::LIBRARY_CONFIRM_FOLDER_REMOVAL.name())
            .expect("the setting is registered");
        assert_eq!(def.kind, SettingKind::Bool);
        assert_eq!(def.default, SettingValue::Bool(true));
        assert!(!def.user_overridable);
        assert_eq!(
            def.description,
            "Whether removing a music folder asks first and names the likes and playlist entries \
             it takes with it"
        );
    }

    #[test]
    fn non_numeric_environment_value_is_rejected() {
        let registry = SettingsRegistry::builtin();
        let mut sources = SettingSources::default();
        sources.env.insert(
            "HEARTHSOUND__PLUGINS__MAX_MEMORY_MB".to_owned(),
            "abc".to_owned(),
        );
        let error = SettingsStore::resolve(&registry, &sources).unwrap_err();
        match error {
            ConfigError::InvalidValue {
                key, origin, value, ..
            } => {
                assert_eq!(key, "plugins.max_memory_mb");
                assert_eq!(origin, SettingSource::Environment);
                assert_eq!(value, "abc");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn out_of_range_file_value_is_rejected() {
        let registry = SettingsRegistry::builtin();
        let error =
            SettingsStore::resolve(&registry, &file_value(toml::Value::Integer(0))).unwrap_err();
        match error {
            ConfigError::InvalidValue {
                key, origin, value, ..
            } => {
                assert_eq!(key, "plugins.max_memory_mb");
                assert_eq!(origin, SettingSource::File);
                assert_eq!(value, "0");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn unknown_file_key_is_rejected() {
        let registry = SettingsRegistry::builtin();
        let mut sources = SettingSources::default();
        sources
            .file
            .insert("plugins.nope".to_owned(), toml::Value::Integer(1));
        let error = SettingsStore::resolve(&registry, &sources).unwrap_err();
        assert_eq!(
            error,
            ConfigError::UnknownSetting {
                key: "plugins.nope".to_owned()
            }
        );
    }

    #[test]
    fn unknown_environment_variables_are_ignored() {
        let registry = SettingsRegistry::builtin();
        let mut sources = SettingSources::default();
        sources.env.insert(
            "HEARTHSOUND__PATHS__DATA".to_owned(),
            "/tmp/data".to_owned(),
        );
        let store = SettingsStore::resolve(&registry, &sources).unwrap();
        assert_eq!(store.get(keys::PLUGINS_MAX_MEMORY_MB).unwrap(), 1024);
    }

    #[test]
    fn unregistered_key_and_type_mismatch_are_reported() {
        let registry = SettingsRegistry::builtin();
        let store = SettingsStore::defaults(&registry);
        let missing = SettingKey::<u32>::new("plugins.missing");
        assert_eq!(
            store.get(missing).unwrap_err(),
            ConfigError::UnregisteredKey {
                key: "plugins.missing".to_owned()
            }
        );
        assert_eq!(
            store
                .get(SettingKey::<String>::new("plugins.max_memory_mb"))
                .unwrap_err(),
            ConfigError::TypeMismatch {
                key: "plugins.max_memory_mb".to_owned()
            }
        );
    }

    #[test]
    fn every_registered_default_validates_and_has_its_kind() {
        let registry = SettingsRegistry::builtin();
        let mut kinds_seen = BTreeSet::new();
        for def in registry.iter() {
            validate(def, &def.default, SettingSource::Default)
                .unwrap_or_else(|error| panic!("default of `{}`: {error}", def.key));
            let readable = match def.kind {
                SettingKind::Bool => bool::from_value(&def.default).is_some(),
                SettingKind::Integer { .. } => i64::from_value(&def.default).is_some(),
                SettingKind::Float { .. } => f64::from_value(&def.default).is_some(),
                SettingKind::String { .. } => String::from_value(&def.default).is_some(),
                SettingKind::StringList { .. } => Vec::<String>::from_value(&def.default).is_some(),
            };
            assert!(readable, "default of `{}` is not readable", def.key);
            assert!(
                !def.description.is_empty(),
                "`{}` has no description",
                def.key
            );
            kinds_seen.insert(format!("{:?}", std::mem::discriminant(&def.kind)));
        }
        assert!(
            SettingsStore::defaults(&registry)
                .get(keys::PLUGINS_CONFIRM_INSTALL)
                .unwrap(),
            "installing a plugin from an index must ask for confirmation by default"
        );
        assert_eq!(kinds_seen.len(), 5, "every setting kind must be exercised");
    }

    #[test]
    fn keys_are_unique_and_dotted() {
        let registry = SettingsRegistry::builtin();
        let names: Vec<&str> = registry.iter().map(|def| def.key).collect();
        let unique: BTreeSet<&str> = names.iter().copied().collect();
        assert_eq!(names.len(), unique.len(), "duplicate setting key");
        for name in names {
            assert!(name.contains('.'), "`{name}` is not dotted");
            assert_eq!(name, name.to_lowercase(), "`{name}` must be lowercase");
        }
    }

    #[test]
    fn out_of_range_and_not_in_set_values_are_rejected() {
        let registry = SettingsRegistry::builtin();
        let mut checked = 0;
        for def in registry.iter() {
            let bad = match def.kind {
                SettingKind::Integer { min, max } => {
                    Some(SettingValue::Integer(if max < i64::MAX {
                        max + 1
                    } else {
                        min - 1
                    }))
                }
                SettingKind::Float { max, .. } => Some(SettingValue::Float(max + 1.0)),
                SettingKind::String { allowed } if !allowed.is_empty() => {
                    Some(SettingValue::String("not-in-set".to_owned()))
                }
                SettingKind::StringList { allowed } if !allowed.is_empty() => {
                    Some(SettingValue::StringList(vec!["not-in-set".to_owned()]))
                }
                SettingKind::Bool | SettingKind::String { .. } | SettingKind::StringList { .. } => {
                    None
                }
            };
            if let Some(value) = bad {
                checked += 1;
                assert!(
                    validate(def, &value, SettingSource::Default).is_err(),
                    "`{}` accepted {value}",
                    def.key
                );
            }
        }
        assert!(checked >= 24, "only {checked} settings were range checked");
    }

    #[test]
    fn values_of_the_wrong_type_are_rejected() {
        let registry = SettingsRegistry::builtin();
        for def in registry.iter() {
            let wrong = match def.kind {
                SettingKind::Bool => SettingValue::Integer(1),
                SettingKind::Integer { .. } => SettingValue::Bool(true),
                SettingKind::Float { .. } => SettingValue::String("1.0".to_owned()),
                SettingKind::String { .. } => SettingValue::Bool(true),
                SettingKind::StringList { .. } => SettingValue::String("acquire".to_owned()),
            };
            assert!(
                validate(def, &wrong, SettingSource::Default).is_err(),
                "`{}` accepted {wrong}",
                def.key
            );
        }
    }

    #[test]
    fn repeated_list_entries_are_rejected() {
        let registry = SettingsRegistry::builtin();
        let def = registry
            .def(keys::USERS_DEFAULT_PERMISSIONS.name())
            .unwrap();
        let repeated = SettingValue::StringList(vec!["upload".to_owned(), "upload".to_owned()]);
        let error = validate(def, &repeated, SettingSource::Default).unwrap_err();
        match error {
            ConfigError::InvalidValue { key, reason, .. } => {
                assert_eq!(key, "users.default_permissions");
                assert_eq!(reason, "must not repeat `upload`");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn unlanded_feature_keys_are_not_registered() {
        let registry = SettingsRegistry::builtin();
        for key in [
            "acquisition.verify.fingerprint",
            "preacquire.max_tracks_per_run",
            "tools.ffmpeg.path",
        ] {
            assert_eq!(registry.def(key), None, "`{key}` must not be registered");
        }
    }

    #[test]
    fn the_attempt_timeout_is_a_registered_acquisition_setting() {
        let registry = SettingsRegistry::builtin();
        let def = registry
            .def(keys::ACQUISITION_ATTEMPT_TIMEOUT_SECS.name())
            .unwrap();
        assert_eq!(def.default, SettingValue::Integer(21_600));
        assert!(!def.user_overridable);
        assert_eq!(
            def.kind,
            SettingKind::Integer {
                min: 0,
                max: 604_800
            }
        );
        for (value, accepted) in [(0, true), (21_600, true), (-1, false), (604_801, false)] {
            assert_eq!(
                validate(def, &SettingValue::Integer(value), SettingSource::Default).is_ok(),
                accepted,
                "`{}` accepted {value}",
                def.key
            );
        }
    }

    #[test]
    fn the_yt_dlp_tool_is_registered() {
        let registry = SettingsRegistry::builtin();
        let path = registry.def(keys::TOOLS_YT_DLP_PATH.name()).unwrap();
        assert_eq!(path.default, SettingValue::String(String::new()));
        let allowlist = registry
            .def(keys::TOOLS_YT_DLP_ENV_ALLOWLIST.name())
            .unwrap();
        assert_eq!(
            allowlist.default,
            SettingValue::StringList(vec!["PATH".to_owned(), "HOME".to_owned()])
        );
    }

    #[test]
    fn user_overridable_settings_are_marked() {
        let registry = SettingsRegistry::builtin();
        assert!(
            registry
                .def(keys::SUBSONIC_DEFAULT_SCOPE.name())
                .unwrap()
                .user_overridable
        );
        assert!(
            registry
                .def(keys::PRIVACY_NOW_PLAYING_VISIBLE.name())
                .unwrap()
                .user_overridable
        );
        for key in [
            keys::PLUGINS_MAX_MEMORY_MB.name(),
            keys::STREAM_PENDING_MODE.name(),
            keys::LIBRARY_COVER_FILENAME.name(),
        ] {
            assert!(
                !registry.def(key).unwrap().user_overridable,
                "`{key}` must not be user overridable"
            );
        }
    }

    #[test]
    fn new_kinds_resolve_from_the_environment_and_the_file() {
        let registry = SettingsRegistry::builtin();
        let mut sources = SettingSources::default();
        sources.env.insert(
            "HEARTHSOUND__USERS__DEFAULT_PERMISSIONS".to_owned(),
            "acquire, upload".to_owned(),
        );
        sources.env.insert(
            "HEARTHSOUND__ACQUISITION__MIN_MATCH_SCORE".to_owned(),
            "1".to_owned(),
        );
        sources.file.insert(
            "stream.pending.mode".to_owned(),
            toml::Value::String("fail".to_owned()),
        );

        let store = SettingsStore::resolve(&registry, &sources).unwrap();
        assert_eq!(
            store.get(keys::USERS_DEFAULT_PERMISSIONS).unwrap(),
            ["acquire", "upload"]
        );
        assert_eq!(
            store.source(keys::USERS_DEFAULT_PERMISSIONS.name()),
            Some(SettingSource::Environment)
        );
        assert_eq!(store.get(keys::ACQUISITION_MIN_MATCH_SCORE).unwrap(), 1.0);
        assert_eq!(store.get(keys::STREAM_PENDING_MODE).unwrap(), "fail");
        assert_eq!(
            store.source(keys::STREAM_PENDING_MODE.name()),
            Some(SettingSource::File)
        );

        let mut sources = SettingSources::default();
        sources.file.insert(
            "users.default_permissions".to_owned(),
            toml::Value::Array(vec![toml::Value::String("download".to_owned())]),
        );
        let store = SettingsStore::resolve(&registry, &sources).unwrap();
        assert_eq!(
            store.get(keys::USERS_DEFAULT_PERMISSIONS).unwrap(),
            ["download"]
        );
    }

    #[test]
    fn a_list_with_a_missing_element_is_rejected_from_the_file() {
        let registry = SettingsRegistry::builtin();
        let mut sources = SettingSources::default();
        sources.file.insert(
            "users.default_permissions".to_owned(),
            toml::Value::Array(vec![toml::Value::String("admin".to_owned())]),
        );
        let error = SettingsStore::resolve(&registry, &sources).unwrap_err();
        match error {
            ConfigError::InvalidValue {
                key,
                origin,
                reason,
                ..
            } => {
                assert_eq!(key, "users.default_permissions");
                assert_eq!(origin, SettingSource::File);
                assert_eq!(reason, "must only contain: acquire, upload, download");
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[test]
    fn the_save_folder_is_a_user_setting() {
        let registry = SettingsRegistry::builtin();
        let def = registry
            .def(keys::LIBRARY_SAVE_FOLDER.name())
            .expect("the save folder is registered");
        assert!(
            def.user_overridable,
            "each account chooses its own save folder"
        );
        assert_eq!(def.kind, SettingKind::String { allowed: &[] });
        assert_eq!(def.default, SettingValue::String(String::new()));

        let store = SettingsStore::resolve(&registry, &SettingSources::default()).unwrap();
        assert_eq!(
            store.get(keys::LIBRARY_SAVE_FOLDER).unwrap(),
            "",
            "the managed library is the default"
        );
    }
}
