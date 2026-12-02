//! Extension host: discovery, lifecycle, registration and cleanup.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use harness_api::{
    Capability, ExtensionConfig, ExtensionContext, ExtensionError, ExtensionEvent,
    ExtensionManifest, ExtensionRegistrar, ExtensionStage, ExtensionState, Frontend,
    FrontendManifest, HarnessEvent, HarnessExtension, Provider, Tool,
};
use tokio_util::sync::CancellationToken;

use crate::event_bus::EventBus;
use crate::registry::ProviderRegistry;

/// One announced extension, before and after initialization.
struct Entry {
    extension: Arc<dyn HarnessExtension>,
    manifest: ExtensionManifest,
}

impl std::fmt::Debug for Entry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Entry")
            .field("id", &self.manifest.id)
            .finish_non_exhaustive()
    }
}

/// A capability an extension registered, kept for rollback and event detail.
struct CapabilityRecord {
    extension_id: String,
    capability: Capability,
}

/// The sink extensions register through. One extension initializes at a time,
/// so a single "current extension" slot attributes every registration.
pub struct Registrar {
    registry: Arc<ProviderRegistry>,
    frontends: Mutex<Vec<Arc<dyn Frontend>>>,
    tools: Mutex<Vec<Arc<dyn Tool>>>,
    skill_providers: Mutex<Vec<Arc<dyn harness_api::SkillProvider>>>,
    commands: Mutex<Vec<Arc<dyn harness_api::Command>>>,
    policies: Mutex<Vec<Arc<dyn harness_api::ToolPolicy>>>,
    modes: Mutex<Vec<Arc<dyn harness_api::ModeSwitcher>>>,
    capabilities: Mutex<Vec<CapabilityRecord>>,
    active: Mutex<Option<String>>,
}

impl std::fmt::Debug for Registrar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registrar")
            .field("active", &self.active.lock().ok().and_then(|g| g.clone()))
            .finish_non_exhaustive()
    }
}

impl Registrar {
    /// Creates a registrar over the given provider registry.
    #[must_use]
    pub fn new(registry: Arc<ProviderRegistry>) -> Self {
        Self {
            registry,
            frontends: Mutex::new(Vec::new()),
            tools: Mutex::new(Vec::new()),
            skill_providers: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            policies: Mutex::new(Vec::new()),
            modes: Mutex::new(Vec::new()),
            capabilities: Mutex::new(Vec::new()),
            active: Mutex::new(None),
        }
    }

    fn set_active(&self, extension_id: Option<String>) {
        *self.lock_active() = extension_id;
    }

    fn current(&self) -> Result<String, ExtensionError> {
        self.lock_active().clone().ok_or_else(|| {
            ExtensionError::Registration(
                "capability registered outside extension initialization".into(),
            )
        })
    }

    fn record(&self, extension_id: String, capability: Capability) {
        self.lock_capabilities().push(CapabilityRecord {
            extension_id,
            capability,
        });
    }

    /// Removes every capability registered by `extension_id`, returning the ones
    /// that were registered so the host can announce the rollback.
    pub fn rollback(&self, extension_id: &str) -> Vec<Capability> {
        let mut capabilities = self.lock_capabilities();
        let mut kept = Vec::with_capacity(capabilities.len());
        let mut removed = Vec::new();
        for record in capabilities.drain(..) {
            if record.extension_id == extension_id {
                removed.push(record.capability);
            } else {
                kept.push(record);
            }
        }
        *capabilities = kept;
        for capability in &removed {
            match capability {
                Capability::Provider(provider) => {
                    self.registry.unregister(provider.metadata().id.as_str());
                }
                Capability::Frontend(frontend) => {
                    let id = frontend.manifest().id;
                    self.lock_frontends()
                        .retain(|existing| existing.manifest().id != id);
                }
                Capability::Tool(tool) => {
                    let name = tool.descriptor().name;
                    self.lock_tools()
                        .retain(|existing| existing.descriptor().name != name);
                }
                Capability::Skill(provider) => {
                    let id = provider.id();
                    self.lock_skill_providers()
                        .retain(|existing| existing.id() != id);
                }
                Capability::Command(command) => {
                    let name = command.descriptor().name;
                    self.lock_commands()
                        .retain(|existing| existing.descriptor().name != name);
                }
                Capability::Policy(policy) => {
                    let id = policy.id().to_string();
                    self.lock_policies().retain(|existing| existing.id() != id);
                }
                Capability::Modes(modes) => {
                    let id = modes.id().to_string();
                    self.lock_modes().retain(|existing| existing.id() != id);
                }
                _ => {}
            }
        }
        removed
    }

    /// Every registered frontend, in registration order.
    #[must_use]
    pub fn frontends(&self) -> Vec<Arc<dyn Frontend>> {
        self.lock_frontends().clone()
    }

    /// Every registered tool, in registration order.
    #[must_use]
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.lock_tools().clone()
    }

    /// Every registered skill provider, in registration order.
    #[must_use]
    pub fn skill_providers(&self) -> Vec<Arc<dyn harness_api::SkillProvider>> {
        self.lock_skill_providers().clone()
    }

    /// Every registered command, in registration order.
    #[must_use]
    pub fn commands(&self) -> Vec<Arc<dyn harness_api::Command>> {
        self.lock_commands().clone()
    }

    /// Every registered tool policy, in registration order.
    #[must_use]
    pub fn policies(&self) -> Vec<Arc<dyn harness_api::ToolPolicy>> {
        self.lock_policies().clone()
    }

    /// Every registered source of modes, in registration order.
    #[must_use]
    pub fn modes(&self) -> Vec<Arc<dyn harness_api::ModeSwitcher>> {
        self.lock_modes().clone()
    }

    /// Every mode on offer, in registration order.
    ///
    /// Two providers offering the same id is a misconfiguration, not a merge: the
    /// first one wins and the duplicate is skipped, so a switch by id is
    /// unambiguous.
    #[must_use]
    pub fn mode_list(&self) -> Vec<harness_api::ModeInfo> {
        let mut seen = std::collections::BTreeSet::new();
        let mut modes = Vec::new();
        for provider in self.modes() {
            for mode in provider.modes() {
                if seen.insert(mode.id.clone()) {
                    modes.push(mode);
                }
            }
        }
        modes
    }

    /// The mode currently in effect, from the first provider that reports one.
    #[must_use]
    pub fn active_mode(&self) -> Option<harness_api::ModeInfo> {
        self.modes().iter().find_map(|provider| provider.active())
    }

    /// Switches to a mode by id, through the provider that offers it.
    ///
    /// # Errors
    ///
    /// Fails when no provider offers the id, or the provider refuses the switch.
    pub fn set_mode(&self, id: &str) -> Result<harness_api::ModeInfo, harness_api::HarnessError> {
        for provider in self.modes() {
            if provider.modes().iter().any(|mode| mode.id == id) {
                return provider.switch(id);
            }
        }
        Err(harness_api::HarnessError::Message(format!(
            "unknown mode `{id}` (available: {})",
            self.mode_list()
                .iter()
                .map(|mode| mode.id.clone())
                .collect::<Vec<_>>()
                .join(", ")
        )))
    }

    /// Registers a command the harness itself provides, attributed to no
    /// extension.
    pub fn register_builtin_command(&self, command: Arc<dyn harness_api::Command>) {
        self.lock_commands().push(command);
    }

    /// Capabilities registered by one extension.
    #[must_use]
    pub fn capabilities_of(&self, extension_id: &str) -> Vec<Capability> {
        self.lock_capabilities()
            .iter()
            .filter(|record| record.extension_id == extension_id)
            .map(|record| record.capability.clone())
            .collect()
    }

    fn lock_active(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_frontends(&self) -> std::sync::MutexGuard<'_, Vec<Arc<dyn Frontend>>> {
        self.frontends
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_tools(&self) -> std::sync::MutexGuard<'_, Vec<Arc<dyn Tool>>> {
        self.tools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_skill_providers(
        &self,
    ) -> std::sync::MutexGuard<'_, Vec<Arc<dyn harness_api::SkillProvider>>> {
        self.skill_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_commands(&self) -> std::sync::MutexGuard<'_, Vec<Arc<dyn harness_api::Command>>> {
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_policies(&self) -> std::sync::MutexGuard<'_, Vec<Arc<dyn harness_api::ToolPolicy>>> {
        self.policies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_modes(&self) -> std::sync::MutexGuard<'_, Vec<Arc<dyn harness_api::ModeSwitcher>>> {
        self.modes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_capabilities(&self) -> std::sync::MutexGuard<'_, Vec<CapabilityRecord>> {
        self.capabilities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl ExtensionRegistrar for Registrar {
    fn register_provider(&self, provider: Arc<dyn Provider>) -> Result<(), ExtensionError> {
        let extension_id = self.current()?;
        self.registry.register(provider.clone())?;
        self.record(extension_id, Capability::Provider(provider));
        Ok(())
    }

    fn register_frontend(&self, frontend: Arc<dyn Frontend>) -> Result<(), ExtensionError> {
        let extension_id = self.current()?;
        let manifest = frontend.manifest();
        if self
            .lock_frontends()
            .iter()
            .any(|existing| existing.manifest().id == manifest.id)
        {
            return Err(ExtensionError::DuplicateFrontend { id: manifest.id });
        }
        self.lock_frontends().push(frontend.clone());
        self.record(extension_id, Capability::Frontend(frontend));
        Ok(())
    }

    fn register_tool(&self, tool: Arc<dyn Tool>) -> Result<(), ExtensionError> {
        let extension_id = self.current()?;
        let name = tool.descriptor().name;
        if name.trim().is_empty() {
            return Err(ExtensionError::InvalidManifest(
                "a tool needs a non-empty name".into(),
            ));
        }
        if self
            .lock_tools()
            .iter()
            .any(|existing| existing.descriptor().name == name)
        {
            return Err(ExtensionError::DuplicateTool { name });
        }
        self.lock_tools().push(tool.clone());
        self.record(extension_id, Capability::Tool(tool));
        Ok(())
    }

    fn register_skill_provider(
        &self,
        provider: Arc<dyn harness_api::SkillProvider>,
    ) -> Result<(), ExtensionError> {
        let extension_id = self.current()?;
        let id = provider.id();
        if self
            .lock_skill_providers()
            .iter()
            .any(|existing| existing.id() == id)
        {
            return Err(ExtensionError::Registration(format!(
                "duplicate skill provider id: {id}"
            )));
        }
        self.lock_skill_providers().push(provider.clone());
        self.record(extension_id, Capability::Skill(provider));
        Ok(())
    }

    fn register_command(
        &self,
        command: Arc<dyn harness_api::Command>,
    ) -> Result<(), ExtensionError> {
        let extension_id = self.current()?;
        let descriptor = command.descriptor();
        if descriptor.name.trim().is_empty() {
            return Err(ExtensionError::InvalidManifest(
                "a command needs a non-empty name".into(),
            ));
        }
        let mut names: Vec<String> = self
            .lock_commands()
            .iter()
            .flat_map(|existing| {
                let descriptor = existing.descriptor();
                std::iter::once(descriptor.name).chain(descriptor.aliases)
            })
            .collect();
        for incoming in std::iter::once(descriptor.name.clone()).chain(descriptor.aliases) {
            if names.contains(&incoming) {
                return Err(ExtensionError::DuplicateCommand { name: incoming });
            }
            names.push(incoming);
        }
        self.lock_commands().push(command.clone());
        self.record(extension_id, Capability::Command(command));
        Ok(())
    }

    fn register_policy(
        &self,
        policy: Arc<dyn harness_api::ToolPolicy>,
    ) -> Result<(), ExtensionError> {
        let extension_id = self.current()?;
        let id = policy.id().to_string();
        if id.trim().is_empty() {
            return Err(ExtensionError::InvalidManifest(
                "a policy needs a non-empty id".into(),
            ));
        }
        if self
            .lock_policies()
            .iter()
            .any(|existing| existing.id() == id)
        {
            return Err(ExtensionError::Registration(format!(
                "duplicate policy id: {id}"
            )));
        }
        self.lock_policies().push(policy.clone());
        self.record(extension_id, Capability::Policy(policy));
        Ok(())
    }

    fn register_modes(
        &self,
        modes: std::sync::Arc<dyn harness_api::ModeSwitcher>,
    ) -> Result<(), ExtensionError> {
        let extension_id = self.current()?;
        let id = modes.id().to_string();
        if id.trim().is_empty() {
            return Err(ExtensionError::InvalidManifest(
                "a mode provider needs a non-empty id".into(),
            ));
        }
        if self.lock_modes().iter().any(|existing| existing.id() == id) {
            return Err(ExtensionError::Registration(format!(
                "duplicate mode provider id: {id}"
            )));
        }
        self.lock_modes().push(modes.clone());
        self.record(extension_id, Capability::Modes(modes));
        Ok(())
    }

    fn register_capability(&self, capability: Capability) -> Result<(), ExtensionError> {
        match capability {
            Capability::Provider(provider) => self.register_provider(provider),
            Capability::Frontend(frontend) => self.register_frontend(frontend),
            Capability::Tool(tool) => self.register_tool(tool),
            Capability::Skill(provider) => self.register_skill_provider(provider),
            Capability::Command(command) => self.register_command(command),
            Capability::Policy(policy) => self.register_policy(policy),
            Capability::Modes(modes) => self.register_modes(modes),
            other => Err(ExtensionError::Registration(format!(
                "capability kind `{}` is not supported yet",
                other.kind()
            ))),
        }
    }
}

/// Owns extension lifecycle and the capability registry.
#[derive(Debug)]
pub struct ExtensionHost {
    entries: Mutex<Vec<Entry>>,
    states: Mutex<Vec<ExtensionState>>,
    registrar: Arc<Registrar>,
    registry: Arc<ProviderRegistry>,
    bus: Arc<EventBus>,
    cancel: CancellationToken,
    configs: BTreeMap<String, ExtensionConfig>,
}

impl ExtensionHost {
    /// Creates a host. Initialization happens in [`ExtensionHost::start`].
    #[must_use]
    pub fn new(
        extensions: Vec<Arc<dyn HarnessExtension>>,
        registry: Arc<ProviderRegistry>,
        registrar: Arc<Registrar>,
        bus: Arc<EventBus>,
        cancel: CancellationToken,
        configs: BTreeMap<String, ExtensionConfig>,
    ) -> Self {
        let entries = extensions
            .into_iter()
            .map(|extension| Entry {
                manifest: extension.manifest(),
                extension,
            })
            .collect::<Vec<_>>();
        let states = entries
            .iter()
            .map(|entry| ExtensionState {
                id: entry.manifest.id.clone(),
                name: entry.manifest.name.clone(),
                version: entry.manifest.version.clone(),
                stage: ExtensionStage::Discovered,
                error: None,
            })
            .collect::<Vec<_>>();
        Self {
            entries: Mutex::new(entries),
            states: Mutex::new(states),
            registrar,
            registry,
            bus,
            cancel,
            configs,
        }
    }

    /// Lifecycle states, in registration order.
    #[must_use]
    pub fn states(&self) -> Vec<ExtensionState> {
        self.lock_states().clone()
    }

    /// Every tool registered by a live extension.
    #[must_use]
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.registrar.tools()
    }

    /// Every command registered by a live extension.
    #[must_use]
    pub fn commands(&self) -> Vec<Arc<dyn harness_api::Command>> {
        self.registrar.commands()
    }

    /// The registrar extensions registered through.
    #[must_use]
    pub fn registrar(&self) -> &Arc<Registrar> {
        &self.registrar
    }

    /// The provider registry the harness reads models from.
    #[must_use]
    pub fn registry(&self) -> &Arc<ProviderRegistry> {
        &self.registry
    }

    /// Runs discovery, loading, initialization and registration, in order.
    ///
    /// A failing extension is marked `Failed`, its registrations are rolled
    /// back, and the remaining extensions still initialize. Duplicate ids are
    /// rejected before initialization.
    pub async fn start(self: &Arc<Self>) {
        let entries = std::mem::take(&mut *self.lock_entries());
        let mut seen: Vec<String> = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            let id = entry.manifest.id.clone();
            self.transition(index, ExtensionStage::Discovered, None)
                .await;
            self.transition(index, ExtensionStage::Loading, None).await;

            if seen.contains(&id) {
                self.fail(index, ExtensionError::DuplicateId { id }).await;
                continue;
            }
            seen.push(id.clone());
            if let Err(error) = validate_manifest(&entry.manifest) {
                self.fail(index, error).await;
                continue;
            }

            self.transition(index, ExtensionStage::Initializing, None)
                .await;
            let context = ExtensionContext::new(
                id.clone(),
                self.configs.get(&id).cloned().unwrap_or_default(),
                self.cancel.clone(),
                self.registrar.clone(),
            );
            self.registrar.set_active(Some(id.clone()));
            let result = entry.extension.initialize(&context).await;
            self.registrar.set_active(None);

            match result {
                Ok(()) => {
                    self.announce_capabilities(index, &id).await;
                    self.transition(index, ExtensionStage::Registered, None)
                        .await;
                    self.transition(index, ExtensionStage::Active, None).await;
                }
                Err(error) => {
                    for capability in self.registrar.rollback(&id) {
                        self.announce_rollback(index, &id, &capability).await;
                    }
                    self.fail(index, error).await;
                }
            }
        }
        *self.lock_entries() = entries;
    }

    /// Re-runs the whole lifecycle: shutdown, release capabilities, initialize
    /// again.
    ///
    /// Capabilities are released first, otherwise re-initialization would trip
    /// over its own provider and frontend ids. The extension list itself is
    /// unchanged: reloading re-runs `initialize`, it does not re-import code.
    pub async fn reload(self: &Arc<Self>) {
        self.shutdown().await;
        for state in self.states() {
            let released = self.registrar.rollback(&state.id);
            tracing::debug!(
                extension = %state.id,
                capabilities = released.len(),
                "released capabilities before reload"
            );
        }
        self.start().await;
    }

    /// Shuts extensions down in reverse registration order.
    pub async fn shutdown(self: &Arc<Self>) {
        let entries = std::mem::take(&mut *self.lock_entries());
        for index in (0..entries.len()).rev() {
            let usable = self
                .lock_states()
                .get(index)
                .is_some_and(|state| state.stage.is_usable());
            if !usable {
                continue;
            }
            let entry = &entries[index];
            self.transition(index, ExtensionStage::ShuttingDown, None)
                .await;
            match entry.extension.shutdown().await {
                Ok(()) => {
                    self.transition(index, ExtensionStage::Unloaded, None).await;
                }
                Err(error) => self.fail(index, error).await,
            }
        }
        *self.lock_entries() = entries;
    }

    /// Stage of one extension.
    #[must_use]
    pub fn stage_of(&self, extension_id: &str) -> Option<ExtensionStage> {
        self.lock_states()
            .iter()
            .find(|state| state.id == extension_id)
            .map(|state| state.stage)
    }

    async fn transition(&self, index: usize, stage: ExtensionStage, detail: Option<String>) {
        let (extension_id, detail) = {
            let mut states = self.lock_states();
            let Some(entry_state) = states.get_mut(index) else {
                return;
            };
            if stage == ExtensionStage::Failed {
                entry_state.error.clone_from(&detail);
            }
            entry_state.stage = stage;
            (entry_state.id.clone(), detail)
        };
        self.bus
            .emit(HarnessEvent::Extension(ExtensionEvent {
                extension_id,
                kind: stage.event_kind(),
                stage,
                detail,
            }))
            .await;
    }

    async fn fail(&self, index: usize, error: ExtensionError) {
        self.transition(index, ExtensionStage::Failed, Some(error.to_string()))
            .await;
    }

    async fn announce_capabilities(&self, index: usize, extension_id: &str) {
        for capability in self.registrar.capabilities_of(extension_id) {
            let detail = capability_detail(&capability, false);
            self.emit_capability(index, extension_id, detail).await;
        }
    }

    async fn announce_rollback(&self, index: usize, extension_id: &str, capability: &Capability) {
        let detail = capability_detail(capability, true);
        self.emit_capability(index, extension_id, detail).await;
    }

    async fn emit_capability(&self, index: usize, extension_id: &str, detail: String) {
        let stage = self
            .lock_states()
            .get(index)
            .map_or(ExtensionStage::Initializing, |state| state.stage);
        self.bus
            .emit(HarnessEvent::Extension(ExtensionEvent {
                extension_id: extension_id.to_string(),
                kind: harness_api::ExtensionEventKind::CapabilityRegistered,
                stage,
                detail: Some(detail),
            }))
            .await;
    }

    fn lock_entries(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_states(&self) -> std::sync::MutexGuard<'_, Vec<ExtensionState>> {
        self.states
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn capability_detail(capability: &Capability, rollback: bool) -> String {
    let prefix = if rollback { "rollback:" } else { "" };
    match capability {
        Capability::Provider(provider) => {
            format!("{prefix}provider:{}", provider.metadata().id)
        }
        Capability::Frontend(frontend) => {
            let FrontendManifest { id, .. } = frontend.manifest();
            format!("{prefix}frontend:{id}")
        }
        Capability::Skill(provider) => format!("{prefix}skills:{}", provider.id()),
        Capability::Command(command) => format!("{prefix}command:{}", command.descriptor().name),
        Capability::Policy(policy) => format!("{prefix}policy:{}", policy.id()),
        Capability::Modes(modes) => format!("{prefix}modes:{}", modes.id()),
        _ => format!("{prefix}unsupported:{}", capability.kind()),
    }
}

fn validate_manifest(manifest: &ExtensionManifest) -> Result<(), ExtensionError> {
    if manifest.id.trim().is_empty() {
        return Err(ExtensionError::InvalidManifest(
            "extension id must not be empty".into(),
        ));
    }
    if !manifest
        .id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
    {
        return Err(ExtensionError::InvalidManifest(format!(
            "extension id `{}` must be lowercase alphanumeric with `-`, `_` or `.`",
            manifest.id
        )));
    }
    if manifest.version.trim().is_empty() {
        return Err(ExtensionError::InvalidManifest(
            "extension version must not be empty".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{FrontendApi, FrontendError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestExt {
        id: &'static str,
        fail: bool,
        order: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl HarnessExtension for TestExt {
        fn manifest(&self) -> ExtensionManifest {
            ExtensionManifest::new(self.id, self.id, "0.1.0", "test extension")
        }

        async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
            self.order
                .lock()
                .unwrap()
                .push(format!("init:{}", context.extension_id));
            if self.fail {
                return Err(ExtensionError::initialize("boom"));
            }
            Ok(())
        }

        async fn shutdown(&self) -> Result<(), ExtensionError> {
            self.order
                .lock()
                .unwrap()
                .push(format!("shutdown:{}", self.id));
            Ok(())
        }
    }

    struct TestFrontend;

    #[async_trait::async_trait]
    impl Frontend for TestFrontend {
        fn manifest(&self) -> FrontendManifest {
            FrontendManifest {
                id: "test-frontend".into(),
                name: "Test".into(),
                interactions: Vec::new(),
            }
        }

        async fn run(
            &self,
            _api: Arc<dyn FrontendApi>,
            _cancel: CancellationToken,
        ) -> Result<(), FrontendError> {
            Ok(())
        }
    }

    fn build(
        extensions: Vec<Arc<dyn HarnessExtension>>,
    ) -> (Arc<ExtensionHost>, Arc<EventBus>, Arc<Registrar>) {
        let bus = Arc::new(EventBus::new(64));
        let registry = Arc::new(ProviderRegistry::new());
        let registrar = Arc::new(Registrar::new(registry.clone()));
        let host = Arc::new(ExtensionHost::new(
            extensions,
            registry,
            registrar.clone(),
            bus.clone(),
            CancellationToken::new(),
            BTreeMap::new(),
        ));
        (host, bus, registrar)
    }

    /// A mode provider that keeps its choice in memory.
    struct TestModes {
        active: Mutex<Option<String>>,
    }

    impl harness_api::ModeSwitcher for TestModes {
        fn id(&self) -> &'static str {
            "test-modes"
        }

        fn modes(&self) -> Vec<harness_api::ModeInfo> {
            vec![
                harness_api::ModeInfo::new("strict", "Strict").described("nothing passes"),
                harness_api::ModeInfo::new("loose", "Loose").described("everything passes"),
            ]
        }

        fn active(&self) -> Option<harness_api::ModeInfo> {
            let id = self.active.lock().unwrap().clone()?;
            self.modes().into_iter().find(|mode| mode.id == id)
        }

        fn switch(&self, id: &str) -> Result<harness_api::ModeInfo, harness_api::HarnessError> {
            let mode = self
                .modes()
                .into_iter()
                .find(|mode| mode.id == id)
                .ok_or_else(|| {
                    harness_api::HarnessError::Message(format!("unknown mode `{id}`"))
                })?;
            *self.active.lock().unwrap() = Some(mode.id.clone());
            Ok(mode)
        }
    }

    struct ModesExt {
        modes: Arc<TestModes>,
    }

    #[async_trait::async_trait]
    impl HarnessExtension for ModesExt {
        fn manifest(&self) -> ExtensionManifest {
            ExtensionManifest::new("modes", "Modes", "0.1.0", "test modes")
                .with_capability(harness_api::CapabilityKind::Modes)
        }

        async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
            *self.modes.active.lock().unwrap() = Some("strict".into());
            context.register_modes(self.modes.clone())
        }

        async fn shutdown(&self) -> Result<(), ExtensionError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn modes_are_routed_through_the_registrar() {
        let modes = Arc::new(TestModes {
            active: Mutex::new(None),
        });
        let (host, _bus, registrar) = build(vec![Arc::new(ModesExt {
            modes: modes.clone(),
        })]);
        assert!(registrar.mode_list().is_empty(), "nothing before start");
        assert!(registrar.active_mode().is_none());
        host.start().await;

        assert_eq!(
            registrar
                .mode_list()
                .iter()
                .map(|mode| mode.id.as_str())
                .collect::<Vec<_>>(),
            vec!["strict", "loose"]
        );
        assert_eq!(
            registrar.active_mode().map(|mode| mode.id),
            Some("strict".to_string()),
            "the provider's active mode reaches the interface"
        );
        let switched = registrar.set_mode("loose").expect("switch");
        assert_eq!(switched.id, "loose");
        assert_eq!(switched.description, "everything passes");
        assert_eq!(
            registrar.active_mode().map(|mode| mode.id),
            Some("loose".to_string())
        );
        let error = registrar.set_mode("nope").expect_err("unknown");
        assert!(
            error.to_string().contains("unknown mode `nope`"),
            "the message names the id: {error}"
        );
        assert_eq!(
            registrar.active_mode().map(|mode| mode.id),
            Some("loose".to_string()),
            "a refused switch leaves the mode alone"
        );

        host.shutdown().await;
    }

    #[tokio::test]
    async fn lifecycle_events_are_ordered_and_complete() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (host, bus, _) = build(vec![Arc::new(TestExt {
            id: "one",
            fail: false,
            order: order.clone(),
        })]);
        let mut subscription = bus.subscribe(64);
        host.start().await;

        let mut stages = Vec::new();
        while let Some(envelope) = subscription.try_recv() {
            if let Some(event) = envelope.event.as_extension() {
                stages.push(event.stage);
            }
        }
        assert_eq!(
            stages,
            vec![
                ExtensionStage::Discovered,
                ExtensionStage::Loading,
                ExtensionStage::Initializing,
                ExtensionStage::Registered,
                ExtensionStage::Active,
            ]
        );
        assert_eq!(host.stage_of("one"), Some(ExtensionStage::Active));

        host.shutdown().await;
        assert_eq!(host.stage_of("one"), Some(ExtensionStage::Unloaded));
        assert_eq!(*order.lock().unwrap(), vec!["init:one", "shutdown:one"]);
    }

    #[tokio::test]
    async fn failing_extension_is_isolated() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (host, _, _) = build(vec![
            Arc::new(TestExt {
                id: "ok",
                fail: false,
                order: order.clone(),
            }),
            Arc::new(TestExt {
                id: "bad",
                fail: true,
                order: order.clone(),
            }),
        ]);
        host.start().await;
        assert_eq!(host.stage_of("ok"), Some(ExtensionStage::Active));
        assert_eq!(host.stage_of("bad"), Some(ExtensionStage::Failed));
        assert!(
            host.states()
                .iter()
                .find(|s| s.id == "bad")
                .and_then(|s| s.error.clone())
                .is_some_and(|error| error.contains("boom"))
        );
    }

    #[tokio::test]
    async fn duplicate_extension_id_fails_the_second_one() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (host, _, _) = build(vec![
            Arc::new(TestExt {
                id: "same",
                fail: false,
                order: order.clone(),
            }),
            Arc::new(TestExt {
                id: "same",
                fail: false,
                order: order.clone(),
            }),
        ]);
        host.start().await;
        let states = host.states();
        assert_eq!(states.len(), 2);
        assert_eq!(states[0].stage, ExtensionStage::Active);
        assert_eq!(states[1].stage, ExtensionStage::Failed);
        assert_eq!(*order.lock().unwrap(), vec!["init:same"]);
    }

    #[tokio::test]
    async fn shutdown_runs_in_reverse_order() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (host, _, _) = build(vec![
            Arc::new(TestExt {
                id: "first",
                fail: false,
                order: order.clone(),
            }),
            Arc::new(TestExt {
                id: "second",
                fail: false,
                order: order.clone(),
            }),
        ]);
        host.start().await;
        host.shutdown().await;
        assert_eq!(
            *order.lock().unwrap(),
            vec![
                "init:first",
                "init:second",
                "shutdown:second",
                "shutdown:first"
            ]
        );
    }

    #[tokio::test]
    async fn frontend_registration_is_deduplicated() {
        let registry = Arc::new(ProviderRegistry::new());
        let registrar = Registrar::new(registry);
        registrar.set_active(Some("test".into()));
        registrar
            .register_frontend(Arc::new(TestFrontend))
            .expect("first");
        let error = registrar
            .register_frontend(Arc::new(TestFrontend))
            .expect_err("duplicate");
        assert!(matches!(error, ExtensionError::DuplicateFrontend { .. }));
        assert_eq!(registrar.frontends().len(), 1);
    }

    #[tokio::test]
    async fn invalid_manifest_is_rejected_before_initialization() {
        struct BadManifest;
        #[async_trait::async_trait]
        impl HarnessExtension for BadManifest {
            fn manifest(&self) -> ExtensionManifest {
                ExtensionManifest::new("Bad Id!", "bad", "1", "bad")
            }
            async fn initialize(&self, _context: &ExtensionContext) -> Result<(), ExtensionError> {
                panic!("must not initialize an invalid extension");
            }
        }
        let counter = Arc::new(AtomicUsize::new(0));
        let (host, _, _) = build(vec![Arc::new(BadManifest)]);
        host.start().await;
        assert_eq!(host.stage_of("Bad Id!"), Some(ExtensionStage::Failed));
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }
}
