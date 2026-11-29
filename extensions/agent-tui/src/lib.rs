//! Terminal frontend extension for the Rust agent harness.
//!
//! This crate is an external frontend: it links only `harness-api`, never
//! `harness-core`, and it drives the runtime exclusively through
//! [`harness_api::FrontendApi`] — snapshots, events, and public commands. It
//! computes no metrics of its own: token counts, context usage, cost, and
//! credits all come from the snapshot.

#![forbid(unsafe_code)]

pub mod app;
pub mod command;
pub mod format;
pub mod keys;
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
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            tick: Duration::from_millis(200),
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
        let mut app = bootstrap(api.as_ref());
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
        let result = self.event_loop(&mut terminal, api, cancel).await;
        drop(guard);
        result
    }
}

/// Restores the terminal when dropped, including on panics.
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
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
    let mut app = AppState::new(api.snapshot());
    app.providers = api
        .providers()
        .into_iter()
        .map(|provider| (provider.id.to_string(), provider.display_name))
        .collect();
    app
}

/// Applies one harness event to the interface state.
pub fn apply_harness_event(app: &mut AppState, api: &dyn FrontendApi, event: &HarnessEvent) {
    // Every agent event can change the observable state, and the snapshot is
    // cheap (shared transcript), so the interface never re-derives metrics.
    if event.as_agent().is_some() {
        app.refresh(api.snapshot());
    }
}

/// Handles one key press. Returns `true` when the frontend should stop.
pub async fn handle_key(
    app: &mut AppState,
    api: &dyn FrontendApi,
    key: KeyEvent,
) -> Result<bool, FrontendError> {
    let action = keys::action_for(key, app.is_running());
    if action == Action::Abort {
        api.abort();
        app.refresh(api.snapshot());
        return Ok(false);
    }
    match app.apply(&action) {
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
            let result = if app.is_running() {
                api.steer(text)
            } else {
                api.prompt(text).await.map(|_| ())
            };
            if let Err(error) = result {
                app.record_error(error.to_string());
            }
            app.refresh(api.snapshot());
            Ok(false)
        }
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
        command::Command::Unknown(name) => {
            app.record_error(format!("unknown command `{name}` — try /help"));
            Ok(false)
        }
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
        aborts: Mutex<usize>,
        reloads: Mutex<usize>,
        reload_error: Mutex<Option<harness_api::HarnessError>>,
        sender: Mutex<Option<tokio::sync::mpsc::Sender<harness_api::EventEnvelope>>>,
    }

    impl MockRuntime {
        fn new(snapshot: AgentSnapshot) -> Arc<Self> {
            Arc::new(Self {
                snapshot: Mutex::new(snapshot),
                events: Mutex::new(Vec::new()),
                prompts: Mutex::new(Vec::new()),
                steers: Mutex::new(Vec::new()),
                aborts: Mutex::new(0),
                reloads: Mutex::new(0),
                reload_error: Mutex::new(None),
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

        fn aborts(&self) -> usize {
            *self.aborts.lock().unwrap()
        }

        fn reloads(&self) -> usize {
            *self.reloads.lock().unwrap()
        }

        fn fail_reload(&self, error: harness_api::HarnessError) {
            *self.reload_error.lock().unwrap() = Some(error);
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
        let app = bootstrap(runtime.as_ref());
        let screen = render(&app, 100, 30);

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
        assert!(screen.contains("prompt"), "the input block is labelled");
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
        let screen = render(&app, 100, 30);

        assert!(screen.contains("HARNESS_OK"), "{screen}");
        assert!(screen.contains("you"), "{screen}");
        assert!(screen.contains("agent…"));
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

        let screen = render(&app, 100, 30);
        assert!(screen.contains("Status: Error"));
        assert!(screen.contains("Operation aborted"));
        assert!(screen.contains("error"));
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

        let screen = render(&app, 100, 30);
        assert!(screen.contains("note"), "the notice is rendered: {screen}");
        assert!(screen.contains("reloaded"));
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
}
