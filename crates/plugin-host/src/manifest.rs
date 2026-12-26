//! Plugin manifest parsing and validation.
//!
//! A plugin archive carries a `manifest.json` describing the plugin: who wrote
//! it, which interface version it speaks, which layers it provides, what
//! resources it needs and what the host is allowed to do on its behalf. The
//! typed model here mirrors the manifest rules field for field, and
//! [`Manifest::parse`] applies the rules a JSON parser cannot express.

use std::str::FromStr;

use hearthsound_config::{ConfigError, SettingsStore, keys};
use hearthsound_core::Layer;
use serde::{Deserialize, Serialize};

/// The API versions this server hosts, newest first.
///
/// The host loads the newest package in `wit/` and every older minor pinned in
/// `wit/since_v0.<minor>/` by `wit/SINCE`. A component whose interfaces carry
/// neither version is refused with [`InstallError::UnsupportedApi`].
///
/// [`InstallError::UnsupportedApi`]: crate::error::InstallError::UnsupportedApi
pub const SUPPORTED_APIS: [&str; 5] = [
    "hearthsound:plugin@0.8.0",
    "hearthsound:plugin@0.7.0",
    "hearthsound:plugin@0.6.0",
    "hearthsound:plugin@0.5.0",
    "hearthsound:plugin@0.4.0",
];

/// The newest API version this server hosts; the one a new plugin should target.
pub const NEWEST_API: &str = SUPPORTED_APIS[0];

/// The supported versions as one readable phrase, for error messages.
pub const SUPPORTED_APIS_LIST: &str = "hearthsound:plugin@0.8.0, hearthsound:plugin@0.7.0, hearthsound:plugin@0.6.0, hearthsound:plugin@0.5.0 and hearthsound:plugin@0.4.0";

/// One plugin API package version the host can load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiVersion {
    /// The oldest hosted minor.
    V0_4,
    /// The 0.5 minor.
    V0_5,
    /// The 0.6 minor.
    V0_6,
    /// The 0.7 minor.
    V0_7,
    /// The current minor.
    V0_8,
}

impl ApiVersion {
    /// Returns the manifest string that names this version.
    ///
    /// # Example
    ///
    /// ```
    /// use hearthsound_plugin_host::manifest::ApiVersion;
    ///
    /// assert_eq!(ApiVersion::V0_8.api(), "hearthsound:plugin@0.8.0");
    /// assert_eq!(ApiVersion::V0_7.api(), "hearthsound:plugin@0.7.0");
    /// assert_eq!(ApiVersion::V0_6.api(), "hearthsound:plugin@0.6.0");
    /// assert_eq!(ApiVersion::V0_5.api(), "hearthsound:plugin@0.5.0");
    /// assert_eq!(ApiVersion::V0_4.api(), "hearthsound:plugin@0.4.0");
    /// ```
    pub const fn api(self) -> &'static str {
        match self {
            ApiVersion::V0_4 => SUPPORTED_APIS[4],
            ApiVersion::V0_5 => SUPPORTED_APIS[3],
            ApiVersion::V0_6 => SUPPORTED_APIS[2],
            ApiVersion::V0_7 => SUPPORTED_APIS[1],
            ApiVersion::V0_8 => SUPPORTED_APIS[0],
        }
    }

    /// Returns the package version, the suffix the WIT interfaces carry.
    ///
    /// # Example
    ///
    /// ```
    /// use hearthsound_plugin_host::manifest::ApiVersion;
    ///
    /// assert_eq!(ApiVersion::V0_8.package(), "0.8.0");
    /// assert_eq!(ApiVersion::V0_7.package(), "0.7.0");
    /// assert_eq!(ApiVersion::V0_6.package(), "0.6.0");
    /// assert_eq!(ApiVersion::V0_5.package(), "0.5.0");
    /// ```
    pub const fn package(self) -> &'static str {
        match self {
            ApiVersion::V0_4 => "0.4.0",
            ApiVersion::V0_5 => "0.5.0",
            ApiVersion::V0_6 => "0.6.0",
            ApiVersion::V0_7 => "0.7.0",
            ApiVersion::V0_8 => "0.8.0",
        }
    }

    /// Parses a manifest `api` value into the version it names.
    ///
    /// # Parameters
    ///
    /// - `api`: the manifest's `api` string, for example
    ///   `hearthsound:plugin@0.8.0`.
    ///
    /// # Returns
    ///
    /// `None` when the string names a version this host does not host.
    pub fn parse(api: &str) -> Option<ApiVersion> {
        SUPPORTED_APIS
            .iter()
            .position(|supported| *supported == api)
            .map(|index| match index {
                0 => ApiVersion::V0_8,
                1 => ApiVersion::V0_7,
                2 => ApiVersion::V0_6,
                3 => ApiVersion::V0_5,
                _ => ApiVersion::V0_4,
            })
    }
}

/// The largest accepted `id` length.
const MAX_ID_LENGTH: usize = 128;

/// The largest accepted `permissions.http.maxBodyBytes`.
const MAX_BODY_BYTES: u64 = 67_108_864;

/// The largest accepted `resources.callTimeoutMs`.
const MAX_CALL_TIMEOUT_MS: u32 = 120_000;

/// The largest accepted `resources.maxInstances`.
const MAX_MAX_INSTANCES: u8 = 8;

/// The largest accepted number of `permissions.process.tools` entries.
const MAX_PROCESS_TOOLS: usize = 8;

/// The server version compiled into this build.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Parses [`SERVER_VERSION`] as a SemVer version.
///
/// # Returns
///
/// The running server's version. A build whose package version is not SemVer
/// answers `0.0.0`, which no plugin declares as its minimum.
///
/// # Example
///
/// ```
/// use hearthsound_plugin_host::manifest::{SERVER_VERSION, server_version};
///
/// assert_eq!(server_version().to_string(), SERVER_VERSION);
/// ```
pub fn server_version() -> semver::Version {
    semver::Version::parse(SERVER_VERSION).unwrap_or(semver::Version::new(0, 0, 0))
}

/// How often a discovery plugin's generated playlists may be refreshed.
///
/// The declaration order is the canonical order used to sort a plugin's
/// accepted frequencies and to pick a default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlaylistFrequency {
    /// Every hour.
    Hourly,
    /// Once a day.
    Daily,
    /// Once a week, on Monday.
    Weekly,
    /// Once a month, on the 1st.
    Monthly,
    /// Once a year, on January 1.
    Yearly,
}

impl PlaylistFrequency {
    /// All five frequencies in canonical order.
    pub const ALL: [PlaylistFrequency; 5] = [
        PlaylistFrequency::Hourly,
        PlaylistFrequency::Daily,
        PlaylistFrequency::Weekly,
        PlaylistFrequency::Monthly,
        PlaylistFrequency::Yearly,
    ];

    /// Returns the lowercase name used in manifests and API payloads.
    ///
    /// # Example
    ///
    /// ```
    /// use hearthsound_plugin_host::manifest::PlaylistFrequency;
    ///
    /// assert_eq!(PlaylistFrequency::Weekly.as_str(), "weekly");
    /// ```
    pub const fn as_str(self) -> &'static str {
        match self {
            PlaylistFrequency::Hourly => "hourly",
            PlaylistFrequency::Daily => "daily",
            PlaylistFrequency::Weekly => "weekly",
            PlaylistFrequency::Monthly => "monthly",
            PlaylistFrequency::Yearly => "yearly",
        }
    }
}

impl FromStr for PlaylistFrequency {
    type Err = ();

    /// Parses a lowercase frequency name.
    ///
    /// # Errors
    ///
    /// Returns `Err(())` when `text` is not one of the five frequency names.
    fn from_str(text: &str) -> Result<PlaylistFrequency, ()> {
        match text {
            "hourly" => Ok(PlaylistFrequency::Hourly),
            "daily" => Ok(PlaylistFrequency::Daily),
            "weekly" => Ok(PlaylistFrequency::Weekly),
            "monthly" => Ok(PlaylistFrequency::Monthly),
            "yearly" => Ok(PlaylistFrequency::Yearly),
            _ => Err(()),
        }
    }
}

/// How precisely a user picks the time of a playlist refresh.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimePrecision {
    /// The user picks an exact hour and minute.
    Minute,
    /// The user picks only the hour; the server draws a random minute.
    Hour,
}

impl TimePrecision {
    /// Returns the lowercase name used in manifests and API payloads.
    ///
    /// # Example
    ///
    /// ```
    /// use hearthsound_plugin_host::manifest::TimePrecision;
    ///
    /// assert_eq!(TimePrecision::Hour.as_str(), "hour");
    /// ```
    pub const fn as_str(self) -> &'static str {
        match self {
            TimePrecision::Minute => "minute",
            TimePrecision::Hour => "hour",
        }
    }
}

/// The `generatedPlaylists` manifest section.
///
/// Its presence declares that a discovery plugin accepts generated-playlist
/// refresh schedules. Every field is optional; see [`GeneratedPlaylists::policy`]
/// for the defaults.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GeneratedPlaylists {
    /// The frequencies a user may pick; omitted means all five.
    #[serde(default)]
    pub frequencies: Option<Vec<PlaylistFrequency>>,
    /// The frequency a link starts with; omitted means `daily` when allowed,
    /// else the first allowed.
    #[serde(default)]
    pub default: Option<PlaylistFrequency>,
    /// How precisely a user picks the time; omitted means [`TimePrecision::Hour`].
    #[serde(default)]
    pub time_precision: Option<TimePrecision>,
}

/// The resolved playlist refresh policy of one plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistPolicy {
    /// The allowed frequencies in canonical order.
    pub frequencies: Vec<PlaylistFrequency>,
    /// The frequency a link without a choice uses.
    pub default: PlaylistFrequency,
    /// How precisely a user picks the time.
    pub time_precision: TimePrecision,
}

impl GeneratedPlaylists {
    /// Resolves this section's defaults into a [`PlaylistPolicy`].
    ///
    /// Omitted `frequencies` allows all five in canonical order; omitted
    /// `default` picks `daily` when allowed, else the first allowed frequency;
    /// omitted `timePrecision` is `hour`.
    ///
    /// # Example
    ///
    /// ```
    /// use hearthsound_plugin_host::manifest::{
    ///     GeneratedPlaylists, PlaylistFrequency, TimePrecision,
    /// };
    ///
    /// let section = GeneratedPlaylists {
    ///     frequencies: None,
    ///     default: None,
    ///     time_precision: None,
    /// };
    /// let policy = section.policy();
    /// assert_eq!(policy.frequencies.len(), 5);
    /// assert_eq!(policy.default, PlaylistFrequency::Daily);
    /// assert_eq!(policy.time_precision, TimePrecision::Hour);
    /// ```
    pub fn policy(&self) -> PlaylistPolicy {
        let mut frequencies = self
            .frequencies
            .clone()
            .unwrap_or_else(|| PlaylistFrequency::ALL.to_vec());
        frequencies.sort();
        frequencies.dedup();
        let default = match self.default {
            Some(frequency) => frequency,
            None if frequencies.contains(&PlaylistFrequency::Daily) => PlaylistFrequency::Daily,
            None => frequencies
                .first()
                .copied()
                .unwrap_or(PlaylistFrequency::Daily),
        };
        PlaylistPolicy {
            frequencies,
            default,
            time_precision: self.time_precision.unwrap_or(TimePrecision::Hour),
        }
    }
}

/// A parsed plugin manifest.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    /// The manifest format version; must be `1`.
    pub manifest_version: u32,
    /// The plugin id, a reverse-domain name.
    pub id: String,
    /// The human readable plugin name.
    pub name: String,
    /// The plugin version, as SemVer.
    pub version: String,
    /// The plugin authors.
    #[serde(default)]
    pub authors: Vec<String>,
    /// A one-line description of the plugin.
    pub description: String,
    /// The license the plugin is distributed under.
    pub license: String,
    /// The project's home page.
    pub homepage: String,
    /// The plugin API version the plugin was built against.
    pub api: String,
    /// The layers the plugin provides.
    pub provides: Vec<String>,
    /// What the plugin is allowed to do.
    pub permissions: Permissions,
    /// The configuration the plugin exposes to administrators and users.
    pub config: PluginConfig,
    /// The resources the plugin asks for.
    pub resources: Resources,
    /// URL patterns the plugin imports; only valid for `playlist-import`.
    #[serde(default)]
    pub url_patterns: Option<Vec<String>>,
    /// The oldest Hearthsound server that can host this plugin version.
    #[serde(default)]
    pub min_server_version: Option<String>,
    /// The generated-playlist refresh choices the plugin supports.
    #[serde(default)]
    pub generated_playlists: Option<GeneratedPlaylists>,
    /// The parsed form of `provides`.
    #[serde(skip)]
    layers: Vec<Layer>,
}

impl Manifest {
    /// Parses and validates a manifest.
    ///
    /// # Parameters
    ///
    /// - `bytes`: the raw `manifest.json` contents.
    /// - `settings`: the resolved settings, used for rules that depend on
    ///   server configuration such as the memory ceiling.
    ///
    /// # Returns
    ///
    /// The parsed manifest.
    ///
    /// # Errors
    ///
    /// Returns [`ManifestError::Parse`] when the bytes are not JSON, are not an
    /// object, or carry unknown properties, [`ManifestError::Invalid`] when a
    /// value breaks a manifest rule, and
    /// [`ManifestError::RequiresNewerServer`] when `minServerVersion` names a
    /// server newer than this build.
    pub fn parse(bytes: &[u8], settings: &SettingsStore) -> Result<Manifest, ManifestError> {
        probe_min_server_version(bytes)?;
        let mut manifest: Manifest = serde_json::from_slice(bytes).map_err(ManifestError::Parse)?;
        manifest.validate(settings)?;
        Ok(manifest)
    }

    /// Returns the layers the plugin provides.
    pub fn provides(&self) -> &[Layer] {
        &self.layers
    }

    /// Returns the API version the manifest names, when this host hosts it.
    ///
    /// # Returns
    ///
    /// The version, or `None` when `api` names one of the versions this server
    /// does not host. The component must then be checked separately: a manifest
    /// accepts any `hearthsound:plugin@X.Y.Z` string, and the archive is refused
    /// when that version is not one of [`SUPPORTED_APIS`].
    pub fn api_version(&self) -> Option<ApiVersion> {
        ApiVersion::parse(&self.api)
    }

    /// Applies every semantic manifest rule.
    fn validate(&mut self, settings: &SettingsStore) -> Result<(), ManifestError> {
        if self.manifest_version != 1 {
            return Err(self.invalid(
                "manifestVersion",
                self.manifest_version.to_string(),
                "the only supported manifest version is 1",
            ));
        }
        if !valid_id(&self.id) {
            return Err(self.invalid(
                "id",
                self.id.clone(),
                "expected a reverse-domain id of at least two lowercase labels",
            ));
        }
        for (field, value) in [
            ("name", &self.name),
            ("description", &self.description),
            ("license", &self.license),
        ] {
            if value.trim().is_empty() {
                return Err(self.invalid(field, value.clone(), "must not be empty"));
            }
        }
        if !self.homepage.starts_with("https://") && !self.homepage.starts_with("http://") {
            return Err(self.invalid(
                "homepage",
                self.homepage.clone(),
                "must start with https:// or http://",
            ));
        }
        if !valid_api(&self.api) {
            return Err(self.invalid(
                "api",
                self.api.clone(),
                "expected an api of the form hearthsound:plugin@X.Y.Z",
            ));
        }
        if semver::Version::parse(&self.version).is_err() {
            return Err(self.invalid("version", self.version.clone(), "expected a SemVer version"));
        }

        if self.provides.is_empty() {
            return Err(self.invalid("provides", "[]".to_owned(), "must not be empty"));
        }
        let mut layers = Vec::with_capacity(self.provides.len());
        for name in &self.provides {
            let layer = Layer::from_str(name)
                .map_err(|_| self.invalid("provides", name.clone(), "is not a known layer"))?;
            if layers.contains(&layer) {
                return Err(self.invalid("provides", name.clone(), "is listed more than once"));
            }
            layers.push(layer);
        }

        let playlist_import = layers.contains(&Layer::PlaylistImport);
        match (&self.url_patterns, playlist_import) {
            (Some(_), false) => {
                return Err(self.invalid(
                    "urlPatterns",
                    "present".to_owned(),
                    "is only allowed when playlist-import is provided",
                ));
            }
            (None, true) => {
                return Err(self.invalid(
                    "urlPatterns",
                    "missing".to_owned(),
                    "is required when playlist-import is provided",
                ));
            }
            _ => {}
        }
        if let Some(section) = &self.generated_playlists {
            if !layers.contains(&Layer::Discovery) {
                return Err(self.invalid(
                    "generatedPlaylists",
                    "present".to_owned(),
                    "is only allowed when discovery is provided",
                ));
            }
            if let Some(frequencies) = &section.frequencies {
                if frequencies.is_empty() {
                    return Err(self.invalid(
                        "generatedPlaylists.frequencies",
                        "[]".to_owned(),
                        "must not be empty",
                    ));
                }
                for (index, frequency) in frequencies.iter().enumerate() {
                    if frequencies[..index].contains(frequency) {
                        return Err(self.invalid(
                            "generatedPlaylists.frequencies",
                            frequency.as_str(),
                            "is listed more than once",
                        ));
                    }
                }
                if let Some(default) = section.default
                    && !frequencies.contains(&default)
                {
                    return Err(self.invalid(
                        "generatedPlaylists.default",
                        default.as_str(),
                        "must be one of generatedPlaylists.frequencies",
                    ));
                }
            }
        }
        self.validate_permissions()?;
        self.validate_config()?;
        self.validate_resources(settings)?;

        self.layers = layers;
        Ok(())
    }

    /// Validates the permissions block.
    fn validate_permissions(&self) -> Result<(), ManifestError> {
        if let Some(http) = &self.permissions.http {
            if http.hosts.is_empty() {
                return Err(self.invalid(
                    "permissions.http.hosts",
                    "[]".to_owned(),
                    "must not be empty",
                ));
            }
            for entry in &http.hosts {
                if !valid_host(entry.host()) {
                    return Err(self.invalid(
                        "permissions.http.hosts",
                        entry.host().to_owned(),
                        "is not a hostname, a wildcard hostname, or a $config: reference",
                    ));
                }
                if let Some(rate_limit) = entry.rate_limit()
                    && (rate_limit.per_second < 1 || rate_limit.burst < 1)
                {
                    return Err(self.invalid(
                        "permissions.http.hosts",
                        entry.host().to_owned(),
                        "has a rateLimit whose perSecond and burst must both be at least 1",
                    ));
                }
            }
            if let Some(rate_limit) = &http.rate_limit
                && rate_limit.per_second < 1
            {
                return Err(self.invalid(
                    "permissions.http.rateLimit.perSecond",
                    rate_limit.per_second.to_string(),
                    "must be at least 1",
                ));
            }
            if let Some(rate_limit) = &http.rate_limit
                && rate_limit.burst < 1
            {
                return Err(self.invalid(
                    "permissions.http.rateLimit.burst",
                    rate_limit.burst.to_string(),
                    "must be at least 1",
                ));
            }
            if let Some(max_body_bytes) = http.max_body_bytes
                && !(1..=MAX_BODY_BYTES).contains(&max_body_bytes)
            {
                return Err(self.invalid(
                    "permissions.http.maxBodyBytes",
                    max_body_bytes.to_string(),
                    "must be between 1 and 67108864",
                ));
            }
        }
        if let Some(max_bytes) = self.permissions.kv.as_ref().and_then(|kv| kv.max_bytes)
            && !(1..=MAX_BODY_BYTES).contains(&max_bytes)
        {
            return Err(self.invalid(
                "permissions.kv.maxBytes",
                max_bytes.to_string(),
                "must be between 1 and 67108864",
            ));
        }
        if let Some(process) = &self.permissions.process {
            if process.tools.len() > MAX_PROCESS_TOOLS {
                return Err(self.invalid(
                    "permissions.process.tools",
                    format!("{:?}", process.tools),
                    format!("must list at most {MAX_PROCESS_TOOLS} tools"),
                ));
            }
            let mut seen = std::collections::HashSet::with_capacity(process.tools.len());
            for tool in &process.tools {
                if !valid_tool_name(tool) {
                    return Err(self.invalid(
                        "permissions.process.tools",
                        tool.clone(),
                        "must match ^[a-z0-9][a-z0-9.-]{0,31}$",
                    ));
                }
                if !seen.insert(tool.as_str()) {
                    return Err(self.invalid(
                        "permissions.process.tools",
                        tool.clone(),
                        "is listed more than once",
                    ));
                }
            }
        }
        Ok(())
    }

    /// Validates that every configuration schema compiles.
    fn validate_config(&self) -> Result<(), ManifestError> {
        for (field, section) in [
            ("config.server", &self.config.server),
            ("config.user", &self.config.user),
        ] {
            let Some(section) = section else {
                continue;
            };
            if let Err(error) = jsonschema::draft7::new(&section.schema) {
                return Err(self.invalid(
                    format!("{field}.schema"),
                    "invalid".to_owned(),
                    error.to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Validates the resource requests against the server's settings.
    fn validate_resources(&self, settings: &SettingsStore) -> Result<(), ManifestError> {
        if self.resources.memory_mb < 1 {
            return Err(self.invalid(
                "resources.memoryMb",
                self.resources.memory_mb.to_string(),
                "must be at least 1",
            ));
        }
        let ceiling = settings
            .get(keys::PLUGINS_MAX_MEMORY_MB)
            .map_err(ManifestError::Settings)?;
        if self.resources.memory_mb > ceiling {
            return Err(self.invalid(
                "resources.memoryMb",
                self.resources.memory_mb.to_string(),
                format!("must not exceed the plugins.max_memory_mb setting of {ceiling}"),
            ));
        }
        if !(1..=MAX_CALL_TIMEOUT_MS).contains(&self.resources.call_timeout_ms) {
            return Err(self.invalid(
                "resources.callTimeoutMs",
                self.resources.call_timeout_ms.to_string(),
                "must be between 1 and 120000",
            ));
        }
        if !(1..=MAX_MAX_INSTANCES).contains(&self.resources.max_instances) {
            return Err(self.invalid(
                "resources.maxInstances",
                self.resources.max_instances.to_string(),
                "must be between 1 and 8",
            ));
        }
        Ok(())
    }

    /// Builds an [`ManifestError::Invalid`] for one of this manifest's fields.
    fn invalid(
        &self,
        field: impl Into<String>,
        value: impl Into<String>,
        reason: impl Into<String>,
    ) -> ManifestError {
        ManifestError::Invalid {
            field: field.into(),
            value: value.into(),
            reason: reason.into(),
        }
    }
}

/// What a plugin is allowed to do.
///
/// A `Default` value grants nothing: an instance whose plugin was approved for
/// no permission can reach nothing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Permissions {
    /// Outbound HTTP permission.
    #[serde(default)]
    pub http: Option<HttpPermission>,
    /// Key-value storage permission.
    #[serde(default)]
    pub kv: Option<KvPermission>,
    /// Filesystem permission.
    #[serde(default)]
    pub files: Option<FilesPermission>,
    /// Process execution permission.
    #[serde(default)]
    pub process: Option<ProcessPermission>,
}

/// The hosts a plugin may reach, and how hard it may hammer them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HttpPermission {
    /// The approved hosts, each with an optional rate limit of its own.
    pub hosts: Vec<HostEntry>,
    /// An optional request rate limit.
    #[serde(default)]
    pub rate_limit: Option<RateLimit>,
    /// An optional cap on request and response body size.
    #[serde(default)]
    pub max_body_bytes: Option<u64>,
}

/// One approved host of an instance's HTTP allowlist.
///
/// A plain string is a host pattern that shares the instance-wide
/// `permissions.http.rateLimit`. An object pins one pattern to its own limit,
/// so a service that allows one request per second can sit beside an API that
/// tolerates more, whatever order the hosts are listed in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HostEntry {
    /// A host pattern with no limit of its own.
    Pattern(String),
    /// A host pattern with its own rate limit.
    Limited {
        /// The host pattern: a literal name, a `*.domain` wildcard, or a
        /// `$config:<field>` reference.
        host: String,
        /// The limit this host is held to.
        #[serde(rename = "rateLimit")]
        rate_limit: RateLimit,
    },
}

impl HostEntry {
    /// Returns the host pattern this entry approves.
    ///
    /// # Example
    ///
    /// ```
    /// use hearthsound_plugin_host::manifest::{HostEntry, RateLimit};
    ///
    /// let plain = HostEntry::Pattern("api.example.com".to_owned());
    /// assert_eq!(plain.host(), "api.example.com");
    ///
    /// let limited = HostEntry::Limited {
    ///     host: "*.example.com".to_owned(),
    ///     rate_limit: RateLimit { per_second: 1, burst: 1 },
    /// };
    /// assert_eq!(limited.host(), "*.example.com");
    /// ```
    pub fn host(&self) -> &str {
        match self {
            HostEntry::Pattern(host) | HostEntry::Limited { host, .. } => host,
        }
    }

    /// Returns the limit this entry declares, or `None` for the instance-wide
    /// limit.
    pub fn rate_limit(&self) -> Option<RateLimit> {
        match self {
            HostEntry::Pattern(_) => None,
            HostEntry::Limited { rate_limit, .. } => Some(*rate_limit),
        }
    }
}

/// A request rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RateLimit {
    /// Sustained requests per second.
    pub per_second: u32,
    /// The burst size above the sustained rate.
    pub burst: u32,
}

/// The key-value storage quota.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KvPermission {
    /// The maximum number of bytes the plugin may store.
    #[serde(default)]
    pub max_bytes: Option<u64>,
}

/// The filesystem permission.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FilesPermission {
    /// Whether the plugin may read import roots.
    #[serde(default)]
    pub import_roots: Option<bool>,
}

/// The process execution permission.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProcessPermission {
    /// Tools the plugin may run through host-process; each is resolved through
    /// the `tools.<name>.path` setting.
    #[serde(default)]
    pub tools: Vec<String>,
}

/// The configuration a plugin exposes.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PluginConfig {
    /// Server-scoped configuration, visible only to administrators.
    pub server: Option<ConfigSection>,
    /// User-scoped configuration.
    pub user: Option<ConfigSection>,
}

/// One configuration section: a JSON Schema and a UI schema.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfigSection {
    /// The draft-07 JSON Schema describing the configuration object.
    pub schema: serde_json::Value,
    /// The UI schema describing how to render the form.
    pub ui_schema: serde_json::Value,
}

/// The resources a plugin asks for.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Resources {
    /// The memory ceiling of one instance, in megabytes.
    #[serde(default = "default_memory_mb")]
    pub memory_mb: u32,
    /// The deadline of one plugin call, in milliseconds.
    #[serde(default = "default_call_timeout_ms")]
    pub call_timeout_ms: u32,
    /// How many instances of the plugin may run at once.
    #[serde(default = "default_max_instances")]
    pub max_instances: u8,
}

/// The default `resources.memoryMb`.
fn default_memory_mb() -> u32 {
    128
}

/// The default `resources.callTimeoutMs`.
fn default_call_timeout_ms() -> u32 {
    30_000
}

/// The default `resources.maxInstances`.
fn default_max_instances() -> u8 {
    2
}

/// Checks a manifest's `minServerVersion` before the strict parse.
///
/// Reading only this field first lets an older server answer "requires
/// Hearthsound X or later" for a manifest that uses fields it does not know,
/// instead of reporting an unknown-field parse error.
///
/// # Parameters
///
/// - `bytes`: the raw `manifest.json` contents.
///
/// # Errors
///
/// Returns [`ManifestError::Invalid`] when the field is present but not a
/// SemVer string, and [`ManifestError::RequiresNewerServer`] when it names a
/// version newer than [`server_version`]. Bytes that are not a JSON object are
/// left for the strict parse to report.
fn probe_min_server_version(bytes: &[u8]) -> Result<(), ManifestError> {
    #[derive(Deserialize)]
    struct VersionProbe {
        #[serde(rename = "minServerVersion", default)]
        min_server_version: Option<serde_json::Value>,
    }

    let Ok(probe) = serde_json::from_slice::<VersionProbe>(bytes) else {
        return Ok(());
    };
    let Some(value) = probe.min_server_version else {
        return Ok(());
    };
    let Some(text) = value.as_str() else {
        return Err(ManifestError::Invalid {
            field: "minServerVersion".to_owned(),
            value: value.to_string(),
            reason: "expected a SemVer version".to_owned(),
        });
    };
    let Ok(required) = semver::Version::parse(text) else {
        return Err(ManifestError::Invalid {
            field: "minServerVersion".to_owned(),
            value: text.to_owned(),
            reason: "expected a SemVer version".to_owned(),
        });
    };
    if required > server_version() {
        return Err(ManifestError::RequiresNewerServer {
            required: text.to_owned(),
        });
    }
    Ok(())
}

/// An error from parsing or validating a manifest.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The bytes are not a valid manifest document.
    #[error("manifest.json: {0}")]
    Parse(serde_json::Error),
    /// The manifest requires a newer Hearthsound server than this one.
    #[error("this plugin requires Hearthsound {required} or later")]
    RequiresNewerServer {
        /// The oldest server version the plugin requires.
        required: String,
    },
    /// A manifest field broke a rule.
    #[error("manifest field `{field}` = {value}: {reason}")]
    Invalid {
        /// The field, named in JSON-pointer style.
        field: String,
        /// The rejected value.
        value: String,
        /// Why the value was rejected.
        reason: String,
    },
    /// A rule that depends on server settings could not be applied.
    #[error(transparent)]
    Settings(ConfigError),
}

/// Returns whether `id` is a valid reverse-domain plugin id.
fn valid_id(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_ID_LENGTH {
        return false;
    }
    let labels: Vec<&str> = id.split('.').collect();
    labels.len() >= 2 && labels.iter().all(|label| valid_label(label))
}

/// Returns whether `label` is a lowercase alphanumeric label with inner dashes.
fn valid_label(label: &str) -> bool {
    if label.is_empty() {
        return false;
    }
    let mut previous_dash = false;
    for (index, byte) in label.bytes().enumerate() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            previous_dash = false;
        } else if byte == b'-' {
            if index == 0 || previous_dash {
                return false;
            }
            previous_dash = true;
        } else {
            return false;
        }
    }
    !previous_dash
}

/// Returns whether `api` has the shape `hearthsound:plugin@X.Y.Z`.
fn valid_api(api: &str) -> bool {
    let Some(rest) = api.strip_prefix("hearthsound:plugin@") else {
        return false;
    };
    let parts: Vec<&str> = rest.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Returns whether `host` is an approved host pattern.
fn valid_host(host: &str) -> bool {
    if let Some(field) = host.strip_prefix("$config:") {
        return valid_config_field(field);
    }
    let hostname = host.strip_prefix("*.").unwrap_or(host);
    valid_hostname(hostname)
}

/// Returns whether `name` is a lowercase dotted hostname.
fn valid_hostname(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(valid_label)
}

/// Returns whether `tool` is a process tool name.
///
/// A tool name starts with a lowercase letter or digit and continues with at
/// most 31 lowercase letters, digits, dots or dashes.
fn valid_tool_name(tool: &str) -> bool {
    let mut bytes = tool.bytes();
    match bytes.next() {
        Some(byte) if byte.is_ascii_lowercase() || byte.is_ascii_digit() => {}
        _ => return false,
    }
    if tool.len() > 32 {
        return false;
    }
    bytes.all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'.' || byte == b'-'
    })
}

/// Returns whether `field` is a configuration field name.
fn valid_config_field(field: &str) -> bool {
    let mut bytes = field.bytes();
    match bytes.next() {
        Some(byte) if byte.is_ascii_alphabetic() => {}
        _ => return false,
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use hearthsound_config::{SettingSources, SettingsRegistry};

    const HELLO: &str =
        include_str!("../../test-support/fixtures/plugins/hello-catalog/manifest.json");

    fn store(sources: &SettingSources) -> SettingsStore {
        SettingsStore::resolve(&SettingsRegistry::builtin(), sources).unwrap()
    }

    #[test]
    fn parses_the_api_versions_this_host_supports() {
        assert_eq!(
            ApiVersion::parse("hearthsound:plugin@0.8.0"),
            Some(ApiVersion::V0_8)
        );
        assert_eq!(
            ApiVersion::parse("hearthsound:plugin@0.7.0"),
            Some(ApiVersion::V0_7)
        );
        assert_eq!(
            ApiVersion::parse("hearthsound:plugin@0.6.0"),
            Some(ApiVersion::V0_6)
        );
        assert_eq!(
            ApiVersion::parse("hearthsound:plugin@0.5.0"),
            Some(ApiVersion::V0_5)
        );
        assert_eq!(
            ApiVersion::parse("hearthsound:plugin@0.4.0"),
            Some(ApiVersion::V0_4)
        );
        assert_eq!(ApiVersion::parse("hearthsound:plugin@0.3.0"), None);
        assert_eq!(ApiVersion::parse("hearthsound:plugin@0.2.0"), None);
        assert_eq!(ApiVersion::parse("hearthsound:plugin@0.4"), None);
        assert_eq!(ApiVersion::parse(""), None);
        assert_eq!(ApiVersion::V0_8.api(), SUPPORTED_APIS[0]);
        assert_eq!(ApiVersion::V0_7.api(), SUPPORTED_APIS[1]);
        assert_eq!(ApiVersion::V0_6.api(), SUPPORTED_APIS[2]);
        assert_eq!(ApiVersion::V0_5.api(), SUPPORTED_APIS[3]);
        assert_eq!(ApiVersion::V0_4.api(), SUPPORTED_APIS[4]);
        assert_eq!(ApiVersion::V0_8.package(), "0.8.0");
        assert_eq!(ApiVersion::V0_7.package(), "0.7.0");
        assert_eq!(ApiVersion::V0_6.package(), "0.6.0");
        assert_eq!(ApiVersion::V0_5.package(), "0.5.0");
        assert_eq!(ApiVersion::V0_4.package(), "0.4.0");
    }

    #[test]
    fn the_supported_versions_phrase_is_built_from_the_list() {
        assert_eq!(
            SUPPORTED_APIS_LIST,
            "hearthsound:plugin@0.8.0, hearthsound:plugin@0.7.0, hearthsound:plugin@0.6.0, hearthsound:plugin@0.5.0 and hearthsound:plugin@0.4.0"
        );
        assert_eq!(NEWEST_API, "hearthsound:plugin@0.8.0");
    }

    #[test]
    fn a_manifest_reports_the_api_version_it_names() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["api"] = serde_json::json!("hearthsound:plugin@0.5.0");
        assert_eq!(
            parse(&value, &settings).unwrap().api_version(),
            Some(ApiVersion::V0_5)
        );
        value["api"] = serde_json::json!("hearthsound:plugin@0.6.0");
        assert_eq!(
            parse(&value, &settings).unwrap().api_version(),
            Some(ApiVersion::V0_6)
        );

        value["api"] = serde_json::json!("hearthsound:plugin@0.2.0");
        assert_eq!(parse(&value, &settings).unwrap().api_version(), None);
    }

    fn hello_value() -> serde_json::Value {
        serde_json::from_str(HELLO).unwrap()
    }

    fn parse(
        value: &serde_json::Value,
        settings: &SettingsStore,
    ) -> Result<Manifest, ManifestError> {
        Manifest::parse(&serde_json::to_vec(value).unwrap(), settings)
    }

    fn rejected_field(value: &serde_json::Value, settings: &SettingsStore) -> String {
        match parse(value, settings).unwrap_err() {
            ManifestError::Invalid { field, .. } => field,
            other => panic!("expected an invalid-field error, got {other}"),
        }
    }

    #[test]
    fn parses_the_hello_fixture() {
        let settings = store(&SettingSources::default());
        let manifest = Manifest::parse(HELLO.as_bytes(), &settings).unwrap();
        assert_eq!(manifest.id, "com.example.hello-catalog");
        assert_eq!(manifest.provides(), [Layer::Catalog]);
        assert_eq!(manifest.resources.memory_mb, 64);
        assert_eq!(manifest.resources.call_timeout_ms, 5000);
        assert_eq!(manifest.resources.max_instances, 2);
    }

    #[test]
    fn rejects_too_many_instances() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["resources"]["maxInstances"] = serde_json::json!(9);
        assert_eq!(rejected_field(&value, &settings), "resources.maxInstances");
    }

    #[test]
    fn rejects_too_long_a_call_timeout() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["resources"]["callTimeoutMs"] = serde_json::json!(120_001);
        assert_eq!(rejected_field(&value, &settings), "resources.callTimeoutMs");
    }

    #[test]
    fn rejects_a_bad_id() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["id"] = serde_json::json!("Bad");
        assert_eq!(rejected_field(&value, &settings), "id");
    }

    #[test]
    fn rejects_an_unknown_top_level_key() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["extra"] = serde_json::json!(true);
        let error = parse(&value, &settings).unwrap_err();
        assert!(
            error.to_string().contains("extra"),
            "the error should name the unknown key: {error}"
        );
    }

    #[test]
    fn accepts_process_tools() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["permissions"] =
            serde_json::json!({ "process": { "tools": ["yt-dlp", "ffmpeg-7.1"] } });
        let manifest = parse(&value, &settings).unwrap();
        assert_eq!(
            manifest.permissions.process.unwrap().tools,
            ["yt-dlp", "ffmpeg-7.1"]
        );
    }

    #[test]
    fn rejects_a_malformed_process_tool() {
        let settings = store(&SettingSources::default());
        for tool in ["Yt-dlp", "-yt-dlp", "", "yt dlp"] {
            let mut value = hello_value();
            value["permissions"] = serde_json::json!({ "process": { "tools": [tool] } });
            assert_eq!(
                rejected_field(&value, &settings),
                "permissions.process.tools",
                "tool `{tool}` should be rejected"
            );
        }
    }

    #[test]
    fn rejects_a_duplicate_process_tool() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["permissions"] = serde_json::json!({ "process": { "tools": ["yt-dlp", "yt-dlp"] } });
        assert_eq!(
            rejected_field(&value, &settings),
            "permissions.process.tools"
        );
    }

    #[test]
    fn rejects_too_many_process_tools() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["permissions"] = serde_json::json!({
            "process": { "tools": ["a", "b", "c", "d", "e", "f", "g", "h", "i"] }
        });
        assert_eq!(
            rejected_field(&value, &settings),
            "permissions.process.tools"
        );
    }

    #[test]
    fn rejects_url_patterns_without_playlist_import() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["urlPatterns"] = serde_json::json!(["https://example.com/playlist"]);
        assert_eq!(rejected_field(&value, &settings), "urlPatterns");
    }

    #[test]
    fn rejects_memory_above_the_server_setting() {
        let mut sources = SettingSources::default();
        sources.env.insert(
            "HEARTHSOUND__PLUGINS__MAX_MEMORY_MB".to_owned(),
            "64".to_owned(),
        );
        let settings = store(&sources);

        let mut value = hello_value();
        value["resources"]["memoryMb"] = serde_json::json!(128);
        assert_eq!(rejected_field(&value, &settings), "resources.memoryMb");
    }

    fn discovery_value() -> serde_json::Value {
        let mut value = hello_value();
        value["provides"] = serde_json::json!(["discovery"]);
        value
    }

    #[test]
    fn resolves_the_generated_playlists_policy_defaults() {
        let section = GeneratedPlaylists {
            frequencies: None,
            default: None,
            time_precision: None,
        };
        let policy = section.policy();
        assert_eq!(policy.frequencies, PlaylistFrequency::ALL);
        assert_eq!(policy.default, PlaylistFrequency::Daily);
        assert_eq!(policy.time_precision, TimePrecision::Hour);

        let section = GeneratedPlaylists {
            frequencies: Some(vec![PlaylistFrequency::Weekly, PlaylistFrequency::Hourly]),
            default: None,
            time_precision: Some(TimePrecision::Minute),
        };
        let policy = section.policy();
        assert_eq!(
            policy.frequencies,
            [PlaylistFrequency::Hourly, PlaylistFrequency::Weekly]
        );
        assert_eq!(policy.default, PlaylistFrequency::Hourly);
        assert_eq!(policy.time_precision, TimePrecision::Minute);

        let section = GeneratedPlaylists {
            frequencies: Some(vec![PlaylistFrequency::Daily, PlaylistFrequency::Weekly]),
            default: Some(PlaylistFrequency::Weekly),
            time_precision: None,
        };
        assert_eq!(section.policy().default, PlaylistFrequency::Weekly);
    }

    #[test]
    fn accepts_a_generated_playlists_section_on_a_discovery_plugin() {
        let settings = store(&SettingSources::default());
        let mut value = discovery_value();
        value["minServerVersion"] = serde_json::json!("0.0.1");
        value["generatedPlaylists"] = serde_json::json!({
            "frequencies": ["daily", "weekly"],
            "default": "daily",
            "timePrecision": "hour"
        });
        let manifest = parse(&value, &settings).unwrap();
        assert_eq!(manifest.min_server_version.as_deref(), Some("0.0.1"));
        assert_eq!(
            manifest.generated_playlists.unwrap().policy().frequencies,
            [PlaylistFrequency::Daily, PlaylistFrequency::Weekly]
        );
    }

    #[test]
    fn rejects_generated_playlists_without_discovery() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["generatedPlaylists"] = serde_json::json!({ "default": "daily" });
        assert_eq!(rejected_field(&value, &settings), "generatedPlaylists");
    }

    #[test]
    fn rejects_an_empty_generated_playlists_frequency_list() {
        let settings = store(&SettingSources::default());
        let mut value = discovery_value();
        value["generatedPlaylists"] = serde_json::json!({ "frequencies": [] });
        assert_eq!(
            rejected_field(&value, &settings),
            "generatedPlaylists.frequencies"
        );
    }

    #[test]
    fn rejects_a_duplicate_generated_playlists_frequency() {
        let settings = store(&SettingSources::default());
        let mut value = discovery_value();
        value["generatedPlaylists"] = serde_json::json!({ "frequencies": ["daily", "daily"] });
        assert_eq!(
            rejected_field(&value, &settings),
            "generatedPlaylists.frequencies"
        );
    }

    #[test]
    fn rejects_a_default_outside_the_frequency_list() {
        let settings = store(&SettingSources::default());
        let mut value = discovery_value();
        value["generatedPlaylists"] =
            serde_json::json!({ "frequencies": ["daily", "weekly"], "default": "hourly" });
        assert_eq!(
            rejected_field(&value, &settings),
            "generatedPlaylists.default"
        );
    }

    #[test]
    fn rejects_unknown_frequency_and_precision_names() {
        let settings = store(&SettingSources::default());
        let mut value = discovery_value();
        value["generatedPlaylists"] = serde_json::json!({ "frequencies": ["fortnightly"] });
        assert!(matches!(
            parse(&value, &settings).unwrap_err(),
            ManifestError::Parse(_)
        ));

        let mut value = discovery_value();
        value["generatedPlaylists"] = serde_json::json!({ "timePrecision": "second" });
        assert!(matches!(
            parse(&value, &settings).unwrap_err(),
            ManifestError::Parse(_)
        ));
    }

    #[test]
    fn refuses_a_manifest_that_requires_a_newer_server() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["minServerVersion"] = serde_json::json!("99.0.0");
        value["futureField"] = serde_json::json!(true);
        let error = parse(&value, &settings).unwrap_err();
        assert!(matches!(error, ManifestError::RequiresNewerServer { .. }));
        assert!(
            error
                .to_string()
                .contains("requires Hearthsound 99.0.0 or later"),
            "{error}"
        );
    }

    #[test]
    fn rejects_a_malformed_min_server_version() {
        let settings = store(&SettingSources::default());
        let mut value = hello_value();
        value["minServerVersion"] = serde_json::json!("x");
        assert_eq!(rejected_field(&value, &settings), "minServerVersion");
    }
}
