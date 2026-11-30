//! Bash tool extension.
//!
//! This crate is the reference example of the *tool* capability: it depends only
//! on `harness-api`, registers one [`Tool`](harness_api::Tool) during
//! `initialize`, and the agent loop never learns where that tool came from. A
//! second extension can follow the same shape to contribute `web_search`,
//! `ask_user`, `write_plan`, or anything else — no core change required, and the
//! tool name is what the model sees.

#![forbid(unsafe_code)]

pub mod bash;

use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{
    CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest, HarnessExtension,
};

use crate::bash::{BashConfig, BashTool};

/// Extension id.
pub const EXTENSION_ID: &str = "tool-bash";

/// The extension: registers the `bash` tool.
#[derive(Debug)]
pub struct BashToolsExtension {
    config: BashConfig,
}

impl BashToolsExtension {
    /// Builds the extension from the process environment.
    #[must_use]
    pub fn from_env() -> Arc<Self> {
        Arc::new(Self {
            config: BashConfig::from_env(),
        })
    }

    /// Builds the extension with an explicit configuration.
    #[must_use]
    pub fn new(config: BashConfig) -> Arc<Self> {
        Arc::new(Self { config })
    }

    /// The configuration in use.
    #[must_use]
    pub fn config(&self) -> &BashConfig {
        &self.config
    }
}

#[async_trait]
impl HarnessExtension for BashToolsExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(
            EXTENSION_ID,
            "Bash tools",
            env!("CARGO_PKG_VERSION"),
            "A shell the model can run commands in: one command per call, bounded \
             output, kill on timeout or abort.",
        )
        .with_capability(CapabilityKind::Tools)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        let tool = BashTool::new(self.config.clone());
        tracing::info!(
            shell = %self.config.shell,
            timeout_s = self.config.timeout.as_secs(),
            max_output_bytes = self.config.max_output_bytes,
            "registering the bash tool"
        );
        context.register_tool(Arc::new(tool))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use harness_api::{
        Capability, CapabilityKind, ExtensionConfig, ExtensionRegistrar, Tool, ToolDescriptor,
    };
    use tokio_util::sync::CancellationToken;

    use super::*;

    /// A registrar that records what the extension registered, so the extension
    /// can be tested through the public contract without a runtime.
    #[derive(Default)]
    struct Recorder {
        tools: Mutex<Vec<Arc<dyn Tool>>>,
    }

    impl ExtensionRegistrar for Recorder {
        fn register_provider(
            &self,
            _provider: Arc<dyn harness_api::Provider>,
        ) -> Result<(), ExtensionError> {
            panic!("this extension registers no provider")
        }

        fn register_frontend(
            &self,
            _frontend: Arc<dyn harness_api::Frontend>,
        ) -> Result<(), ExtensionError> {
            panic!("this extension registers no frontend")
        }

        fn register_tool(&self, tool: Arc<dyn Tool>) -> Result<(), ExtensionError> {
            self.tools.lock().expect("lock").push(tool);
            Ok(())
        }

        fn register_capability(&self, capability: Capability) -> Result<(), ExtensionError> {
            match capability {
                Capability::Tool(tool) => self.register_tool(tool),
                other => panic!("unexpected capability: {other:?}"),
            }
        }
    }

    async fn initialize_into(extension: &BashToolsExtension, registrar: &Arc<Recorder>) {
        let context = ExtensionContext::new(
            EXTENSION_ID,
            ExtensionConfig::new(BTreeMap::new()),
            CancellationToken::new(),
            registrar.clone(),
        );
        extension.initialize(&context).await.expect("initialize");
    }

    #[test]
    fn the_manifest_declares_the_tools_capability() {
        let manifest = BashToolsExtension::from_env().manifest();
        assert_eq!(manifest.id, EXTENSION_ID);
        assert_eq!(manifest.capabilities, vec![CapabilityKind::Tools]);
        assert!(manifest.description.contains("shell"));
    }

    #[tokio::test]
    async fn initialization_registers_exactly_one_bash_tool() {
        let registrar = Arc::new(Recorder::default());
        initialize_into(&BashToolsExtension::from_env(), &registrar).await;

        let tools = registrar.tools.lock().expect("lock").clone();
        assert_eq!(tools.len(), 1);
        let descriptor = tools[0].descriptor();
        assert_eq!(descriptor.name, "bash");
        assert_eq!(
            descriptor.parameters["properties"]["command"]["type"],
            "string"
        );
    }

    #[tokio::test]
    async fn the_configuration_reaches_the_tool() {
        let registrar = Arc::new(Recorder::default());
        let extension = BashToolsExtension::new(BashConfig {
            shell: "/bin/sh".into(),
            max_output_bytes: 1234,
            ..BashConfig::default()
        });
        initialize_into(&extension, &registrar).await;

        let tools = registrar.tools.lock().expect("lock").clone();
        assert!(tools[0].descriptor().description.contains("/bin/sh"));
        assert!(tools[0].descriptor().description.contains("1234"));
    }

    #[test]
    fn the_descriptor_is_stable_across_runs() {
        let descriptor: ToolDescriptor = BashTool::from_env().descriptor();
        assert_eq!(descriptor.name, "bash");
        assert!(descriptor.label.len() <= 16, "the label fits a footer");
    }
}
