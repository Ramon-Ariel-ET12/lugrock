//! Terminal frontend extension for the Rust agent harness.
//!
//! This crate is an external frontend: it links only `harness-api`, never
//! `harness-core`, and it drives the runtime exclusively through
//! [`harness_api::FrontendApi`] — snapshots, events, and public commands. It
//! computes no metrics of its own: token counts, context usage, cost, and
//! credits all come from the snapshot.

#![forbid(unsafe_code)]

pub mod app;
pub mod attach;
pub mod command;
pub mod completion;
pub mod design;
pub mod format;
pub mod icons;
pub mod keys;
pub mod layout;
pub mod palette;
pub mod ui;

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use crossterm::event::{Event, KeyEvent, KeyEventKind};
use futures::StreamExt;
use harness_api::{
    CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest, Frontend, FrontendApi,
    FrontendError, FrontendManifest, HarnessEvent, HarnessExtension,
};
use ratatui::DefaultTerminal;
use tokio_util::sync::CancellationToken;

use crate::app::{AppState, Outcome};
use crate::keys::Action;

/// Extension id of this frontend.
pub const EXTENSION_ID: &str = "agent-tui";
/// Frontend id reported in the manifest.
pub const FRONTEND_ID: &str = "agent-tui";

/// Runtime knobs of the interface.
#[derive(Debug, Clone)]
pub struct TuiConfig {
    /// Refresh interval for the elapsed counter and snapshot.
    pub tick: Duration,
    /// Root `@path` references are resolved against (default: the working directory).
    pub root: Option<std::path::PathBuf>,
    /// Glyph pack; defaults to `HARNESS_ICONS` or the Nerd Font set.
    pub icons: Option<icons::IconPack>,
    /// Color palette; defaults to `HARNESS_PALETTE` or the built-in dark palette.
    pub palette: Option<palette::ColorPalette>,
    /// Presentation design; defaults to `HARNESS_DESIGN` or `claude`.
    pub design: Option<std::sync::Arc<dyn design::Design>>,
    /// Instruction files the composition layer loaded into the prompt, for the
    /// landing panel. The interface never reads them itself.
    pub instructions: Vec<String>,
    /// Where `/skills <name>` installs; project scope of the working directory by
    /// default.
    pub skills_scope: Option<harness_api::InstallScope>,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(200),
            root: None,
            icons: None,
            palette: None,
            design: None,
            instructions: Vec::new(),
            skills_scope: None,
        }
    }
}

/// The terminal interface.
#[derive(Debug, Default)]
pub struct AgentTui {
    config: TuiConfig,
}

impl AgentTui {
    /// Creates the frontend with the default configuration.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Creates the frontend with an explicit configuration.
    #[must_use]
    pub fn with_config(config: TuiConfig) -> Arc<Self> {
        Arc::new(Self { config })
    }

    async fn event_loop(
        &self,
        terminal: &mut DefaultTerminal,
        api: Arc<dyn FrontendApi>,
        cancel: CancellationToken,
    ) -> Result<(), FrontendError> {
        let mut app = match &self.config.root {
            Some(root) => bootstrap_at(api.as_ref(), root.clone()),
            None => bootstrap(api.as_ref()),
        };
        if let Some(pack) = self.config.icons {
            app.icons = pack;
        }
        if let Some(palette) = self.config.palette.clone() {
            app.palette = palette;
        }
        if let Some(design) = self.config.design.clone() {
            app.design = design;
        }
        app.instructions = self.config.instructions.clone();
        app.skills_scope = self.config.skills_scope.clone();
        let mut subscription = api.subscribe_with_replay();
        let mut input = crossterm::event::EventStream::new();
        let mut ticker = tokio::time::interval(self.config.tick);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            terminal
                .draw(|frame| ui::draw(frame, &app))
                .map_err(|error| FrontendError::Io(error.to_string()))?;
            if app.quit {
                return Ok(());
            }

            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                maybe = input.next() => {
                    match maybe {
                        Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                            if handle_key(&mut app, api.as_ref(), key).await? {
                                return Ok(());
                            }
                        }
                        Some(Ok(Event::Mouse(mouse))) => {
                            handle_mouse(&mut app, mouse);
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => return Err(FrontendError::Io(error.to_string())),
                        None => return Ok(()),
                    }
                }
                envelope = subscription.recv() => {
                    match envelope {
                        Some(envelope) => apply_harness_event(&mut app, api.as_ref(), &envelope.event),
                        None => return Ok(()),
                    }
                }
                _ = ticker.tick() => {
                    app.tick = app.tick.wrapping_add(1);
                    app.refresh(api.snapshot());
                }
            }
        }
    }
}

#[async_trait]
impl Frontend for AgentTui {
    fn manifest(&self) -> FrontendManifest {
        FrontendManifest {
            id: FRONTEND_ID.to_string(),
            name: "Agent TUI".to_string(),
        }
    }

    async fn run(
        &self,
        api: Arc<dyn FrontendApi>,
        cancel: CancellationToken,
    ) -> Result<(), FrontendError> {
        let mut terminal = ratatui::init();
        let guard = TerminalGuard;
        // Mouse capture is what makes the wheel a wheel: without it the terminal
        // scrolls its own scrollback and, in the alternate screen, reports the
        // wheel as arrow keys, which is why it used to scroll and reorder the
        // wrong things. With capture on, the interface decides, and Shift keeps
        // the terminal's own selection available.
        if let Err(error) =
            crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture)
        {
            tracing::warn!(%error, "mouse capture is unavailable; the wheel scrolls the terminal");
        }
        let result = self.event_loop(&mut terminal, api, cancel).await;
        drop(guard);
        result
    }
}

/// Restores the terminal when dropped, including on panics.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableMouseCapture);
        ratatui::restore();
    }
}

#[async_trait]
impl HarnessExtension for AgentTui {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(
            EXTENSION_ID,
            "Agent TUI",
            env!("CARGO_PKG_VERSION"),
            "Terminal interface for the agent harness: conversation, prompt line, status and metrics",
        )
        .with_capability(CapabilityKind::Frontend)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        context.register_frontend(AgentTui::with_config(self.config.clone()))
    }
}

/// Builds the initial application state from a snapshot.
#[must_use]
pub fn bootstrap(api: &dyn FrontendApi) -> AppState {
    let root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    bootstrap_at(api, root)
}

/// Builds the initial application state with an explicit `@path` root.
#[must_use]
pub fn bootstrap_at(api: &dyn FrontendApi, root: std::path::PathBuf) -> AppState {
    let mut app = AppState::with_root(api.snapshot(), root);
    app.providers = api
        .providers()
        .into_iter()
        .map(|provider| (provider.id.to_string(), provider.display_name))
        .collect();
    app
}

/// Applies one harness event to the interface state.
/// Applies the visible consequences of one harness event.
///
///
/// A wheel event that arrived while a completion list is open is dropped: the
/// list belongs to the line being typed, and scrolling it would move the
/// highlight under the user's fingers. Three lines per notch matches what a
/// terminal usually scrolls.
pub fn handle_mouse(app: &mut AppState, mouse: crossterm::event::MouseEvent) {
    use crossterm::event::MouseEventKind;
    if app.completion_open() {
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => app.scroll_up(app::WHEEL_LINES),
        MouseEventKind::ScrollDown => app.scroll_down(app::WHEEL_LINES),
        _ => {}
    }
}

pub fn apply_harness_event(app: &mut AppState, api: &dyn FrontendApi, event: &HarnessEvent) {
    // Every agent event can change the observable state, and the snapshot is
    // cheap (shared transcript), so the interface never re-derives metrics.
    if event.as_agent().is_some() || event.as_skill().is_some() {
        app.refresh(api.snapshot());
    }
}

/// Handles one key press. Returns `true` when the frontend should stop.
pub async fn handle_key(
    app: &mut AppState,
    api: &dyn FrontendApi,
    key: KeyEvent,
) -> Result<bool, FrontendError> {
    // An open completion list owns the arrow keys and Esc; Tab is handled by
    // `Action::Complete` so it also *opens* the list.
    if app.completion_open() {
        match key.code {
            crossterm::event::KeyCode::Esc => {
                app.dismiss_completion();
                return Ok(false);
            }
            crossterm::event::KeyCode::Up => {
                app.move_completion(false);
                return Ok(false);
            }
            crossterm::event::KeyCode::Down => {
                app.move_completion(true);
                return Ok(false);
            }
            _ => {}
        }
    }

    let action = keys::action_for(key, app.is_running());
    if action == Action::Abort {
        api.abort();
        app.refresh(api.snapshot());
        return Ok(false);
    }
    let outcome = app.apply(&action);
    if matches!(
        action,
        Action::Insert(_)
            | Action::Backspace
            | Action::Delete
            | Action::Left
            | Action::Right
            | Action::Home
            | Action::End
    ) {
        app.refresh_completion();
    }
    match outcome {
        Outcome::None => Ok(false),
        Outcome::Quit => Ok(true),
        Outcome::Abort => {
            api.abort();
            Ok(false)
        }
        Outcome::Submit(text) => {
            if let Some(command) = command::parse(&text) {
                return handle_command(app, api, command).await;
            }
            return submit(app, api, &text).await;
        }
    }
}

/// Sends one line to the runtime, or queues it as steering.
///
/// A prompt refused because a previous run is finishing hands the line back
/// instead of steering it into a run that has no drain point left.
async fn submit(
    app: &mut AppState,
    api: &dyn FrontendApi,
    text: &str,
) -> Result<bool, FrontendError> {
    {
        // `@path` references are resolved here, by the frontend: the prompt
        // the model receives carries the file or listing, the transcript
        // still shows what the user typed.
        let composed = match attach::collect(text, &app.root) {
            Ok(attachments) if !attachments.is_empty() => attach::compose(text, &attachments),
            Ok(_) => text.to_string(),
            Err(errors) => {
                app.record_error(errors.join("; "));
                // Bad reference: give the line back so it can be fixed.
                app.input.set(text);
                return Ok(false);
            }
        };
        let result = if app.accepts_steering() {
            api.steer(composed)
        } else {
            match api.prompt(composed.clone()).await {
                Ok(_) => Ok(()),
                // The previous run is finishing (typically right after an
                // abort): it has no drain point left, so a steering message
                // would vanish. Give the line back with an explanation
                // instead of losing the prompt silently.
                Err(harness_api::HarnessError::AlreadyRunning) if app.is_running() => {
                    app.input.set(text);
                    app.record_notice(
                        "the previous run is still finishing — press ⏎ again in a moment",
                    );
                    return Ok(false);
                }
                Err(error) => Err(error),
            }
        };
        if let Err(error) = result {
            app.record_error(error.to_string());
            app.input.set(text);
        }
        app.refresh(api.snapshot());
        Ok(false)
    }
}

/// Handles one slash command. Returns `true` when the frontend should stop.
pub async fn handle_command(
    app: &mut AppState,
    api: &dyn FrontendApi,
    command: command::Command,
) -> Result<bool, FrontendError> {
    match command {
        command::Command::Reload => {
            match api.reload_extensions().await {
                Ok(report) => {
                    app.providers = api
                        .providers()
                        .into_iter()
                        .map(|provider| (provider.id.to_string(), provider.display_name))
                        .collect();
                    app.refresh(api.snapshot());
                    let failures = report.failures();
                    let model = report
                        .model
                        .as_ref()
                        .map_or_else(|| "none".to_string(), |model| model.display_name.clone());
                    let mut summary = format!(
                        "reloaded {} extension(s), {} model(s), model {model} ({} ms)",
                        report.active_count(),
                        report.models.len(),
                        report.duration_ms
                    );
                    if !failures.is_empty() {
                        let names = failures
                            .iter()
                            .map(|(id, error)| format!("{id}: {error}"))
                            .collect::<Vec<_>>()
                            .join("; ");
                        let _ = write!(summary, " — failed: {names}");
                    }
                    app.record_notice(summary);
                }
                Err(error) => app.record_error(format!("/reload failed: {error}")),
            }
            Ok(false)
        }
        command::Command::Tools => {
            // Ask the runtime, so a tool registered by a recent reload shows.
            app.refresh(api.snapshot());
            let tools = app.snapshot.tools.clone();
            if tools.is_empty() {
                app.record_notice("no tools registered — the model can only answer from memory");
            } else {
                let names = tools
                    .iter()
                    .map(|tool| format!("{} ({})", tool.name, tool.label))
                    .collect::<Vec<_>>()
                    .join(", ");
                let noun = if tools.len() == 1 { "tool" } else { "tools" };
                app.record_notice(format!("{} {noun}: {names}", tools.len()));
            }
            Ok(false)
        }
        command::Command::Help => {
            for line in command::HELP_LINES {
                app.record_notice(line);
            }
            Ok(false)
        }
        command::Command::Quit => {
            app.quit = true;
            Ok(true)
        }
        command::Command::Skills(sub) => {
            handle_skills(app, api, sub).await;
            Ok(false)
        }
        command::Command::Skill { name, arguments } => {
            match api.activate_skill(&name, &arguments).await {
                Ok(activation) => {
                    app.refresh(api.snapshot());
                    let source = activation.skill.source.label();
                    if activation.already_active {
                        app.record_notice(format!(
                            "skill `{name}` is already active ({source}) — reusing the instructions in the conversation"
                        ));
                    } else {
                        app.record_notice(format!(
                            "skill `{name}` activated ({source}, {} chars)",
                            activation.chars
                        ));
                    }
                    // The instructions are the prompt: they were written to be
                    // handed to the model, with the arguments substituted.
                    let prompt = if activation.already_active {
                        if arguments.trim().is_empty() {
                            format!("Continue with the `{name}` skill.")
                        } else {
                            arguments.clone()
                        }
                    } else {
                        activation.instructions.clone()
                    };
                    if let Err(error) = submit(app, api, &prompt).await {
                        app.record_error(error.to_string());
                    }
                }
                Err(error) => app.record_error(format!("/skill:{name} failed: {error}")),
            }
            Ok(false)
        }
        command::Command::Unknown(name) => {
            app.record_error(format!("unknown command `{name}` — try /help"));
            Ok(false)
        }
    }
}

/// Where the marketplace installs: the configured scope, else this project.
fn install_scope(app: &AppState) -> harness_api::InstallScope {
    app.skills_scope
        .clone()
        .unwrap_or_else(|| harness_api::InstallScope::Project(app.root.clone()))
}

/// Handles `/skills`: list, search, inspect, install, update, remove.
async fn handle_skills(app: &mut AppState, api: &dyn FrontendApi, sub: command::SkillsCommand) {
    match sub {
        command::SkillsCommand::List => {
            app.refresh(api.snapshot());
            let skills = app.snapshot.skills.clone();
            let diagnostics = api.skill_diagnostics();
            if skills.is_empty() {
                app.record_notice(
                    "no skills installed — `/skills <name>` installs one from skills.sh,                      `/skills search <query>` looks them up",
                );
            } else {
                let active = skills.iter().filter(|skill| skill.active).count();
                let noun = if skills.len() == 1 { "skill" } else { "skills" };
                app.record_notice(format!(
                    "{} {noun} · {active} active · marketplace skills.sh",
                    skills.len()
                ));
                for skill in &skills {
                    app.record_notice(format!(
                        "{}{} [{}] {}",
                        if skill.active { "* " } else { "  " },
                        skill.name,
                        skill.source.label(),
                        skill.description.lines().next().unwrap_or("")
                    ));
                }
            }
            for diagnostic in diagnostics {
                app.record_notice(format!("warning: {diagnostic}"));
            }
        }
        command::SkillsCommand::Search(query) => {
            if query.trim().is_empty() {
                app.record_error("/skills search needs a query");
                return;
            }
            match api.search_skills(&query, 10).await {
                Ok(results) if results.is_empty() => {
                    app.record_notice(format!("skills.sh has no match for `{query}`"));
                }
                Ok(results) => {
                    app.record_notice(format!(
                        "skills.sh: {} result(s) for `{query}` — install with `/skills <name>`",
                        results.len()
                    ));
                    for skill in results {
                        let installs = skill
                            .installs
                            .map_or_else(String::new, |count| format!(" · {count} installs"));
                        let description = if skill.description.trim().is_empty() {
                            skill.source.clone()
                        } else {
                            first_line(&skill.description)
                        };
                        app.record_notice(format!(
                            "  {}{} — {description}{installs}",
                            skill.name,
                            if skill.installed { " (installed)" } else { "" },
                        ));
                    }
                }
                Err(error) => app.record_error(format!("/skills search failed: {error}")),
            }
        }
        command::SkillsCommand::Info(name) => {
            if name.trim().is_empty() {
                app.record_error("/skills info needs a name");
                return;
            }
            app.refresh(api.snapshot());
            let local = app
                .snapshot
                .skills
                .iter()
                .find(|skill| skill.name.as_str() == name.trim())
                .cloned();
            match local {
                Some(skill) => {
                    app.record_notice(format!("{} [{}]", skill.name, skill.source.label()));
                    app.record_notice(format!("  {}", first_line(&skill.description)));
                    if let Some(root) = &skill.root {
                        app.record_notice(format!("  root: {}", root.display()));
                    }
                    app.record_notice(format!(
                        "  {}{}",
                        skill.resources.summary(),
                        if skill.allowed_tools.is_empty() {
                            String::new()
                        } else {
                            format!(" · allowed-tools: {}", skill.allowed_tools.join(", "))
                        }
                    ));
                    app.record_notice(format!(
                        "  user-invocable: {} · model-invocable: {} · {}",
                        skill.user_invocable,
                        !skill.disable_model_invocation,
                        if skill.active { "active" } else { "not active" }
                    ));
                    for diagnostic in &skill.diagnostics {
                        app.record_notice(format!("  warning: {diagnostic}"));
                    }
                }
                None => match api.skill_info(&name).await {
                    Ok(skill) => {
                        app.record_notice(format!("{} — not installed (skills.sh)", skill.name));
                        if let Some(publisher) = &skill.publisher {
                            app.record_notice(format!("  publisher: {publisher}"));
                        }
                        app.record_notice(format!("  source: {}", skill.source));
                        if let Some(repository) = &skill.repository {
                            app.record_notice(format!("  repository: {repository}"));
                        }
                        if let Some(homepage) = &skill.homepage {
                            app.record_notice(format!("  page: {homepage}"));
                        }
                        if !skill.description.trim().is_empty() {
                            app.record_notice(format!("  {}", first_line(&skill.description)));
                        }
                        app.record_notice(format!("  install with `/skills {}`", skill.name));
                    }
                    Err(error) => app.record_error(format!("/skills info failed: {error}")),
                },
            }
        }
        command::SkillsCommand::Install(name) => {
            let name = name.trim().to_string();
            if name.is_empty() {
                app.record_error("/skills needs a skill name");
                return;
            }
            let scope = install_scope(app);
            app.record_notice(format!(
                "installing `{name}` from skills.sh ({}…)",
                scope.label()
            ));
            match api.install_skill(&name, scope).await {
                Ok(report) => {
                    app.refresh(api.snapshot());
                    app.record_notice(format!(
                        "installed `{}` ({} file(s)) into {}{}",
                        report.skill,
                        report.files.unwrap_or(0),
                        report.path.display(),
                        if report.updated {
                            ", replacing the previous copy"
                        } else {
                            ""
                        }
                    ));
                    let count = app.snapshot.skills.len();
                    app.record_notice(format!(
                        "{count} skill(s) available now — `/skill:{}` activates it",
                        report.skill
                    ));
                }
                Err(error) => app.record_error(format!("/skills {name} failed: {error}")),
            }
        }
        command::SkillsCommand::Update(name) => {
            let name = name.trim().to_string();
            if name.is_empty() {
                app.record_error("/skills update needs a name");
                return;
            }
            let scope = install_scope(app);
            match api.update_skill(&name, scope).await {
                Ok(report) => {
                    app.refresh(api.snapshot());
                    app.record_notice(format!(
                        "updated `{}` ({} file(s)) in {}",
                        report.skill,
                        report.files.unwrap_or(0),
                        report.path.display()
                    ));
                }
                Err(error) => app.record_error(format!("/skills update {name} failed: {error}")),
            }
        }
        command::SkillsCommand::Remove(name) => {
            let name = name.trim().to_string();
            if name.is_empty() {
                app.record_error("/skills remove needs a name");
                return;
            }
            let scope = install_scope(app);
            match api.remove_skill(&name, scope).await {
                Ok(report) => {
                    app.refresh(api.snapshot());
                    let paths = report
                        .paths
                        .iter()
                        .map(|path| path.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    app.record_notice(format!("removed `{}` from {paths}", report.skill));
                }
                Err(error) => app.record_error(format!("/skills remove {name} failed: {error}")),
            }
        }
    }
}

fn first_line(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 120 {
        line.chars().take(117).collect::<String>() + "..."
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{
        AccountCredits, AgentSnapshot, AgentStatus, AssistantMessage, Content, ContextUsage, Cost,
        CostClass, ExtensionStage, ExtensionState, Message, Modality, ModelId, ModelInfo,
        ProviderMetadata, QueueMode, RunId, Subscription, ThinkingLevel, UsageTotals,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::Mutex;

    /// A mock runtime that records commands and replays events.
    struct MockRuntime {
        snapshot: Mutex<AgentSnapshot>,
        events: Mutex<Vec<HarnessEvent>>,
        prompts: Mutex<Vec<String>>,
        steers: Mutex<Vec<String>>,
        prompt_error: Mutex<Option<harness_api::HarnessError>>,
        aborts: Mutex<usize>,
        reloads: Mutex<usize>,
        reload_error: Mutex<Option<harness_api::HarnessError>>,
        marketplace_results: Mutex<Vec<harness_api::MarketplaceSkill>>,
        installs: Mutex<Vec<(String, harness_api::InstallScope)>>,
        remove_error: Mutex<Option<harness_api::HarnessError>>,
        sender: Mutex<Option<tokio::sync::mpsc::Sender<harness_api::EventEnvelope>>>,
    }

    impl MockRuntime {
        fn new(snapshot: AgentSnapshot) -> Arc<Self> {
            Arc::new(Self {
                snapshot: Mutex::new(snapshot),
                events: Mutex::new(Vec::new()),
                prompts: Mutex::new(Vec::new()),
                steers: Mutex::new(Vec::new()),
                prompt_error: Mutex::new(None),
                aborts: Mutex::new(0),
                reloads: Mutex::new(0),
                reload_error: Mutex::new(None),
                marketplace_results: Mutex::new(Vec::new()),
                installs: Mutex::new(Vec::new()),
                remove_error: Mutex::new(None),
                sender: Mutex::new(None),
            })
        }

        fn set_snapshot(&self, snapshot: AgentSnapshot) {
            *self.snapshot.lock().unwrap() = snapshot;
        }

        fn prompts(&self) -> Vec<String> {
            self.prompts.lock().unwrap().clone()
        }

        fn steers(&self) -> Vec<String> {
            self.steers.lock().unwrap().clone()
        }

        fn installs(&self) -> Vec<(String, harness_api::InstallScope)> {
            self.installs.lock().unwrap().clone()
        }

        fn aborts(&self) -> usize {
            *self.aborts.lock().unwrap()
        }

        fn reloads(&self) -> usize {
            *self.reloads.lock().unwrap()
        }

        fn fail_reload(&self, error: harness_api::HarnessError) {
            *self.reload_error.lock().unwrap() = Some(error);
        }

        fn fail_prompt(&self, error: harness_api::HarnessError) {
            *self.prompt_error.lock().unwrap() = Some(error);
        }
    }

    #[async_trait]
    impl FrontendApi for MockRuntime {
        fn snapshot(&self) -> AgentSnapshot {
            self.snapshot.lock().unwrap().clone()
        }

        fn subscribe(&self) -> Subscription {
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            *self.sender.lock().unwrap() = Some(tx);
            Subscription::new(1, rx)
        }

        fn subscribe_with_replay(&self) -> Subscription {
            let subscription = self.subscribe();
            let pending = self.events.lock().unwrap().clone();
            if let Some(sender) = self.sender.lock().unwrap().clone() {
                for (index, event) in pending.into_iter().enumerate() {
                    let envelope = harness_api::EventEnvelope {
                        seq: u64::try_from(index).unwrap_or(0) + 1,
                        event,
                    };
                    let _ = sender.try_send(envelope);
                }
            }
            subscription
        }

        async fn prompt(&self, text: String) -> Result<RunId, harness_api::HarnessError> {
            if let Some(error) = self.prompt_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.prompts.lock().unwrap().push(text);
            Ok(RunId::new("run-1"))
        }

        async fn continue_run(&self) -> Result<RunId, harness_api::HarnessError> {
            Ok(RunId::new("run-2"))
        }

        fn steer(&self, text: String) -> Result<(), harness_api::HarnessError> {
            self.steers.lock().unwrap().push(text);
            Ok(())
        }

        fn follow_up(&self, _text: String) {}

        fn abort(&self) {
            *self.aborts.lock().unwrap() += 1;
        }

        async fn wait_for_idle(&self) {}

        fn clear_steering_queue(&self) {}

        fn clear_follow_up_queue(&self) {}

        fn clear_all_queues(&self) {}

        fn set_steering_mode(&self, _mode: QueueMode) {}

        fn set_follow_up_mode(&self, _mode: QueueMode) {}

        async fn set_model(&self, id: ModelId) -> Result<ModelInfo, harness_api::HarnessError> {
            Ok(model_info(id.model))
        }

        async fn models(&self) -> Vec<ModelInfo> {
            vec![model_info("recursive/flint-v1.0:free".into())]
        }

        fn providers(&self) -> Vec<ProviderMetadata> {
            vec![ProviderMetadata {
                id: "command-code".into(),
                display_name: "Command Code".into(),
                version: "0.1.0".into(),
            }]
        }

        fn skills(&self) -> Vec<harness_api::SkillState> {
            self.snapshot.lock().unwrap().skills.clone()
        }

        async fn activate_skill(
            &self,
            name: &str,
            arguments: &str,
        ) -> Result<harness_api::SkillActivation, harness_api::HarnessError> {
            let skills = self.snapshot.lock().unwrap().skills.clone();
            let Some(skill) = skills.iter().find(|skill| skill.name.as_str() == name) else {
                return Err(harness_api::HarnessError::Skill(
                    harness_api::SkillError::Unknown {
                        name: name.to_string(),
                    },
                ));
            };
            let mut active = skill.clone();
            active.active = true;
            active.arguments = Some(arguments.to_string());
            Ok(harness_api::SkillActivation {
                skill: active,
                instructions: format!("INSTRUCTIONS for {name} with [{arguments}]"),
                already_active: false,
                chars: 30,
            })
        }

        async fn deactivate_skill(
            &self,
            name: &str,
        ) -> Result<harness_api::SkillState, harness_api::HarnessError> {
            let skills = self.snapshot.lock().unwrap().skills.clone();
            skills
                .into_iter()
                .find(|skill| skill.name.as_str() == name)
                .ok_or_else(|| {
                    harness_api::HarnessError::Skill(harness_api::SkillError::Unknown {
                        name: name.to_string(),
                    })
                })
        }

        async fn search_skills(
            &self,
            _query: &str,
            _limit: usize,
        ) -> Result<Vec<harness_api::MarketplaceSkill>, harness_api::HarnessError> {
            Ok(self.marketplace_results.lock().unwrap().clone())
        }

        async fn install_skill(
            &self,
            name: &str,
            scope: harness_api::InstallScope,
        ) -> Result<harness_api::InstallReport, harness_api::HarnessError> {
            self.installs
                .lock()
                .unwrap()
                .push((name.to_string(), scope));
            Ok(harness_api::InstallReport {
                skill: name.to_string(),
                path: std::path::PathBuf::from("/skills").join(name),
                source: Some(format!("owner/repo@{name}")),
                files: Some(3),
                updated: false,
                output: String::new(),
            })
        }

        async fn update_skill(
            &self,
            name: &str,
            _scope: harness_api::InstallScope,
        ) -> Result<harness_api::InstallReport, harness_api::HarnessError> {
            Ok(harness_api::InstallReport {
                skill: name.to_string(),
                path: std::path::PathBuf::from("/skills").join(name),
                source: None,
                files: Some(3),
                updated: true,
                output: String::new(),
            })
        }

        async fn remove_skill(
            &self,
            name: &str,
            _scope: harness_api::InstallScope,
        ) -> Result<harness_api::RemoveReport, harness_api::HarnessError> {
            if let Some(error) = self.remove_error.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(harness_api::RemoveReport {
                skill: name.to_string(),
                paths: vec![std::path::PathBuf::from("/skills").join(name)],
                output: String::new(),
            })
        }

        async fn reload_extensions(
            &self,
        ) -> Result<harness_api::ReloadReport, harness_api::HarnessError> {
            *self.reloads.lock().unwrap() += 1;
            if let Some(error) = self.reload_error.lock().unwrap().clone() {
                return Err(error);
            }
            let snapshot = self.snapshot();
            Ok(harness_api::ReloadReport {
                extensions: snapshot.extensions.clone(),
                models: vec![model_info("recursive/flint-v1.0:free".into())],
                tools: snapshot.tools.clone(),
                model: snapshot.model,
                duration_ms: 42,
            })
        }

        fn set_thinking_level(&self, _level: ThinkingLevel) {}

        async fn credits(&self) -> Option<AccountCredits> {
            None
        }

        fn extension_states(&self) -> Vec<ExtensionState> {
            Vec::new()
        }
    }

    fn model_info(model: String) -> ModelInfo {
        ModelInfo {
            id: ModelId::new("command-code", model),
            display_name: "Flint".into(),
            api_format: harness_api::ApiFormat::OpenAiChatCompletions,
            context_window: 262_144,
            max_output_tokens: None,
            supports_reasoning: true,
            supported_modalities: vec![Modality::Text],
            pricing: None,
            cost_class: CostClass::VerifiedFree,
            base_url: None,
        }
    }

    fn snapshot_with(model: bool) -> AgentSnapshot {
        let mut snapshot = AgentSnapshot::empty();
        if model {
            snapshot.model = Some(model_info("recursive/flint-v1.0:free".into()));
        }
        snapshot
    }

    /// Renders with the ASCII pack, so assertions never depend on Nerd Font
    /// glyphs being present in the build environment.
    fn render_ascii(app: &mut AppState, width: u16, height: u16) -> String {
        app.icons = icons::IconPack::Ascii;
        render(app, width, height)
    }

    fn render_buffer(app: &AppState, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|frame| ui::draw(frame, app)).expect("draw");
        terminal.backend().buffer().clone()
    }

    /// Foreground color of the first cell of `needle` in the rendered buffer.
    fn fg_of(buffer: &ratatui::buffer::Buffer, needle: &str) -> Option<ratatui::style::Color> {
        for y in 0..buffer.area.height {
            let row = (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol().to_string())
                .collect::<String>();
            if let Some(at) = row.find(needle) {
                let x = u16::try_from(row[..at].chars().count()).ok()?;
                return Some(buffer[(x, y)].fg);
            }
        }
        None
    }

    fn render(app: &AppState, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|frame| ui::draw(frame, app)).expect("draw");
        let buffer = terminal.backend().buffer().clone();
        let mut out = String::new();
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn key(code: crossterm::event::KeyCode) -> KeyEvent {
        KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    #[tokio::test]
    async fn idle_screen_shows_provider_model_and_unavailable_metrics() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let screen = render_ascii(&mut app, 100, 30);

        assert!(screen.contains("Provider: Command Code"), "{screen}");
        assert!(screen.contains("Model: Flint"), "{screen}");
        assert!(screen.contains("Status: Idle"));
        assert!(screen.contains("Input 0"));
        assert!(screen.contains("Cache write 0"));
        assert!(screen.contains("Context: unavailable"));
        assert!(
            screen.contains("Estimated cost: free (verified by provider)"),
            "a verified-free model is labelled, not priced"
        );
        assert!(screen.contains("Account credits: unavailable"));
        // Claude-Code-style chrome: banner, landing panel, prompt marker, hints.
        assert!(
            screen.contains("own-harness 0.1.0 · Command Code · Flint"),
            "{screen}"
        );
        assert!(
            screen.contains("getting started"),
            "the landing panel fills the space"
        );
        assert!(screen.contains("@path attaches a file or directory"));
        assert!(screen.contains("> "), "the prompt marker");
        assert!(screen.contains("⏎ send"), "the key hints");
    }

    #[tokio::test]
    async fn streaming_screen_renders_partial_text_and_status() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut snapshot = runtime.snapshot();
        snapshot.run_id = Some(RunId::new("run-1"));
        snapshot.status = AgentStatus::Streaming;
        let mut partial = AssistantMessage::pending(
            harness_api::ApiFormat::OpenAiChatCompletions,
            "command-code".into(),
            "recursive/flint-v1.0:free",
            ThinkingLevel::Off,
        );
        partial.content.push(Content::text("HARNESS_OK"));
        snapshot.streaming_message = Some(Arc::new(partial));
        snapshot.messages = Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("be terse", 0)),
            Message::user_text("Reply with exactly: HARNESS_OK"),
        ]);

        let mut app = bootstrap(runtime.as_ref());
        app.refresh(snapshot);
        let screen = render_ascii(&mut app, 100, 30);

        assert!(screen.contains("HARNESS_OK"), "{screen}");
        assert!(screen.contains("> Reply with exactly"), "{screen}");
        assert!(screen.contains("* HARNESS_OK"), "{screen}");
        assert!(screen.contains("streaming…"));
        assert!(screen.contains("Status: Streaming"));
    }

    #[tokio::test]
    async fn error_state_is_visible_in_conversation_and_status() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut snapshot = runtime.snapshot();
        snapshot.status = AgentStatus::Error;
        snapshot.error_message = Some("Operation aborted".into());
        let mut assistant = AssistantMessage::pending(
            harness_api::ApiFormat::OpenAiChatCompletions,
            "command-code".into(),
            "m",
            ThinkingLevel::Off,
        );
        assistant.stop_reason = harness_api::StopReason::Aborted;
        assistant.error_message = Some("Operation aborted".into());
        snapshot.messages = Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("p", 0)),
            Message::Assistant(assistant),
        ]);
        let mut app = bootstrap(runtime.as_ref());
        app.refresh(snapshot);

        let screen = render_ascii(&mut app, 100, 30);
        assert!(screen.contains("Status: Error"));
        assert!(screen.contains("x Operation aborted"), "{screen}");
    }

    #[tokio::test]
    async fn usage_and_context_come_straight_from_the_snapshot() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut snapshot = runtime.snapshot();
        snapshot.usage = UsageTotals {
            input: 10,
            output: 32,
            cache_read: 4,
            cache_write: 0,
            total_tokens: 42,
            cost: Some(Cost::default()),
            ..UsageTotals::default()
        };
        snapshot.usage.cost = Some(Cost::default());
        snapshot.context = ContextUsage {
            tokens: Some(42),
            context_window: 262_144,
            percent: Some(0.016),
        };
        let app_app = {
            let mut app = bootstrap(runtime.as_ref());
            app.refresh(snapshot);
            app
        };
        let screen = render(&app_app, 100, 30);
        assert!(screen.contains("Input 10"));
        assert!(screen.contains("Output 32"));
        assert!(screen.contains("Cache read 4"));
        assert!(
            screen.contains("Total 42"),
            "the panel shows the reported total"
        );
        assert!(screen.contains("42 / 262,144 (0.02%)"));
    }

    #[tokio::test]
    async fn enter_sends_a_prompt_when_idle_and_steers_when_running() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        for character in "hello".chars() {
            app.input.insert(character);
        }
        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Enter),
        )
        .await
        .expect("key");
        assert_eq!(runtime.prompts(), vec!["hello".to_string()]);
        assert!(app.input.text().is_empty());

        let mut running = runtime.snapshot();
        running.run_id = Some(RunId::new("run-1"));
        running.status = harness_api::AgentStatus::Streaming;
        runtime.set_snapshot(running);
        app.refresh(runtime.snapshot());

        for character in "wait".chars() {
            app.input.insert(character);
        }
        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Enter),
        )
        .await
        .expect("key");
        assert_eq!(runtime.steers(), vec!["wait".to_string()]);
        assert_eq!(runtime.prompts().len(), 1, "no second prompt while running");
    }

    #[tokio::test]
    async fn a_prompt_after_an_abort_is_not_lost_to_a_finishing_run() {
        // The run keeps its id until `agent_end` arrives; status is no longer
        // Streaming. A steer posted in that window would sit in a queue nothing
        // drains, so the message must be offered as a prompt.
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let mut settling = runtime.snapshot();
        settling.run_id = Some(RunId::new("run-1"));
        settling.status = harness_api::AgentStatus::Error;
        runtime.set_snapshot(settling);
        app.refresh(runtime.snapshot());

        submit(&mut app, runtime.as_ref(), "after the abort").await;

        assert_eq!(runtime.prompts(), vec!["after the abort".to_string()]);
        assert!(
            runtime.steers().is_empty(),
            "nothing is queued into a dead run"
        );
    }

    #[tokio::test]
    async fn a_prompt_refused_by_a_finishing_run_comes_back_to_the_line() {
        // Run id set, status not yet Streaming, and the runtime refuses: a steer
        // would be posted into a run that is past its last drain, so the text is
        // handed back with an explanation instead of vanishing.
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.fail_prompt(harness_api::HarnessError::AlreadyRunning);
        let mut app = bootstrap(runtime.as_ref());
        let mut settling = runtime.snapshot();
        settling.run_id = Some(RunId::new("run-1"));
        settling.status = harness_api::AgentStatus::Idle;
        runtime.set_snapshot(settling);
        app.refresh(runtime.snapshot());

        submit(&mut app, runtime.as_ref(), "keep me").await;

        assert!(runtime.prompts().is_empty(), "the prompt was refused");
        assert!(
            runtime.steers().is_empty(),
            "nothing is queued into a dying run"
        );
        assert_eq!(app.input.text(), "keep me", "the line is given back");
        let notice = app.notices.last().expect("a notice");
        assert!(notice.contains("still finishing"), "{notice}");
        assert!(app.error.is_none(), "this is not an error state");
    }

    #[tokio::test]
    async fn escape_aborts_a_running_turn_and_ctrl_c_quits_when_idle() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Esc),
        )
        .await
        .expect("key");
        assert_eq!(runtime.aborts(), 0, "nothing to abort when idle");

        let mut running = runtime.snapshot();
        running.run_id = Some(RunId::new("run-1"));
        running.status = harness_api::AgentStatus::Streaming;
        runtime.set_snapshot(running);
        app.refresh(runtime.snapshot());
        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Esc),
        )
        .await
        .expect("key");
        assert_eq!(runtime.aborts(), 1);

        // Idle again: Ctrl+C exits instead of aborting.
        runtime.set_snapshot(snapshot_with(true));
        app.refresh(runtime.snapshot());
        let quit = handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Char('c'),
                crossterm::event::KeyModifiers::CONTROL,
            ),
        )
        .await
        .expect("key");
        assert!(quit);
        assert_eq!(runtime.aborts(), 1);
    }

    #[tokio::test]
    async fn harness_events_refresh_the_visible_snapshot() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        assert!(app.snapshot.messages.is_empty());

        let mut updated = runtime.snapshot();
        updated.messages = Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("p", 0)),
            Message::user_text("hi"),
        ]);
        runtime.set_snapshot(updated);
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &HarnessEvent::Agent(harness_api::AgentEvent::MessageEnd {
                message: Arc::new(Message::user_text("hi")),
            }),
        );
        assert_eq!(app.snapshot.messages.len(), 2);
        let screen = render(&app, 100, 30);
        assert!(screen.contains("hi"));
    }

    #[tokio::test]
    async fn a_failed_extension_is_reported_in_the_status_panel() {
        let runtime = MockRuntime::new(snapshot_with(false));
        let mut snapshot = runtime.snapshot();
        snapshot.extensions = vec![ExtensionState {
            id: "command-code-provider-no-official".into(),
            name: "Command Code Provider".into(),
            version: "0.1.0".into(),
            stage: ExtensionStage::Failed,
            error: Some("CMD_API_KEY is not set".into()),
        }];
        let mut app = bootstrap(runtime.as_ref());
        app.refresh(snapshot);
        let screen = render(&app, 120, 30);
        assert!(screen.contains("extension failed: Command Code Provider"));
        assert!(screen.contains("CMD_API_KEY is not set"));
        assert!(screen.contains("Model: none"));
    }

    #[tokio::test]
    async fn commands_rejected_by_the_runtime_are_shown() {
        struct FailingRuntime(Arc<MockRuntime>);

        #[async_trait]
        impl FrontendApi for FailingRuntime {
            fn snapshot(&self) -> AgentSnapshot {
                self.0.snapshot()
            }
            fn subscribe(&self) -> Subscription {
                self.0.subscribe()
            }
            fn subscribe_with_replay(&self) -> Subscription {
                self.0.subscribe_with_replay()
            }
            async fn prompt(&self, _text: String) -> Result<RunId, harness_api::HarnessError> {
                Err(harness_api::HarnessError::NoModel)
            }
            async fn continue_run(&self) -> Result<RunId, harness_api::HarnessError> {
                Err(harness_api::HarnessError::NoModel)
            }
            fn steer(&self, _text: String) -> Result<(), harness_api::HarnessError> {
                Err(harness_api::HarnessError::NoModel)
            }
            fn follow_up(&self, _text: String) {}
            fn abort(&self) {}
            async fn wait_for_idle(&self) {}
            fn clear_steering_queue(&self) {}
            fn clear_follow_up_queue(&self) {}
            fn clear_all_queues(&self) {}
            fn set_steering_mode(&self, _mode: QueueMode) {}
            fn set_follow_up_mode(&self, _mode: QueueMode) {}
            async fn set_model(
                &self,
                _id: ModelId,
            ) -> Result<ModelInfo, harness_api::HarnessError> {
                Err(harness_api::HarnessError::NoModel)
            }
            async fn models(&self) -> Vec<ModelInfo> {
                Vec::new()
            }
            fn providers(&self) -> Vec<ProviderMetadata> {
                Vec::new()
            }
            async fn reload_extensions(
                &self,
            ) -> Result<harness_api::ReloadReport, harness_api::HarnessError> {
                Err(harness_api::HarnessError::NoModel)
            }
            fn set_thinking_level(&self, _level: ThinkingLevel) {}
            async fn credits(&self) -> Option<AccountCredits> {
                None
            }
            fn extension_states(&self) -> Vec<ExtensionState> {
                Vec::new()
            }
        }

        let inner = MockRuntime::new(snapshot_with(false));
        let runtime = FailingRuntime(MockRuntime::new(inner.snapshot()));
        let mut app = bootstrap(&runtime);
        for character in "hello".chars() {
            app.input.insert(character);
        }
        handle_key(&mut app, &runtime, key(crossterm::event::KeyCode::Enter))
            .await
            .expect("key");

        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("no model")),
            "the rejected command is reported: {:?}",
            app.error
        );
        let screen = render(&app, 120, 30);
        assert!(screen.contains("error: no model selected"));
    }

    /// Types a line into the prompt and presses Enter.
    async fn submit(app: &mut AppState, api: &dyn FrontendApi, text: &str) -> bool {
        for character in text.chars() {
            app.input.insert(character);
        }
        handle_key(app, api, key(crossterm::event::KeyCode::Enter))
            .await
            .expect("key")
    }

    #[tokio::test]
    async fn reload_command_reloads_extensions_and_reports_it() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        let quit = submit(&mut app, runtime.as_ref(), "/reload").await;

        assert!(!quit);
        assert_eq!(runtime.reloads(), 1);
        assert!(runtime.prompts().is_empty(), "a command is never a prompt");
        assert_eq!(app.notices.len(), 1);
        let notice = &app.notices[0];
        assert!(notice.contains("reloaded 0 extension(s)"), "{notice}");
        assert!(notice.contains("1 model(s)"), "{notice}");
        assert!(notice.contains("model Flint"), "{notice}");
        assert!(notice.contains("42 ms"), "{notice}");

        let screen = render_ascii(&mut app, 100, 30);
        assert!(
            screen.contains("- reloaded"),
            "the notice is rendered: {screen}"
        );
        assert!(app.input.text().is_empty());
    }

    #[tokio::test]
    async fn reload_failure_is_reported_without_losing_the_interface() {
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.fail_reload(harness_api::HarnessError::AlreadyRunning);
        let mut app = bootstrap(runtime.as_ref());

        submit(&mut app, runtime.as_ref(), "/reload").await;

        assert_eq!(runtime.reloads(), 1);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("already processing")),
            "{:?}",
            app.error
        );
        let screen = render(&app, 120, 30);
        assert!(screen.contains("/reload failed"));
    }

    #[tokio::test]
    async fn help_lists_the_commands_and_quit_leaves() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        submit(&mut app, runtime.as_ref(), "/help").await;
        assert_eq!(app.notices.len(), command::HELP_LINES.len());
        let screen = render(&app, 120, 30);
        assert!(screen.contains("/reload"));
        assert!(screen.contains("/quit"));

        let quit = submit(&mut app, runtime.as_ref(), "/quit").await;
        assert!(quit);
        assert!(app.quit);
        assert!(runtime.prompts().is_empty());
    }

    #[tokio::test]
    async fn unknown_commands_are_rejected_locally() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        submit(&mut app, runtime.as_ref(), "/model gpt").await;

        assert!(runtime.prompts().is_empty(), "never sent to the model");
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("unknown command `/model`")),
            "{:?}",
            app.error
        );
    }

    // --------------------------------------------------------- @path support

    fn temp_project(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("own-harness-tui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).expect("mkdir");
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").expect("write");
        std::fs::write(dir.join("notes.txt"), "hello from the file\n").expect("write");
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").expect("write");
        dir
    }

    async fn type_text(app: &mut AppState, api: &dyn FrontendApi, text: &str) {
        for character in text.chars() {
            handle_key(
                app,
                api,
                KeyEvent::new(
                    crossterm::event::KeyCode::Char(character),
                    crossterm::event::KeyModifiers::NONE,
                ),
            )
            .await
            .expect("key");
        }
    }

    #[tokio::test]
    async fn at_references_are_attached_to_the_prompt() {
        let root = temp_project("attach");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);

        submit(&mut app, runtime.as_ref(), "explain @notes.txt").await;

        let prompts = runtime.prompts();
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].contains("<attached path=\"notes.txt\" kind=\"file\""),
            "the attachment block is in the prompt: {}",
            prompts[0]
        );
        assert!(prompts[0].contains("hello from the file"));
        assert!(app.input.text().is_empty());
    }

    #[tokio::test]
    async fn directory_references_attach_a_listing() {
        let root = temp_project("dir");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);

        submit(&mut app, runtime.as_ref(), "review @src/").await;

        let prompts = runtime.prompts();
        assert!(prompts[0].contains("kind=\"dir\""), "{}", prompts[0]);
        assert!(prompts[0].contains("src/main.rs"));
    }

    #[tokio::test]
    async fn a_missing_reference_is_reported_and_the_line_is_kept() {
        let root = temp_project("missing");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);

        submit(&mut app, runtime.as_ref(), "read @nope.txt").await;

        assert!(runtime.prompts().is_empty(), "nothing is sent");
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("@nope.txt")),
            "{:?}",
            app.error
        );
        assert_eq!(app.input.text(), "read @nope.txt", "the line is given back");
    }

    #[tokio::test]
    async fn attached_content_is_not_re_rendered_in_the_transcript() {
        let root = temp_project("chip");
        let attachments = attach::collect("@notes.txt", &root).expect("collect");
        let composed = attach::compose("see @notes.txt", &attachments);

        let mut snapshot = snapshot_with(true);
        snapshot.messages = Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("p", 0)),
            Message::User(harness_api::UserMessage {
                content: vec![Content::text(composed)],
                timestamp: 0,
            }),
        ]);
        let mut app = AppState::with_root(snapshot, root);
        let screen = render_ascii(&mut app, 100, 40);

        assert!(screen.contains("> see @notes.txt"), "{screen}");
        assert!(screen.contains("f @notes.txt · 1 lines"), "{screen}");
        assert!(
            !screen.contains("hello from the file"),
            "the file body stays out of the transcript"
        );
    }

    #[tokio::test]
    async fn tab_completes_a_path_reference() {
        let root = temp_project("complete");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);

        type_text(&mut app, runtime.as_ref(), "@Carg").await;
        assert!(app.completion_open(), "typing a reference opens the list");
        let screen = render(&app, 100, 40);
        assert!(screen.contains("@path"), "the popup is titled: {screen}");
        assert!(screen.contains("Cargo.toml"), "{screen}");

        handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Tab,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .expect("tab");

        assert_eq!(app.input.text(), "@Cargo.toml ");
        assert!(!app.completion_open(), "a file closes the list");
    }

    #[tokio::test]
    async fn completing_a_directory_keeps_the_list_open() {
        let root = temp_project("complete-dir");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);

        type_text(&mut app, runtime.as_ref(), "@s").await;
        handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Tab,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .expect("tab");

        assert_eq!(app.input.text(), "@src/");
        assert!(app.completion_open(), "the next level is offered");
        let values = app.completion.as_ref().map(|open| {
            open.candidates
                .iter()
                .map(|candidate| candidate.value.clone())
                .collect::<Vec<_>>()
        });
        assert_eq!(values, Some(vec!["src/main.rs".to_string()]));
    }

    #[tokio::test]
    async fn escape_closes_the_completion_without_aborting() {
        let root = temp_project("escape");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);

        type_text(&mut app, runtime.as_ref(), "@C").await;
        assert!(app.completion_open());
        handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .expect("esc");

        assert!(!app.completion_open());
        assert_eq!(runtime.aborts(), 0, "esc closed the list, not the run");
        assert_eq!(app.input.text(), "@C");
    }

    #[tokio::test]
    async fn submitting_closes_the_completion() {
        let root = temp_project("submit-close");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);

        type_text(&mut app, runtime.as_ref(), "read @notes.txt").await;
        assert!(app.completion_open(), "typing the reference opens the list");

        handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .expect("enter");

        assert!(
            !app.completion_open(),
            "the popup must not outlive the line"
        );
        let prompts = runtime.prompts();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains("hello from the file"));
    }

    #[tokio::test]
    async fn ctrl_u_clears_the_line_and_the_completion() {
        let root = temp_project("clear");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);

        type_text(&mut app, runtime.as_ref(), "@C").await;
        assert!(app.completion_open());
        handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Char('u'),
                crossterm::event::KeyModifiers::CONTROL,
            ),
        )
        .await
        .expect("ctrl+u");

        assert!(app.input.text().is_empty());
        assert!(!app.completion_open());
    }

    fn tool_descriptor(name: &str, label: &str) -> harness_api::ToolDescriptor {
        harness_api::ToolDescriptor {
            name: name.into(),
            label: label.into(),
            description: format!("{name} tool"),
            parameters: serde_json::json!({"type": "object"}),
            execution_mode: None,
        }
    }

    #[tokio::test]
    async fn the_landing_panel_lists_the_registered_tools() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut snapshot = runtime.snapshot();
        snapshot.tools = vec![
            tool_descriptor("bash", "Bash"),
            tool_descriptor("web_search", "Web search"),
        ];

        let mut app = AppState::with_root(snapshot, std::env::temp_dir());
        let screen = render_ascii(&mut app, 100, 40);
        assert!(
            screen.contains("tools bash, web_search"),
            "the empty screen names what the model can call:\n{screen}"
        );
        assert!(
            screen.contains("design claude"),
            "the active design is visible before the first prompt:\n{screen}"
        );
    }

    #[tokio::test]
    async fn the_landing_panel_lists_the_instruction_files() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        app.instructions = vec!["AGENTS.md".to_string(), "~/crate/AGENTS.md".to_string()];
        let screen = render_ascii(&mut app, 100, 40);
        assert!(
            screen.contains("instructions AGENTS.md, ~/crate/AGENTS.md"),
            "the loaded files are visible before the first prompt:\n{screen}"
        );
    }

    #[tokio::test]
    async fn no_instruction_line_when_nothing_was_loaded() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        let screen = render_ascii(&mut app, 100, 40);
        assert!(!screen.contains("instructions "), "{screen}");
    }

    #[tokio::test]
    async fn the_landing_panel_says_when_no_tool_is_registered() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        let screen = render_ascii(&mut app, 100, 40);
        assert!(screen.contains("no tools registered"));
    }

    /// A snapshot carrying two skills, one of them already active.
    fn snapshot_with_skills() -> AgentSnapshot {
        let mut snapshot = snapshot_with(true);
        let mut pdf = harness_api::SkillState {
            name: harness_api::SkillName::new("pdf-tools").expect("name"),
            description: "Extract text from PDFs".into(),
            source: harness_api::SkillSource::Project,
            user_invocable: true,
            disable_model_invocation: false,
            allowed_tools: vec!["bash".into()],
            argument_hint: Some("[file]".into()),
            license: None,
            compatibility: None,
            root: Some(std::path::PathBuf::from("/skills/pdf-tools")),
            instructions_bytes: 120,
            resources: harness_api::SkillResources::default(),
            diagnostics: Vec::new(),
            active: false,
            arguments: None,
            active_chars: 0,
        };
        pdf.active = true;
        pdf.arguments = Some("report.pdf".into());
        let mut second = pdf.clone();
        second.name = harness_api::SkillName::new("frontend-design").expect("name");
        second.description = "Distinctive visual design".into();
        second.active = false;
        second.arguments = None;
        second.user_invocable = false;
        snapshot.skills = vec![pdf, second];
        snapshot
    }

    #[tokio::test]
    async fn skills_lists_installed_packages_with_the_active_one_marked() {
        let runtime = MockRuntime::new(snapshot_with_skills());
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        handle_command(
            &mut app,
            runtime.as_ref(),
            command::parse("/skills").expect("command"),
        )
        .await
        .expect("command runs");
        let notices = app.notices.join("\n");
        assert!(
            notices.contains("2 skills · 1 active · marketplace skills.sh"),
            "{notices}"
        );
        assert!(notices.contains("* pdf-tools [project] Extract text from PDFs"));
        assert!(notices.contains("  frontend-design [project] Distinctive visual design"));
    }

    #[tokio::test]
    async fn skills_search_reports_marketplace_results() {
        let runtime = MockRuntime::new(snapshot_with_skills());
        *runtime.marketplace_results.lock().unwrap() = vec![
            harness_api::MarketplaceSkill {
                installs: Some(1_200_000),
                installed: false,
                ..harness_api::MarketplaceSkill::new(
                    "frontend-design",
                    "anthropics/skills",
                    "Guidance for distinctive visual design.",
                )
            },
            harness_api::MarketplaceSkill::new("pdf-tools", "someone/pdf", "Read PDFs"),
        ];
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        handle_command(
            &mut app,
            runtime.as_ref(),
            command::parse("/skills search design").expect("command"),
        )
        .await
        .expect("command runs");
        let notices = app.notices.join("\n");
        assert!(notices.contains("2 result(s) for `design`"), "{notices}");
        assert!(notices.contains("frontend-design — Guidance"), "{notices}");
        assert!(notices.contains("1200000 installs"), "{notices}");
    }

    #[tokio::test]
    async fn installing_from_the_marketplace_uses_the_project_scope() {
        let runtime = MockRuntime::new(snapshot_with_skills());
        let mut app = AppState::with_root(runtime.snapshot(), std::path::PathBuf::from("/work"));
        handle_command(
            &mut app,
            runtime.as_ref(),
            command::parse("/skills frontend-design").expect("command"),
        )
        .await
        .expect("command runs");
        let installs = runtime.installs();
        assert_eq!(
            installs.len(),
            1,
            "notices={:?} error={:?}",
            app.notices,
            app.error
        );
        assert_eq!(installs[0].0, "frontend-design");
        assert_eq!(
            installs[0].1,
            harness_api::InstallScope::Project(std::path::PathBuf::from("/work"))
        );
        assert!(
            app.notices
                .join("\n")
                .contains("installed `frontend-design` (3 file(s))")
        );
    }

    #[tokio::test]
    async fn skill_invocation_activates_and_sends_the_instructions() {
        let runtime = MockRuntime::new(snapshot_with_skills());
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        handle_command(
            &mut app,
            runtime.as_ref(),
            command::parse("/skill:pdf-tools report.pdf").expect("command"),
        )
        .await
        .expect("command runs");
        assert_eq!(
            runtime.prompts(),
            vec!["INSTRUCTIONS for pdf-tools with [report.pdf]"],
            "the rendered instructions are the prompt"
        );
        assert!(
            app.notices
                .join("\n")
                .contains("skill `pdf-tools` activated")
        );
    }

    #[tokio::test]
    async fn an_unknown_skill_is_an_error_not_a_prompt() {
        let runtime = MockRuntime::new(snapshot_with_skills());
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        handle_command(
            &mut app,
            runtime.as_ref(),
            command::parse("/skill:nope").expect("command"),
        )
        .await
        .expect("command runs");
        assert!(runtime.prompts().is_empty());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("unknown skill")),
            "{:?}",
            app.error
        );
    }

    #[tokio::test]
    async fn typing_the_skill_prefix_offers_the_user_invocable_names() {
        let runtime = MockRuntime::new(snapshot_with_skills());
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        app.input.set("/skill:p");
        app.refresh_completion();
        let open = app.completion.clone().expect("a completion list");
        assert_eq!(open.kind, app::CompletionKind::Command);
        assert_eq!(open.selected_value(), Some("/skill:pdf-tools"));

        // frontend-design is not user-invocable, so it is not offered.
        app.input.set("/skill:");
        app.refresh_completion();
        let values = app
            .completion
            .clone()
            .expect("a completion list")
            .candidates
            .into_iter()
            .map(|candidate| candidate.value)
            .collect::<Vec<_>>();
        assert_eq!(values, vec!["/skill:pdf-tools"]);

        app.input.set("/skills info pdf");
        app.refresh_completion();
        let open = app.completion.clone().expect("a completion list");
        assert_eq!(open.selected_value(), Some("/skills info pdf-tools"));
    }

    fn wheel(kind: crossterm::event::MouseEventKind) -> crossterm::event::MouseEvent {
        crossterm::event::MouseEvent {
            kind,
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::NONE,
        }
    }

    #[tokio::test]
    async fn the_wheel_scrolls_the_transcript_and_leaves_the_menu_alone() {
        use crossterm::event::MouseEventKind;
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        handle_mouse(&mut app, wheel(MouseEventKind::ScrollUp));
        assert_eq!(
            app.scroll_back, 3,
            "one notch is three lines, not the whole log"
        );
        assert!(!app.following());

        handle_mouse(&mut app, wheel(MouseEventKind::ScrollDown));
        assert_eq!(
            app.scroll_back, 0,
            "and back down again, clamped at the tail"
        );
        assert!(app.following());

        // With a completion list open the wheel is dropped: the list belongs to
        // the line being typed, and a notch must not move its highlight.
        app.input.set("/");
        app.refresh_completion();
        let selected = app.completion.as_ref().map(|open| open.selected);
        handle_mouse(&mut app, wheel(MouseEventKind::ScrollUp));
        handle_mouse(&mut app, wheel(MouseEventKind::ScrollDown));
        assert_eq!(app.scroll_back, 0, "the list does not scroll");
        assert_eq!(
            app.completion.as_ref().map(|open| open.selected),
            selected,
            "and the highlight does not move"
        );
    }

    #[tokio::test]
    async fn the_command_menu_lists_installed_skills_by_name() {
        let runtime = MockRuntime::new(snapshot_with_skills());
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        app.input.set("/skill:");
        app.refresh_completion();
        let values = app
            .completion
            .clone()
            .expect("a completion list")
            .candidates
            .into_iter()
            .map(|candidate| candidate.value)
            .collect::<Vec<_>>();
        assert_eq!(
            values,
            vec!["/skill:pdf-tools"],
            "the real name, not a placeholder"
        );
    }

    #[tokio::test]
    async fn the_completion_popup_uses_the_available_width() {
        let runtime = MockRuntime::new(snapshot_with_skills());
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        app.design = design::cards();
        app.input.set("/");
        app.refresh_completion();
        let screen = render_ascii(&mut app, 140, 40);
        let popup = screen
            .lines()
            .find(|line| line.contains("/command"))
            .map_or(0, |line| line.trim_end().chars().count());
        assert!(
            popup >= 130,
            "the popup spans the terminal instead of a narrow column ({popup} of 140 columns):\n{screen}"
        );
    }

    #[tokio::test]
    async fn a_slash_opens_the_command_menu() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        type_text(&mut app, runtime.as_ref(), "/").await;

        let open = app.completion.as_ref().expect("the menu is open");
        assert_eq!(open.kind, app::CompletionKind::Command);
        assert_eq!(
            open.candidates
                .iter()
                .map(|candidate| candidate.value.as_str())
                .collect::<Vec<_>>(),
            vec!["/help", "/quit", "/reload", "/skills", "/tools"],
        );
        let screen = render_ascii(&mut app, 100, 30);
        assert!(
            screen.contains("/command · 5"),
            "the menu has a header:\n{screen}"
        );
        assert!(screen.contains("re-run the extension lifecycle"));
    }

    #[tokio::test]
    async fn tab_completes_a_command_and_enter_runs_it() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        type_text(&mut app, runtime.as_ref(), "/re").await;
        handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Tab,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .expect("tab");
        assert_eq!(app.input.text(), "/reload");
        assert!(!app.completion_open(), "accepting closes the menu");

        handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .expect("enter");
        assert_eq!(runtime.reloads(), 1, "the completed command ran");
    }

    #[tokio::test]
    async fn enter_runs_the_highlighted_command_without_tab() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        type_text(&mut app, runtime.as_ref(), "/too").await;
        handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
        )
        .await
        .expect("enter");

        assert_eq!(app.input.text(), "", "the line is consumed");
        let notice = app.notices.last().expect("a notice");
        assert!(notice.contains("tool"), "the command ran: {notice}");
        assert!(runtime.prompts().is_empty(), "a command is not a prompt");
    }

    #[tokio::test]
    async fn a_command_menu_does_not_fire_on_plain_text() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        type_text(&mut app, runtime.as_ref(), "what /reload does").await;
        assert!(!app.completion_open(), "a command is only at the start");
    }

    // ------------------------------------------------------------- design

    fn conversation_snapshot() -> AgentSnapshot {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut snapshot = runtime.snapshot();
        let mut assistant = AssistantMessage::pending(
            harness_api::ApiFormat::OpenAiChatCompletions,
            "command-code".into(),
            "m",
            ThinkingLevel::Off,
        );
        assistant
            .content
            .push(Content::Thinking(harness_api::ThinkingContent::new(
                "weighing the options",
            )));
        assistant
            .content
            .push(Content::ToolCall(harness_api::ToolCall::new(
                "1",
                "bash",
                serde_json::json!({"command": "ls"}),
            )));
        assistant.content.push(Content::text("here is the answer"));
        snapshot.messages = Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("p", 0)),
            Message::User(harness_api::UserMessage {
                content: vec![Content::text("do the thing")],
                timestamp: 0,
            }),
            Message::Assistant(assistant),
            Message::ToolResult(harness_api::ToolResultMessage {
                tool_call_id: "1".into(),
                tool_name: "bash".into(),
                content: vec![Content::text("file-a\nfile-b")],
                details: None,
                usage: None,
                is_error: false,
                duration_ms: Some(4),
                timestamp: 0,
            }),
        ]);
        snapshot
    }

    #[tokio::test]
    async fn the_cards_design_frames_every_conversation_block() {
        let mut app = AppState::with_root(conversation_snapshot(), std::env::temp_dir());
        app.design = design::cards();
        let screen = render_ascii(&mut app, 100, 40);

        for caption in ["user", "thinking", "tool", "agent", "result"] {
            assert!(
                screen.contains(&format!(" {caption} ")),
                "the `{caption}` block has a caption:\n{screen}"
            );
        }
        assert!(screen.contains('╭'), "frames are drawn");
        assert!(screen.contains('╰'), "frames are closed");
        let body_rows = screen
            .lines()
            .filter(|line| line.contains('│') && line.contains("here is the answer"))
            .count();
        assert_eq!(body_rows, 1, "the answer sits inside a framed row");
    }

    #[tokio::test]
    async fn a_card_spans_the_transcript_width() {
        let mut app = AppState::with_root(conversation_snapshot(), std::env::temp_dir());
        app.design = design::cards();
        let screen = render_ascii(&mut app, 100, 40);
        let top = screen
            .lines()
            .find(|line| line.contains("╭") && line.contains(" thinking "))
            .expect("a thinking card");
        // The transcript area is the terminal width minus the scrollbar column;
        // the renderer pads the rest of the terminal row with spaces.
        assert_eq!(
            top.trim_end().chars().count(),
            99,
            "the card fills the row: {top:?}"
        );
        let bottom = screen.lines().filter(|line| line.contains('╰')).count();
        assert!(bottom >= 5, "every card is closed: {bottom}");
    }

    #[tokio::test]
    async fn the_claude_design_draws_no_frames() {
        let mut app = AppState::with_root(conversation_snapshot(), std::env::temp_dir());
        app.design = design::claude();
        let screen = render_ascii(&mut app, 100, 40);
        // The prompt box is the only frame; the transcript itself has none.
        assert_eq!(
            screen.matches('╭').count(),
            1,
            "only the input box is framed:\n{screen}"
        );
        let transcript = screen
            .lines()
            .take_while(|line| !line.starts_with('╭'))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !transcript.contains('│') && !transcript.contains('╰'),
            "no frame characters in the transcript:\n{transcript}"
        );
        assert!(
            screen.contains("weighing the options"),
            "the reasoning text is shown as a marker line:\n{screen}"
        );
    }

    #[tokio::test]
    async fn the_tools_command_lists_what_the_model_can_call() {
        let mut snapshot = snapshot_with(true);
        snapshot.tools = vec![tool_descriptor("bash", "Bash")];
        let runtime = MockRuntime::new(snapshot);
        let mut app = bootstrap(runtime.as_ref());
        submit(&mut app, runtime.as_ref(), "/tools").await;
        let screen = render_ascii(&mut app, 100, 30);
        assert!(
            screen.contains("1 tool: bash (Bash)"),
            "/tools names the tool:\n{screen}"
        );
    }

    #[tokio::test]
    async fn the_tools_command_reports_an_empty_tool_set() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        submit(&mut app, runtime.as_ref(), "/tools").await;
        let screen = render_ascii(&mut app, 100, 30);
        assert!(screen.contains("no tools registered"));
    }

    #[tokio::test]
    async fn the_interface_renders_through_the_design_it_is_given() {
        // A design defined in the test, not one the interface knows: proves the
        // TUI defers to whatever design it is handed instead of patching a
        // built-in one.
        #[derive(Debug)]
        struct Terse;

        impl design::Design for Terse {
            fn id(&self) -> &'static str {
                "terse"
            }
            fn name(&self) -> &'static str {
                "Terse"
            }
            fn description(&self) -> &'static str {
                "no chrome"
            }
            fn blocks(&self) -> Vec<&str> {
                Vec::new()
            }
            fn style(&self, _kind: &str) -> Option<&design::BlockStyle> {
                None
            }
            fn surfaces(&self) -> design::Surfaces {
                design::Surfaces {
                    input: design::Border::None,
                    completion: design::Border::None,
                }
            }
            fn render(
                &self,
                view: &design::BlockView<'_>,
                lines: &mut Vec<ratatui::text::Line<'static>>,
            ) {
                for chunk in crate::layout::wrap(view.text, view.width.saturating_sub(2)) {
                    lines.push(ratatui::text::Line::from(ratatui::text::Span::styled(
                        format!("«{chunk}»"),
                        view.style,
                    )));
                }
            }
        }

        let runtime = MockRuntime::new(conversation_snapshot());
        let mut app = AppState::with_root(runtime.snapshot(), std::env::temp_dir());
        app.design = Arc::new(Terse);
        let screen = render_ascii(&mut app, 100, 40);

        assert!(
            screen.contains("«do the thing»"),
            "the custom design drew the user block:\n{screen}"
        );
        assert!(
            screen.contains("«here is the answer»"),
            "the custom design drew the agent block"
        );
        assert!(
            !screen.contains('╭'),
            "no built-in chrome leaked into a custom design"
        );
    }

    #[tokio::test]
    async fn the_claude_design_keeps_icons_and_nests_tool_output() {
        let mut app = AppState::with_root(conversation_snapshot(), std::env::temp_dir());
        app.design = design::claude();
        let screen = render_ascii(&mut app, 100, 40);

        let user = screen
            .lines()
            .find(|line| line.contains("do the thing"))
            .expect("the prompt line");
        assert!(
            user.trim_start().starts_with('>'),
            "the icon pack still draws the role glyph: {user:?}"
        );
        let tool = screen
            .lines()
            .find(|line| line.contains("bash("))
            .expect("the tool call");
        assert!(
            tool.trim_start().starts_with('+'),
            "the tool keeps its icon: {tool:?}"
        );
        let result = screen
            .lines()
            .find(|line| line.contains("file-a"))
            .expect("the tool result");
        assert!(
            result.starts_with("  | "),
            "a result is indented under its call: {result:?}"
        );
    }

    #[tokio::test]
    async fn the_prompt_is_a_framed_box_in_the_claude_design() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let screen = render_ascii(&mut app, 100, 30);
        assert!(screen.contains("╭"), "the prompt box is framed:\n{screen}");
        assert!(
            screen.lines().any(|line| line.starts_with("│ ❯")),
            "the prompt marker sits inside the box:\n{screen}"
        );
        assert!(screen.contains("╰"));
    }

    #[tokio::test]
    async fn the_completion_list_follows_the_design() {
        // Claude: a borderless list, so the prompt box stays the only frame.
        let root = temp_project("completion-design");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), root);
        type_text(&mut app, runtime.as_ref(), "@notes").await;
        let screen = render_ascii(&mut app, 100, 30);
        assert!(screen.contains("@path"), "the list has a header:\n{screen}");
        assert_eq!(
            screen.matches('╭').count(),
            1,
            "only the prompt box is framed in the claude design:\n{screen}"
        );

        // Cards: a framed popup as well.
        app.design = design::cards();
        let screen = render_ascii(&mut app, 100, 30);
        assert!(
            screen.contains('┌') && screen.contains('└'),
            "the cards design frames the popup too:\n{screen}"
        );
    }

    // ------------------------------------------------------------- palette

    fn palette_with(pairs: &[(&str, &str)]) -> palette::ColorPalette {
        palette::ColorPalette::default_dark()
            .with_overrides(pairs.iter().map(|(role, color)| (*role, *color)))
            .expect("overrides are valid")
    }

    #[tokio::test]
    async fn palette_roles_color_the_transcript() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut snapshot = runtime.snapshot();
        let mut assistant = AssistantMessage::pending(
            harness_api::ApiFormat::OpenAiChatCompletions,
            "command-code".into(),
            "m",
            ThinkingLevel::Off,
        );
        assistant.content.push(Content::text("agent words"));
        let mut failed = assistant.clone();
        failed.stop_reason = harness_api::StopReason::Error;
        failed.content = Vec::new();
        failed.error_message = Some("boom happened".into());

        snapshot.messages = Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("p", 0)),
            Message::User(harness_api::UserMessage {
                content: vec![Content::text("user words")],
                timestamp: 0,
            }),
            Message::Assistant(assistant),
            Message::Assistant(failed),
        ]);

        let mut app = AppState::with_root(snapshot, std::env::temp_dir());
        app.icons = icons::IconPack::Ascii;
        app.palette = palette_with(&[
            (palette::role::USER, "#ff0000"),
            (palette::role::AGENT, "#00ff00"),
            (palette::role::ERROR, "#0000ff"),
        ]);

        // The design decides which role paints a body; `claude` keeps message
        // text neutral and lets the icon carry the role, so the palette reaches
        // the body only where the design says so (errors here).
        app.palette = palette_with(&[
            (palette::role::TEXT, "#abcabc"),
            (palette::role::ERROR, "#0000ff"),
        ]);
        let buffer = render_buffer(&app, 100, 40);
        assert_eq!(
            fg_of(&buffer, "user words"),
            Some(ratatui::style::Color::Rgb(0xab, 0xca, 0xbc)),
            "the prompt body is text, not the user role"
        );
        assert_eq!(
            fg_of(&buffer, "agent words"),
            Some(ratatui::style::Color::Rgb(0xab, 0xca, 0xbc))
        );
        assert_eq!(
            fg_of(&buffer, "boom happened"),
            Some(ratatui::style::Color::Rgb(0x00, 0x00, 0xff)),
            "an error body is the error role"
        );
    }

    #[tokio::test]
    async fn each_tool_can_have_its_own_color_and_falls_back_to_tool() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut snapshot = runtime.snapshot();
        let mut assistant = AssistantMessage::pending(
            harness_api::ApiFormat::OpenAiChatCompletions,
            "command-code".into(),
            "m",
            ThinkingLevel::Off,
        );
        let _ = &mut assistant;
        snapshot.messages = Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("p", 0)),
            Message::Assistant(assistant),
        ]);
        // Two tool calls on separate lines so each has its own color.
        let mut with_tools = AssistantMessage::pending(
            harness_api::ApiFormat::OpenAiChatCompletions,
            "command-code".into(),
            "m",
            ThinkingLevel::Off,
        );
        with_tools
            .content
            .push(Content::ToolCall(harness_api::ToolCall::new(
                "1",
                "read",
                serde_json::json!({}),
            )));
        with_tools
            .content
            .push(Content::ToolCall(harness_api::ToolCall::new(
                "2",
                "mystery",
                serde_json::json!({}),
            )));
        let mut messages = (*snapshot.messages).clone();
        messages.push(Message::Assistant(with_tools));
        snapshot.messages = Arc::new(messages);

        let mut app = AppState::with_root(snapshot, std::env::temp_dir());
        app.icons = icons::IconPack::Ascii;
        app.palette = palette_with(&[("tool.read", "#112233"), ("tool", "#445566")]);

        let buffer = render_buffer(&app, 100, 40);
        assert_eq!(
            fg_of(&buffer, "read("),
            Some(ratatui::style::Color::Rgb(0x11, 0x22, 0x33)),
            "tool.read uses its own role"
        );
        assert_eq!(
            fg_of(&buffer, "mystery("),
            Some(ratatui::style::Color::Rgb(0x44, 0x55, 0x66)),
            "an unknown tool falls back to `tool`"
        );
    }

    #[tokio::test]
    async fn unavailable_metrics_are_a_warning_and_free_is_a_success() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        app.icons = icons::IconPack::Ascii;
        app.palette = palette_with(&[
            (palette::role::WARN, "#aa0000"),
            (palette::role::SUCCESS, "#00aa00"),
        ]);

        let buffer = render_buffer(&app, 120, 40);
        assert_eq!(
            fg_of(&buffer, "Account credits: unavailable"),
            Some(ratatui::style::Color::Rgb(0xaa, 0x00, 0x00)),
            "an unavailable balance is a warning, not plain text"
        );
        assert_eq!(
            fg_of(&buffer, "Estimated cost:"),
            Some(ratatui::style::Color::Rgb(0x00, 0xaa, 0x00)),
            "a verified-free model is a success"
        );
    }

    #[tokio::test]
    async fn reload_keeps_the_palette() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        app.icons = icons::IconPack::Ascii;
        app.palette = palette_with(&[(palette::role::TEXT, "#010203")]);
        let before = app.palette.clone();

        submit(&mut app, runtime.as_ref(), "/reload").await;

        assert_eq!(runtime.reloads(), 1);
        assert_eq!(app.palette, before, "reloading extensions keeps the theme");
        let buffer = render_buffer(&app, 100, 40);
        assert_eq!(
            fg_of(&buffer, "Provider:"),
            Some(ratatui::style::Color::Rgb(0xcb, 0xa6, 0xf7)),
            "the secondary role still paints the provider line"
        );
    }
}
