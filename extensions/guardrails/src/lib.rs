//! Guardrails: the security extension.
//!
//! It contributes four things to the harness:
//!
//! * a **tool policy** (`CapabilityKind::Policy`) that the runtime consults for
//!   every tool call, before anything executes — the mandatory gateway;
//! * the **`bash` tool** itself (`CapabilityKind::Tools`): the component that
//!   decides whether a command may run is the component that runs it, and it
//!   applies the kernel boundary the policy computed;
//! * a **`/guardrails` command** to inspect the policy, switch modes and explain
//!   what a command would do;
//! * the **modes** themselves (`CapabilityKind::Modes`): the interface shows the
//!   active one in its footer, cycles them with shift+tab and offers a picker,
//!   without knowing the security policy exists;
//! * an optional **redaction hook** for tool output, which the composition layer
//!   installs through the ordinary `afterToolCall` hook.
//!
//! The extension depends only on `harness-sdk`: it never sees the runtime, never
//! executes anything, and never inspects another session. The execution context
//! (workspace root, session scratch directory) is supplied by the core on every
//! evaluation.
//!
//! # Files
//!
//! ```text
//! <config dir>/guardrails/config.md            user configuration
//! <config dir>/guardrails/modes/*.md           user modes
//! <workspace>/.agents/guardrails/config.md     workspace configuration
//! <workspace>/.agents/guardrails/modes/*.md    workspace modes
//! ```
//!
//! `plan` and `auto` are built in; a file with the same name overrides one, and
//! any other file adds a mode. A configuration file that exists but cannot be read
//! is fatal: the policy then refuses every call instead of running with a policy
//! nobody can see.
//!
//! # Boundary
//!
//! The policy decides; the core enforces the decision; the kernel boundary (when
//! a launcher is available) confines the process. In-process analysis alone is
//! not a sandbox for arbitrary code — the documentation says so in
//! `docs/guardrails.md`, and the `/guardrails` status reports whether the kernel
//! layer is actually active.

#![forbid(unsafe_code)]

pub mod bash;
pub mod command;
pub mod config;
pub mod glob;
pub mod modes;
pub mod paths;
pub mod policy;
pub mod redact;
pub mod rules;
pub mod sandbox;
pub mod shell;

use std::sync::Arc;

use async_trait::async_trait;
use harness_sdk::{
    AfterToolCallHook, CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest,
    HarnessExtension,
};

pub use crate::command::GuardrailsCommand;
pub use crate::config::{Config, SandboxMode, SandboxSettings, SearchPaths};
pub use crate::modes::{Mode, ModeSet};
pub use crate::policy::{Guardrails, GuardrailsSettings, POLICY_ID, Report};
pub use crate::rules::{Decision, Effect, Finding, Rule, RuleSet, RuleSubject, Verdict};
pub use crate::sandbox::{Availability, Sandbox};
pub use crate::shell::{BashConfig, BashTool};

/// Extension id.
pub const EXTENSION_ID: &str = "guardrails";

/// The extension: registers the policy, the `bash` tool and the command.
pub struct GuardrailsExtension {
    guardrails: Arc<Guardrails>,
}

impl std::fmt::Debug for GuardrailsExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GuardrailsExtension")
            .field("guardrails", &self.guardrails)
            .finish()
    }
}

impl GuardrailsExtension {
    /// Builds the extension and loads its configuration.
    #[must_use]
    pub fn new(settings: GuardrailsSettings) -> Arc<Self> {
        Arc::new(Self {
            guardrails: Arc::new(Guardrails::load(settings)),
        })
    }

    /// The shared policy state, for the composition layer's own wiring
    /// (`/guardrails` is registered by the extension itself).
    #[must_use]
    pub fn guardrails(&self) -> &Arc<Guardrails> {
        &self.guardrails
    }

    /// The redaction hook, when the composition layer wants output scrubbed.
    ///
    /// It reads the configuration on every result, so `redact: false` and
    /// `/reload` take effect without restarting.
    #[must_use]
    pub fn redaction_hook(&self) -> Arc<dyn AfterToolCallHook> {
        let guardrails = self.guardrails.clone();
        Arc::new(redact::RedactionHook::new(Arc::new(move || {
            guardrails.redaction_enabled()
        })))
    }
}

/// The security modes, as the generic mode contract sees them.
///
/// The extension keeps owning what a mode *means*; this adapter only says which
/// modes exist, which one is active and how to switch, which is all a frontend
/// needs to render `Mode: plan` and a picker.
pub struct SecurityModes {
    guardrails: Arc<Guardrails>,
}

impl SecurityModes {
    /// Exposes one policy's modes.
    #[must_use]
    pub fn new(guardrails: Arc<Guardrails>) -> Self {
        Self { guardrails }
    }
}

impl std::fmt::Debug for SecurityModes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecurityModes")
            .field("active", &self.guardrails.mode_name())
            .finish_non_exhaustive()
    }
}

impl harness_sdk::ModeSwitcher for SecurityModes {
    fn id(&self) -> &'static str {
        "guardrails"
    }

    fn modes(&self) -> Vec<harness_sdk::ModeInfo> {
        self.guardrails
            .report()
            .modes
            .iter()
            .map(mode_info)
            .collect()
    }

    fn active(&self) -> Option<harness_sdk::ModeInfo> {
        self.guardrails.report().mode.as_ref().map(mode_info)
    }

    fn switch(&self, id: &str) -> Result<harness_sdk::ModeInfo, harness_sdk::HarnessError> {
        self.guardrails
            .switch_mode(id)
            .map_err(|error| harness_sdk::HarnessError::Message(format!("guardrails: {error}")))?;
        self.active().ok_or_else(|| {
            harness_sdk::HarnessError::Message(format!(
                "guardrails: `{id}` was applied but no mode is active"
            ))
        })
    }
}

fn mode_info(mode: &crate::modes::Mode) -> harness_sdk::ModeInfo {
    harness_sdk::ModeInfo::new(mode.name.clone(), mode.title.clone())
        .described(mode.description.clone())
}

#[async_trait]
impl HarnessExtension for GuardrailsExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(
            EXTENSION_ID,
            "Guardrails",
            env!("CARGO_PKG_VERSION"),
            "The mandatory tool-call policy and the `bash` tool it governs: security \
             modes, allow/ask/deny rules, Bash analysis, a sensitive-file floor and \
             an optional OS-level sandbox.",
        )
        .with_capability(CapabilityKind::Policy)
        .with_capability(CapabilityKind::Tools)
        .with_capability(CapabilityKind::Commands)
        .with_capability(CapabilityKind::Modes)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        // A reload re-runs this on the same instance: re-read the files and clear
        // the session grants so nothing approved under the old policy survives.
        self.guardrails.reload();
        let report = self.guardrails.report();
        tracing::info!(
            mode = %report.mode.as_ref().map_or("none", |mode| mode.name.as_str()),
            sandbox = %report.sandbox,
            error = report.error.as_deref().unwrap_or("none"),
            "guardrails initialized"
        );
        context.register_policy(self.guardrails.clone())?;
        context.register_tool(Arc::new(BashTool::new(BashConfig::from_env())))?;
        context.register_command(Arc::new(GuardrailsCommand::new(self.guardrails.clone())))?;
        context.register_modes(Arc::new(SecurityModes::new(self.guardrails.clone())))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_sdk::{Capability, ExtensionConfig, ExtensionRegistrar, Tool, ToolPolicy};
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct Recorder {
        policies: Mutex<Vec<Arc<dyn ToolPolicy>>>,
        tools: Mutex<Vec<Arc<dyn Tool>>>,
        commands: Mutex<Vec<Arc<dyn harness_sdk::Command>>>,
        modes: Mutex<Vec<Arc<dyn harness_sdk::ModeSwitcher>>>,
    }

    impl ExtensionRegistrar for Recorder {
        fn register_provider(
            &self,
            _provider: Arc<dyn harness_sdk::Provider>,
        ) -> Result<(), ExtensionError> {
            panic!("guardrails registers no provider")
        }

        fn register_frontend(
            &self,
            _frontend: Arc<dyn harness_sdk::Frontend>,
        ) -> Result<(), ExtensionError> {
            panic!("guardrails registers no frontend")
        }

        fn register_tool(&self, tool: Arc<dyn Tool>) -> Result<(), ExtensionError> {
            self.tools.lock().expect("lock").push(tool);
            Ok(())
        }

        fn register_policy(&self, policy: Arc<dyn ToolPolicy>) -> Result<(), ExtensionError> {
            self.policies.lock().expect("lock").push(policy);
            Ok(())
        }

        fn register_command(
            &self,
            command: Arc<dyn harness_sdk::Command>,
        ) -> Result<(), ExtensionError> {
            self.commands.lock().expect("lock").push(command);
            Ok(())
        }

        fn register_modes(
            &self,
            modes: Arc<dyn harness_sdk::ModeSwitcher>,
        ) -> Result<(), ExtensionError> {
            self.modes.lock().expect("lock").push(modes);
            Ok(())
        }

        fn register_capability(&self, capability: Capability) -> Result<(), ExtensionError> {
            match capability {
                Capability::Policy(policy) => self.register_policy(policy),
                Capability::Tool(tool) => self.register_tool(tool),
                Capability::Command(command) => self.register_command(command),
                Capability::Modes(modes) => self.register_modes(modes),
                other => panic!("unexpected capability: {other:?}"),
            }
        }
    }

    fn extension(dir: &std::path::Path) -> Arc<GuardrailsExtension> {
        std::fs::create_dir_all(dir.join("workspace")).expect("workspace");
        GuardrailsExtension::new(GuardrailsSettings {
            search: SearchPaths {
                config_dir: dir.join("config"),
                working_dir: dir.join("workspace"),
            },
            mode: None,
            home: None,
        })
    }

    #[test]
    fn the_manifest_declares_policy_tools_and_commands() {
        let dir = std::env::temp_dir().join(format!("guardrails-ext-{}", std::process::id()));
        let manifest = extension(&dir).manifest();
        assert_eq!(manifest.id, EXTENSION_ID);
        assert!(manifest.capabilities.contains(&CapabilityKind::Policy));
        assert!(manifest.capabilities.contains(&CapabilityKind::Tools));
        assert!(manifest.capabilities.contains(&CapabilityKind::Commands));
        assert!(manifest.capabilities.contains(&CapabilityKind::Modes));
    }

    #[tokio::test]
    async fn initialize_registers_one_policy_one_tool_and_one_command() {
        let dir = std::env::temp_dir().join(format!("guardrails-init-{}", std::process::id()));
        let extension = extension(&dir);
        let registrar = Arc::new(Recorder::default());
        let context = ExtensionContext::new(
            EXTENSION_ID,
            ExtensionConfig::default(),
            CancellationToken::new(),
            registrar.clone(),
        );
        extension.initialize(&context).await.expect("initialize");
        {
            let policies = registrar.policies.lock().expect("lock");
            assert_eq!(policies.len(), 1);
            assert_eq!(policies[0].id(), POLICY_ID);
        }
        {
            let tools = registrar.tools.lock().expect("lock");
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].descriptor().name, "bash");
        }
        {
            let modes = registrar.modes.lock().expect("lock");
            assert_eq!(modes.len(), 1);
            assert_eq!(modes[0].id(), "guardrails");
            assert!(
                modes[0].modes().iter().any(|mode| mode.id == "plan"),
                "the built-in modes are on offer"
            );
            assert_eq!(
                modes[0].active().map(|mode| mode.id),
                Some("auto".to_string()),
                "the built-in default is active"
            );
            assert_eq!(
                modes[0].switch("plan").expect("switch").id,
                "plan",
                "switching through the contract works"
            );
            assert!(modes[0].switch("nope").is_err(), "an unknown mode refuses");
            modes[0].switch("auto").expect("back to auto");
        }
        {
            let commands = registrar.commands.lock().expect("lock");
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0].descriptor().name, "guardrails");
        }
        // A reload releases the capabilities first (the host does that), then
        // re-initializes: the registration set is the same, not doubled.
        registrar.policies.lock().expect("lock").clear();
        registrar.tools.lock().expect("lock").clear();
        registrar.commands.lock().expect("lock").clear();
        extension.initialize(&context).await.expect("reload");
        assert_eq!(registrar.policies.lock().expect("lock").len(), 1);
        assert_eq!(registrar.tools.lock().expect("lock").len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}
