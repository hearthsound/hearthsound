//! The plugin host: installing, loading, and running plugins.
//!
//! Installation is deliberately a directory rename: the archive is unpacked
//! into a staging directory next to the final location and moved into place
//! only once every file is written, so a crash cannot leave a half-installed
//! plugin behind. Loading prefers the precompiled `plugin.cwasm` written at
//! install time and falls back to recompiling `plugin.wasm` when the artifact
//! is unusable.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use hearthsound_config::SettingsStore;
use hearthsound_config::settings::Settings;
use hearthsound_core::Layer;
use hearthsound_core::Slug;
use hearthsound_core::events::EventBus;
use hearthsound_core::providers::{
    AccountLinkProvider, AcquisitionProvider, ArtworkProvider, CatalogProvider, DiscoveryProvider,
    LyricsProvider, MetadataProvider, ScrobbleProvider, VerificationProvider,
};
use hearthsound_db::Database;
use sha2::{Digest, Sha256};
use uuid::Uuid;
use wasmtime::Engine;
use wasmtime::component::{Component, HasSelf, Linker};

use crate::api::{v4, v5, v6, v7, v8};
use crate::archive::PluginArchive;
use crate::engine::PluginEngine;
use crate::error::{HostError, InstallError};
use crate::files::FileAccess;
use crate::http::{HttpClient, HttpGrant};
use crate::instance::InstanceConfig;
use crate::kv::KvStore;
use crate::log::LogSink;
use crate::manifest::{ApiVersion, Manifest, ManifestError};
use crate::pool::{self, PoolConfig, StorePool};
use crate::process::ProcessTable;
use crate::protected::ProtectedPlugins;
use crate::repo::InstanceDisabler;
use crate::state::InstanceState;
use crate::validate;

/// An installed plugin, ready to be instantiated.
#[derive(Debug)]
pub struct InstalledPlugin {
    manifest: Manifest,
    manifest_json: String,
    dir: PathBuf,
    sha256: [u8; 32],
    component: Component,
    api: ApiVersion,
}

impl InstalledPlugin {
    /// Returns the plugin's manifest.
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Returns the plugin API version the plugin is built for.
    ///
    /// The version comes from the manifest on disk, never from the `plugins.api`
    /// column, so a stale row cannot drive a component through the wrong
    /// adapter.
    pub fn api(&self) -> ApiVersion {
        self.api
    }

    /// Returns the plugin's manifest as the JSON text the install wrote.
    ///
    /// This is the document that is stored in `plugins.manifest`, not a
    /// re-serialization of the parsed manifest, so nothing the parser accepted
    /// is lost or reformatted on the way into the database.
    pub fn manifest_json(&self) -> &str {
        &self.manifest_json
    }

    /// Returns the directory the plugin is installed in.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Returns the SHA-256 of the archive the plugin was installed from.
    pub fn sha256(&self) -> [u8; 32] {
        self.sha256
    }

    /// Returns the compiled component.
    pub fn component(&self) -> &Component {
        &self.component
    }
}

/// Owns the wasmtime engine, the host linker, and the plugin directory.
pub struct PluginHost {
    engine: PluginEngine,
    linker: Linker<InstanceState>,
    plugins_dir: PathBuf,
    settings: Arc<SettingsStore>,
    live_settings: Option<Settings>,
    database: Arc<Database>,
    events: Arc<EventBus>,
    protected: ProtectedPlugins,
    disabled: tokio::sync::broadcast::Sender<Slug>,
}

impl PluginHost {
    /// Creates a host rooted at `plugins_dir`.
    ///
    /// The linker is built once here: the WASI preview 2 interfaces and the host
    /// imports of every plugin API version this server hosts, both backed by
    /// [`InstanceState`].
    ///
    /// # Parameters
    ///
    /// - `plugins_dir`: the directory plugin installs live under. It is created
    ///   when a plugin is installed, not here.
    /// - `settings`: the resolved settings, used to validate manifests.
    /// - `database`: the open database, used for the per-instance key-value
    ///   store and for loading instances.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Engine`] when the wasmtime engine or the linker
    /// cannot be built.
    pub fn new(
        plugins_dir: PathBuf,
        settings: Arc<SettingsStore>,
        database: Arc<Database>,
    ) -> Result<PluginHost, HostError> {
        let engine = PluginEngine::new()?;

        let mut linker = Linker::new(engine.engine());
        wasmtime_wasi::p2::add_to_linker_async(&mut linker).map_err(HostError::Engine)?;
        // One linker serves every API version: an interface's instance name
        // carries its version, so the import sets never collide.
        v4::bindings::imports::HostImports::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| {
            state
        })
        .map_err(HostError::Engine)?;
        v5::bindings::imports::HostImports::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| {
            state
        })
        .map_err(HostError::Engine)?;
        v6::bindings::imports::HostImports::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| {
            state
        })
        .map_err(HostError::Engine)?;
        v7::bindings::imports::HostImports::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| {
            state
        })
        .map_err(HostError::Engine)?;
        v8::bindings::imports::HostImports::add_to_linker::<_, HasSelf<_>>(&mut linker, |state| {
            state
        })
        .map_err(HostError::Engine)?;

        Ok(PluginHost {
            engine,
            linker,
            plugins_dir,
            settings,
            live_settings: None,
            database,
            events: Arc::new(EventBus::new()),
            protected: ProtectedPlugins::none(),
            disabled: tokio::sync::broadcast::channel(64).0,
        })
    }

    /// Returns a receiver for the instances this host switches off itself.
    ///
    /// A host disables an instance that traps often enough to be unusable, and
    /// the change is written straight to `provider_instances`. A registry is
    /// only rebuilt when something asks it to, so the composition root
    /// subscribes here and rebuilds: without that, the disabled instance keeps
    /// serving its layers and reports "unavailable" from a layer that should
    /// simply have no candidate left.
    ///
    /// The receiver sees every instance this host disables after the call; a
    /// send with no receiver is ignored, so a host nobody subscribed to is not
    /// an error.
    pub fn subscribe_instance_disabled(&self) -> tokio::sync::broadcast::Receiver<Slug> {
        self.disabled.subscribe()
    }

    /// Returns the directory plugin installs live under.
    pub fn plugins_dir(&self) -> &Path {
        &self.plugins_dir
    }

    /// Returns the resolved settings the host validates manifests against.
    ///
    /// The snapshot is the one the host was built with; a setting changed later
    /// applies to what the next start loads.
    pub fn settings(&self) -> &Arc<SettingsStore> {
        &self.settings
    }

    /// Returns the bus the host publishes plugin status events on.
    ///
    /// The host publishes a `plugin.status` event whenever it disables an
    /// instance itself, and a composition root that wants those events on the
    /// server's bus hands its own bus to [`PluginHost::with_event_bus`].
    pub fn events(&self) -> &Arc<EventBus> {
        &self.events
    }

    /// Reads process-tool settings from the server's live settings.
    ///
    /// The manifest-validation snapshot stays fixed, but a tool's path and
    /// environment allowlist may change while the server runs, so the process
    /// table resolves them from the newest snapshot at every spawn.
    ///
    /// # Parameters
    ///
    /// - `settings`: the server's runtime settings.
    pub fn with_live_settings(mut self, settings: Settings) -> PluginHost {
        self.live_settings = Some(settings);
        self
    }

    /// Marks plugins the server installs by itself and refuses to let an
    /// administrator remove, switch off, or drop from a layer they provide.
    ///
    /// # Parameters
    ///
    /// - `protected`: the ids; the server passes the mandatory ids of
    ///   `bundled-plugins.lock`.
    pub fn with_protected_plugins(mut self, protected: ProtectedPlugins) -> PluginHost {
        self.protected = protected;
        self
    }

    /// Returns the ids this host will not let an administrator remove.
    pub fn protected(&self) -> &ProtectedPlugins {
        &self.protected
    }

    /// Publishes plugin status events on `events` instead of a private bus.
    ///
    /// # Parameters
    ///
    /// - `events`: the bus the server serves its clients from.
    pub fn with_event_bus(mut self, events: Arc<EventBus>) -> PluginHost {
        self.events = events;
        self
    }

    /// Installs the archive at `archive`.
    ///
    /// # Parameters
    ///
    /// - `archive`: the `.hsplugin` file to install.
    ///
    /// # Returns
    ///
    /// The installed plugin.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError`] when the archive cannot be read, its manifest
    /// is invalid, its component fails to compile or breaks the import and
    /// export rules, it does not type-check against the host's world, or the
    /// same version is already installed.
    pub async fn install(&self, archive: &Path) -> Result<InstalledPlugin, InstallError> {
        let archive = archive.to_path_buf();
        let plugins_dir = self.plugins_dir.clone();
        let settings = Arc::clone(&self.settings);
        let engine = self.engine.engine().clone();
        let linker = self.linker.clone();
        let failure_path = plugins_dir.clone();

        tokio::task::spawn_blocking(move || {
            install_blocking(&engine, &linker, &plugins_dir, &settings, &archive)
        })
        .await
        .map_err(|error| InstallError::Io {
            path: failure_path,
            source: std::io::Error::other(error),
        })?
    }

    /// Reads an archive's manifest without installing it.
    ///
    /// The archive is opened and its manifest parsed exactly as
    /// [`PluginHost::install`] does, including the API version check and the
    /// SemVer check on the version. The component is neither compiled nor
    /// validated, and nothing is written.
    ///
    /// # Parameters
    ///
    /// - `archive`: the `.hsplugin` file to read.
    ///
    /// # Returns
    ///
    /// The manifest the archive carries.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError::Io`] when the archive cannot be read,
    /// [`InstallError::Archive`] when it is not a readable zip,
    /// [`InstallError::MissingEntry`] when the manifest entry is absent,
    /// [`InstallError::EntryTooLarge`] when an entry exceeds the host's limits,
    /// [`InstallError::Manifest`] when the manifest is invalid,
    /// [`InstallError::UnsupportedApi`] when the plugin targets another API
    /// version, and [`InstallError::Settings`] when a setting cannot be read.
    pub async fn inspect(&self, archive: &Path) -> Result<Manifest, InstallError> {
        let archive = archive.to_path_buf();
        let settings = Arc::clone(&self.settings);
        let failure_path = archive.clone();

        tokio::task::spawn_blocking(move || inspect_blocking(&settings, &archive))
            .await
            .map_err(|error| InstallError::Io {
                path: failure_path,
                source: std::io::Error::other(error),
            })?
    }

    /// Removes an installed plugin's directory, with every installed version.
    ///
    /// # Parameters
    ///
    /// - `id`: the plugin id.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError::OutsidePluginsDir`] when the path resolves outside
    /// the plugins directory and [`InstallError::Io`] when it cannot be removed.
    /// A directory that is already absent is not an error.
    pub async fn remove_plugin(&self, id: &str) -> Result<(), InstallError> {
        self.remove_within(vec![id.to_owned()]).await
    }

    /// Removes one installed version of a plugin.
    ///
    /// # Parameters
    ///
    /// - `id`: the plugin id.
    /// - `version`: the version directory to remove.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError::OutsidePluginsDir`] when the path resolves outside
    /// the plugins directory and [`InstallError::Io`] when it cannot be removed.
    /// A directory that is already absent is not an error.
    pub async fn remove_version(&self, id: &str, version: &str) -> Result<(), InstallError> {
        self.remove_within(vec![id.to_owned(), version.to_owned()])
            .await
    }

    /// Removes a path inside the plugins directory on a blocking thread.
    async fn remove_within(&self, parts: Vec<String>) -> Result<(), InstallError> {
        let plugins_dir = self.plugins_dir.clone();
        tokio::task::spawn_blocking(move || -> Result<(), InstallError> {
            let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
            match removal_target(&plugins_dir, &parts)? {
                Some(target) => {
                    std::fs::remove_dir_all(&target).map_err(|source| InstallError::Io {
                        path: target,
                        source,
                    })
                }
                None => Ok(()),
            }
        })
        .await
        .map_err(|error| InstallError::Io {
            path: self.plugins_dir.clone(),
            source: std::io::Error::other(error),
        })?
    }

    /// Loads an already installed plugin.
    ///
    /// # Parameters
    ///
    /// - `id`: the plugin id.
    /// - `version`: the plugin version.
    ///
    /// # Returns
    ///
    /// The loaded plugin.
    ///
    /// # Errors
    ///
    /// Returns [`InstallError::Io`] when the plugin directory cannot be read,
    /// [`InstallError::Manifest`] when the installed manifest is invalid, and
    /// [`InstallError`] when the component cannot be loaded or revalidated.
    pub async fn load(
        &self,
        id: &str,
        version: &semver::Version,
    ) -> Result<InstalledPlugin, InstallError> {
        let dir = self.plugins_dir.join(id).join(version.to_string());
        let settings = Arc::clone(&self.settings);
        let engine = self.engine.engine().clone();
        let linker = self.linker.clone();
        let failure_path = dir.clone();

        tokio::task::spawn_blocking(move || load_blocking(&engine, &linker, &settings, dir))
            .await
            .map_err(|error| InstallError::Io {
                path: failure_path,
                source: std::io::Error::other(error),
            })?
    }

    /// Wraps an installed plugin as a catalog provider.
    ///
    /// The returned provider owns a pool of guest stores for one instance; each
    /// call borrows a store, runs under the instance's deadline, and is returned
    /// to the pool when the guest answers. Every hosted plugin API version is
    /// supported: the adapter the plugin's manifest names is the one used.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Incompatible`] when the component cannot be prepared
    /// for instantiation against this host, and [`HostError::Http`] when the
    /// instance's HTTP client cannot be built.
    pub fn catalog_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn CatalogProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_4 => {
                let (pool, _process) =
                    self.store_pool::<v4::bindings::CatalogProvider>(plugin, &instance)?;
                Ok(Arc::new(v4::catalog::WasmCatalogProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_5 => {
                let (pool, _process) =
                    self.store_pool::<v5::bindings::CatalogProvider>(plugin, &instance)?;
                Ok(Arc::new(v5::catalog::WasmCatalogProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_6 => {
                let (pool, _process) =
                    self.store_pool::<v6::bindings::CatalogProvider>(plugin, &instance)?;
                Ok(Arc::new(v6::catalog::WasmCatalogProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_7 => {
                let (pool, _process) =
                    self.store_pool::<v7::bindings::CatalogProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::catalog::WasmCatalogProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, _process) =
                    self.store_pool::<v8::bindings::CatalogProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::catalog::WasmCatalogProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
        }
    }

    /// Wraps an installed plugin as a metadata provider.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PluginHost::catalog_provider`].
    pub fn metadata_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn MetadataProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_4 => {
                let (pool, _process) =
                    self.store_pool::<v4::bindings::MetadataProvider>(plugin, &instance)?;
                Ok(Arc::new(v4::metadata::WasmMetadataProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_5 => {
                let (pool, _process) =
                    self.store_pool::<v5::bindings::MetadataProvider>(plugin, &instance)?;
                Ok(Arc::new(v5::metadata::WasmMetadataProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_6 => {
                let (pool, _process) =
                    self.store_pool::<v6::bindings::MetadataProvider>(plugin, &instance)?;
                Ok(Arc::new(v6::metadata::WasmMetadataProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_7 => {
                let (pool, _process) =
                    self.store_pool::<v7::bindings::MetadataProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::metadata::WasmMetadataProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, _process) =
                    self.store_pool::<v8::bindings::MetadataProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::metadata::WasmMetadataProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
        }
    }

    /// Wraps an installed plugin as a artwork provider.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PluginHost::catalog_provider`].
    pub fn artwork_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn ArtworkProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_4 => {
                let (pool, _process) =
                    self.store_pool::<v4::bindings::ArtworkProvider>(plugin, &instance)?;
                Ok(Arc::new(v4::artwork::WasmArtworkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_5 => {
                let (pool, _process) =
                    self.store_pool::<v5::bindings::ArtworkProvider>(plugin, &instance)?;
                Ok(Arc::new(v5::artwork::WasmArtworkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_6 => {
                let (pool, _process) =
                    self.store_pool::<v6::bindings::ArtworkProvider>(plugin, &instance)?;
                Ok(Arc::new(v6::artwork::WasmArtworkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_7 => {
                let (pool, _process) =
                    self.store_pool::<v7::bindings::ArtworkProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::artwork::WasmArtworkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, _process) =
                    self.store_pool::<v8::bindings::ArtworkProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::artwork::WasmArtworkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
        }
    }

    /// Wraps an installed plugin as a acquisition provider.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PluginHost::catalog_provider`].
    pub fn acquisition_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn AcquisitionProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_4 => {
                let (pool, process) =
                    self.store_pool::<v4::bindings::AcquisitionProvider>(plugin, &instance)?;
                Ok(Arc::new(v4::acquisition::WasmAcquisitionProvider::new(
                    pool,
                    process,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_5 => {
                let (pool, process) =
                    self.store_pool::<v5::bindings::AcquisitionProvider>(plugin, &instance)?;
                Ok(Arc::new(v5::acquisition::WasmAcquisitionProvider::new(
                    pool,
                    process,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_6 => {
                let (pool, process) =
                    self.store_pool::<v6::bindings::AcquisitionProvider>(plugin, &instance)?;
                Ok(Arc::new(v6::acquisition::WasmAcquisitionProvider::new(
                    pool,
                    process,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_7 => {
                let (pool, process) =
                    self.store_pool::<v7::bindings::AcquisitionProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::acquisition::WasmAcquisitionProvider::new(
                    pool,
                    process,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, process) =
                    self.store_pool::<v8::bindings::AcquisitionProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::acquisition::WasmAcquisitionProvider::new(
                    pool,
                    process,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
        }
    }

    /// Wraps an installed plugin as a verification provider.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PluginHost::catalog_provider`].
    pub fn verification_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn VerificationProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_4 => {
                let (pool, _process) =
                    self.store_pool::<v4::bindings::VerificationProvider>(plugin, &instance)?;
                Ok(Arc::new(v4::verification::WasmVerificationProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_5 => {
                let (pool, _process) =
                    self.store_pool::<v5::bindings::VerificationProvider>(plugin, &instance)?;
                Ok(Arc::new(v5::verification::WasmVerificationProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_6 => {
                let (pool, _process) =
                    self.store_pool::<v6::bindings::VerificationProvider>(plugin, &instance)?;
                Ok(Arc::new(v6::verification::WasmVerificationProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_7 => {
                let (pool, _process) =
                    self.store_pool::<v7::bindings::VerificationProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::verification::WasmVerificationProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, _process) =
                    self.store_pool::<v8::bindings::VerificationProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::verification::WasmVerificationProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
        }
    }

    /// Wraps an installed plugin as a scrobble provider.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PluginHost::catalog_provider`].
    pub fn scrobble_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn ScrobbleProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_4 => {
                let (pool, _process) =
                    self.store_pool::<v4::bindings::ScrobbleProvider>(plugin, &instance)?;
                Ok(Arc::new(v4::scrobble::WasmScrobbleProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_5 => {
                let (pool, _process) =
                    self.store_pool::<v5::bindings::ScrobbleProvider>(plugin, &instance)?;
                Ok(Arc::new(v5::scrobble::WasmScrobbleProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_6 => {
                let (pool, _process) =
                    self.store_pool::<v6::bindings::ScrobbleProvider>(plugin, &instance)?;
                Ok(Arc::new(v6::scrobble::WasmScrobbleProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_7 => {
                let (pool, _process) =
                    self.store_pool::<v7::bindings::ScrobbleProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::scrobble::WasmScrobbleProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, _process) =
                    self.store_pool::<v8::bindings::ScrobbleProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::scrobble::WasmScrobbleProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
        }
    }

    /// Wraps an installed plugin as a discovery provider.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PluginHost::catalog_provider`].
    pub fn discovery_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn DiscoveryProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_4 => {
                let (pool, _process) =
                    self.store_pool::<v4::bindings::DiscoveryProvider>(plugin, &instance)?;
                Ok(Arc::new(v4::discovery::WasmDiscoveryProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_5 => {
                let (pool, _process) =
                    self.store_pool::<v5::bindings::DiscoveryProvider>(plugin, &instance)?;
                Ok(Arc::new(v5::discovery::WasmDiscoveryProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_6 => {
                let (pool, _process) =
                    self.store_pool::<v6::bindings::DiscoveryProvider>(plugin, &instance)?;
                Ok(Arc::new(v6::discovery::WasmDiscoveryProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_7 => {
                let (pool, _process) =
                    self.store_pool::<v7::bindings::DiscoveryProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::discovery::WasmDiscoveryProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, _process) =
                    self.store_pool::<v8::bindings::DiscoveryProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::discovery::WasmDiscoveryProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
        }
    }

    /// Wraps an installed plugin as a lyrics provider.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PluginHost::catalog_provider`], and
    /// [`HostError::Incompatible`] when the plugin's API version has no lyrics
    /// interface.
    pub fn lyrics_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn LyricsProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_7 => {
                let (pool, _process) =
                    self.store_pool::<v7::bindings::LyricsProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::lyrics::WasmLyricsProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, _process) =
                    self.store_pool::<v8::bindings::LyricsProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::lyrics::WasmLyricsProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            other => Err(HostError::Incompatible(format!(
                "plugin API {} has no lyrics interface",
                other.package()
            ))),
        }
    }

    /// Wraps an installed plugin as a account link provider.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Returns
    ///
    /// The provider, as the core trait object the rest of the server uses.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`PluginHost::catalog_provider`]., and
    /// [`HostError::Incompatible`] when the component exports no `account-link`
    /// interface.
    pub fn account_link_provider(
        &self,
        plugin: &InstalledPlugin,
        instance: InstanceConfig,
    ) -> Result<Arc<dyn AccountLinkProvider>, HostError> {
        match plugin.api() {
            ApiVersion::V0_4 => {
                let (pool, _process) =
                    self.store_pool::<v4::bindings::AccountLinkProvider>(plugin, &instance)?;
                Ok(Arc::new(v4::account_link::WasmAccountLinkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_5 => {
                let (pool, _process) =
                    self.store_pool::<v5::bindings::AccountLinkProvider>(plugin, &instance)?;
                Ok(Arc::new(v5::account_link::WasmAccountLinkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_6 => {
                let (pool, _process) =
                    self.store_pool::<v6::bindings::AccountLinkProvider>(plugin, &instance)?;
                Ok(Arc::new(v6::account_link::WasmAccountLinkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_7 => {
                let (pool, _process) =
                    self.store_pool::<v7::bindings::AccountLinkProvider>(plugin, &instance)?;
                Ok(Arc::new(v7::account_link::WasmAccountLinkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
            ApiVersion::V0_8 => {
                let (pool, _process) =
                    self.store_pool::<v8::bindings::AccountLinkProvider>(plugin, &instance)?;
                Ok(Arc::new(v8::account_link::WasmAccountLinkProvider::new(
                    pool,
                    plugin.manifest().id.clone(),
                    instance.slug,
                )))
            }
        }
    }

    /// Builds the store pool of one instance for one provider world.
    ///
    /// Every world shares this setup, so an instance's log sink, HTTP client,
    /// key-value store and file grant are built the same way no matter which
    /// layer drives it. The HTTP client is the one the configuration carries
    /// when the caller built it - the provider registry keeps one per instance
    /// across rebuilds - so every world and every layer of an instance share one
    /// rate limiter instead of one each.
    ///
    /// # Parameters
    ///
    /// - `plugin`: the installed plugin to drive.
    /// - `instance`: the instance's configuration.
    ///
    /// # Errors
    ///
    /// Returns [`HostError::Http`] when the instance's HTTP client cannot be
    /// built and [`HostError::Incompatible`] when the component cannot be
    /// prepared for the world.
    fn store_pool<W: pool::World>(
        &self,
        plugin: &InstalledPlugin,
        instance: &InstanceConfig,
    ) -> Result<(StorePool<W>, Arc<ProcessTable>), HostError> {
        let manifest = plugin.manifest();
        let log = Arc::new(LogSink::new(manifest.id.clone(), instance.slug.clone()));

        let http = match &instance.http {
            Some(http) => Arc::clone(&http.0),
            None => instance_http_client(manifest, instance)?,
        };
        let kv = Arc::new(KvStore::from_permission(
            self.database.writer().clone(),
            instance.id,
            instance.permissions.kv.as_ref(),
        ));

        let files = Arc::new(FileAccess::new(
            &instance.host_config,
            instance.permissions.files.as_ref(),
        ));

        let tools = manifest
            .permissions
            .process
            .as_ref()
            .map(|process| process.tools.clone())
            .unwrap_or_default();
        let max_live = crate::process::live_process_budget(&instance.host_config);
        let process = Arc::new(match &self.live_settings {
            Some(settings) => ProcessTable::live(
                &manifest.id,
                &instance.slug,
                &tools,
                settings.clone(),
                max_live,
            ),
            None => ProcessTable::new(
                &manifest.id,
                &instance.slug,
                &tools,
                Arc::clone(&self.settings),
                max_live,
            ),
        });

        let pool = StorePool::new(
            self.engine.engine(),
            &self.linker,
            plugin.component(),
            PoolConfig {
                plugin: manifest.id.clone(),
                slug: instance.slug.clone(),
                server_config: Arc::from(instance.server_config.as_str()),
                log,
                http,
                kv,
                files,
                process: Arc::clone(&process),
                memory_mb: manifest.resources.memory_mb,
                max_instances: manifest.resources.max_instances,
                call_timeout_ms: manifest.resources.call_timeout_ms,
                auto_disable: InstanceDisabler::new(
                    &self.database,
                    Arc::clone(&self.events),
                    instance.id,
                    manifest.id.clone(),
                    instance.slug.clone(),
                    self.protected.contains(&manifest.id),
                    self.disabled.clone(),
                ),
            },
        )
        .map_err(|error| HostError::Incompatible(format!("{error:#}")))?;
        Ok((pool, process))
    }
}

/// Builds the outbound HTTP client of one instance.
///
/// The client applies the instance's approved allowlist and its resolved
/// `$config:` hosts, so everything that reaches the network on an instance's
/// behalf shares one grant: the `host-http` import and the host's own artwork
/// fetches.
///
/// # Parameters
///
/// - `manifest`: the plugin's manifest, used for the User-Agent.
/// - `instance`: the instance's configuration, with secrets decrypted.
///
/// # Errors
///
/// Returns [`HostError::Http`] when the client cannot be built.
pub(crate) fn instance_http_client(
    manifest: &Manifest,
    instance: &InstanceConfig,
) -> Result<Arc<HttpClient>, HostError> {
    let grant = HttpGrant::new(instance.permissions.http.as_ref(), &instance.server_config);
    HttpClient::new(
        manifest.id.clone(),
        &manifest.version,
        instance.slug.clone(),
        grant,
    )
    .map(Arc::new)
    .map_err(|error| HostError::Http(error.to_string()))
}

/// Installs an archive without touching the async runtime.
fn install_blocking(
    engine: &Engine,
    linker: &Linker<InstanceState>,
    plugins_dir: &Path,
    settings: &SettingsStore,
    archive_path: &Path,
) -> Result<InstalledPlugin, InstallError> {
    let archive = PluginArchive::read(archive_path)?;
    let manifest = Manifest::parse(archive.manifest(), settings)?;

    let Some(api) = manifest.api_version() else {
        return Err(InstallError::UnsupportedApi {
            api: manifest.api.clone(),
        });
    };
    let version = parse_version(&manifest.version)?;
    let target = plugins_dir.join(&manifest.id).join(version.to_string());
    if target.exists() {
        return Err(InstallError::AlreadyInstalled {
            id: manifest.id.clone(),
            version: version.to_string(),
        });
    }

    let component = Component::new(engine, archive.wasm()).map_err(InstallError::Compile)?;
    validate::validate(&component, &manifest, api)?;
    ensure_instantiable(linker, &component, &manifest, api)?;

    let staging = plugins_dir.join(format!(".staging-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&staging).map_err(|source| InstallError::Io {
        path: staging.clone(),
        source,
    })?;

    if let Err(error) = stage(&staging, &archive, &component) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(error);
    }

    let parent = plugins_dir.join(&manifest.id);
    if let Err(source) = std::fs::create_dir_all(&parent) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(InstallError::Io {
            path: parent,
            source,
        });
    }

    if let Err(source) = std::fs::rename(&staging, &target) {
        let _ = std::fs::remove_dir_all(&staging);
        if target.exists() {
            return Err(InstallError::AlreadyInstalled {
                id: manifest.id.clone(),
                version: version.to_string(),
            });
        }
        return Err(InstallError::Io {
            path: target,
            source,
        });
    }

    Ok(InstalledPlugin {
        manifest,
        // The bytes parsed as JSON, so this lossy conversion is exact.
        manifest_json: String::from_utf8_lossy(archive.manifest()).into_owned(),
        dir: target,
        sha256: archive.sha256(),
        component,
        api,
    })
}

/// Reads an archive's manifest without touching the async runtime.
///
/// This is the part of [`install_blocking`] that decides whether an archive is
/// a plugin this host can host; the component is never compiled or validated.
fn inspect_blocking(
    settings: &SettingsStore,
    archive_path: &Path,
) -> Result<Manifest, InstallError> {
    let archive = PluginArchive::read(archive_path)?;
    let manifest = Manifest::parse(archive.manifest(), settings)?;

    if manifest.api_version().is_none() {
        return Err(InstallError::UnsupportedApi {
            api: manifest.api.clone(),
        });
    }
    parse_version(&manifest.version)?;

    Ok(manifest)
}

/// Writes the plugin's files into the staging directory.
fn stage(
    staging: &Path,
    archive: &PluginArchive,
    component: &Component,
) -> Result<(), InstallError> {
    let write = |name: &str, bytes: &[u8]| {
        let path = staging.join(name);
        std::fs::write(&path, bytes).map_err(|source| InstallError::Io { path, source })
    };

    write("manifest.json", archive.manifest())?;
    write("plugin.wasm", archive.wasm())?;
    let cwasm = component.serialize().map_err(InstallError::Compile)?;
    write("plugin.cwasm", &cwasm)?;
    if let Some(readme) = archive.readme() {
        write("README.md", readme)?;
    }
    if let Some(license) = archive.license() {
        write("LICENSE", license)?;
    }
    if let Some(icon) = archive.icon() {
        write("icon.png", icon)?;
    }
    Ok(())
}

/// Resolves `plugins_dir/<parts>` for removal.
///
/// Returns `None` when the path does not exist. Refuses any part that is not a
/// single normal path component, and any path whose canonical form is not
/// strictly inside the canonical plugins directory, so a symbolic link cannot
/// steer a removal elsewhere.
fn removal_target(plugins_dir: &Path, parts: &[&str]) -> Result<Option<PathBuf>, InstallError> {
    let outside = || InstallError::OutsidePluginsDir(parts.iter().collect::<PathBuf>());
    for part in parts {
        let components: Vec<_> = Path::new(part).components().collect();
        if !matches!(components.as_slice(), [std::path::Component::Normal(_)]) {
            return Err(outside());
        }
    }

    let root = match plugins_dir.canonicalize() {
        Ok(root) => root,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(InstallError::Io {
                path: plugins_dir.to_path_buf(),
                source,
            });
        }
    };
    let joined = plugins_dir.join(parts.iter().collect::<PathBuf>());
    let target = match joined.canonicalize() {
        Ok(target) => target,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(InstallError::Io {
                path: joined,
                source,
            });
        }
    };
    if target == root || !target.starts_with(&root) {
        return Err(outside());
    }
    Ok(Some(target))
}

/// Loads an installed plugin from its directory.
fn load_blocking(
    engine: &Engine,
    linker: &Linker<InstanceState>,
    settings: &SettingsStore,
    dir: PathBuf,
) -> Result<InstalledPlugin, InstallError> {
    let manifest_bytes =
        std::fs::read(dir.join("manifest.json")).map_err(|source| InstallError::Io {
            path: dir.join("manifest.json"),
            source,
        })?;
    let manifest = Manifest::parse(&manifest_bytes, settings)?;
    let Some(api) = manifest.api_version() else {
        return Err(InstallError::UnsupportedApi {
            api: manifest.api.clone(),
        });
    };

    let component = load_component(engine, &dir.join("plugin.cwasm"), &dir.join("plugin.wasm"))?;
    validate::validate(&component, &manifest, api)?;
    ensure_instantiable(linker, &component, &manifest, api)?;

    let sha256 = std::fs::read(dir.join("plugin.wasm"))
        .map(|bytes| {
            let mut sha256 = [0u8; 32];
            sha256.copy_from_slice(Sha256::digest(&bytes).as_slice());
            sha256
        })
        .unwrap_or([0u8; 32]);

    Ok(InstalledPlugin {
        manifest,
        // The bytes parsed as JSON, so this lossy conversion is exact.
        manifest_json: String::from_utf8_lossy(&manifest_bytes).into_owned(),
        dir,
        sha256,
        component,
        api,
    })
}

/// Checks that the host can instantiate the component.
///
/// This is the strongest validation available without running the guest: the
/// linker resolves every import and each world's types must match exactly. Every
/// layer the manifest provides must be instantiable, and so must the
/// `account-link` interface when the component exports it.
fn ensure_instantiable(
    linker: &Linker<InstanceState>,
    component: &Component,
    manifest: &Manifest,
    api: ApiVersion,
) -> Result<(), InstallError> {
    let incompatible = |error: wasmtime::Error| InstallError::Incompatible(format!("{error:#}"));
    for layer in manifest.provides() {
        let pre = linker.instantiate_pre(component).map_err(incompatible)?;
        match (api, layer) {
            (ApiVersion::V0_4, Layer::Catalog) => {
                v4::bindings::CatalogProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_4, Layer::Metadata) => {
                v4::bindings::MetadataProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_4, Layer::Acquisition) => {
                v4::bindings::AcquisitionProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_4, Layer::Artwork) => {
                v4::bindings::ArtworkProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_4, Layer::Verification) => {
                v4::bindings::VerificationProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_4, Layer::Scrobble) => {
                v4::bindings::ScrobbleProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_4, Layer::Discovery) => {
                v4::bindings::DiscoveryProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_5, Layer::Catalog) => {
                v5::bindings::CatalogProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_6, Layer::Catalog) => {
                v6::bindings::CatalogProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_7, Layer::Catalog) => {
                v7::bindings::CatalogProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_8, Layer::Catalog) => {
                v8::bindings::CatalogProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_5, Layer::Metadata) => {
                v5::bindings::MetadataProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_6, Layer::Metadata) => {
                v6::bindings::MetadataProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_7, Layer::Metadata) => {
                v7::bindings::MetadataProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_8, Layer::Metadata) => {
                v8::bindings::MetadataProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_5, Layer::Acquisition) => {
                v5::bindings::AcquisitionProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_6, Layer::Acquisition) => {
                v6::bindings::AcquisitionProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_7, Layer::Acquisition) => {
                v7::bindings::AcquisitionProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_8, Layer::Acquisition) => {
                v8::bindings::AcquisitionProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_5, Layer::Artwork) => {
                v5::bindings::ArtworkProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_6, Layer::Artwork) => {
                v6::bindings::ArtworkProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_7, Layer::Artwork) => {
                v7::bindings::ArtworkProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_8, Layer::Artwork) => {
                v8::bindings::ArtworkProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_5, Layer::Verification) => {
                v5::bindings::VerificationProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_6, Layer::Verification) => {
                v6::bindings::VerificationProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_7, Layer::Verification) => {
                v7::bindings::VerificationProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_8, Layer::Verification) => {
                v8::bindings::VerificationProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_5, Layer::Scrobble) => {
                v5::bindings::ScrobbleProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_6, Layer::Scrobble) => {
                v6::bindings::ScrobbleProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_7, Layer::Scrobble) => {
                v7::bindings::ScrobbleProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_8, Layer::Scrobble) => {
                v8::bindings::ScrobbleProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_5, Layer::Discovery) => {
                v5::bindings::DiscoveryProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_6, Layer::Discovery) => {
                v6::bindings::DiscoveryProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_7, Layer::Discovery) => {
                v7::bindings::DiscoveryProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_8, Layer::Discovery) => {
                v8::bindings::DiscoveryProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_7, Layer::Lyrics) => {
                v7::bindings::LyricsProviderPre::new(pre).map_err(incompatible)?;
            }
            (ApiVersion::V0_8, Layer::Lyrics) => {
                v8::bindings::LyricsProviderPre::new(pre).map_err(incompatible)?;
            }
            (_, other) => return Err(InstallError::UnsupportedCapability(*other)),
        }
    }

    if validate::exports_account_link(component, api) {
        let pre = linker.instantiate_pre(component).map_err(incompatible)?;
        match api {
            ApiVersion::V0_4 => {
                v4::bindings::AccountLinkProviderPre::new(pre).map_err(incompatible)?;
            }
            ApiVersion::V0_5 => {
                v5::bindings::AccountLinkProviderPre::new(pre).map_err(incompatible)?;
            }
            ApiVersion::V0_6 => {
                v6::bindings::AccountLinkProviderPre::new(pre).map_err(incompatible)?;
            }
            ApiVersion::V0_7 => {
                v7::bindings::AccountLinkProviderPre::new(pre).map_err(incompatible)?;
            }
            ApiVersion::V0_8 => {
                v8::bindings::AccountLinkProviderPre::new(pre).map_err(incompatible)?;
            }
        }
    }
    Ok(())
}

/// Loads a precompiled component, recompiling when the artifact is unusable.
///
/// # Parameters
///
/// - `engine`: the engine to load into.
/// - `cwasm`: the precompiled artifact.
/// - `wasm`: the component bytes, used when the artifact cannot be loaded.
///
/// # Errors
///
/// Returns [`InstallError::Io`] when the component bytes cannot be read and
/// [`InstallError::Compile`] when the component does not compile.
#[allow(unsafe_code)]
fn load_component(engine: &Engine, cwasm: &Path, wasm: &Path) -> Result<Component, InstallError> {
    // SAFETY: `cwasm` is `plugin.cwasm`, a file this host wrote with
    // `Component::serialize` into its own plugin data directory, and wasmtime
    // rejects an artifact produced by a different version or configuration of
    // the engine. A user who can write that file can already replace
    // `plugin.wasm`, so this adds no trust beyond the plugin directory itself.
    if let Ok(component) = unsafe { Component::deserialize_file(engine, cwasm) } {
        return Ok(component);
    }

    let bytes = std::fs::read(wasm).map_err(|source| InstallError::Io {
        path: wasm.to_path_buf(),
        source,
    })?;
    let component = Component::new(engine, bytes).map_err(InstallError::Compile)?;
    if let Ok(serialized) = component.serialize() {
        let _ = std::fs::write(cwasm, serialized);
    }
    Ok(component)
}

/// Parses a manifest version, which [`Manifest::parse`] already checked as
/// text but not as semver.
pub(crate) fn parse_version(text: &str) -> Result<semver::Version, InstallError> {
    semver::Version::parse(text).map_err(|error| {
        InstallError::Manifest(ManifestError::Invalid {
            field: "version".to_owned(),
            value: text.to_owned(),
            reason: error.to_string(),
        })
    })
}
