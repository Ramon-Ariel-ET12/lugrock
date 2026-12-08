//! Observable agent state, event model, and event subscription.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::api::compaction::{CompactionCheckpoint, CompactionReason, CompactionState};
use crate::api::extension::{ExtensionStage, ExtensionState};
use crate::api::ids::RunId;
use crate::api::message::{AssistantMessage, Message, ToolResultMessage};
use crate::api::model::ModelInfo;
use crate::api::provider::ProviderEvent;
use crate::api::thinking::ThinkingLevel;
use crate::api::tools::{QueueMode, ToolDescriptor, ToolResult};
use crate::api::usage::{AccountCredits, ContextUsage, UsageTotals};

/// Coarse status a frontend displays instead of deriving it from raw state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    /// Nothing is running.
    Idle,
    /// A model response is streaming.
    Streaming,
    /// Tool calls are executing.
    ExecutingTools,
    /// The last run ended in an error or was aborted.
    Error,
}

impl AgentStatus {
    /// Name used by interfaces.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Streaming => "Streaming",
            Self::ExecutingTools => "Executing tools",
            Self::Error => "Error",
        }
    }
}

/// Why a run finished.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunEndReason {
    /// The model stopped and no queue had work left.
    Completed,
    /// The assistant response failed.
    Error,
    /// The run was aborted.
    Aborted,
    /// A tool result asked to terminate the run.
    Terminated,
}

/// A tool call that is currently executing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingToolCall {
    /// Provider-assigned call id.
    pub tool_call_id: String,
    /// Tool name.
    pub tool_name: String,
    /// When execution started.
    pub started_at: super::Timestamp,
}

/// Queue occupancy at snapshot time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QueueSnapshot {
    /// Messages waiting in the steering queue.
    pub steering: usize,
    /// Messages waiting in the follow-up queue.
    pub follow_up: usize,
    /// Drain mode of the steering queue.
    pub steering_mode: QueueMode,
    /// Drain mode of the follow-up queue.
    pub follow_up_mode: QueueMode,
}

/// The complete observable agent state.
///
/// Produced by the runtime, immutable for the caller, and cheap to clone: the
/// transcript is shared and is only copied when it changes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSnapshot {
    /// Active run, if any.
    pub run_id: Option<RunId>,
    /// Turn index within the active run, 1-based.
    pub turn_index: u32,
    /// Current system prompt, replayed from the transcript's system messages.
    ///
    /// Shared rather than cloned: a frontend takes a snapshot per event, and the
    /// prompt can be a hundred kilobytes.
    pub system_prompt: Arc<str>,
    /// Active model.
    ///
    /// Shared for the same reason as `system_prompt`: a model descriptor is not
    /// mutated by a snapshot, so cloning it per event is wasted work.
    pub model: Option<Arc<ModelInfo>>,
    /// Requested reasoning level.
    pub thinking_level: ThinkingLevel,
    /// Executable tools.
    pub tools: Vec<ToolDescriptor>,
    /// Conversation transcript.
    pub messages: Arc<Vec<Message>>,
    /// Partial assistant message of the response being streamed.
    pub streaming_message: Option<Arc<AssistantMessage>>,
    /// Tool calls currently executing.
    pub pending_tool_calls: Vec<PendingToolCall>,
    /// Coarse status.
    pub status: AgentStatus,
    /// Error text from the most recent failed or aborted turn.
    pub error_message: Option<String>,
    /// Accumulated usage.
    pub usage: UsageTotals,
    /// Context metrics for the active model.
    pub context: ContextUsage,
    /// Account credits, when the provider reports them.
    pub credits: Option<AccountCredits>,
    /// Queue occupancy.
    pub queues: QueueSnapshot,
    /// Lifecycle state of every known extension.
    pub extensions: Vec<ExtensionState>,
    /// Every discovered skill, with its activation state.
    #[serde(default)]
    pub skills: Vec<crate::api::skills::SkillState>,
    /// Active compaction checkpoint, when older turns were summarized away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionState>,
}

impl AgentSnapshot {
    /// An idle snapshot with no model and an empty transcript.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            run_id: None,
            turn_index: 0,
            system_prompt: Arc::from(""),
            model: None,
            thinking_level: ThinkingLevel::Off,
            tools: Vec::new(),
            messages: Arc::new(Vec::new()),
            streaming_message: None,
            pending_tool_calls: Vec::new(),
            status: AgentStatus::Idle,
            error_message: None,
            usage: UsageTotals::default(),
            context: ContextUsage::from_usage(None, 0),
            credits: None,
            queues: QueueSnapshot::default(),
            extensions: Vec::new(),
            skills: Vec::new(),
            compaction: None,
        }
    }

    /// The user and assistant text of the transcript, for simple frontends.
    #[must_use]
    pub fn conversation_text(&self) -> String {
        let mut out = String::new();
        for message in self.messages.iter() {
            match message {
                Message::User(m) => {
                    out.push_str("user: ");
                    out.push_str(
                        &m.content
                            .iter()
                            .filter_map(|c| c.as_text())
                            .collect::<Vec<_>>()
                            .join(""),
                    );
                    out.push('\n');
                }
                Message::Assistant(m) => {
                    out.push_str("assistant: ");
                    out.push_str(&m.text_content());
                    out.push('\n');
                }
                Message::System(_) | Message::ToolResult(_) => {}
            }
        }
        out
    }
}

/// Events emitted by the agent runtime.
///
/// Order is total and observable: a run always emits `AgentStart` before any
/// `TurnStart`, `MessageStart` before `MessageUpdate`/`MessageEnd` for the same
/// message, and `AgentEnd` last.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// A run started.
    AgentStart {
        /// Run identifier.
        run_id: RunId,
    },
    /// The run finished; no further agent events follow.
    AgentEnd {
        /// Run identifier.
        run_id: RunId,
        /// Every message produced by the run.
        messages: Arc<Vec<Message>>,
        /// Why the run ended.
        reason: RunEndReason,
    },
    /// A turn started (one provider request plus its tool execution).
    TurnStart {
        /// 1-based turn index.
        turn_index: u32,
    },
    /// A turn finished.
    TurnEnd {
        /// 1-based turn index.
        turn_index: u32,
        /// The assistant message that completed the turn.
        message: Arc<Message>,
        /// Tool results produced in the turn, in assistant source order.
        tool_results: Vec<Arc<ToolResultMessage>>,
    },
    /// Any message was added to the transcript and began.
    MessageStart {
        /// The message.
        message: Arc<Message>,
    },
    /// The streaming assistant message changed.
    MessageUpdate {
        /// Partial assistant message.
        message: Arc<AssistantMessage>,
        /// The provider event that caused the update.
        event: ProviderEvent,
    },
    /// A message is complete and part of the transcript.
    MessageEnd {
        /// The message.
        message: Arc<Message>,
    },
    /// A tool call started executing.
    ToolExecutionStart {
        /// Call id.
        tool_call_id: String,
        /// Tool name.
        tool_name: String,
        /// Parsed arguments.
        args: Value,
    },
    /// A tool published a partial result.
    ToolExecutionUpdate {
        /// Call id.
        tool_call_id: String,
        /// Tool name.
        tool_name: String,
        /// Parsed arguments.
        args: Value,
        /// Partial result.
        partial: Arc<ToolResult>,
    },
    /// A compaction started; no request may run until it settles.
    CompactionStart {
        /// Why it runs.
        reason: CompactionReason,
        /// Generation the new checkpoint will carry.
        generation: u32,
        /// Messages the summary will cover.
        messages: usize,
    },
    /// A compaction committed a checkpoint.
    CompactionEnd {
        /// Why it ran.
        reason: CompactionReason,
        /// The committed checkpoint.
        checkpoint: Arc<CompactionCheckpoint>,
        /// Messages replaced by the summary.
        messages_compacted: usize,
        /// Messages kept verbatim.
        messages_kept: usize,
        /// Estimated request tokens after compaction.
        tokens_after: Option<u64>,
        /// How long it took.
        duration_ms: u64,
    },
    /// A compaction failed; the previous context is still in use.
    CompactionFailed {
        /// Why it was attempted.
        reason: CompactionReason,
        /// Failure text.
        error: String,
    },
    /// A tool call finished.
    ToolExecutionEnd {
        /// Call id.
        tool_call_id: String,
        /// Tool name.
        tool_name: String,
        /// Final result.
        result: Arc<ToolResult>,
        /// Whether the result reports failure.
        is_error: bool,
        /// Execution duration.
        duration_ms: Option<u64>,
    },
}

/// Where an extension is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionEventKind {
    /// The composition layer announced the extension.
    Discovered,
    /// The runtime is loading it.
    Loading,
    /// `initialize()` is running.
    Initializing,
    /// `initialize()` returned and its capabilities are registered.
    Registered,
    /// The extension is active.
    Active,
    /// `shutdown()` is running.
    ShuttingDown,
    /// The extension is unloaded.
    Unloaded,
    /// The extension failed; the harness kept running.
    Failed,
    /// A capability was registered.
    CapabilityRegistered,
}

/// Lifecycle event of the extension system.
#[derive(Debug, Clone)]
pub struct ExtensionEvent {
    /// Extension id.
    pub extension_id: String,
    /// What happened.
    pub kind: ExtensionEventKind,
    /// New lifecycle stage.
    pub stage: ExtensionStage,
    /// Detail: failure text, capability name, provider id.
    pub detail: Option<String>,
}

/// Any event a subscriber can observe.
///
/// The interaction variant is the largest; boxing it would change the public
/// event shape for a size win on a value that is cloned once per subscriber
/// send, so the enum stays plain.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum HarnessEvent {
    /// Agent runtime event.
    Agent(AgentEvent),
    /// Extension lifecycle event.
    Extension(ExtensionEvent),
    /// Skill discovery or activation event.
    Skill(crate::api::skills::SkillEvent),
    /// Interaction request lifecycle event.
    Interaction(crate::api::interaction::InteractionEvent),
}

impl HarnessEvent {
    /// Borrows the agent payload.
    #[must_use]
    pub fn as_agent(&self) -> Option<&AgentEvent> {
        match self {
            Self::Agent(event) => Some(event),
            _ => None,
        }
    }

    /// Borrows the extension payload.
    #[must_use]
    pub fn as_extension(&self) -> Option<&ExtensionEvent> {
        match self {
            Self::Extension(event) => Some(event),
            _ => None,
        }
    }

    /// Borrows the skill payload.
    #[must_use]
    pub fn as_skill(&self) -> Option<&crate::api::skills::SkillEvent> {
        match self {
            Self::Skill(event) => Some(event),
            _ => None,
        }
    }

    /// Borrows the interaction payload.
    #[must_use]
    pub fn as_interaction(&self) -> Option<&crate::api::interaction::InteractionEvent> {
        match self {
            Self::Interaction(event) => Some(event),
            _ => None,
        }
    }
}

/// A sequenced event, as delivered to subscribers and replayed from the journal.
#[derive(Debug, Clone)]
pub struct EventEnvelope {
    /// Monotonic sequence number, starting at 1.
    pub seq: u64,
    /// The event.
    pub event: HarnessEvent,
}

/// An ordered, back-pressured subscription to harness events.
///
/// Dropping it removes the subscriber. The receiving end of the channel is
/// bounded, and the emitter awaits delivery, so a slow subscriber slows the run
/// instead of losing events.
#[derive(Debug)]
pub struct Subscription {
    rx: mpsc::Receiver<EventEnvelope>,
    id: u64,
}

impl Subscription {
    /// Wraps a receiver created by the runtime's event bus.
    #[must_use]
    pub fn new(id: u64, rx: mpsc::Receiver<EventEnvelope>) -> Self {
        Self { rx, id }
    }

    /// Subscription identifier, stable for its lifetime.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Awaits the next event; `None` once the runtime dropped the subscriber.
    pub async fn recv(&mut self) -> Option<EventEnvelope> {
        self.rx.recv().await
    }

    /// Takes the next event if one is already buffered.
    #[must_use]
    pub fn try_recv(&mut self) -> Option<EventEnvelope> {
        self.rx.try_recv().ok()
    }
}
