//! Every provider package, hosted as one extension.
//!
//! The application registers this once instead of the linked-in provider. On
//! `initialize` it re-reads both extension roots, prepares (compiles, when the
//! source is new) and starts every package that announces a provider, then
//! registers the providers it got. That is what makes `/reload` mean the same
//! thing for a package as for a linked-in extension: shutdown stops the
//! processes, initialize discovers again, rebuilds what changed and starts what
//! is there now.
//!
//! A checkout with no package installed gets the fallback — the same provider
//! linked into the binary — so the interface opens exactly as it does in a
//! development tree. The fallback is only used when **no** package started: two
//! providers with the same id would collide in the registry.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::api::{
    CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest, HarnessExtension, Provider,
};
use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::extensions::lifecycle::runtime::ExtensionRuntime;
use crate::extensions::protocol::host::ProcessExtension;

/// The extension id this host registers under.
pub const HOST_ID: &str = "provider-host";

/// The provider packages this runtime started.
pub struct ProviderHost {
    runtime: Arc<ExtensionRuntime>,
    config_dir: PathBuf,
    fallback: Option<Arc<dyn HarnessExtension>>,
    hosted: Mutex<Vec<ProcessExtension>>,
    errors: std::sync::Mutex<Vec<String>>,
    fallback_active: AtomicBool,
}

impl std::fmt::Debug for ProviderHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderHost")
            .field("system", &self.runtime.roots().system)
            .field("user", &self.runtime.roots().user)
            .finish_non_exhaustive()
    }
}

impl ProviderHost {
    /// `fallback` is the linked-in extension used when no package can serve.
    #[must_use]
    pub fn new(
        runtime: Arc<ExtensionRuntime>,
        config_dir: PathBuf,
        fallback: Option<Arc<dyn HarnessExtension>>,
    ) -> Self {
        Self {
            runtime,
            config_dir,
            fallback,
            hosted: Mutex::new(Vec::new()),
            errors: std::sync::Mutex::new(Vec::new()),
            fallback_active: AtomicBool::new(false),
        }
    }

    /// What went wrong during the last `initialize`.
    ///
    /// A package that cannot be prepared or started is a diagnostic, not a
    /// failure of the host: the other packages (and the fallback) still serve,
    /// and the startup path prints these lines before the interface opens.
    #[must_use]
    pub fn errors(&self) -> Vec<String> {
        self.errors
            .lock()
            .map(|errors| errors.clone())
            .unwrap_or_default()
    }

    /// Ids of the packages that are running.
    pub async fn hosted_ids(&self) -> Vec<String> {
        self.hosted
            .lock()
            .await
            .iter()
            .map(|extension| extension.manifest().id)
            .collect()
    }

    async fn start_packages(&self, context: &ExtensionContext, errors: &mut Vec<String>) -> usize {
        let states = {
            let runtime = self.runtime.clone();
            match tokio::task::spawn_blocking(move || runtime.states()).await {
                Ok(states) => states,
                Err(error) => {
                    errors.push(format!("the extension roots could not be read: {error}"));
                    return 0;
                }
            }
        };
        let mut started = Vec::new();
        for state in states {
            if !state
                .manifest
                .capabilities
                .contains(&CapabilityKind::Provider)
            {
                continue;
            }
            let id = state.manifest.id.clone();
            // Per-package settings and the working directory. It must not be
            // `<config>/extensions/<id>`: that is the root discovery reads, and
            // creating a directory there would make the host report one of its
            // own directories as a broken package.
            let settings = self.config_dir.join("extensions.d").join(&id);
            if let Err(error) = std::fs::create_dir_all(&settings) {
                errors.push(format!(
                    "extension `{id}` has no settings directory ({}): {error}",
                    settings.display()
                ));
            }
            let prepared = {
                let runtime = self.runtime.clone();
                let prepared_id = id.clone();
                match tokio::task::spawn_blocking(move || runtime.prepare(&prepared_id)).await {
                    Ok(Ok(prepared)) => prepared,
                    Ok(Err(error)) => {
                        errors.push(format!("extension `{id}` cannot run: {error}"));
                        continue;
                    }
                    Err(error) => {
                        errors.push(format!("extension `{id}` could not be prepared: {error}"));
                        continue;
                    }
                }
            };
            tracing::info!(
                extension = %id,
                executable = %prepared.executable.display(),
                "hosting a provider package"
            );
            // `/reload` asks the source plan again, so an edited and re-approved
            // package is rebuilt instead of a stale process being restarted.
            let refresh = {
                let runtime = self.runtime.clone();
                let id = id.clone();
                move || {
                    runtime
                        .prepare(&id)
                        .map(|prepared| prepared.executable)
                        .map_err(|error| error.to_string())
                }
            };
            match ProcessExtension::start(
                &prepared.executable,
                &id,
                crate::api::ExtensionConfig::default(),
                Some(settings),
                state.manifest.permissions.clone(),
            )
            .await
            {
                Ok(extension) => {
                    let extension = extension.with_refresh(refresh);
                    let provider: Option<Arc<dyn Provider>> = extension.provider().await;
                    let Some(provider) = provider else {
                        errors.push(format!("extension `{id}` registered no provider"));
                        let _ = extension.shutdown().await;
                        continue;
                    };
                    if let Err(error) = context.register_provider(provider) {
                        errors.push(format!("extension `{id}` could not be registered: {error}"));
                        let _ = extension.shutdown().await;
                        continue;
                    }
                    started.push(extension);
                }
                Err(error) => errors.push(format!("extension `{id}` did not start: {error}")),
            }
        }
        let registered = started.len();
        *self.hosted.lock().await = started;
        registered
    }
}

#[async_trait]
impl HarnessExtension for ProviderHost {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(
            HOST_ID,
            "Provider packages",
            env!("CARGO_PKG_VERSION"),
            "Runs the discovered provider packages; falls back to the bundled provider",
        )
        .with_capability(CapabilityKind::Provider)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        // `initialize` may follow a `shutdown` (that is what `/reload` does), but
        // it must also be safe on its own: stop anything still running first.
        for extension in std::mem::take(&mut *self.hosted.lock().await) {
            let _ = extension.shutdown().await;
        }
        self.fallback_active.store(false, Ordering::Relaxed);

        let mut errors = Vec::new();
        let mut registered = self.start_packages(context, &mut errors).await;
        if registered == 0
            && let Some(fallback) = &self.fallback
        {
            fallback.initialize(context).await?;
            self.fallback_active.store(true, Ordering::Relaxed);
            registered = 1;
        }
        for error in &errors {
            tracing::warn!(%error, "provider package");
        }
        if let Ok(mut current) = self.errors.lock() {
            *current = errors;
        }
        if registered == 0 {
            return Err(ExtensionError::initialize(
                "no provider is available: no provider package started, and this build has no \
                 bundled provider",
            ));
        }
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), ExtensionError> {
        for extension in std::mem::take(&mut *self.hosted.lock().await) {
            extension.shutdown().await?;
        }
        if self.fallback_active.swap(false, Ordering::Relaxed)
            && let Some(fallback) = &self.fallback
        {
            fallback.shutdown().await?;
        }
        Ok(())
    }
}
