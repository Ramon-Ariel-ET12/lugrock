//! The agent runtime: state reduction, the execution loop, and the public
//! operations a frontend invokes.
//!
//! The loop is a structural port of `pi-agent-core`'s `agent-loop.ts`:
//! `runPromptMessages` → `runAgentLoop` → `runLoop`, with the same drain
//! points, the same tool batching rules, and the same terminal handling.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use harness_api::{
    AgentEvent, AgentHooks, AgentSnapshot, AssistantMessage, CompletionRequest, ExtensionEvent,
    HarnessError, HarnessEvent, Message, ModelInfo, ProviderEvent, QueueMode, QueueSnapshot,
    RunEndReason, RunId, StopReason, SystemMessage, ThinkingLevel, Tool, ToolCall, ToolDeclaration,
    ToolResultMessage, TurnContext, TurnDecision,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::event_bus::EventBus;
use crate::extension::ExtensionHost;
use crate::queue::PendingQueue;
use crate::registry::ProviderRegistry;
use crate::state::{AgentState, declared_tools};
use crate::tools::{
    EmitSink, ToolBatch, ToolRunContext, emit_message, execute_tool_calls,
    fail_truncated_tool_calls,
};

/// Fixed runtime settings of one agent.
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    /// How tool calls of one assistant message execute.
    pub tool_execution: harness_api::ToolExecutionMode,
    /// Output token cap sent to providers.
    pub max_output_tokens: Option<u32>,
    /// Session id forwarded to providers for cache-aware backends.
    pub session_id: Option<String>,
    /// Capacity of one subscriber's event channel.
    pub event_capacity: usize,
    /// Capacity of the replay journal.
    pub journal_capacity: usize,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            tool_execution: harness_api::ToolExecutionMode::Parallel,
            max_output_tokens: None,
            session_id: None,
            event_capacity: 256,
            journal_capacity: 4096,
        }
    }
}

/// Active run bookkeeping.
struct ActiveRun {
    id: RunId,
    cancel: CancellationToken,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for ActiveRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveRun")
            .field("id", &self.id)
            .field("cancel", &self.cancel)
            .finish_non_exhaustive()
    }
}

/// Mutable state of one run while the loop executes.
struct RunState {
    run_id: RunId,
    cancel: CancellationToken,
    model: ModelInfo,
    turn_index: u32,
    max_output_tokens: Option<u32>,
}

/// The agent runtime.
#[derive(Debug)]
pub struct Agent {
    state: Mutex<AgentState>,
    bus: Arc<EventBus>,
    registry: Arc<ProviderRegistry>,
    hooks: AgentHooks,
    settings: RuntimeSettings,
    steering: Mutex<PendingQueue>,
    follow_up: Mutex<PendingQueue>,
    active: Mutex<Option<Arc<ActiveRun>>>,
    idle: watch::Sender<bool>,
    extensions: Arc<ExtensionHost>,
    /// Skills, when the harness has a skill subsystem.
    skills: Mutex<Option<Arc<crate::skills::SkillRuntime>>>,
}

#[async_trait::async_trait]
impl EmitSink for Agent {
    async fn emit(&self, event: AgentEvent) {
        Agent::dispatch(self, event).await;
    }
}

impl Agent {
    /// Creates the agent.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        state: AgentState,
        bus: Arc<EventBus>,
        registry: Arc<ProviderRegistry>,
        extensions: Arc<ExtensionHost>,
        hooks: AgentHooks,
        settings: RuntimeSettings,
        steering_mode: QueueMode,
        follow_up_mode: QueueMode,
    ) -> Arc<Self> {
        let (idle, _) = watch::channel(false);
        Arc::new(Self {
            state: Mutex::new(state),
            bus,
            registry,
            hooks,
            settings,
            steering: Mutex::new(PendingQueue::new(steering_mode)),
            follow_up: Mutex::new(PendingQueue::new(follow_up_mode)),
            active: Mutex::new(None),
            idle,
            extensions,
            skills: Mutex::new(None),
        })
    }

    // ---------------------------------------------------------------- state

    fn lock_state(&self) -> std::sync::MutexGuard<'_, AgentState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Current state snapshot.
    ///
    /// Every lock is released before the next one is taken: a snapshot must
    /// never hold two runtime locks at once.
    #[must_use]
    pub fn snapshot(&self) -> AgentSnapshot {
        let queues = self.queues();
        let extensions = self.extensions.states();
        let skills = self
            .skill_runtime()
            .map_or_else(Vec::new, |runtime| runtime.list());
        self.lock_state().snapshot(queues, extensions, skills)
    }

    /// Attaches the skill subsystem, or replaces it after a reload.
    pub fn set_skill_runtime(&self, runtime: Arc<crate::skills::SkillRuntime>) {
        *self
            .skills
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(runtime);
    }

    /// The skill subsystem, when one is attached.
    #[must_use]
    pub fn skill_runtime(&self) -> Option<Arc<crate::skills::SkillRuntime>> {
        self.skills
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Queue occupancy and drain modes.
    #[must_use]
    pub fn queues(&self) -> QueueSnapshot {
        let (steering, steering_mode) = {
            let queue = self
                .steering
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (queue.len(), queue.mode())
        };
        let (follow_up, follow_up_mode) = {
            let queue = self
                .follow_up
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (queue.len(), queue.mode())
        };
        QueueSnapshot {
            steering,
            follow_up,
            steering_mode,
            follow_up_mode,
        }
    }

    /// Replaces the active model.
    pub fn set_model(&self, model: ModelInfo) {
        self.lock_state().set_model(model);
    }

    /// Removes the active model, leaving the harness without a provider.
    pub fn clear_model(&self) {
        let mut state = self.lock_state();
        state.model = None;
        state.last_context_tokens = None;
        state.credits = None;
    }

    /// Caches the account credits reported by the provider.
    pub fn set_credits(&self, credits: Option<harness_api::AccountCredits>) {
        self.lock_state().credits = credits;
    }

    /// Sets the requested reasoning level.
    pub fn set_thinking_level(&self, level: ThinkingLevel) {
        self.lock_state().thinking_level = level;
    }

    /// Replaces the executable tool set.
    pub fn set_tools(&self, tools: Vec<Arc<dyn Tool>>) {
        self.lock_state().set_tools(tools);
    }

    /// Adds or replaces one named prompt section on the leading system message.
    ///
    /// Sections are the runtime's own channel into the prompt: the model reads
    /// them as part of the instructions, and a later message can replace one by
    /// name without rewriting the user's system prompt.
    pub fn set_prompt_section(&self, name: impl Into<String>, text: impl Into<String>) {
        self.lock_state().set_prompt_section(name, text);
    }

    /// Removes a named prompt section.
    pub fn remove_prompt_section(&self, name: &str) {
        self.lock_state().remove_prompt_section(name);
    }

    /// Subscribes to events emitted from now on.
    #[must_use]
    pub fn subscribe(&self) -> harness_api::Subscription {
        self.bus.subscribe(self.settings.event_capacity)
    }

    /// Subscribes and replays the journal.
    #[must_use]
    pub fn subscribe_with_replay(&self) -> harness_api::Subscription {
        self.bus.subscribe_with_replay(self.settings.event_capacity)
    }

    /// The event bus, for the runtime facade and tests.
    #[must_use]
    pub fn bus(&self) -> &Arc<EventBus> {
        &self.bus
    }

    // ------------------------------------------------------------ event flow

    /// Applies the state reduction for an event, then publishes it.
    ///
    /// Reduction happens before publication so a listener that takes a snapshot
    /// on `message_end` already sees the message in the transcript.
    pub async fn dispatch(&self, event: AgentEvent) {
        self.reduce(&event);
        self.bus.emit(HarnessEvent::Agent(event)).await;
    }

    /// Publishes an extension lifecycle event.
    pub async fn dispatch_extension(&self, event: ExtensionEvent) {
        self.bus.emit(HarnessEvent::Extension(event)).await;
    }

    fn reduce(&self, event: &AgentEvent) {
        let mut state = self.lock_state();
        match event {
            AgentEvent::AgentStart { run_id } => {
                state.run_id = Some(run_id.clone());
                state.is_streaming = true;
                state.streaming_message = None;
                state.error_message = None;
                state.turn_index = 0;
            }
            AgentEvent::AgentEnd { .. } => {
                state.streaming_message = None;
            }
            AgentEvent::TurnStart { turn_index } => {
                state.turn_index = *turn_index;
            }
            AgentEvent::TurnEnd { message, .. } => {
                if let Some(assistant) = message
                    .as_assistant()
                    .filter(|assistant| assistant.is_failure())
                {
                    state.error_message = Some(
                        assistant
                            .error_message
                            .clone()
                            .unwrap_or_else(|| "run failed".into()),
                    );
                }
            }
            AgentEvent::MessageStart { message } => {
                if let Message::Assistant(assistant) = &**message {
                    state.streaming_message = Some(Arc::new(assistant.clone()));
                }
            }
            AgentEvent::MessageUpdate { message, .. } => {
                state.streaming_message = Some(message.clone());
            }
            AgentEvent::MessageEnd { message } => {
                state.streaming_message = None;
                if let Message::Assistant(assistant) = &**message
                    && (!assistant.is_failure() || assistant.usage.total_tokens > 0)
                {
                    state.record_usage(&assistant.usage);
                }
                state.push_message((**message).clone());
            }
            AgentEvent::ToolExecutionStart {
                tool_call_id,
                tool_name,
                ..
            } => {
                state.pending_tool_calls.insert(
                    tool_call_id.clone(),
                    harness_api::PendingToolCall {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        started_at: harness_api::now_millis(),
                    },
                );
            }
            AgentEvent::ToolExecutionUpdate { .. } => {}
            AgentEvent::ToolExecutionEnd { tool_call_id, .. } => {
                state.pending_tool_calls.remove(tool_call_id);
            }
        }
    }

    // ------------------------------------------------------------- queues

    /// Queues a steering message.
    pub fn steer(&self, message: Message) {
        self.steering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue(message);
    }

    /// Queues a follow-up message.
    pub fn follow_up(&self, message: Message) {
        self.follow_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .enqueue(message);
    }

    /// Removes all steering messages.
    pub fn clear_steering_queue(&self) {
        self.steering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Removes all follow-up messages.
    pub fn clear_follow_up_queue(&self) {
        self.follow_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    /// Removes both queues.
    pub fn clear_all_queues(&self) {
        self.clear_steering_queue();
        self.clear_follow_up_queue();
    }

    /// Sets the steering drain mode.
    pub fn set_steering_mode(&self, mode: QueueMode) {
        self.steering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_mode(mode);
    }

    /// Sets the follow-up drain mode.
    pub fn set_follow_up_mode(&self, mode: QueueMode) {
        self.follow_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_mode(mode);
    }

    fn drain_steering(&self) -> Vec<Message> {
        self.steering
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
    }

    fn drain_follow_up(&self) -> Vec<Message> {
        self.follow_up
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain()
    }

    // --------------------------------------------------------------- runs

    /// True while a run is active.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Cancellation token of the active run.
    #[must_use]
    pub fn signal(&self) -> Option<CancellationToken> {
        self.active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|run| run.cancel.clone())
    }

    /// Cancels the active run, if any.
    pub fn abort(&self) {
        if let Some(run) = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            run.cancel.cancel();
        }
    }

    /// Resolves when the active run and its event listeners have settled.
    pub async fn wait_for_idle(&self) {
        let mut receiver = self.idle.subscribe();
        while *receiver.borrow_and_update() {
            if receiver.changed().await.is_err() {
                return;
            }
        }
    }

    /// Starts a run with one user text prompt and returns immediately.
    pub fn start_prompt(self: &Arc<Self>, text: String) -> Result<RunId, HarnessError> {
        self.start_run(vec![Message::user_text(text)])
    }

    /// Continues from the current transcript, mirroring Pi's queue fallbacks.
    pub fn start_continue(self: &Arc<Self>) -> Result<RunId, HarnessError> {
        if self.is_running() {
            return Err(HarnessError::AlreadyRunning);
        }
        let (last_role, non_system) = {
            let state = self.lock_state();
            let last = state
                .messages
                .last()
                .map(|message| message.role().to_string());
            let non_system = state
                .messages
                .iter()
                .any(|message| !matches!(message, Message::System(_)));
            (last, non_system)
        };
        if !non_system {
            return Err(HarnessError::NothingToContinue);
        }
        if last_role.as_deref() == Some("assistant") {
            let steering = self.drain_steering();
            if !steering.is_empty() {
                return self.start_run(steering);
            }
            let follow_ups = self.drain_follow_up();
            if !follow_ups.is_empty() {
                return self.start_run(follow_ups);
            }
            return Err(HarnessError::ContinueFromAssistant);
        }
        self.start_run(Vec::new())
    }

    fn start_run(self: &Arc<Self>, messages: Vec<Message>) -> Result<RunId, HarnessError> {
        if self.is_running() {
            return Err(HarnessError::AlreadyRunning);
        }
        if self.lock_state().model.is_none() {
            return Err(HarnessError::NoModel);
        }
        let run_id = RunId::new(uuid::Uuid::new_v4().to_string());
        let cancel = CancellationToken::new();
        {
            let mut state = self.lock_state();
            state.is_streaming = true;
            state.streaming_message = None;
            state.error_message = None;
            state.run_id = Some(run_id.clone());
            state.turn_index = 0;
            state.pending_tool_calls.clear();
        }
        self.idle.send_replace(true);

        let active = Arc::new(ActiveRun {
            id: run_id.clone(),
            cancel: cancel.clone(),
            handle: Mutex::new(None),
        });
        *self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(active.clone());

        let agent = Arc::clone(self);
        let task_id = run_id.clone();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            agent.run_lifecycle(messages, task_id, task_cancel).await;
        });
        *active
            .handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
        Ok(run_id)
    }

    async fn run_lifecycle(
        self: Arc<Self>,
        messages: Vec<Message>,
        run_id: RunId,
        cancel: CancellationToken,
    ) {
        let result = self.run_messages(messages, &run_id, &cancel).await;
        if let Err(error) = result {
            self.handle_run_failure(&error, &run_id, &cancel).await;
        }
        self.finish_run();
    }

    fn finish_run(&self) {
        {
            let mut state = self.lock_state();
            state.is_streaming = false;
            state.streaming_message = None;
            state.pending_tool_calls.clear();
            state.run_id = None;
        }
        *self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        self.idle.send_replace(false);
    }

    async fn handle_run_failure(
        self: &Arc<Self>,
        error: &HarnessError,
        run_id: &RunId,
        cancel: &CancellationToken,
    ) {
        let aborted = cancel.is_cancelled();
        let (model, thinking_level, turn_index) = {
            let state = self.lock_state();
            (
                state.model.clone(),
                state.thinking_level,
                state.turn_index.max(1),
            )
        };
        let mut message = match &model {
            Some(model) => AssistantMessage::pending(
                model.api_format.clone(),
                model.id.provider.clone(),
                model.id.model.clone(),
                thinking_level,
            ),
            None => AssistantMessage::pending(
                harness_api::ApiFormat::Other("unknown".into()),
                harness_api::ProviderId::new("unknown"),
                "unknown",
                thinking_level,
            ),
        };
        message.stop_reason = if aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        message.error_message = Some(if aborted {
            "Operation aborted".to_string()
        } else {
            error.to_string()
        });
        let message = Arc::new(Message::Assistant(message));
        self.dispatch(AgentEvent::MessageStart {
            message: message.clone(),
        })
        .await;
        self.dispatch(AgentEvent::MessageEnd {
            message: message.clone(),
        })
        .await;
        self.dispatch(AgentEvent::TurnEnd {
            turn_index,
            message: message.clone(),
            tool_results: Vec::new(),
        })
        .await;
        self.dispatch(AgentEvent::AgentEnd {
            run_id: run_id.clone(),
            messages: Arc::new(vec![(*message).clone()]),
            reason: if aborted {
                RunEndReason::Aborted
            } else {
                RunEndReason::Error
            },
        })
        .await;
    }

    async fn run_messages(
        self: &Arc<Self>,
        messages: Vec<Message>,
        run_id: &RunId,
        cancel: &CancellationToken,
    ) -> Result<RunEndReason, HarnessError> {
        let (model, thinking_level) = {
            let state = self.lock_state();
            (state.model.clone(), state.thinking_level)
        };
        let model = model.ok_or(HarnessError::NoModel)?;
        if self.registry.provider(model.id.provider.as_str()).is_none() {
            return Err(HarnessError::NoProvider(model.id.provider.to_string()));
        }

        let mut run = RunState {
            run_id: run_id.clone(),
            cancel: cancel.clone(),
            model,
            turn_index: 1,
            max_output_tokens: self.settings.max_output_tokens,
        };
        let mut transcript: Vec<Message> = (*self.lock_state().messages).clone();
        let mut new_messages: Vec<Message> = Vec::new();

        let _ = thinking_level;
        self.dispatch(AgentEvent::AgentStart {
            run_id: run_id.clone(),
        })
        .await;
        self.dispatch(AgentEvent::TurnStart { turn_index: 1 }).await;

        // The prompt batch announces any tool-loadout change first, as Pi does.
        for message in self.declare_tool_changes(&transcript, messages) {
            emit_message(self.as_ref(), message.clone()).await;
            transcript.push(message.clone());
            new_messages.push(message);
        }

        self.run_loop(&mut run, &mut transcript, &mut new_messages)
            .await
    }

    #[allow(clippy::too_many_lines)]
    async fn run_loop(
        self: &Arc<Self>,
        run: &mut RunState,
        transcript: &mut Vec<Message>,
        new_messages: &mut Vec<Message>,
    ) -> Result<RunEndReason, HarnessError> {
        // Steering queued before the run started is injected first.
        let mut pending = self.drain_steering();
        let mut last_turn: Option<TurnContext> = None;
        let mut explicit_continuation = false;
        let mut terminated = false;

        loop {
            let mut has_more_tool_calls = true;

            while has_more_tool_calls || !pending.is_empty() {
                if let Some(turn) = last_turn.as_ref() {
                    if let Some(hook) = &self.hooks.prepare_next_turn
                        && let Some(adjustment) =
                            hook.prepare_next_turn(turn, run.cancel.clone()).await
                    {
                        self.apply_adjustment(run, adjustment).await?;
                    }
                    // Pick up steering queued while preparation ran, but only when
                    // the earlier poll returned nothing: otherwise `one-at-a-time`
                    // would deliver two messages in the same turn.
                    if pending.is_empty() {
                        pending = self.drain_steering();
                    }
                    run.turn_index += 1;
                    self.dispatch(AgentEvent::TurnStart {
                        turn_index: run.turn_index,
                    })
                    .await;
                }

                let queued = std::mem::take(&mut pending);
                for message in self.declare_tool_changes(transcript, queued) {
                    emit_message(self.as_ref(), message.clone()).await;
                    transcript.push(message.clone());
                    new_messages.push(message);
                }

                if let Some(hook) = &self.hooks.prepare_request
                    && let Some(adjustment) = hook
                        .prepare_request(run.turn_index, run.cancel.clone())
                        .await
                {
                    self.apply_adjustment(run, adjustment).await?;
                }

                let message = self
                    .stream_assistant_response(run, transcript, new_messages)
                    .await?;

                if message.is_failure() {
                    let turn = TurnContext {
                        turn_index: run.turn_index,
                        message: message.clone(),
                        tool_results: Vec::new(),
                        messages: Arc::new(transcript.clone()),
                    };
                    if let Some(hook) = &self.hooks.finish_turn {
                        let _ = hook.finish_turn(&turn, run.cancel.clone()).await;
                    }
                    self.dispatch(AgentEvent::TurnEnd {
                        turn_index: run.turn_index,
                        message: Arc::new(Message::Assistant((*message).clone())),
                        tool_results: Vec::new(),
                    })
                    .await;
                    let reason = if message.stop_reason == StopReason::Aborted {
                        RunEndReason::Aborted
                    } else {
                        RunEndReason::Error
                    };
                    self.dispatch(AgentEvent::AgentEnd {
                        run_id: run.run_id.clone(),
                        messages: Arc::new(new_messages.clone()),
                        reason,
                    })
                    .await;
                    return Ok(reason);
                }

                let calls: Vec<ToolCall> = message.tool_calls().into_iter().cloned().collect();
                let mut tool_results: Vec<Arc<ToolResultMessage>> = Vec::new();
                has_more_tool_calls = false;

                if !calls.is_empty() {
                    let tools: Vec<Arc<dyn Tool>> = self.lock_state().tools.clone();
                    let context = ToolRunContext {
                        tools: &tools,
                        hooks: &self.hooks,
                        cancel: &run.cancel,
                        emit: Arc::clone(self) as Arc<dyn EmitSink>,
                        assistant: message.clone(),
                        transcript: Arc::new(transcript.clone()),
                    };
                    // A "length" stop means the output was cut off, so every tool
                    // call may carry truncated arguments: fail them all.
                    let batch: ToolBatch = if message.stop_reason == StopReason::Length {
                        fail_truncated_tool_calls(&context, calls.clone()).await
                    } else {
                        execute_tool_calls(&context, calls.clone(), self.settings.tool_execution)
                            .await
                    };
                    has_more_tool_calls = !batch.terminate;
                    terminated = batch.terminate && !batch.messages.is_empty();
                    for result in &batch.messages {
                        transcript.push(Message::ToolResult(result.clone()));
                        new_messages.push(Message::ToolResult(result.clone()));
                        tool_results.push(Arc::new(result.clone()));
                    }
                }

                let turn = TurnContext {
                    turn_index: run.turn_index,
                    message: message.clone(),
                    tool_results: tool_results.clone(),
                    messages: Arc::new(transcript.clone()),
                };
                let decision = match &self.hooks.finish_turn {
                    Some(hook) => hook.finish_turn(&turn, run.cancel.clone()).await,
                    None => None,
                };
                self.dispatch(AgentEvent::TurnEnd {
                    turn_index: run.turn_index,
                    message: Arc::new(Message::Assistant((*message).clone())),
                    tool_results,
                })
                .await;
                if decision == Some(TurnDecision::End) {
                    self.dispatch(AgentEvent::AgentEnd {
                        run_id: run.run_id.clone(),
                        messages: Arc::new(new_messages.clone()),
                        reason: RunEndReason::Terminated,
                    })
                    .await;
                    return Ok(RunEndReason::Terminated);
                }
                explicit_continuation = decision == Some(TurnDecision::Continue);
                last_turn = Some(turn);
                pending = self.drain_steering();
                if has_more_tool_calls || !pending.is_empty() {
                    explicit_continuation = false;
                }
            }

            let follow_ups = self.drain_follow_up();
            if !follow_ups.is_empty() {
                explicit_continuation = false;
                pending = follow_ups;
                continue;
            }
            if explicit_continuation {
                explicit_continuation = false;
                continue;
            }
            break;
        }

        let reason = if terminated {
            RunEndReason::Terminated
        } else if run.cancel.is_cancelled() {
            RunEndReason::Aborted
        } else {
            RunEndReason::Completed
        };
        self.dispatch(AgentEvent::AgentEnd {
            run_id: run.run_id.clone(),
            messages: Arc::new(new_messages.clone()),
            reason,
        })
        .await;
        Ok(reason)
    }

    async fn stream_assistant_response(
        self: &Arc<Self>,
        run: &mut RunState,
        transcript: &mut Vec<Message>,
        new_messages: &mut Vec<Message>,
    ) -> Result<Arc<AssistantMessage>, HarnessError> {
        let (tools, thinking_level) = {
            let state = self.lock_state();
            (state.declarations(), state.thinking_level)
        };
        let request = CompletionRequest {
            model: run.model.clone(),
            messages: transcript.clone(),
            tools,
            thinking_level,
            max_output_tokens: run.max_output_tokens,
            session_id: self.settings.session_id.clone(),
        };

        let started = Instant::now();
        let stream = self.registry.stream(request, run.cancel.clone()).await;

        let mut stream = match stream {
            Ok(stream) => stream,
            Err(error) => {
                let message = Self::failure_message(run, thinking_level, error.to_string());
                emit_message(self.as_ref(), Message::Assistant((*message).clone())).await;
                transcript.push(Message::Assistant((*message).clone()));
                new_messages.push(Message::Assistant((*message).clone()));
                return Ok(message);
            }
        };

        let mut partial: Option<Arc<AssistantMessage>> = None;
        let mut started_stream = false;

        loop {
            let event = tokio::select! {
                biased;
                () = run.cancel.cancelled() => None,
                next = futures::StreamExt::next(&mut stream) => next,
            };
            let Some(event) = event else {
                break;
            };

            // Terminal events end the response.
            let terminal = match &event {
                ProviderEvent::Done { message } | ProviderEvent::Error { message } => {
                    Some(message.clone())
                }
                _ => None,
            };
            if let Some(message) = terminal {
                if started_stream {
                    if let Some(last) = transcript.last_mut() {
                        *last = Message::Assistant((*message).clone());
                    }
                } else {
                    transcript.push(Message::Assistant((*message).clone()));
                    self.dispatch(AgentEvent::MessageStart {
                        message: Arc::new(Message::Assistant((*message).clone())),
                    })
                    .await;
                }
                self.dispatch(AgentEvent::MessageEnd {
                    message: Arc::new(Message::Assistant((*message).clone())),
                })
                .await;
                new_messages.push(Message::Assistant((*message).clone()));
                return Ok(message);
            }

            match &event {
                ProviderEvent::Start { partial: live } => {
                    let live = live.clone();
                    started_stream = true;
                    transcript.push(Message::Assistant((*live).clone()));
                    new_messages.push(Message::Assistant((*live).clone()));
                    self.dispatch(AgentEvent::MessageStart {
                        message: Arc::new(Message::Assistant((*live).clone())),
                    })
                    .await;
                    partial = Some(live);
                }
                ProviderEvent::BlockStart { partial: live, .. }
                | ProviderEvent::BlockDelta { partial: live, .. }
                | ProviderEvent::BlockEnd { partial: live, .. }
                | ProviderEvent::ToolCallEnd { partial: live, .. } => {
                    let live = live.clone();
                    if started_stream && let Some(last) = transcript.last_mut() {
                        *last = Message::Assistant((*live).clone());
                    }
                    self.dispatch(AgentEvent::MessageUpdate {
                        message: live.clone(),
                        event,
                    })
                    .await;
                    partial = Some(live);
                }
                ProviderEvent::Done { .. } | ProviderEvent::Error { .. } => {}
            }
        }

        // Aborted, or the provider ended the stream without a terminal event.
        let aborted = run.cancel.is_cancelled();
        let mut message = partial.as_ref().map_or_else(
            || (*Self::failure_message(run, thinking_level, String::new())).clone(),
            |partial| (**partial).clone(),
        );
        message.stop_reason = if aborted {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        message.error_message = Some(if aborted {
            "Operation aborted".to_string()
        } else {
            "provider stream ended without a terminal event".to_string()
        });
        message.duration_ms = u64::try_from(started.elapsed().as_millis()).ok();
        let message = Arc::new(message);

        if started_stream {
            if let Some(last) = transcript.last_mut() {
                *last = Message::Assistant((*message).clone());
            }
        } else {
            transcript.push(Message::Assistant((*message).clone()));
            self.dispatch(AgentEvent::MessageStart {
                message: Arc::new(Message::Assistant((*message).clone())),
            })
            .await;
        }
        self.dispatch(AgentEvent::MessageEnd {
            message: Arc::new(Message::Assistant((*message).clone())),
        })
        .await;
        new_messages.push(Message::Assistant((*message).clone()));
        Ok(message)
    }

    fn failure_message(
        run: &RunState,
        thinking_level: ThinkingLevel,
        error: String,
    ) -> Arc<AssistantMessage> {
        let mut message = AssistantMessage::pending(
            run.model.api_format.clone(),
            run.model.id.provider.clone(),
            run.model.id.model.clone(),
            thinking_level,
        );
        message.stop_reason = if run.cancel.is_cancelled() {
            StopReason::Aborted
        } else {
            StopReason::Error
        };
        // An abort is reported as an abort, whatever the provider said: the
        // token being cancelled is the authoritative reason.
        message.error_message = Some(if run.cancel.is_cancelled() {
            "Operation aborted".to_string()
        } else if error.is_empty() {
            "request failed".to_string()
        } else {
            error
        });
        Arc::new(message)
    }

    async fn apply_adjustment(
        &self,
        run: &mut RunState,
        adjustment: harness_api::RequestAdjustment,
    ) -> Result<(), HarnessError> {
        if let Some(model_id) = adjustment.model {
            let Some((_, model)) = self.registry.find_model(&model_id).await else {
                return Err(HarnessError::UnknownModel(model_id));
            };
            self.set_model(model.clone());
            run.model = model;
        }
        if let Some(level) = adjustment.thinking_level {
            self.set_thinking_level(level);
        }
        if let Some(max_tokens) = adjustment.max_output_tokens {
            run.max_output_tokens = Some(max_tokens);
        }
        Ok(())
    }

    /// Announces a tool-loadout change to the model before a request.
    ///
    /// The transcript's system messages are the source of truth: the executable
    /// set is diffed against what the model was told, and a delta system message
    /// is inserted (or an existing pending one is patched) when they differ.
    fn declare_tool_changes(&self, transcript: &[Message], pending: Vec<Message>) -> Vec<Message> {
        let pending_system = pending
            .iter()
            .rposition(|message| matches!(message, Message::System(_)));

        let mut baseline_messages: Vec<Message> = transcript.to_vec();
        for (index, message) in pending.iter().enumerate() {
            if Some(index) == pending_system {
                if let Message::System(system) = message {
                    let mut system = system.clone();
                    system.tools_added.clear();
                    system.tools_removed.clear();
                    baseline_messages.push(Message::System(system));
                }
            } else {
                baseline_messages.push(message.clone());
            }
        }

        let baseline = declared_tools(&baseline_messages);
        let executable: std::collections::BTreeMap<String, ToolDeclaration> = self
            .lock_state()
            .declarations()
            .into_iter()
            .map(|declaration| (declaration.name.clone(), declaration))
            .collect();

        let mut added: Vec<ToolDeclaration> = Vec::new();
        for (name, declaration) in &executable {
            if baseline.get(name) != Some(declaration) {
                added.push(declaration.clone());
            }
        }
        let removed: Vec<String> = baseline
            .keys()
            .filter(|name| !executable.contains_key(*name))
            .cloned()
            .collect();

        if added.is_empty() && removed.is_empty() {
            return pending;
        }

        // The prompt's tool guidance must follow the loadout: the delta message
        // carries the replacement section, and the provider merges sections by
        // name, so the model never sees two versions of it.
        // An empty value removes the section: when the reload leaves no tools,
        // the model must stop being told about the ones it had.
        let sections = std::collections::BTreeMap::from([(
            crate::state::TOOLS_SECTION.to_string(),
            crate::state::tool_section(&self.lock_state().declarations()).unwrap_or_default(),
        )]);

        if let Some(index) = pending_system {
            let mut patched = pending;
            if let Some(Message::System(system)) = patched.get_mut(index) {
                system.tools_added = added;
                system.tools_removed = removed;
                system.sections = sections;
            }
            return patched;
        }

        let insert_at = pending
            .iter()
            .position(|message| !matches!(message, Message::System(_)))
            .unwrap_or(pending.len());
        let mut out = pending;
        out.insert(
            insert_at,
            Message::System(SystemMessage {
                content: Vec::new(),
                sections,
                tools_added: added,
                tools_removed: removed,
                timestamp: harness_api::now_millis(),
            }),
        );
        out
    }
}
