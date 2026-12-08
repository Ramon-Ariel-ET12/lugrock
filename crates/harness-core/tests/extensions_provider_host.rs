//! The provider host: discovery, process start and registration as one
//! extension, including what `/reload` does.
//!
//! The package here is the real fixture provider, copied into a system root as a
//! prebuilt binary, so the test runs the same path a distribution package takes.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness_core::api::{
    Capability, CapabilityKind, CompletionRequest, ExtensionConfig, ExtensionContext,
    ExtensionError, ExtensionManifest, ExtensionRegistrar, Frontend, HarnessExtension, ModelInfo,
    Provider, ProviderError, ProviderMetadata, ProviderStream,
};
use harness_core::extensions::discovery::Roots;
use harness_core::extensions::loading::manifest::MANIFEST_FILE;
use harness_core::extensions::{ExtensionRuntime, ProviderHost};
use tokio_util::sync::CancellationToken;

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "harness-provider-host-{label}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn fixture() -> Option<PathBuf> {
    let available = std::process::Command::new("cargo")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !available {
        eprintln!("skipped: no cargo in PATH");
        return None;
    }
    let fixture_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/echo-provider");
    let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("target")
        .join("fixture-sdk");
    let status = std::process::Command::new("cargo")
        .arg("build")
        .arg("--manifest-path")
        .arg(fixture_dir.join("Cargo.toml"))
        .arg("--target-dir")
        .arg(&target)
        .status()
        .expect("cargo runs");
    assert!(status.success(), "the fixture extension must build");
    Some(target.join("debug").join("echo-provider"))
}

fn install_package(roots: &Roots, binary: &Path) -> PathBuf {
    let dir = roots.system.join("echo-provider");
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    std::fs::write(
        dir.join(MANIFEST_FILE),
        format!(
            "[extension]\nid = \"echo-provider\"\nname = \"Echo\"\nversion = \"0.1.0\"\n\
             description = \"streams from memory\"\napi_version = \"{}\"\n\
             capabilities = [\"provider\"]\n\n[build]\nbinary = \"bin/echo-provider\"\n",
            harness_core::api::API_VERSION
        ),
    )
    .unwrap();
    std::fs::copy(binary, dir.join("bin/echo-provider")).unwrap();
    std::fs::set_permissions(
        dir.join("bin/echo-provider"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    dir
}

fn roots(root: &Path) -> Roots {
    Roots {
        system: root.join("system"),
        user: root.join("user"),
        extra: Vec::new(),
        cache: root.join("cache"),
        config: root.join("config"),
        sdk: root.join("sdk"),
    }
}

#[derive(Default)]
struct Registrar {
    providers: Mutex<Vec<Arc<dyn Provider>>>,
}

impl ExtensionRegistrar for Registrar {
    fn register_provider(&self, provider: Arc<dyn Provider>) -> Result<(), ExtensionError> {
        self.providers.lock().unwrap().push(provider);
        Ok(())
    }

    fn register_frontend(&self, _frontend: Arc<dyn Frontend>) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration("no".to_string()))
    }

    fn register_capability(&self, _capability: Capability) -> Result<(), ExtensionError> {
        Err(ExtensionError::Registration("no".to_string()))
    }
}

impl Registrar {
    fn ids(&self) -> Vec<String> {
        self.providers
            .lock()
            .unwrap()
            .iter()
            .map(|provider| provider.metadata().id.to_string())
            .collect()
    }
}

struct Offline;

#[async_trait]
impl Provider for Offline {
    fn metadata(&self) -> ProviderMetadata {
        ProviderMetadata {
            id: harness_core::api::ProviderId::new("bundled"),
            display_name: "Bundled".to_string(),
            version: "0.1.0".to_string(),
        }
    }

    async fn discover_models(
        &self,
        _cancel: CancellationToken,
    ) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(Vec::new())
    }

    async fn stream(
        &self,
        _request: CompletionRequest,
        _cancel: CancellationToken,
    ) -> Result<ProviderStream, ProviderError> {
        Err(ProviderError::Transport("offline".to_string()))
    }
}

/// The linked-in provider a checkout falls back to.
struct Bundled {
    initialized: Arc<AtomicUsize>,
}

#[async_trait]
impl HarnessExtension for Bundled {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new("bundled", "Bundled", "0.1.0", "the linked-in provider")
            .with_capability(CapabilityKind::Provider)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        self.initialized.fetch_add(1, Ordering::Relaxed);
        context.register_provider(Arc::new(Offline))
    }
}

#[tokio::test]
async fn a_package_is_discovered_prepared_started_and_registered() {
    let Some(binary) = fixture() else { return };
    let root = scratch("start");
    let roots = roots(&root);
    install_package(&roots, &binary);
    let host = ProviderHost::new(
        Arc::new(ExtensionRuntime::load(roots.clone())),
        roots.config.clone(),
        None,
    );
    let registrar = Arc::new(Registrar::default());
    let context = ExtensionContext::new(
        "provider-host",
        ExtensionConfig::default(),
        CancellationToken::new(),
        registrar.clone(),
    );
    host.initialize(&context).await.expect("the host starts");
    assert_eq!(registrar.ids(), vec!["echo-provider"]);
    assert_eq!(host.hosted_ids().await, vec!["echo-provider"]);
    assert!(host.errors().is_empty(), "{:?}", host.errors());
    // The settings directory is the package's working directory, and it is
    // outside both extension roots: creating it inside one would look like a
    // package without a manifest on the next discovery.
    assert!(roots.config.join("extensions.d/echo-provider").is_dir());
    assert!(!roots.user.join("echo-provider").exists());
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn a_reload_discovers_a_package_installed_after_startup() {
    let Some(binary) = fixture() else { return };
    let root = scratch("reload");
    let roots = roots(&root);
    let initialized = Arc::new(AtomicUsize::new(0));
    let host = ProviderHost::new(
        Arc::new(ExtensionRuntime::load(roots.clone())),
        roots.config.clone(),
        Some(Arc::new(Bundled {
            initialized: initialized.clone(),
        })),
    );
    let registrar = Arc::new(Registrar::default());
    let context = ExtensionContext::new(
        "provider-host",
        ExtensionConfig::default(),
        CancellationToken::new(),
        registrar.clone(),
    );
    host.initialize(&context)
        .await
        .expect("the fallback serves");
    assert_eq!(registrar.ids(), vec!["bundled"]);

    // The user installs a provider package while the application is running.
    install_package(&roots, &binary);
    registrar.providers.lock().unwrap().clear();
    host.shutdown().await.unwrap();
    host.initialize(&context)
        .await
        .expect("the package serves after a reload");
    assert_eq!(
        registrar.ids(),
        vec!["echo-provider"],
        "a reload hosts the package and does not register the fallback as well"
    );
    assert_eq!(
        initialized.load(Ordering::Relaxed),
        1,
        "the fallback ran once"
    );
    host.shutdown().await.unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}
