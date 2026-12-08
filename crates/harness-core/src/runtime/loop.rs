//! The agent runtime: state reduction, the execution loop, and the public
//! operations a frontend invokes.
//!
//! The loop is a structural port of `pi-agent-core`'s `agent-loop.ts`:
//! `runPromptMessages` → `runAgentLoop` → `runLoop`, with the same drain
//! points, the same tool batching rules, and the same terminal handling.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;

use futures::FutureExt as _;

use crate::api::{
    AgentEvent, AgentHooks, AgentSnapshot, AssistantMessage, CompactionCheckpoint,
    CompactionConfig, CompactionError, CompactionOutcome, CompactionReason, CompactionState,
    CompletionRequest, ContextBudget, ExtensionEvent, HarnessError, HarnessEvent, Message,
    ModelInfo, NOT_TERMINATED, ProviderEvent, QueueMode, QueueSnapshot, RunEndReason, RunId,
    StopReason, SystemMessage, ThinkingLevel, Tool, ToolCall, ToolDeclaration, ToolResultMessage,
    TurnContext, TurnDecision, estimate_tokens, is_context_overflow_text,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::events::bus::EventBus;
use crate::extensions::host::ExtensionHost;
use crate::policies::gate::PolicyGate;
use crate::providers::registry::ProviderRegistry;
use crate::runtime::queue::PendingQueue;
use crate::runtime::state::{AgentState, declared_tools};
use crate::tools::execution::{
    EmitSink, ToolBatch, ToolRunContext, emit_message, execute_tool_calls,
    fail_truncated_tool_calls,
};

/// Fixed runtime settings of one agent.
#[derive(Debug, Clone)]
pub struct RuntimeSettings {
    /// How tool calls of one assistant message execute.
    pub tool_execution: crate::api::ToolExecutionMode,
    /// Output token cap sent to providers.
    pub max_output_tokens: Option<u32>,
    /// Capacity of one subscriber's event channel.
    pub event_capacity: usize,
    /// Capacity of the replay journal.
    pub journal_capacity: usize,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            tool_execution: crate::api::ToolExecutionMode::Parallel,
            max_output_tokens: None,
            event_capacity: 256,
            journal_capacity: 4096,
        }
    }
}

/// Active run bookkeeping.
struct ActiveRun {
    id: RunId,
    cancel: CancellationToken,
}

/// Releases a run when its task ends, however it ends.
struct RunGuard {
    agent: Arc<Agent>,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        // This runs on the unwind path too, so `finish_run` must never panic:
        // its `save_session` failure is logged, not unwrapped.
        self.agent.finish_run();
    }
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
pub struct Agent {
    state: Mutex<AgentState>,
    bus: Arc<EventBus>,
    registry: Arc<ProviderRegistry>,
    hooks: AgentHooks,
    settings: RuntimeSettings,
    /// Session id in force. It starts as the configured one and changes when a
    /// persisted session is resumed, so provider cache keys and the file a turn
    /// is written to both follow the session the user is looking at.
    session_id: Mutex<Option<String>>,
    steering: Mutex<PendingQueue>,
    follow_up: Mutex<PendingQueue>,
    active: Mutex<Option<Arc<ActiveRun>>>,
    idle: watch::Sender<bool>,
    extensions: Arc<ExtensionHost>,
    /// Skills, when the harness has a skill subsystem.
    skills: Mutex<Option<Arc<crate::skills::SkillRuntime>>>,
    /// The interaction surface handed to hooks and tools, so a policy can ask
    /// the user without knowing which interface answers.
    interactions: Mutex<Option<Arc<dyn crate::api::InteractionHost>>>,
    /// The mandatory tool-call gateway. Set after extensions register their
    /// policies, refreshed on reload.
    policy: Mutex<Option<Arc<PolicyGate>>>,
    /// Compaction behaviour and thresholds.
    compaction: std::sync::RwLock<CompactionConfig>,
    /// Held for the duration of one compaction, so two never interleave.
    compaction_lock: tokio::sync::Mutex<()>,
    /// Where the transcript and its checkpoint are persisted, when configured.
    session: Mutex<Option<crate::sessions::store::SessionStore>>,
}

#[async_trait::async_trait]
impl EmitSink for Agent {
    async fn emit(&self, event: AgentEvent) {
        Agent::dispatch(self, event).await;
    }
}

impl std::fmt::Debug for Agent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Agent")
            .field("state", &self.state)
            .field("hooks", &self.hooks)
            .field("settings", &self.settings)
            .field("interactions", &self.interactions().is_some())
            .finish_non_exhaustive()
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
        session_id: Option<String>,
        steering_mode: QueueMode,
        follow_up_mode: QueueMode,
        compaction: CompactionConfig,
    ) -> Arc<Self> {
        let (idle, _) = watch::channel(false);
        Arc::new(Self {
            state: Mutex::new(state),
            bus,
            registry,
            hooks,
            session_id: Mutex::new(session_id),
            settings,
            steering: Mutex::new(PendingQueue::new(steering_mode)),
            follow_up: Mutex::new(PendingQueue::new(follow_up_mode)),
            active: Mutex::new(None),
            idle,
            extensions,
            skills: Mutex::new(None),
            interactions: Mutex::new(None),
            policy: Mutex::new(None),
            compaction: std::sync::RwLock::new(compaction.sanitized()),
            compaction_lock: tokio::sync::Mutex::new(()),
            session: Mutex::new(None),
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

    /// Attaches the interaction surface for hooks and tools.
    pub fn set_interactions(&self, interactions: Arc<dyn crate::api::InteractionHost>) {
        *self
            .interactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(interactions);
    }

    /// The interaction surface, when the harness has one.
    #[must_use]
    pub fn interactions(&self) -> Option<Arc<dyn crate::api::InteractionHost>> {
        self.interactions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Attaches the tool-call policy gateway.
    pub fn set_policy(&self, policy: Arc<PolicyGate>) {
        *self
            .policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(policy);
    }

    /// The tool-call policy gateway, when one was attached.
    #[must_use]
    pub fn policy(&self) -> Option<Arc<PolicyGate>> {
        self.policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    // ------------------------------------------------------- compaction

    /// The compaction configuration in force.
    #[must_use]
    pub fn compaction_config(&self) -> CompactionConfig {
        self.compaction
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Replaces the compaction policy for future turns.
    pub fn set_compaction_config(&self, config: CompactionConfig) {
        *self
            .compaction
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config.sanitized();
    }

    /// The session id in force, which changes when a session is resumed.
    #[must_use]
    pub fn current_session_id(&self) -> Option<String> {
        self.session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Points the agent at another session: later turns are written to it and
    /// provider requests carry its id.
    pub fn set_session_id(&self, id: Option<String>) {
        *self
            .session_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = id;
    }

    /// Attaches the session store compaction checkpoints are persisted to.
    pub fn set_session_store(&self, store: crate::sessions::store::SessionStore) {
        *self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(store);
    }

    /// Restores a persisted session.
    ///
    /// The leading system message of the live state wins: project instructions,
    /// the tool loadout and the skill menu may have changed since the file was
    /// written, and a resumed session must see the prompt that is current now.
    /// Everything after it comes from the file. A checkpoint whose range no
    /// longer fits the transcript is dropped rather than applied.
    pub fn restore_session(&self, file: &crate::sessions::store::SessionFile) -> usize {
        let mut state = self.lock_state();
        let start = usize::from(matches!(file.messages.first(), Some(Message::System(_))));
        let leading = state.messages.first().cloned();
        let mut restored: Vec<Message> = leading.into_iter().collect();
        restored.extend(file.messages[start..].iter().cloned());
        if restored.len() < 2 {
            return 0;
        }
        let checkpoint = file.compaction.clone().filter(|checkpoint| {
            checkpoint.covered_messages > 0 && 1 + checkpoint.covered_messages < restored.len()
        });
        state.messages = Arc::new(restored);
        state.compaction = checkpoint;
        state.last_context_tokens = None;
        state.messages.len()
    }

    /// Empties the conversation, keeping everything that describes the session
    /// rather than the turn: system prompt, model, reasoning level, tools, credits.
    ///
    /// Usage and the compaction checkpoint belong to the transcript that is going
    /// away, so they go with it; the queues are drained, because a message queued
    /// for a run that ended already has nothing to land in.
    pub fn reset_conversation(&self) {
        {
            let mut state = self.lock_state();
            let system = state
                .messages
                .first()
                .filter(|message| matches!(message, Message::System(_)))
                .cloned();
            state.messages = Arc::new(system.into_iter().collect());
            state.usage = crate::api::UsageTotals::default();
            state.compaction = None;
            state.last_context_tokens = None;
            state.streaming_message = None;
            state.pending_tool_calls.clear();
            state.error_message = None;
            state.is_streaming = false;
            state.turn_index = 0;
            state.run_id = None;
        }
        self.clear_all_queues();
    }

    /// Context pressure of the next request, when the model publishes a window.
    #[must_use]
    pub fn context_budget(&self) -> Option<ContextBudget> {
        let state = self.lock_state();
        state.context_budget(&self.compaction_config())
    }

    /// The active checkpoint, projected for snapshots.
    #[must_use]
    pub fn compaction_state(&self) -> Option<CompactionState> {
        let state = self.lock_state();
        state
            .compaction
            .as_ref()
            .map(|checkpoint| CompactionState::of(checkpoint, state.messages.len()))
    }

    /// Writes the transcript and its checkpoint, when a store is configured.
    pub fn save_session(&self) -> Result<Option<std::path::PathBuf>, String> {
        let store = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(store) = store else {
            return Ok(None);
        };
        let (messages, compaction, model, thinking) = {
            let state = self.lock_state();
            (
                state.messages.to_vec(),
                state.compaction.clone(),
                state.model.as_ref().map(|model| model.id.clone()),
                Some(state.thinking_level),
            )
        };
        let mut file = crate::sessions::store::SessionFile::new(
            self.current_session_id()
                .unwrap_or_else(|| "session".to_string()),
            messages,
            compaction,
            model,
            thinking,
        );
        // The session's workspace is the one the runtime is operating in: the
        // policy gate carries the execution context, which resume keeps current.
        file.workspace = self.policy().map_or_else(
            || std::env::current_dir().unwrap_or_default(),
            |gate| gate.context().working_dir.clone(),
        );
        store.save(&file)?;
        // The first write is also when a new session becomes visible; claiming
        // it here means a selector can tell that this process holds it.
        if let Err(error) = crate::sessions::store::claim(&store, &file.id) {
            tracing::warn!(%error, session = %file.id, "the session could not be claimed");
        }
        Ok(Some(store.root().to_path_buf()))
    }

    /// Reclaims context space by summarizing the older part of the transcript.
    ///
    /// `Manual` runs even when automatic compaction is switched off, because the
    /// user asked for it; `Automatic` and `Overflow` respect the switch. The
    /// transcript itself is never modified: only the checkpoint changes, so the
    /// original history stays resumable and inspectable.
    pub async fn compact(
        &self,
        reason: CompactionReason,
        focus: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<CompactionOutcome, HarnessError> {
        let result = self.compact_inner(reason, focus, cancel).await;
        if let Err(error) = &result {
            self.dispatch(AgentEvent::CompactionFailed {
                reason,
                error: error.to_string(),
            })
            .await;
        }
        result
    }

    async fn compact_inner(
        &self,
        reason: CompactionReason,
        focus: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<CompactionOutcome, HarnessError> {
        let _guard = self
            .compaction_lock
            .try_lock()
            .map_err(|_| CompactionError::Busy)?;
        let config = self.compaction_config();
        if !config.enabled && reason != CompactionReason::Manual {
            return Err(CompactionError::Disabled.into());
        }
        let (messages, model, previous, tools) = {
            let state = self.lock_state();
            if reason == CompactionReason::Manual && state.is_streaming {
                // `/compact` while a run is active would summarize a transcript
                // that is still growing; the user waits for the run instead.
                return Err(CompactionError::Busy.into());
            }
            (
                state.messages.clone(),
                state.model.clone(),
                state.compaction.clone(),
                state.declarations(),
            )
        };
        let model = model.ok_or_else(|| {
            CompactionError::NoModel("no model is selected for this session".to_string())
        })?;
        let plan = crate::runtime::compaction::plan(&config, &model, &messages, previous.as_ref())
            .ok_or(CompactionError::NothingToCompact)?;
        let generation = previous
            .as_ref()
            .map_or(1, |checkpoint| checkpoint.generation + 1);
        self.dispatch(AgentEvent::CompactionStart {
            reason,
            generation,
            messages: plan.covered_messages,
        })
        .await;

        let started = Instant::now();
        tracing::info!(
            reason = %reason,
            covered = plan.covered_messages,
            kept = messages.len() - plan.keep_from,
            model = %model.id,
            "compaction: requesting a summary"
        );
        let request = crate::runtime::compaction::summary_request(
            &config,
            &model,
            &messages,
            &plan,
            previous.as_ref(),
            focus.as_deref(),
            self.current_session_id(),
        );
        let (raw, usage) = self.summarize(request, cancel).await?;
        tracing::info!(chars = raw.chars().count(), "compaction: summary received");
        let summary = crate::runtime::compaction::validate_summary(&config, &raw)?;

        // The projection after this checkpoint, so the reported and displayed
        // context figure is the one the next request will actually use.
        let mut projected: Vec<Message> = Vec::with_capacity(messages.len());
        if let Some(system) = messages.first() {
            projected.push(system.clone());
        }
        projected.push(
            CompactionCheckpoint {
                generation,
                summary: summary.clone(),
                covered_messages: plan.covered_messages,
                created_at: u64::try_from(crate::api::now_millis()).unwrap_or(0),
                model: None,
                tokens_before: None,
                tokens_after: None,
                estimated: true,
                focus: None,
            }
            .summary_message(),
        );
        projected.extend_from_slice(&messages[plan.keep_from..]);
        let tokens_after = estimate_tokens(&projected, &tools);

        let checkpoint = CompactionCheckpoint {
            generation,
            summary,
            covered_messages: plan.covered_messages,
            created_at: u64::try_from(crate::api::now_millis()).unwrap_or(0),
            model: Some(model.id.clone()),
            tokens_before: Some(plan.tokens_before),
            tokens_after: Some(tokens_after),
            estimated: true,
            focus: focus.clone(),
        };

        // Persist first: a compaction that cannot be written must not report
        // success, and the in-memory context stays on its previous checkpoint.
        // The store is cloned out so no session guard spans the write, and the
        // file carries the session in force — a compaction after `/new` or a
        // resume must never write the transcript into the session just left.
        let store = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(store) = store {
            let file = crate::sessions::store::SessionFile::new(
                self.current_session_id()
                    .unwrap_or_else(|| "session".to_string()),
                (*messages).clone(),
                Some(checkpoint.clone()),
                Some(model.id.clone()),
                Some(self.lock_state().thinking_level),
            );
            store.save(&file).map_err(CompactionError::Storage)?;
        }

        {
            let mut state = self.lock_state();
            if 1 + checkpoint.covered_messages >= state.messages.len() {
                return Err(CompactionError::Stale(
                    "the transcript shrank while the summary was generated".to_string(),
                )
                .into());
            }
            state.set_compaction(checkpoint.clone(), tokens_after);
            let cost = state
                .model
                .as_ref()
                .and_then(|model| model.estimate_cost(&usage));
            state.usage.add(&usage, cost);
        }

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.dispatch(AgentEvent::CompactionEnd {
            reason,
            checkpoint: Arc::new(checkpoint.clone()),
            messages_compacted: plan.covered_messages,
            messages_kept: messages.len() - plan.keep_from,
            tokens_after: Some(tokens_after),
            duration_ms,
        })
        .await;
        Ok(CompactionOutcome {
            checkpoint,
            messages_compacted: plan.covered_messages,
            messages_kept: messages.len() - plan.keep_from,
            tokens_before: Some(plan.tokens_before),
            tokens_after: Some(tokens_after),
            estimated: true,
            duration_ms,
            reason,
        })
    }

    /// Runs the summarization request and returns its text and usage.
    ///
    /// Bounded by the configured timeout: a provider that streams forever must
    /// fail the compaction, not freeze the session.
    async fn summarize(
        &self,
        request: CompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<(String, crate::api::Usage), HarnessError> {
        let limit =
            std::time::Duration::from_secs(self.compaction_config().summarizer_timeout_seconds);
        match tokio::time::timeout(limit, self.summarize_inner(request, cancel)).await {
            Ok(result) => result,
            Err(_) => Err(CompactionError::Provider(format!(
                "the summarizer did not finish within {}s",
                limit.as_secs()
            ))
            .into()),
        }
    }

    async fn summarize_inner(
        &self,
        request: CompletionRequest,
        cancel: &CancellationToken,
    ) -> Result<(String, crate::api::Usage), HarnessError> {
        use futures::StreamExt as _;
        let mut stream = self
            .registry
            .stream(request, cancel.clone())
            .await
            .map_err(|error| CompactionError::Provider(error.to_string()))?;
        let mut text = String::new();
        let mut usage = crate::api::Usage::default();
        loop {
            let event = tokio::select! {
                biased;
                () = cancel.cancelled() => {
                    return Err(CompactionError::Provider("cancelled".to_string()).into());
                }
                next = stream.next() => next,
            };
            let Some(event) = event else { break };
            match event {
                ProviderEvent::Done { message } => {
                    if text.trim().is_empty() {
                        text = message.text_content();
                    }
                    usage = message.usage;
                    break;
                }
                ProviderEvent::Error { message } => {
                    let error = message
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "the summarizer failed".to_string());
                    return Err(CompactionError::Provider(error).into());
                }
                _ => {}
            }
        }
        if text.trim().is_empty() {
            return Err(CompactionError::EmptySummary.into());
        }
        Ok((text, usage))
    }

    /// Compacts before a request when the context reached the threshold.
    pub async fn maybe_auto_compact(
        &self,
        cancel: &CancellationToken,
    ) -> Option<CompactionOutcome> {
        if !self.compaction_config().enabled || cancel.is_cancelled() {
            return None;
        }
        let budget = self.context_budget()?;
        if !budget.over_threshold(&self.compaction_config()) {
            return None;
        }
        tracing::info!(
            tokens = budget.tokens,
            limit = budget.input_limit,
            percent = budget.percent,
            "context threshold reached; compacting before the next request"
        );
        match self
            .compact(CompactionReason::Automatic, None, cancel)
            .await
        {
            Ok(outcome) => Some(outcome),
            Err(error) => {
                tracing::warn!(%error, "automatic compaction failed; sending the full context");
                None
            }
        }
    }

    /// Sends one request, compacting and retrying once on an explicit overflow.
    async fn stream_assistant_response(
        self: &Arc<Self>,
        run: &mut RunState,
        transcript: &mut Vec<Message>,
        new_messages: &mut Vec<Message>,
    ) -> Result<Arc<AssistantMessage>, HarnessError> {
        let first = self.request_once(run, transcript, new_messages).await?;
        if !first.is_failure() {
            return Ok(first);
        }
        let text = first.error_message.clone().unwrap_or_default();
        if !self.compaction_config().enabled
            || !is_context_overflow_text(&text)
            || run.cancel.is_cancelled()
            || self.compaction_lock.try_lock().is_err()
            || transcript.len() < 3
        {
            return Ok(first);
        }
        tracing::info!("the provider reported a context overflow; compacting and retrying once");
        self.discard_message(transcript, new_messages, &first);
        if let Err(error) = self
            .compact(CompactionReason::Overflow, None, &run.cancel)
            .await
        {
            // Compaction failed: the original failure is what the user gets.
            tracing::warn!(%error, "overflow recovery could not compact");
            self.restore_message(transcript, new_messages, first.clone())
                .await;
            return Ok(first);
        }
        self.request_once(run, transcript, new_messages).await
    }

    /// Removes a message that was appended by a failed attempt.
    fn discard_message(
        &self,
        transcript: &mut Vec<Message>,
        new_messages: &mut Vec<Message>,
        message: &Arc<AssistantMessage>,
    ) {
        let target = Message::Assistant((**message).clone());
        if transcript.last().is_some_and(|last| *last == target) {
            transcript.pop();
        }
        if new_messages.last().is_some_and(|last| *last == target) {
            new_messages.pop();
        }
        let mut state = self.lock_state();
        if state.messages.last().is_some_and(|last| *last == target) {
            Arc::make_mut(&mut state.messages).pop();
        }
        drop(state);
    }

    /// Puts a discarded failure message back when recovery gave up.
    async fn restore_message(
        &self,
        transcript: &mut Vec<Message>,
        new_messages: &mut Vec<Message>,
        message: Arc<AssistantMessage>,
    ) {
        let restored = Message::Assistant((*message).clone());
        transcript.push(restored.clone());
        new_messages.push(restored.clone());
        emit_message(self, restored).await;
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
    pub fn set_credits(&self, credits: Option<crate::api::AccountCredits>) {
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
    pub fn subscribe(&self) -> crate::api::Subscription {
        self.bus.subscribe(self.settings.event_capacity)
    }

    /// Subscribes and replays the journal.
    #[must_use]
    pub fn subscribe_with_replay(&self) -> crate::api::Subscription {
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
            AgentEvent::CompactionEnd { checkpoint, .. } => {
                state.compaction = Some((**checkpoint).clone());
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
                    crate::api::PendingToolCall {
                        tool_call_id: tool_call_id.clone(),
                        tool_name: tool_name.clone(),
                        started_at: crate::api::now_millis(),
                    },
                );
            }
            // A failed compaction is reported as an event, not as a failed run:
            // the turn that triggered it still proceeds on the full context.
            AgentEvent::ToolExecutionUpdate { .. }
            | AgentEvent::CompactionStart { .. }
            | AgentEvent::CompactionFailed { .. } => {}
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
        });
        *self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(active);

        let agent = Arc::clone(self);
        let task_id = run_id.clone();
        let task_cancel = cancel.clone();
        tokio::spawn(async move {
            agent.run_lifecycle(messages, task_id, task_cancel).await;
        });
        Ok(run_id)
    }

    async fn run_lifecycle(
        self: Arc<Self>,
        messages: Vec<Message>,
        run_id: RunId,
        cancel: CancellationToken,
    ) {
        // A panic anywhere in the loop must not leave the runtime believing a run
        // is still live: the guard clears the active run, the streaming flag and
        // the idle signal on every path, unwind included.
        let _guard = RunGuard {
            agent: Arc::clone(&self),
        };
        let result = std::panic::AssertUnwindSafe(self.run_messages(messages, &run_id, &cancel))
            .catch_unwind()
            .await;
        match result {
            // The loop reports its own failures through the run's end reason;
            // `run_messages` only returns `Err` for a run that could not start.
            Ok(Ok(_end)) => {}
            Ok(Err(error)) => self.handle_run_failure(&error, &run_id, &cancel).await,
            Err(panic) => {
                let detail = crate::tools::execution::panic_message(panic.as_ref());
                tracing::error!(
                    run = %run_id,
                    panic = %detail,
                    "the agent loop panicked; releasing the run"
                );
                let error = HarnessError::Message(format!("the agent loop panicked: {detail}"));
                self.handle_run_failure(&error, &run_id, &cancel).await;
            }
        }
    }

    fn finish_run(&self) {
        {
            let mut state = self.lock_state();
            state.is_streaming = false;
            state.streaming_message = None;
            state.pending_tool_calls.clear();
            state.run_id = None;
        }
        if let Err(error) = self.save_session() {
            tracing::warn!(%error, "session not persisted");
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
                crate::api::ApiFormat::Other("unknown".into()),
                crate::api::ProviderId::new("unknown"),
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
            model: (*model).clone(),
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
                    let policy = self.policy();
                    // Tools resolve a call's directory against the session's
                    // workspace, not the process cwd: a resumed session may have
                    // been started somewhere else.
                    let working_dir = policy.as_ref().map_or_else(
                        || std::env::current_dir().unwrap_or_else(|_| ".".into()),
                        |gate| gate.context().working_dir.clone(),
                    );
                    let context = ToolRunContext {
                        tools: &tools,
                        hooks: &self.hooks,
                        cancel: &run.cancel,
                        emit: Arc::clone(self) as Arc<dyn EmitSink>,
                        assistant: message.clone(),
                        transcript: Arc::new(transcript.clone()),
                        interactions: self.interactions(),
                        policy: policy.as_deref(),
                        working_dir: &working_dir,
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

    /// Sends exactly one request; the failure it returns is part of the
    /// transcript, so a caller decides whether to keep it.
    async fn request_once(
        self: &Arc<Self>,
        run: &mut RunState,
        transcript: &mut Vec<Message>,
        new_messages: &mut Vec<Message>,
    ) -> Result<Arc<AssistantMessage>, HarnessError> {
        // The threshold is checked here, at the one boundary where the previous
        // turn is complete: never mid-tool-call, never mid-stream.
        self.maybe_auto_compact(&run.cancel).await;
        let (tools, thinking_level, messages) = {
            let state = self.lock_state();
            (
                state.declarations(),
                state.thinking_level,
                state.project_messages(transcript),
            )
        };
        let request = CompletionRequest {
            model: run.model.clone(),
            messages,
            tools,
            thinking_level,
            max_output_tokens: run.max_output_tokens,
            session_id: self.current_session_id(),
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
            NOT_TERMINATED.to_string()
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
        adjustment: crate::api::RequestAdjustment,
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
            crate::runtime::state::TOOLS_SECTION.to_string(),
            crate::runtime::state::tool_section(&self.lock_state().declarations())
                .unwrap_or_default(),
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
                timestamp: crate::api::now_millis(),
            }),
        );
        out
    }
}
