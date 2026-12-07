//! Terminal frontend extension for the Rust agent harness.
//!
//! This crate is an external frontend: it links only `harness-api`, never
//! `harness-core`, and it drives the runtime exclusively through
//! [`harness_api::FrontendApi`] — snapshots, events, and public commands. It
//! computes no metrics of its own: token counts, context usage, cost, and
//! credits all come from the snapshot.

#![forbid(unsafe_code)]

/// The terminal toolkit a design draws with.
///
/// Re-exported so a design crate depends on `agent-tui` alone instead of pinning
/// its own `ratatui` version.
pub use ratatui;

pub mod app;
pub mod attach;
pub mod command;
pub mod completion;
pub mod design;
pub mod format;
pub mod icons;
pub mod interaction;
pub mod keys;
pub mod layout;
pub mod palette;
pub mod sessions;
pub mod ui;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use harness_api::{
    CancellationReason, CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest,
    Frontend, FrontendApi, FrontendError, FrontendManifest, HarnessEvent, HarnessExtension,
    InteractionEventKind, InteractionKind, InteractionResponse,
};
use ratatui::DefaultTerminal;
use tokio_util::sync::CancellationToken;

use crate::app::{ApiHandle, AppState, CommandReport, Outcome};
use crate::interaction::KeyOutcome;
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
    /// Presentation design; defaults to `HARNESS_DESIGN` or `cards`.
    pub design: Option<std::sync::Arc<dyn design::Design>>,
    /// Instruction files the composition layer loaded into the prompt, for the
    /// landing panel. The interface never reads them itself.
    pub instructions: Vec<String>,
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
        app.refresh_commands(api.commands());
        let (command_tx, mut command_rx) = tokio::sync::mpsc::unbounded_channel();
        app.command_sink = Some(command_tx);
        app.api = Some(ApiHandle::from(api.clone()));
        app.session = api.session_id();
        app.session_name = api.session_name();
        let mut subscription = api.subscribe_with_replay();
        let mut input = crossterm::event::EventStream::new();
        let mut ticker = tokio::time::interval(self.config.tick);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            terminal
                .draw(|frame| ui::draw(frame, &mut app))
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
                        Some(envelope) => {
                            apply_harness_event(&mut app, api.as_ref(), &envelope.event);
                        }
                        None => return Ok(()),
                    }
                }
                Some(report) = command_rx.recv() => {
                    // A command that asked the user something is only now done;
                    // its outcome is applied here, on the loop, like an inline one.
                    apply_command_report(&mut app, api.as_ref(), report).await?;
                }
                _ = ticker.tick() => {
                    app.tick = app.tick.wrapping_add(1);
                    sync(&mut app, api.as_ref());
                }
            }
        }
    }
}

#[async_trait]
impl Frontend for AgentTui {
    fn manifest(&self) -> FrontendManifest {
        // Every kind this component can render. Declaring them is what lets the
        // runtime route a request here instead of refusing it as unanswerable.
        FrontendManifest::new(FRONTEND_ID, "Agent TUI")
            .with_interactions(InteractionKind::all().iter().copied())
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
    app.refresh_commands(api.commands());
    app.providers = api
        .providers()
        .into_iter()
        .map(|provider| (provider.id.to_string(), provider.display_name))
        .collect();
    app.provider_note = provider_note(api);
    app.interactions.sync(api.pending_interactions());
    app.mode = api.active_mode();
    app.session = api.session_id();
    app.session_name = api.session_name();
    app
}

/// Follows the runtime: adopts the session it reports, then pulls its snapshot.
///
/// One place, because every path that re-reads state (a tick, an event, a
/// command's report) must notice a session switch the same way.
fn sync(app: &mut AppState, api: &dyn FrontendApi) {
    app.adopt_session(api.session_id());
    // The name is the runtime's answer, read like the session id is: the model's
    // `session_name` call and `/rename` both land here without the interface
    // knowing which one happened.
    app.session_name = api.session_name();
    app.refresh(api.snapshot());
    app.provider_note = provider_note(api);
    app.expire_notices();
    app.expire_error();
}

/// What to say when a provider is registered but serves no model.
///
/// The catalog status carries the provider's own explanation — "not signed in",
/// an outage — so the interface repeats it instead of guessing or claiming there
/// is no provider at all.
fn provider_note(api: &dyn FrontendApi) -> Option<String> {
    let catalog = api.model_catalog();
    if catalog.providers.is_empty() {
        return None;
    }
    if catalog
        .providers
        .iter()
        .any(|entry| !entry.models.is_empty())
    {
        return None;
    }
    let error = catalog
        .providers
        .iter()
        .find_map(|entry| entry.error.clone());
    Some(match error {
        Some(error) => format!("unavailable: {error}"),
        None => "not signed in — /login".to_string(),
    })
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
    // A menu owns the wheel, and so does a request: scrolling behind a modal
    // would move the transcript under an answer that is still being chosen.
    if app.completion_open() || app.interactions.is_open() {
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
        sync(app, api);
    }
    if let HarnessEvent::Interaction(interaction) = event {
        match interaction.kind {
            InteractionEventKind::Requested => {
                // The request is the only popup that may be open: a completion
                // list behind it would take the keys back as soon as it closed.
                app.dismiss_completion();
                app.interactions.requested(interaction.pending.clone());
            }
            InteractionEventKind::Resolved => {
                app.interactions.resolved(&interaction.pending.id);
            }
        }
    }
}

/// Handles one key press. Returns `true` when the frontend should stop.
pub async fn handle_key(
    app: &mut AppState,
    api: &dyn FrontendApi,
    key: KeyEvent,
) -> Result<bool, FrontendError> {
    // An open request owns every key except the two that can always end the
    // interface: a dialog must never trap the user.
    if app.interactions.is_open() && !quit_or_abort(key) {
        return handle_interaction_key(app, api, key).await;
    }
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

    // Shift+Tab cycles the modes an extension offers (Guardrails' plan/auto/…)
    // without the interface knowing what a mode means.
    if key.code == KeyCode::BackTab && !key.modifiers.contains(KeyModifiers::CONTROL) {
        return cycle_mode(app, api).await;
    }

    let action = keys::action_for(key, app.is_running());
    if action == Action::OpenSessions {
        if !sessions::open(app, api) {
            app.record_error("a prompt is already open; answer or close it first");
        }
        return Ok(false);
    }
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
        Outcome::CopyInput(text) => {
            // OSC 52: the terminal copies without the interface knowing which
            // clipboard tool the desktop has, and it works over ssh.
            use std::io::Write as _;
            let mut stdout = std::io::stdout();
            let encoded = base64(text.as_bytes());
            write!(stdout, "\x1b]52;c;{encoded}\x07")
                .and_then(|()| stdout.flush())
                .map_err(|error| FrontendError::Io(error.to_string()))?;
            app.record_notice("line copied to the clipboard");
            Ok(false)
        }
        Outcome::OpenSessions => {
            if !sessions::open(app, api) {
                app.record_error("a prompt is already open; answer or close it first");
            }
            Ok(false)
        }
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

/// Switches to the next mode, in the order the extension lists them.
async fn cycle_mode(app: &mut AppState, api: &dyn FrontendApi) -> Result<bool, FrontendError> {
    let modes = api.modes();
    if modes.is_empty() {
        app.record_error("no modes are available in this runtime");
        return Ok(false);
    }
    let current = api.active_mode().map(|mode| mode.id);
    let next = current
        .as_ref()
        .and_then(|id| modes.iter().position(|mode| &mode.id == id))
        .map_or(0, |index| (index + 1) % modes.len());
    apply_mode(app, api, &modes[next].id).await;
    Ok(false)
}

/// Switches the mode and reports what happened, in one place.
async fn apply_mode(app: &mut AppState, api: &dyn FrontendApi, id: &str) {
    match api.set_mode(id).await {
        Ok(mode) => {
            let suffix = if mode.description.is_empty() {
                String::new()
            } else {
                format!(" — {}", mode.description)
            };
            app.mode = Some(mode.clone());
            app.record_notice(format!("mode set to {}{suffix}", mode.name));
        }
        Err(error) => app.record_error(format!("mode: {error}")),
    }
}

/// Standard base64 (RFC 4648), for the OSC 52 clipboard sequence.
///
/// Inline rather than a dependency: the alphabet and three lines of bit shuffling
/// are the whole algorithm, and the interface needs it once.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let quad = [
            b[0] >> 2,
            (b[0] & 0b11) << 4 | b[1] >> 4,
            (b[1] & 0b1111) << 2 | b[2] >> 6,
            b[2] & 0b11_1111,
        ];
        for (index, value) in quad.iter().enumerate() {
            if index < chunk.len() + 1 {
                out.push(char::from(ALPHABET[*value as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// True for the keys that keep their global meaning while a request is open.
fn quit_or_abort(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(key.code, KeyCode::Char('c' | 'q' | 'd'))
}

/// Routes one key press into the open request.
///
/// The component decides what the key means; this only performs the effect:
/// submit the answer to the runtime, dismiss the request, or keep it open with the
/// rejection shown in the popup.
async fn handle_interaction_key(
    app: &mut AppState,
    api: &dyn FrontendApi,
    key: KeyEvent,
) -> Result<bool, FrontendError> {
    // A local picker is answered by the frontend that opened it: the queue keeps
    // the answer and the loop dispatches it, so it never reaches the runtime.
    let local = app.interactions.is_local();
    let Some(open) = app.interactions.open_mut() else {
        return Ok(false);
    };
    let id = open.id().clone();
    match open.handle_key(key) {
        KeyOutcome::Redraw => Ok(false),
        KeyOutcome::Cancel => {
            if local {
                app.local_picker = None;
                app.interactions.close_open();
                return Ok(false);
            }
            match api
                .cancel_interaction(&id, CancellationReason::User, None)
                .await
            {
                Ok(()) => app.interactions.close_open(),
                Err(error) => refuse(app, error.to_string()),
            }
            Ok(false)
        }
        KeyOutcome::Submit(answer) => {
            if local {
                app.interactions.store_local_answer(answer);
                if app.local_picker.take().is_some() {
                    let answer = app.interactions.take_local_answer();
                    if let Some(answer) = answer {
                        return Ok(sessions::apply_answer(app, api, &answer).await);
                    }
                }
                return Ok(false);
            }
            match api
                .respond_interaction(InteractionResponse::new(id, answer))
                .await
            {
                Ok(()) => app.interactions.close_open(),
                // The runtime is the authority: show why it said no and keep the
                // request open so it can be answered again.
                Err(error) => refuse(app, error.to_string()),
            }
            Ok(false)
        }
    }
}

fn refuse(app: &mut AppState, reason: String) {
    if let Some(open) = app.interactions.open_mut() {
        open.refuse(reason);
    }
}

/// Applies a command outcome, from an inline command or a spawned one.
///
/// Returns true when the interface should close.
async fn apply_command_report(
    app: &mut AppState,
    api: &dyn FrontendApi,
    report: CommandReport,
) -> Result<bool, FrontendError> {
    sync(app, api);
    // A command may have switched the mode (/mode, /guardrails mode …): read it
    // back rather than guessing which command changes what.
    app.mode = api.active_mode();
    for notice in report.notices {
        app.record_notice(notice);
    }
    if let Some(error) = report.error {
        app.record_error(error);
    }
    if let Some(prompt) = report.prompt
        && let Err(error) = submit(app, api, &prompt).await
    {
        app.record_error(error.to_string());
    }
    if report.quit {
        app.quit = true;
    }
    Ok(report.quit)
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
///
/// The interface owns two things here: `/help`, which lists what the runtime
/// registered, and `/skill:<name>`, which activates a package. Everything else is
/// a command the runtime provides — a built-in or one an extension registered.
pub async fn handle_command(
    app: &mut AppState,
    api: &dyn FrontendApi,
    invocation: command::Invocation,
) -> Result<bool, FrontendError> {
    match invocation {
        command::Invocation::InvalidSkill(message) => {
            app.record_error(message);
            Ok(false)
        }
        command::Invocation::Skill(skill) => {
            let name = skill.name.to_string();
            match api.activate_skill(&name, &skill.arguments.raw).await {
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
                    let prompt = if activation.already_active {
                        if skill.arguments.raw.trim().is_empty() {
                            format!("Continue with the `{name}` skill.")
                        } else {
                            skill.arguments.raw.trim().to_string()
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
        command::Invocation::Slash { name, arguments } => {
            if name == "help" {
                show_help(app, api);
                return Ok(false);
            }
            // `/resume` (and its aliases) is the interface's own: it presents the
            // picker, and the runtime still lists, claims and loads the session.
            // With no argument it lists; with one it follows that id or prefix.
            if command::is_local(&name) {
                let typed = arguments.trim();
                if typed.is_empty() {
                    if !sessions::open(app, api) {
                        app.record_error("a prompt is already open; answer or close it first");
                    }
                    return Ok(false);
                }
                let sessions = api.sessions();
                let matches: Vec<String> = sessions
                    .iter()
                    .filter(|session| session.id().starts_with(typed))
                    .map(|session| session.id().to_string())
                    .collect();
                match matches.as_slice() {
                    [] => app.record_error(format!(
                        "no session matches `{typed}` — run /resume to list them"
                    )),
                    [id] => {
                        sessions::resume(app, api, id).await;
                    }
                    _ => app.record_error(format!(
                        "`{typed}` matches {} sessions — run /resume to pick one",
                        matches.len()
                    )),
                }
                return Ok(false);
            }
            // A command may block on a user interaction, and this loop is what
            // presents and answers that interaction. So a command never runs
            // here: it runs on its own task and reports back. Without a channel
            // (a unit test driving keys directly) it runs inline, which is what
            // the synchronous command tests want.
            if let (Some(sink), Some(runtime)) = (app.command_sink.clone(), app.api.clone()) {
                tokio::spawn(async move {
                    let report = match runtime.0.run_command(&name, &arguments).await {
                        Ok(outcome) => CommandReport::from(outcome),
                        Err(error) => CommandReport {
                            error: Some(format!("{error} — try /help")),
                            ..CommandReport::default()
                        },
                    };
                    let _ = sink.send(report);
                });
                return Ok(false);
            }
            let report = match api.run_command(&name, &arguments).await {
                Ok(outcome) => CommandReport::from(outcome),
                Err(error) => {
                    app.record_error(format!("{error} — try /help"));
                    return Ok(false);
                }
            };
            apply_command_report(app, api, report).await
        }
    }
}

/// `/help`: one row per registered command, then the interface's own syntax.
fn show_help(app: &mut AppState, api: &dyn FrontendApi) {
    app.refresh_commands(api.commands());
    let mut lines = Vec::new();
    // One row per command: `/help` shares the transcript with the conversation,
    // so the subcommands stay in the command that owns them.
    for descriptor in &app.commands {
        lines.push(descriptor.help_line());
    }
    for line in command::LOCAL_HELP_LINES {
        lines.push(line.to_string());
    }
    app.record_notices(lines);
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
        commands: Mutex<Vec<harness_api::CommandDescriptor>>,
        command_calls: Mutex<Vec<(String, String)>>,
        command_outcomes: Mutex<std::collections::BTreeMap<String, harness_api::CommandOutcome>>,
        marketplace_results: Mutex<Vec<harness_api::MarketplaceSkill>>,
        installs: Mutex<Vec<(String, harness_api::InstallScope)>>,
        remove_error: Mutex<Option<harness_api::HarnessError>>,
        sender: Mutex<Option<tokio::sync::mpsc::Sender<harness_api::EventEnvelope>>>,
        pending_interactions: Mutex<Vec<harness_api::PendingInteraction>>,
        interaction_responses: Mutex<Vec<harness_api::InteractionResponse>>,
        interaction_cancels:
            Mutex<Vec<(harness_api::InteractionId, harness_api::CancellationReason)>>,
        respond_error: Mutex<Option<harness_api::HarnessError>>,
        sessions: Mutex<Vec<harness_api::SessionSummary>>,
        session_id: Mutex<Option<String>>,
        session_name: Mutex<Option<String>>,
        resume_calls: Mutex<Vec<String>>,
        resume_error: Mutex<Option<harness_api::HarnessError>>,
        modes: Mutex<Vec<harness_api::ModeInfo>>,
        active_mode: Mutex<Option<harness_api::ModeInfo>>,
        mode_calls: Mutex<Vec<String>>,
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
                commands: Mutex::new(test_commands()),
                command_calls: Mutex::new(Vec::new()),
                command_outcomes: Mutex::new(std::collections::BTreeMap::new()),
                marketplace_results: Mutex::new(Vec::new()),
                installs: Mutex::new(Vec::new()),
                remove_error: Mutex::new(None),
                sender: Mutex::new(None),
                pending_interactions: Mutex::new(Vec::new()),
                interaction_responses: Mutex::new(Vec::new()),
                interaction_cancels: Mutex::new(Vec::new()),
                respond_error: Mutex::new(None),
                sessions: Mutex::new(Vec::new()),
                session_id: Mutex::new(Some("current".into())),
                session_name: Mutex::new(Some("current".into())),
                resume_calls: Mutex::new(Vec::new()),
                resume_error: Mutex::new(None),
                modes: Mutex::new(Vec::new()),
                active_mode: Mutex::new(None),
                mode_calls: Mutex::new(Vec::new()),
            })
        }

        /// Offers modes, the first one active, the way Guardrails does.
        fn with_modes(self: &Arc<Self>, modes: &[(&str, &str)]) -> Arc<Self> {
            let info = modes
                .iter()
                .map(|(id, name)| harness_api::ModeInfo::new(*id, *name))
                .collect::<Vec<_>>();
            *self.active_mode.lock().unwrap() = info.first().cloned();
            *self.modes.lock().unwrap() = info;
            self.clone()
        }

        fn mode_calls(&self) -> Vec<String> {
            self.mode_calls.lock().unwrap().clone()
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

        #[allow(dead_code)]
        fn installs(&self) -> Vec<(String, harness_api::InstallScope)> {
            self.installs.lock().unwrap().clone()
        }

        fn command_calls(&self) -> Vec<(String, String)> {
            self.command_calls.lock().unwrap().clone()
        }

        fn set_outcome(&self, name: &str, outcome: harness_api::CommandOutcome) {
            self.command_outcomes
                .lock()
                .unwrap()
                .insert(name.to_string(), outcome);
        }

        fn aborts(&self) -> usize {
            *self.aborts.lock().unwrap()
        }

        #[allow(dead_code)]
        fn reloads(&self) -> usize {
            *self.reloads.lock().unwrap()
        }

        #[allow(dead_code)]
        fn fail_reload(&self, error: harness_api::HarnessError) {
            *self.reload_error.lock().unwrap() = Some(error);
        }

        fn fail_prompt(&self, error: harness_api::HarnessError) {
            *self.prompt_error.lock().unwrap() = Some(error);
        }

        fn interaction_responses(&self) -> Vec<harness_api::InteractionResponse> {
            self.interaction_responses.lock().unwrap().clone()
        }

        fn interaction_cancels(
            &self,
        ) -> Vec<(harness_api::InteractionId, harness_api::CancellationReason)> {
            self.interaction_cancels.lock().unwrap().clone()
        }

        fn set_pending(&self, pending: Vec<harness_api::PendingInteraction>) {
            *self.pending_interactions.lock().unwrap() = pending;
        }

        fn fail_respond(&self, error: harness_api::HarnessError) {
            *self.respond_error.lock().unwrap() = Some(error);
        }

        fn set_sessions(&self, sessions: Vec<harness_api::SessionSummary>) {
            *self.sessions.lock().unwrap() = sessions;
        }

        fn resume_calls(&self) -> Vec<String> {
            self.resume_calls.lock().unwrap().clone()
        }

        fn fail_resume(&self, error: harness_api::HarnessError) {
            *self.resume_error.lock().unwrap() = Some(error);
        }
    }

    #[async_trait]
    impl harness_api::InteractionHost for MockRuntime {
        async fn respond_interaction(
            &self,
            response: harness_api::InteractionResponse,
        ) -> Result<(), harness_api::HarnessError> {
            if let Some(error) = self.respond_error.lock().unwrap().clone() {
                return Err(error);
            }
            self.interaction_responses.lock().unwrap().push(response);
            Ok(())
        }

        async fn cancel_interaction(
            &self,
            id: &harness_api::InteractionId,
            reason: harness_api::CancellationReason,
            _detail: Option<String>,
        ) -> Result<(), harness_api::HarnessError> {
            self.interaction_cancels
                .lock()
                .unwrap()
                .push((id.clone(), reason));
            Ok(())
        }

        fn pending_interactions(&self) -> Vec<harness_api::PendingInteraction> {
            self.pending_interactions.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl harness_api::CommandApi for MockRuntime {
        fn command_snapshot(&self) -> AgentSnapshot {
            self.snapshot.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl FrontendApi for MockRuntime {
        fn snapshot(&self) -> AgentSnapshot {
            self.snapshot.lock().unwrap().clone()
        }
        fn modes(&self) -> Vec<harness_api::ModeInfo> {
            self.modes.lock().unwrap().clone()
        }

        fn active_mode(&self) -> Option<harness_api::ModeInfo> {
            self.active_mode.lock().unwrap().clone()
        }

        async fn set_mode(
            &self,
            id: &str,
        ) -> Result<harness_api::ModeInfo, harness_api::HarnessError> {
            self.mode_calls.lock().unwrap().push(id.to_string());
            let found = self
                .modes
                .lock()
                .unwrap()
                .iter()
                .find(|mode| mode.id == id)
                .cloned();
            let Some(mode) = found else {
                return Err(harness_api::HarnessError::Message(format!(
                    "unknown mode `{id}`"
                )));
            };
            *self.active_mode.lock().unwrap() = Some(mode.clone());
            Ok(mode)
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
            vec![model_info("stealth/glyph-cluster:free".into())]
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

        fn sessions(&self) -> Vec<harness_api::SessionSummary> {
            self.sessions.lock().unwrap().clone()
        }

        fn session_id(&self) -> Option<String> {
            self.session_id.lock().unwrap().clone()
        }

        fn session_name(&self) -> Option<String> {
            self.session_name.lock().unwrap().clone()
        }

        async fn rename_session(
            &self,
            name: &str,
        ) -> Result<harness_api::SessionSummary, harness_api::HarnessError> {
            *self.session_name.lock().unwrap() = Some(name.to_string());
            let meta = self.sessions.lock().unwrap().first().map_or_else(
                || harness_api::SessionMeta {
                    version: 1,
                    id: "current".into(),
                    name: String::new(),
                    title: String::new(),
                    workspace: std::env::current_dir().unwrap_or_default(),
                    created_at: 0,
                    updated_at: 0,
                    model: None,
                    messages: 1,
                    active: None,
                },
                |session| session.meta.clone(),
            );
            let mut meta = meta;
            meta.name = name.to_string();
            Ok(harness_api::SessionSummary::new(meta, true))
        }

        async fn resume_session(
            &self,
            id: &str,
        ) -> Result<harness_api::SessionSummary, harness_api::HarnessError> {
            if let Some(error) = self.resume_error.lock().unwrap().clone() {
                return Err(error);
            }
            let summary = self
                .sessions
                .lock()
                .unwrap()
                .iter()
                .find(|session| session.id() == id)
                .cloned()
                .ok_or_else(|| harness_api::HarnessError::Message(format!("no session `{id}`")))?;
            self.resume_calls.lock().unwrap().push(id.to_string());
            Ok(summary)
        }

        fn commands(&self) -> Vec<harness_api::CommandDescriptor> {
            self.commands.lock().unwrap().clone()
        }

        async fn run_command(
            &self,
            name: &str,
            args: &str,
        ) -> Result<harness_api::CommandOutcome, harness_api::HarnessError> {
            self.command_calls
                .lock()
                .unwrap()
                .push((name.to_string(), args.to_string()));
            if let Some(outcome) = self.command_outcomes.lock().unwrap().get(name).cloned() {
                return Ok(outcome);
            }
            // Canned outcomes that mirror what the runtime's built-ins answer,
            // so the interface tests exercise rendering, not command semantics.
            Ok(match name {
                "clear" => {
                    // What the runtime does: the conversation is gone and the
                    // session the frontend is on has a new id.
                    let mut snapshot = self.snapshot.lock().unwrap().clone();
                    let system = snapshot.messages.first().cloned();
                    snapshot.messages = Arc::new(system.into_iter().collect());
                    snapshot.usage = harness_api::UsageTotals::default();
                    self.set_snapshot(snapshot);
                    *self.session_id.lock().unwrap() = Some("session-c1e02".into());
                    harness_api::CommandOutcome::notice(
                        "new session session-c1e02 — the previous one is stored; /resume lists it",
                    )
                }
                "reload" => harness_api::CommandOutcome::notice(
                    "reloaded 2 extension(s), 3 model(s), model Flint (12 ms)",
                ),
                "tools" => {
                    let tools = self.snapshot.lock().unwrap().tools.clone();
                    if tools.is_empty() {
                        harness_api::CommandOutcome::notice("no tools registered")
                    } else {
                        harness_api::CommandOutcome::notice(format!(
                            "{} tool(s): {}",
                            tools.len(),
                            tools
                                .iter()
                                .map(|tool| tool.name.clone())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    }
                }
                "quit" | "q" | "exit" => harness_api::CommandOutcome::quit(),
                other => {
                    return Err(harness_api::HarnessError::UnknownCommand(other.to_string()));
                }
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
                models: vec![model_info("stealth/glyph-cluster:free".into())],
                tools: snapshot.tools.clone(),
                model: snapshot.model.map(|model| (*model).clone()),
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
            display_name: "Glyph Cluster".into(),
            api_format: harness_api::ApiFormat::OpenAiChatCompletions,
            context_window: 262_144,
            max_output_tokens: None,
            supports_reasoning: true,
            supported_modalities: vec![Modality::Text],
            pricing: None,
            cost_class: CostClass::VerifiedFree,
            base_url: None,
            ..ModelInfo::default()
        }
    }

    /// The descriptors the mock runtime reports, mirroring the built-ins.
    fn test_commands() -> Vec<harness_api::CommandDescriptor> {
        use harness_api::CommandDescriptor;
        vec![
            CommandDescriptor::new(
                "reload",
                "re-run the extension lifecycle (shutdown, initialize, register)",
            ),
            CommandDescriptor::new("tools", "list the tools the model can call"),
            CommandDescriptor::new(
                "skills",
                "list skills; search, info, update, remove, or a name to install",
            )
            .with_alias("skill")
            .with_argument_hint("[search|info|update|remove] <name>"),
            CommandDescriptor::new("context", "write what is sent to the model"),
            CommandDescriptor::new("help", "show this list"),
            CommandDescriptor::new("quit", "leave the interface").with_aliases(&["q", "exit"]),
        ]
    }

    fn snapshot_with(model: bool) -> AgentSnapshot {
        let mut snapshot = AgentSnapshot::empty();
        if model {
            snapshot.model = Some(std::sync::Arc::new(model_info(
                "stealth/glyph-cluster:free".into(),
            )));
        }
        snapshot
    }

    /// Renders with the ASCII pack, so assertions never depend on Nerd Font
    /// glyphs being present in the build environment.
    fn render_ascii(app: &mut AppState, width: u16, height: u16) -> String {
        app.icons = icons::IconPack::Ascii;
        render(app, width, height)
    }

    /// How much the cache saves, on a transcript the size of a long session.
    ///
    /// Not an assertion about wall-clock in CI (shared runners vary too much to
    /// assert on milliseconds); it prints the two numbers so the recorded
    /// measurement in `docs/benchmarks/transcript-cache.md` can be reproduced.
    #[test]
    #[ignore = "measurement; run with --ignored --nocapture"]
    fn measure_the_transcript_cache() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        app.icons = icons::IconPack::Ascii;
        let mut messages = vec![Message::System(harness_api::SystemMessage::text("p", 0))];
        for index in 0..400 {
            messages.push(Message::User(harness_api::UserMessage::text(
                format!("question {index} {}", "word ".repeat(30)),
                0,
            )));
            let mut assistant = AssistantMessage::pending(
                harness_api::ApiFormat::OpenAiChatCompletions,
                "command-code".into(),
                "m",
                ThinkingLevel::Off,
            );
            assistant.content.push(Content::text("answer ".repeat(60)));
            messages.push(Message::Assistant(assistant));
        }
        app.snapshot.messages = std::sync::Arc::new(messages);
        let width = 120usize;

        let started = std::time::Instant::now();
        for _ in 0..20 {
            let _ = ui::transcript_lines(&app, width);
        }
        let uncached = started.elapsed() / 20;

        app.refresh_transcript(width);
        let started = std::time::Instant::now();
        for _ in 0..20 {
            let _ = app.transcript.to_vec();
        }
        let cached = started.elapsed() / 20;
        println!(
            "{} messages: rebuild {uncached:?}, cache hit {cached:?}, {} lines",
            app.snapshot.messages.len(),
            app.transcript.to_vec().len()
        );
    }

    /// The two invalidation holes a block-count key had: a streaming text block
    /// grows in place (the block count never changes), and a capped notice list
    /// keeps its length while its contents are replaced.
    #[test]
    fn the_cache_notices_growing_text_and_replaced_notices() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        app.icons = icons::IconPack::Ascii;
        render(&mut app, 100, 30);
        let baseline = app.transcript.rebuilds;

        // A streaming message whose one text block grows: same block count, new
        // content, so the frame must rebuild.
        let mut streaming = AssistantMessage::pending(
            harness_api::ApiFormat::OpenAiChatCompletions,
            "command-code".into(),
            "m",
            ThinkingLevel::Off,
        );
        streaming.content.push(Content::text("first"));
        app.snapshot.streaming_message = Some(Arc::new(streaming.clone()));
        render(&mut app, 100, 30);
        let after_first = app.transcript.rebuilds;
        assert_eq!(after_first, baseline + 1, "the first delta renders");

        // Same number of blocks, longer text.
        if let Some(Content::Text(text)) = streaming.content.first_mut() {
            text.text.push_str(" and more");
        }
        app.snapshot.streaming_message = Some(Arc::new(streaming));
        render(&mut app, 100, 30);
        assert_eq!(
            app.transcript.rebuilds,
            after_first + 1,
            "a delta inside the open block renders too"
        );

        // A capped notice list: push past the cap, then one more. The length stops
        // changing, so the revision is what has to move.
        app.snapshot.streaming_message = None;
        for index in 0..40 {
            app.record_notice(format!("notice {index}"));
        }
        render(&mut app, 100, 30);
        let full = app.transcript.rebuilds;
        app.record_notice("notice 41");
        render(&mut app, 100, 30);
        assert_eq!(
            app.transcript.rebuilds,
            full + 1,
            "a notice that replaces the oldest still renders"
        );
    }

    /// The transcript lines are the expensive part of a frame, and the loop draws
    /// on every streamed delta and every tick. They must be reused until one of
    /// their inputs changes — and invalidated when one does.
    #[test]
    fn the_transcript_is_rebuilt_only_when_an_input_changes() {
        let runtime = MockRuntime::new(conversation_snapshot());
        let mut app = bootstrap(runtime.as_ref());
        app.icons = icons::IconPack::Ascii;
        let width = 100u16;

        render(&mut app, width, 30);
        let first = app.transcript.rebuilds;
        assert_eq!(first, 1, "the first draw builds the lines");

        // A second draw with nothing changed reuses them.
        render(&mut app, width, 30);
        assert_eq!(
            app.transcript.rebuilds, first,
            "an unchanged frame reuses the cached lines"
        );

        // A tick that only advances the animation counter changes nothing.
        app.tick += 1;
        render(&mut app, width, 30);
        assert_eq!(app.transcript.rebuilds, first, "a tick does not rebuild");

        // A new width rewraps.
        render(&mut app, 60, 30);
        assert_eq!(
            app.transcript.rebuilds,
            first + 1,
            "a resize rebuilds the lines"
        );

        // A new message does too.
        let mut snapshot = app.snapshot.clone();
        let mut messages = (*snapshot.messages).clone();
        messages.push(Message::User(harness_api::UserMessage::text("again", 0)));
        snapshot.messages = Arc::new(messages);
        app.refresh(snapshot);
        render(&mut app, 60, 30);
        assert_eq!(
            app.transcript.rebuilds,
            first + 2,
            "a new message rebuilds the lines"
        );

        // A palette change restyles every line, so it must rebuild as well.
        app.palette = app.palette.clone();
        app.icons = icons::IconPack::Nerd;
        render(&mut app, 60, 30);
        assert_eq!(
            app.transcript.rebuilds,
            first + 3,
            "a glyph pack change rebuilds the lines"
        );
    }

    /// A prompt holding glyphs wider than one cell: the box must keep its right
    /// wall in the last column, which it can only do if the body was measured in
    /// columns. Counting characters instead pushed the wall off the frame.
    #[test]
    fn a_wide_glyph_prompt_keeps_its_right_wall() {
        let width = 40u16;
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        app.design = crate::design::from_name("cards").expect("cards");
        app.icons = icons::IconPack::Ascii;
        // The failing shape is a text whose character count fits the box but
        // whose column count does not: counting characters let it through and the
        // right wall was pushed off the frame.
        for text in [
            "日本語のテキストを入力しています。これは長い入力です。",
            "🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂🙂",
            "ab日本cd",
            "ascii only",
        ] {
            app.input.set(text);
            let buffer = render_buffer(&mut app, width, 20);
            // Find the box: the row whose first cell is its top-left corner.
            let top = (0..buffer.area.height)
                .find(|y| buffer[(0, *y)].symbol() == "╭")
                .unwrap_or_else(|| panic!("no prompt box for {text:?}"));
            for y in top..top + 3 {
                let last = buffer[(width - 1, y)].symbol();
                assert!(
                    last == "│" || last == "╮" || last == "╯",
                    "row {y} of the box lost its right wall for {text:?}: {last:?}"
                );
            }
        }
    }

    fn render_buffer(app: &mut AppState, width: u16, height: u16) -> ratatui::buffer::Buffer {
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

    fn render(app: &mut AppState, width: u16, height: u16) -> String {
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

    fn backtab() -> KeyEvent {
        KeyEvent::new(
            crossterm::event::KeyCode::BackTab,
            crossterm::event::KeyModifiers::SHIFT,
        )
    }

    fn session(
        id: &str,
        title: &str,
        workspace: &str,
        updated_at: i64,
    ) -> harness_api::SessionSummary {
        harness_api::SessionSummary::new(
            harness_api::SessionMeta {
                version: 1,
                id: id.into(),
                name: String::new(),
                title: title.into(),
                workspace: std::path::PathBuf::from(workspace),
                created_at: updated_at,
                updated_at,
                model: None,
                messages: 4,
                active: None,
            },
            false,
        )
    }

    fn real_dir(label: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "tui-selector-{label}-{}-{}",
            std::process::id(),
            harness_api::now_millis()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.display().to_string()
    }

    fn ctrl_s() -> KeyEvent {
        KeyEvent::new(
            crossterm::event::KeyCode::Char('s'),
            crossterm::event::KeyModifiers::CONTROL,
        )
    }

    #[tokio::test]
    async fn ctrl_s_opens_the_session_picker_with_both_tabs_and_the_search_line() {
        let here = real_dir("home");
        let elsewhere = real_dir("elsewhere");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![
            session("a", "in this project", &here, 20),
            session("b", "elsewhere entirely", &elsewhere, 10),
        ]);
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));

        handle_key(&mut app, runtime.as_ref(), ctrl_s())
            .await
            .unwrap();

        let open = app.interactions.open().expect("the picker is open");
        assert_eq!(open.request().title, "Resume a session");
        assert_eq!(open.filters().len(), 2, "exactly two tabs");
        assert_eq!(open.filter_label(), Some("All"));
        assert!(open.is_searchable());
        let screen = render_ascii(&mut app, 110, 40);
        assert!(screen.contains("All"), "{screen}");
        assert!(screen.contains("Workspace"), "{screen}");
        assert!(screen.contains("search:"), "{screen}");
        assert!(screen.contains("in this project"), "{screen}");
        assert!(screen.contains("elsewhere entirely"), "{screen}");
        assert!(screen.contains("/tmp/"), "the directory is shown: {screen}");
        assert_eq!(app.local_picker, Some(crate::app::LocalPicker::Sessions));
    }

    #[tokio::test]
    async fn the_workspace_tab_removes_sessions_from_another_directory() {
        let here = real_dir("ws-home");
        let elsewhere = real_dir("ws-other");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![
            session("a", "in this project", &here, 20),
            session("b", "elsewhere entirely", &elsewhere, 10),
        ]);
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));
        handle_key(&mut app, runtime.as_ref(), ctrl_s())
            .await
            .unwrap();

        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Right),
        )
        .await
        .unwrap();
        assert_eq!(
            app.interactions.open().expect("open").filter_label(),
            Some("Workspace")
        );
        let screen = render_ascii(&mut app, 110, 40);
        assert!(screen.contains("in this project"), "{screen}");
        assert!(
            !screen.contains("elsewhere entirely"),
            "another directory is not in this workspace:\n{screen}"
        );
    }

    #[tokio::test]
    async fn enter_resumes_the_highlighted_session_and_follows_its_workspace() {
        let here = real_dir("resume-home");
        let elsewhere = real_dir("resume-other");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![
            session("a", "the newest", &here, 30),
            session("b", "the other one", &elsewhere, 20),
        ]);
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));
        handle_key(&mut app, runtime.as_ref(), ctrl_s())
            .await
            .unwrap();
        // The newest resumable session is preselected; Enter takes it.
        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Enter),
        )
        .await
        .unwrap();

        assert_eq!(runtime.resume_calls(), vec!["a".to_string()]);
        assert!(app.interactions.open().is_none(), "the picker closes");
        assert_eq!(app.local_picker, None);
        assert_eq!(
            app.root,
            std::path::PathBuf::from(here),
            "the interface follows the resumed workspace"
        );
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.contains("resumed `the newest`")),
            "{:?}",
            app.notices
        );
    }

    #[tokio::test]
    async fn slash_resume_opens_the_same_picker_as_ctrl_s() {
        let here = real_dir("slash-open");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![session("a", "in this project", &here, 10)]);
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));

        submit(&mut app, runtime.as_ref(), "/resume").await;

        let open = app.interactions.open().expect("the picker is open");
        assert_eq!(open.request().title, "Resume a session");
        assert_eq!(app.local_picker, Some(crate::app::LocalPicker::Sessions));
        assert!(app.commands.iter().any(|command| command.name == "resume"));
        assert!(runtime.resume_calls().is_empty(), "listing is not resuming");
    }

    #[tokio::test]
    async fn slash_resume_follows_an_id_and_reports_an_unknown_one() {
        let here = real_dir("slash-id");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![
            session("keep-this", "in this project", &here, 10),
            session("keep-that", "in this project", &here, 20),
        ]);
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));

        submit(&mut app, runtime.as_ref(), "/resume keep-this").await;
        assert_eq!(runtime.resume_calls(), vec!["keep-this".to_string()]);
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.contains("resumed `in this project`"))
        );

        // A prefix that names more than one session is refused, not guessed.
        submit(&mut app, runtime.as_ref(), "/resume keep-").await;
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("matches 2 sessions")),
            "{:?}",
            app.error
        );
        assert_eq!(runtime.resume_calls().len(), 1);

        submit(&mut app, runtime.as_ref(), "/resume nope").await;
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("no session matches")),
            "{:?}",
            app.error
        );
    }

    #[tokio::test]
    async fn resuming_into_another_workspace_moves_the_interface_root() {
        let here = real_dir("cross-home");
        let elsewhere = real_dir("cross-other");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![
            session("a", "in this project", &here, 10),
            session("b", "from the other project", &elsewhere, 20),
        ]);
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));
        handle_key(&mut app, runtime.as_ref(), ctrl_s())
            .await
            .unwrap();
        // The default is the newest (b); Down moves to a and back up to b.
        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Enter),
        )
        .await
        .unwrap();
        assert_eq!(runtime.resume_calls(), vec!["b".to_string()]);
        assert_eq!(app.root, std::path::PathBuf::from(elsewhere));
    }

    #[tokio::test]
    async fn a_refused_resume_is_reported_and_keeps_the_workspace() {
        let here = real_dir("refused-home");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![session("a", "target", &here, 10)]);
        runtime.fail_resume(harness_api::HarnessError::Message(
            "session `a` is in use by process 42".into(),
        ));
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));
        handle_key(&mut app, runtime.as_ref(), ctrl_s())
            .await
            .unwrap();
        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Enter),
        )
        .await
        .unwrap();
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("in use by process 42")),
            "{:?}",
            app.error
        );
        assert_eq!(app.root, std::path::PathBuf::from(&here));
    }

    #[tokio::test]
    async fn typing_searches_and_escape_clears_then_closes_without_resuming() {
        let here = real_dir("search-home");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![
            session("a", "alpha", &here, 20),
            session("b", "beta", &here, 10),
        ]);
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));
        handle_key(&mut app, runtime.as_ref(), ctrl_s())
            .await
            .unwrap();

        for character in "beta".chars() {
            handle_key(
                &mut app,
                runtime.as_ref(),
                KeyEvent::new(
                    crossterm::event::KeyCode::Char(character),
                    crossterm::event::KeyModifiers::NONE,
                ),
            )
            .await
            .unwrap();
        }
        let screen = render_ascii(&mut app, 110, 40);
        assert!(screen.contains("beta"), "{screen}");
        assert!(
            !screen.contains("alpha"),
            "the search filters rows:\n{screen}"
        );

        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Esc),
        )
        .await
        .unwrap();
        assert!(
            app.interactions.open().is_some(),
            "esc clears the query first"
        );
        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Esc),
        )
        .await
        .unwrap();
        assert!(
            app.interactions.open().is_none(),
            "then it closes the picker"
        );
        assert!(runtime.resume_calls().is_empty());
    }

    #[tokio::test]
    async fn ctrl_s_is_ignored_while_a_runtime_request_owns_the_keyboard() {
        let here = real_dir("stack-home");
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_sessions(vec![session("a", "target", &here, 10)]);
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));
        app.interactions.requested(harness_api::PendingInteraction {
            id: harness_api::InteractionId::new("policy-1"),
            request: harness_api::InteractionRequest::text(
                harness_api::InteractionOrigin::new("policy"),
                "allow this?",
                harness_api::TextSpec::new("Answer"),
            ),
            session: None,
            created_at: 0,
        });
        handle_key(&mut app, runtime.as_ref(), ctrl_s())
            .await
            .unwrap();
        let open = app.interactions.open().expect("open");
        assert_eq!(
            open.request().title,
            "allow this?",
            "the modal request keeps the screen"
        );
        assert_eq!(
            app.local_picker, None,
            "a picker never covers a request the runtime is waiting on"
        );
        assert!(runtime.resume_calls().is_empty());
        assert!(app.error.is_none(), "{:?}", app.error);
    }

    #[tokio::test]
    async fn an_empty_list_explains_both_tabs() {
        let here = real_dir("empty-home");
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap_at(runtime.as_ref(), std::path::PathBuf::from(&here));
        handle_key(&mut app, runtime.as_ref(), ctrl_s())
            .await
            .unwrap();
        let screen = render_ascii(&mut app, 110, 40);
        assert!(screen.contains("No sessions yet"), "{screen}");
        handle_key(
            &mut app,
            runtime.as_ref(),
            key(crossterm::event::KeyCode::Right),
        )
        .await
        .unwrap();
        let screen = render_ascii(&mut app, 110, 40);
        assert!(screen.contains("No sessions in this workspace"), "{screen}");
    }

    #[tokio::test]
    async fn idle_screen_shows_provider_model_and_unavailable_metrics() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let screen = render_ascii(&mut app, 100, 30);

        // Identity is one line: model, provider, effort. No labels.
        assert!(screen.contains("Glyph Cluster · Command Code"), "{screen}");
        assert!(
            !screen.contains("Provider:"),
            "no labelled column: {screen}"
        );
        // The status rides the prompt's edge, not a footer row.
        assert!(screen.contains(" Idle "), "{screen}");
        assert!(!screen.contains("Status: Idle"), "{screen}");
        // A counter nothing has spent yet is not printed at all.
        assert!(!screen.contains("Input 0"), "{screen}");
        assert!(!screen.contains("unavailable"), "{screen}");
        assert!(
            screen.contains("free"),
            "a verified-free model says so, unpriced"
        );
        // Claude-Code-style chrome: banner, landing panel, prompt marker, hints.
        assert!(
            screen.contains(&format!(
                "own-harness {} · Command Code · Glyph Cluster",
                env!("CARGO_PKG_VERSION")
            )),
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
            "stealth/glyph-cluster:free",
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
        assert!(
            screen.contains("Reply with exactly: HARNESS_OK"),
            "{screen}"
        );
        assert!(screen.contains(" user "), "the prompt is a card:\n{screen}");
        assert!(
            screen.contains(" agent "),
            "the answer is a card:\n{screen}"
        );
        assert!(screen.contains("streaming…"));
        assert!(
            screen.contains(" Streaming · "),
            "status and run age: {screen}"
        );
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
        assert!(
            screen.contains(" Error"),
            "the prompt edge names it: {screen}"
        );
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
        let mut app_app = {
            let mut app = bootstrap(runtime.as_ref());
            app.refresh(snapshot);
            app
        };
        let screen = render(&mut app_app, 100, 30);
        // Compact counters, no labels, only what the provider reported.
        assert!(screen.contains("↑ 10"), "{screen}");
        assert!(screen.contains("↓ 32"), "{screen}");
        assert!(screen.contains("cache 4"), "{screen}");
        assert!(
            screen.contains("total 42"),
            "the panel shows the reported total"
        );
        assert!(
            screen.contains("ctx 42/262k (0%)"),
            "the context is compact: {screen}"
        );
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
        let screen = render(&mut app, 100, 30);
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
        let screen = render(&mut app, 120, 30);
        assert!(screen.contains("extension failed: Command Code Provider"));
        assert!(screen.contains("CMD_API_KEY is not set"));
        assert!(screen.contains("no model"), "{screen}");
    }

    #[tokio::test]
    async fn commands_rejected_by_the_runtime_are_shown() {
        struct FailingRuntime(Arc<MockRuntime>);

        impl harness_api::InteractionHost for FailingRuntime {}

        #[async_trait]
        impl harness_api::CommandApi for FailingRuntime {
            fn command_snapshot(&self) -> AgentSnapshot {
                self.0.snapshot()
            }
        }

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
        let screen = render(&mut app, 120, 30);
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
    async fn clear_starts_a_new_session_and_empties_the_transcript_and_the_history() {
        let runtime = MockRuntime::new(snapshot_with(true));
        // A transcript with one prompt, so both the screen and the history have
        // something to lose.
        let mut snapshot = runtime.snapshot();
        let mut messages = (*snapshot.messages).clone();
        // The transcript always starts with the system prompt; the renderer skips
        // it and draws everything after it.
        messages.push(Message::System(harness_api::SystemMessage::text(
            "system prompt",
            0,
        )));
        messages.push(Message::user_text("the earlier prompt"));
        messages.push(Message::Assistant(AssistantMessage::pending(
            harness_api::ApiFormat::OpenAiChatCompletions,
            "command-code".into(),
            "stealth/glyph-cluster:free",
            ThinkingLevel::Off,
        )));
        snapshot.messages = Arc::new(messages);
        runtime.set_snapshot(snapshot);

        let mut app = bootstrap(runtime.as_ref());
        assert_eq!(app.history, vec!["the earlier prompt".to_string()]);
        assert_eq!(app.snapshot.messages.len(), 3, "system + prompt + answer");
        assert!(app.snapshot.messages.len() > 1, "not the landing panel");
        let before = render_ascii(&mut app, 100, 30);
        assert!(before.contains("the earlier prompt"), "{before}");

        submit(&mut app, runtime.as_ref(), "/clear").await;

        assert_eq!(
            runtime.command_calls(),
            vec![("clear".to_string(), String::new())],
            "the line reaches the runtime's command"
        );
        assert_eq!(
            app.session.as_deref(),
            Some("session-c1e02"),
            "the interface follows the session the runtime moved to"
        );
        assert!(
            app.snapshot.messages.len() == 1,
            "the transcript is emptied: {:?}",
            app.snapshot.messages
        );
        assert!(
            app.history.is_empty(),
            "the new session has sent nothing: {:?}",
            app.history
        );
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.contains("new session")),
            "the command says what happened: {:?}",
            app.notices
        );
        let after = render_ascii(&mut app, 100, 30);
        assert!(!after.contains("the earlier prompt"), "{after}");
        assert!(
            after.contains("new session session-c1e02"),
            "the notice is drawn in the emptied transcript:\n{after}"
        );
        // Once the notice goes, the empty transcript is the landing panel again.
        app.notices.clear();
        let panel = render_ascii(&mut app, 100, 30);
        assert!(
            panel.contains("getting started"),
            "the landing panel is back on an empty transcript:\n{panel}"
        );
    }

    #[tokio::test]
    async fn a_command_outcome_is_rendered_as_notices() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        let quit = submit(&mut app, runtime.as_ref(), "/reload").await;

        assert!(!quit);
        assert_eq!(
            runtime.command_calls(),
            vec![("reload".to_string(), String::new())],
            "the line is dispatched to the runtime, not handled here"
        );
        assert!(runtime.prompts().is_empty(), "a command is never a prompt");
        assert_eq!(app.notices.len(), 1);
        let notice = &app.notices[0];
        assert!(notice.contains("reloaded 2 extension(s)"), "{notice}");
        assert!(notice.contains("model Flint"), "{notice}");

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
        runtime.set_outcome(
            "reload",
            harness_api::CommandOutcome::error("/reload failed: agent is already processing a run"),
        );
        let mut app = bootstrap(runtime.as_ref());

        submit(&mut app, runtime.as_ref(), "/reload").await;

        assert_eq!(runtime.command_calls().len(), 1);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("already processing")),
            "{:?}",
            app.error
        );
        let screen = render(&mut app, 120, 30);
        assert!(screen.contains("/reload failed"));
    }

    #[tokio::test]
    async fn help_lists_the_commands_and_quit_leaves() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());

        submit(&mut app, runtime.as_ref(), "/help").await;
        // One row per registered command, its detail lines, then the
        // interface's own syntax rows.
        assert_eq!(
            app.notices.len(),
            app.commands.len() + command::LOCAL_HELP_LINES.len(),
            "{:?}",
            app.notices
        );
        let screen = render(&mut app, 120, 30);
        assert!(screen.contains("/reload"));
        assert!(screen.contains("/quit"));

        let quit = submit(&mut app, runtime.as_ref(), "/quit").await;
        assert!(quit);
        assert!(app.quit);
        assert_eq!(
            runtime
                .command_calls()
                .last()
                .map(|(name, _)| name.as_str()),
            Some("quit")
        );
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

        assert!(screen.contains("see @notes.txt"), "{screen}");
        assert!(screen.contains("@notes.txt · 1 lines"), "{screen}");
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
        let screen = render(&mut app, 100, 40);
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
            screen.contains("design cards"),
            "the active design (the default) is visible before the first prompt:\n{screen}"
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
        let mut app = bootstrap(runtime.as_ref());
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
        assert_eq!(
            values,
            vec!["/skill:pdf-tools"],
            "the plain `/skills` command does not match `/skill:`"
        );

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
            vec![
                "/context", "/help", "/quit", "/reload", "/resume", "/skills", "/tools"
            ],
        );
        let screen = render_ascii(&mut app, 100, 30);
        assert!(
            screen.contains("/command · 7"),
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
        assert_eq!(
            runtime.command_calls(),
            vec![("reload".to_string(), String::new())],
            "the completed command ran"
        );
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
    async fn the_cards_design_frames_what_the_model_sees_and_fills_the_rest() {
        let mut app = AppState::with_root(conversation_snapshot(), std::env::temp_dir());
        app.design = design::cards();
        let screen = render_ascii(&mut app, 100, 40);

        // A message the model is sent again: framed, with a title in the border.
        // A tool call and its result are titled with the tool's own name.
        for caption in ["user", "agent", "bash"] {
            assert!(
                screen
                    .lines()
                    .any(|line| line.contains('╭') && line.contains(&format!(" {caption} "))),
                "the `{caption}` block is a card:\n{screen}"
            );
        }
        // A card says what it is, what it contains and how it went.
        assert!(
            screen.contains("done in 4 ms"),
            "the tool result footer carries the duration and status:\n{screen}"
        );
        let body_rows = screen
            .lines()
            .filter(|line| line.contains('│') && line.contains("here is the answer"))
            .count();
        assert_eq!(body_rows, 1, "the answer sits inside a framed row");

        // Reasoning is not replayed to the model, so it is a band: no frame, and
        // not framed even though it sits between two cards.
        assert!(
            screen.contains("weighing the options"),
            "the reasoning is still shown:\n{screen}"
        );
        assert!(
            !screen
                .lines()
                .any(|line| line.contains('╭') && line.contains(" thinking ")),
            "reasoning is a band, not a card:\n{screen}"
        );
    }

    #[tokio::test]
    async fn a_failed_tool_result_is_still_a_card() {
        // A tool that fails is reported back to the model, so the row is part of
        // the conversation: a card with a failed footer, not a local-only band.
        let mut snapshot = conversation_snapshot();
        snapshot.messages = Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("p", 0)),
            Message::ToolResult(harness_api::ToolResultMessage {
                tool_call_id: "1".into(),
                tool_name: "bash".into(),
                content: vec![Content::text("permission denied")],
                details: None,
                usage: None,
                is_error: true,
                duration_ms: Some(7),
                timestamp: 0,
            }),
        ]);
        let mut app = AppState::with_root(snapshot, std::env::temp_dir());
        app.design = design::cards();
        let screen = render_ascii(&mut app, 100, 40);
        assert!(
            screen.contains('╭') && screen.contains(" bash "),
            "the failed result keeps its card and its tool name:\n{screen}"
        );
        assert!(
            screen.contains("failed in 7 ms"),
            "the footer says what happened:\n{screen}"
        );
    }

    #[tokio::test]
    async fn a_card_spans_the_transcript_width() {
        let mut app = AppState::with_root(conversation_snapshot(), std::env::temp_dir());
        app.design = design::cards();
        let screen = render_ascii(&mut app, 100, 40);
        let top = screen
            .lines()
            .find(|line| line.contains('╭') && line.contains(" user "))
            .expect("a user card");
        // The transcript column is the terminal width minus the scrollbar
        // column, and the test buffer exposes the whole terminal row.
        assert_eq!(
            top.trim_end().chars().count(),
            99,
            "the card fills the transcript column: {top:?}"
        );
        let bottom = screen.lines().filter(|line| line.contains('╰')).count();
        assert!(bottom >= 4, "every card is closed: {bottom}");
        // A band is padded to the same width, so its fill covers the row.
        let band = screen
            .lines()
            .find(|line| line.contains("weighing the options"))
            .expect("the reasoning band");
        // A band pads itself to the whole transcript width, so its fill covers
        // the row (a card's last cell is its corner, hence one column less).
        assert_eq!(
            band.chars().count(),
            100,
            "the band fills the row: {band:?}"
        );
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
            screen.contains("1 tool(s): bash"),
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
            .find(|line| line.contains("$ ls"))
            .expect("the tool call");
        assert!(
            tool.trim_start().starts_with('+'),
            "the tool keeps its icon and shows the command it was asked to run: {tool:?}"
        );
        let result = screen
            .lines()
            .find(|line| line.contains("file-a"))
            .expect("the tool result");
        assert!(
            result.starts_with("  "),
            "the output is indented under its call: {result:?}"
        );
        let footer = screen
            .lines()
            .find(|line| line.contains("done in"))
            .expect("the tool footer");
        assert!(
            footer.starts_with("  ") && !footer.trim_start().starts_with('+'),
            "the details align under the body: {footer:?}"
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
        let buffer = render_buffer(&mut app, 100, 40);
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

        let buffer = render_buffer(&mut app, 100, 40);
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
    async fn a_free_model_paints_its_price_as_a_success() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        app.icons = icons::IconPack::Ascii;
        app.palette = palette_with(&[
            (palette::role::WARN, "#aa0000"),
            (palette::role::SUCCESS, "#00aa00"),
        ]);

        let mut snapshot = runtime.snapshot();
        snapshot.context = ContextUsage {
            tokens: Some(42),
            context_window: 262_144,
            percent: Some(0.016),
        };
        app.refresh(snapshot);
        let buffer = render_buffer(&mut app, 120, 40);
        assert_eq!(
            fg_of(&buffer, "· free"),
            Some(ratatui::style::Color::Rgb(0x00, 0xaa, 0x00)),
            "a verified-free model is a success"
        );
        assert!(
            fg_of(&buffer, "unavailable").is_none(),
            "an unreported metric takes no row at all"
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

        assert_eq!(runtime.command_calls().len(), 1);
        assert_eq!(app.palette, before, "reloading extensions keeps the theme");
        let buffer = render_buffer(&mut app, 100, 40);
        assert_eq!(
            fg_of(&buffer, "Glyph Cluster · Command Code"),
            Some(ratatui::style::Color::Rgb(0xcb, 0xa6, 0xf7)),
            "the secondary role still paints the identity line"
        );
    }

    // -------------------------------------------------------- interactions

    fn interaction_request(title: &str) -> harness_api::InteractionRequest {
        harness_api::InteractionRequest::select_one(
            harness_api::InteractionOrigin::new("test"),
            title,
            harness_api::SelectSpec::one(vec![
                harness_api::InteractionOption::new("first", "First").described("the first one"),
                harness_api::InteractionOption::new("second", "Second").default_selected(),
            ]),
        )
    }

    fn pending_request(
        id: &str,
        request: harness_api::InteractionRequest,
    ) -> harness_api::PendingInteraction {
        harness_api::PendingInteraction {
            id: harness_api::InteractionId::new(id),
            request,
            session: Some("session-1".into()),
            created_at: 0,
        }
    }

    fn interaction_event(
        kind: harness_api::InteractionEventKind,
        pending: harness_api::PendingInteraction,
        outcome: Option<harness_api::InteractionOutcome>,
    ) -> HarnessEvent {
        HarnessEvent::Interaction(harness_api::InteractionEvent {
            kind,
            pending,
            outcome,
        })
    }

    #[tokio::test]
    async fn up_recalls_what_was_sent_and_a_resumed_session_starts_with_it() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        for character in "run the tests".chars() {
            handle_key(&mut app, runtime.as_ref(), key(KeyCode::Char(character)))
                .await
                .expect("key");
        }
        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Enter))
            .await
            .expect("key");
        assert_eq!(runtime.prompts(), vec!["run the tests".to_string()]);
        assert!(app.input.text().is_empty(), "the line is cleared");

        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Up))
            .await
            .expect("key");
        assert_eq!(
            app.input.text(),
            "run the tests",
            "up brings back what was sent"
        );
        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Down))
            .await
            .expect("key");
        assert!(app.input.text().is_empty(), "down returns to the draft");

        // A resumed session knows its prompts before anything is typed: the
        // history is seeded from the transcript the session restored.
        let mut snapshot = snapshot_with(true);
        snapshot.messages = std::sync::Arc::new(vec![
            Message::System(harness_api::SystemMessage::text("p", 0)),
            Message::User(harness_api::UserMessage {
                content: vec![Content::text("earlier prompt")],
                timestamp: 0,
            }),
        ]);
        let runtime = MockRuntime::new(snapshot);
        let mut app = bootstrap(runtime.as_ref());
        assert_eq!(app.history, vec!["earlier prompt"]);
        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Up))
            .await
            .expect("key");
        assert_eq!(app.input.text(), "earlier prompt");
    }

    #[tokio::test]
    async fn an_open_completion_list_still_owns_the_vertical_arrows() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        app.record_prompt("a previous prompt");
        app.completion = Some(app::Completion {
            kind: app::CompletionKind::Path,
            candidates: vec![completion::Candidate::path("@src/main.rs")],
            selected: 0,
        });
        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Up))
            .await
            .expect("key");
        assert!(
            app.input.text().is_empty(),
            "up moved the menu, not the history: {:?}",
            app.input.text()
        );
    }

    #[tokio::test]
    async fn shift_tab_cycles_the_modes_and_the_footer_names_the_active_one() {
        let runtime =
            MockRuntime::new(snapshot_with(true)).with_modes(&[("plan", "Plan"), ("auto", "Auto")]);
        let mut app = bootstrap(runtime.as_ref());
        let screen = render_ascii(&mut app, 120, 30);
        assert!(
            screen.contains("Plan") && screen.contains("⇧⇥ cycle"),
            "the footer reports the active mode: {screen}"
        );
        assert!(
            screen.contains("cycle"),
            "and names the key that changes it: {screen}"
        );

        handle_key(&mut app, runtime.as_ref(), backtab())
            .await
            .expect("key");
        assert_eq!(runtime.mode_calls(), vec!["auto".to_string()]);
        assert_eq!(
            app.mode.as_ref().map(|mode| mode.id.as_str()),
            Some("auto"),
            "the interface follows the switch"
        );
        let screen = render_ascii(&mut app, 120, 30);
        assert!(screen.contains("Auto  ⇧⇥ cycle"), "{screen}");
        assert!(screen.contains("mode set to Auto"), "{screen}");

        // Wraps around, and a runtime with no modes says so instead of guessing.
        handle_key(&mut app, runtime.as_ref(), backtab())
            .await
            .expect("key");
        assert_eq!(
            runtime.mode_calls(),
            vec!["auto".to_string(), "plan".to_string()]
        );

        let bare = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(bare.as_ref());
        handle_key(&mut app, bare.as_ref(), backtab())
            .await
            .expect("key");
        assert!(bare.mode_calls().is_empty(), "nothing to switch");
        assert!(
            app.error
                .as_deref()
                .unwrap_or_default()
                .contains("no modes"),
            "the runtime's absence is reported: {:?}",
            app.error
        );
    }

    #[tokio::test]
    async fn the_prompt_edge_shows_a_name_never_a_session_id() {
        // An unnamed session shows nothing: an id is a directory, not a name.
        let runtime = MockRuntime::new(snapshot_with(true));
        *runtime.session_name.lock().unwrap() = None;
        let mut app = bootstrap(runtime.as_ref());
        let plain = render_ascii(&mut app, 100, 30);
        let edge = plain
            .lines()
            .find(|row| row.contains(" Idle "))
            .expect("the status rides the prompt edge");
        assert!(
            !edge.contains("session-"),
            "an unnamed session puts no id on the edge: {edge:?}"
        );

        // A name the runtime reports is what the edge shows.
        *runtime.session_name.lock().unwrap() = Some("resume picker session ids".into());
        app.session_name = runtime.session_name();
        let named = render_ascii(&mut app, 100, 30);
        let edge = named
            .lines()
            .find(|row| row.contains(" Idle "))
            .expect("the status rides the prompt edge");
        assert!(
            edge.contains("resume picker session ids"),
            "the name ends the edge: {edge:?}"
        );
        assert!(
            !edge.contains("session-"),
            "and the id stays out of it: {edge:?}"
        );

        // A name wider than the edge is cut, not allowed to push the status out.
        *runtime.session_name.lock().unwrap() = Some("a name that is far too long to fit".into());
        app.session_name = runtime.session_name();
        let narrow = render_ascii(&mut app, 40, 20);
        let edge = narrow
            .lines()
            .find(|row| row.contains("Idle"))
            .expect("the status survives");
        assert!(edge.contains('…'), "an overlong name is cut: {edge:?}");
    }

    #[tokio::test]
    async fn the_prompt_edge_carries_the_status_the_run_age_and_the_session() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let api: Arc<dyn FrontendApi> = runtime.clone();
        app.api = Some(crate::app::ApiHandle(api));

        let idle = render_ascii(&mut app, 100, 30);
        let edge = idle
            .lines()
            .find(|row| row.contains(" Idle "))
            .expect("the status rides the prompt edge");
        assert!(edge.starts_with("╭─"), "the edge is the box top: {edge:?}");
        assert!(
            edge.contains("current"),
            "the session name ends it: {edge:?}"
        );
        assert_eq!(
            edge.trim_end_matches(' ').chars().last(),
            Some('╮'),
            "and the name sits inside the box: {edge:?}"
        );
        assert!(
            !idle.contains("Status:"),
            "no footer row repeats it:\n{idle}"
        );

        // A running turn shows its age on the same edge.
        let mut running = runtime.snapshot();
        running.run_id = Some(RunId::new("run-1"));
        running.status = AgentStatus::Streaming;
        app.refresh(running);
        let streaming = render_ascii(&mut app, 100, 30);
        assert!(
            streaming.contains("Streaming · "),
            "the age is part of the status: {streaming}"
        );

        // The session name is the first thing to go when the line is tight; the
        // status stays, because it is the one that changes.
        let narrow = render_ascii(&mut app, 24, 20);
        let edge = narrow
            .lines()
            .find(|row| row.contains("Streaming"))
            .expect("the status survives a narrow terminal");
        assert!(!edge.contains("current"), "the name gives way: {edge:?}");
    }

    #[tokio::test]
    async fn the_picker_takes_the_prompt_region_and_shrinks_the_transcript() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let request = interaction_request("Select a model");
        let before = render_ascii(&mut app, 100, 30);
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Requested,
                pending_request("int-1", request),
                None,
            ),
        );
        let after = render_ascii(&mut app, 100, 30);
        let lines_of = |screen: &str| screen.lines().map(str::to_string).collect::<Vec<_>>();
        let rows = lines_of(&after);
        // The block's rows end where the prompt box starts, and they span the
        // whole width: it is the prompt area, not a window over the interface.
        let title = rows
            .iter()
            .position(|row| row.contains("Select a model"))
            .expect("the header is drawn");
        assert!(
            rows[title - 1].chars().all(|c| c == '─') && rows[title - 1].chars().count() == 100,
            "a full-width rule opens the block: {:?}",
            rows[title - 1]
        );
        let hint = rows
            .iter()
            .position(|row| row.contains("↑↓ select"))
            .expect("the hints are drawn");
        // The block takes the footer's place: its hint row is the last row of the
        // interface, and the prompt line and the metrics are not drawn under it.
        let last = rows
            .iter()
            .rposition(|row| !row.trim().is_empty())
            .expect("something is drawn");
        assert_eq!(last, hint, "the block owns the bottom of the screen");
        assert!(
            !after.contains("Glyph Cluster · Command Code"),
            "the footer is replaced, not pushed aside:\n{after}"
        );
        assert!(
            !after.contains(" Idle ") && !after.contains("⇧⇥ cycle"),
            "the footer rows are gone with the prompt:\n{after}"
        );
        // Nothing of the floating dialog is left: no wall beside the rows.
        assert!(
            !rows[title].trim_end().ends_with('│'),
            "no box wall on the header: {:?}",
            rows[title]
        );
        // The interface still fills the screen: the block took rows from the
        // transcript, it did not add any.
        assert_eq!(lines_of(&before).len(), 30);
        assert_eq!(after.lines().count(), 30);
    }

    #[tokio::test]
    async fn a_runtime_request_is_presented_and_answered_from_the_keyboard() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let request = interaction_request("Select a model");
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Requested,
                pending_request("int-1", request),
                None,
            ),
        );
        assert!(app.interactions.is_open());

        let screen = render_ascii(&mut app, 100, 30);
        assert!(screen.contains("Select a model"), "{screen}");
        assert!(screen.contains("First"), "{screen}");
        assert!(screen.contains("Second"), "{screen}");
        assert!(
            screen.contains("the first one"),
            "descriptions are rendered"
        );
        assert!(
            screen.contains("↑↓ select · ⏎ confirm"),
            "the keys are explained in the picker footer: {screen}"
        );

        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Enter))
            .await
            .expect("key");
        let responses = runtime.interaction_responses();
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].id.as_str(), "int-1");
        assert_eq!(
            responses[0].answer,
            harness_api::InteractionAnswer::selected("second"),
            "enter answers the preselected option"
        );
        assert!(!app.interactions.is_open(), "the popup closes on an answer");
    }

    #[tokio::test]
    async fn escape_dismisses_a_request_without_answering_it() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Requested,
                pending_request("int-1", interaction_request("pick")),
                None,
            ),
        );

        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Esc))
            .await
            .expect("key");
        assert!(runtime.interaction_responses().is_empty(), "never answered");
        assert_eq!(
            runtime.interaction_cancels(),
            vec![(
                harness_api::InteractionId::new("int-1"),
                harness_api::CancellationReason::User
            )]
        );
        assert!(!app.interactions.is_open());
    }

    #[tokio::test]
    async fn a_mandatory_request_keeps_the_popup_open_on_escape() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let request = interaction_request("run the command").without_cancel();
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Requested,
                pending_request("int-1", request),
                None,
            ),
        );

        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Esc))
            .await
            .expect("key");
        assert!(app.interactions.is_open(), "a mandatory request stays");
        assert!(runtime.interaction_cancels().is_empty());
        assert!(
            app.interactions
                .open()
                .and_then(crate::interaction::OpenInteraction::error)
                .is_some_and(|error| error.contains("cannot be cancelled"))
        );
    }

    #[tokio::test]
    async fn pending_requests_are_presented_one_at_a_time() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        for (id, title) in [("int-1", "first"), ("int-2", "second")] {
            apply_harness_event(
                &mut app,
                runtime.as_ref(),
                &interaction_event(
                    harness_api::InteractionEventKind::Requested,
                    pending_request(id, interaction_request(title)),
                    None,
                ),
            );
        }
        assert_eq!(
            app.interactions.open().map(|open| open.id().to_string()),
            Some("int-1".to_string())
        );
        assert_eq!(
            app.interactions.waiting(),
            1,
            "the second waits in core order"
        );

        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Enter))
            .await
            .expect("key");
        assert_eq!(
            app.interactions.open().map(|open| open.id().to_string()),
            Some("int-2".to_string()),
            "the next request is presented after the first is answered"
        );
    }

    #[tokio::test]
    async fn another_frontends_answer_closes_the_popup() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        let pending = pending_request("int-1", interaction_request("pick"));
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Requested,
                pending.clone(),
                None,
            ),
        );
        let outcome = harness_api::InteractionOutcome::responded(
            harness_api::InteractionAnswer::selected("first"),
        );
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Resolved,
                pending,
                Some(outcome),
            ),
        );
        assert!(!app.interactions.is_open(), "the resolved event closes it");
    }

    #[tokio::test]
    async fn a_rejected_answer_keeps_the_popup_open_with_the_reason() {
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.fail_respond(harness_api::HarnessError::Interaction(
            harness_api::InteractionError::AlreadyResolved {
                id: harness_api::InteractionId::new("int-1"),
            },
        ));
        let mut app = bootstrap(runtime.as_ref());
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Requested,
                pending_request("int-1", interaction_request("pick")),
                None,
            ),
        );
        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Enter))
            .await
            .expect("key");
        assert!(app.interactions.is_open(), "the request is still waiting");
        assert!(
            app.interactions
                .open()
                .and_then(crate::interaction::OpenInteraction::error)
                .is_some_and(|error| error.contains("already resolved"))
        );
    }

    #[tokio::test]
    async fn requests_created_before_the_interface_started_are_presented() {
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_pending(vec![pending_request(
            "int-early",
            interaction_request("waiting since startup"),
        )]);
        let app = bootstrap(runtime.as_ref());
        assert_eq!(
            app.interactions.open().map(|open| open.id().to_string()),
            Some("int-early".to_string())
        );
    }

    #[tokio::test]
    async fn the_prompt_line_does_not_take_keys_while_a_request_is_open() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Requested,
                pending_request("int-1", interaction_request("pick")),
                None,
            ),
        );
        handle_key(&mut app, runtime.as_ref(), key(KeyCode::Char('x')))
            .await
            .expect("key");
        assert!(
            app.input.text().is_empty(),
            "the key never reached the prompt"
        );
        assert!(runtime.prompts().is_empty());
        assert!(app.interactions.is_open());
    }

    #[tokio::test]
    async fn ctrl_c_still_ends_the_interface_while_a_request_is_open() {
        let runtime = MockRuntime::new(snapshot_with(true));
        let mut app = bootstrap(runtime.as_ref());
        apply_harness_event(
            &mut app,
            runtime.as_ref(),
            &interaction_event(
                harness_api::InteractionEventKind::Requested,
                pending_request("int-1", interaction_request("pick")),
                None,
            ),
        );
        let stop = handle_key(
            &mut app,
            runtime.as_ref(),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        )
        .await
        .expect("key");
        assert!(stop, "a dialog must never trap the interface");
    }

    #[tokio::test]
    async fn a_spawned_command_reports_back_instead_of_blocking_the_loop() {
        let runtime = MockRuntime::new(snapshot_with(true));
        runtime.set_outcome(
            "reload",
            harness_api::CommandOutcome::notice("reloaded now"),
        );
        let mut app = bootstrap(runtime.as_ref());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        app.command_sink = Some(tx);
        let api: Arc<dyn FrontendApi> = runtime.clone();
        app.api = Some(crate::app::ApiHandle(api));

        submit(&mut app, runtime.as_ref(), "/reload").await;

        assert!(
            app.notices.is_empty(),
            "the key handler returned before the command ran"
        );
        let report = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("the command reports back")
            .expect("a report");
        apply_command_report(&mut app, runtime.as_ref(), report)
            .await
            .expect("applied");
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.contains("reloaded now")),
            "{:?}",
            app.notices
        );
    }
}
