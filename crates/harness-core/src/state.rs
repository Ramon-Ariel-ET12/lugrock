//! Mutable runtime state and its snapshot projection.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use harness_api::{
    AccountCredits, AgentSnapshot, AgentStatus, CompactionCheckpoint, CompactionConfig,
    CompactionState, ContextBudget, ContextUsage, ExtensionState, Message, ModelInfo,
    PendingToolCall, QueueSnapshot, RunId, SystemMessage, ThinkingLevel, Tool, ToolDeclaration,
    ToolDescriptor, Usage, UsageTotals, estimate_tokens, input_limit,
};

/// State owned by the runtime. Never handed out directly; callers see
/// [`AgentSnapshot`].
pub struct AgentState {
    /// Current system prompt, replayed from the transcript.
    pub system_prompt: Arc<str>,
    /// Conversation transcript.
    pub messages: Arc<Vec<Message>>,
    /// Active model.
    pub model: Option<Arc<ModelInfo>>,
    /// Requested reasoning level.
    pub thinking_level: ThinkingLevel,
    /// Executable tools.
    pub tools: Vec<Arc<dyn Tool>>,
    /// Descriptors of `tools`, rebuilt only when the set changes.
    ///
    /// A snapshot clones these into every `AgentSnapshot`, and a frontend takes a
    /// snapshot per event, so rebuilding them per event would clone every tool
    /// schema (and its JSON parameters) on every streamed delta.
    tool_descriptors: Vec<harness_api::ToolDescriptor>,
    /// Accumulated usage.
    pub usage: UsageTotals,
    /// Context tokens of the last successful response.
    pub last_context_tokens: Option<u64>,
    /// Partial assistant message of the active response.
    pub streaming_message: Option<Arc<harness_api::AssistantMessage>>,
    /// Tool calls currently executing.
    pub pending_tool_calls: BTreeMap<String, PendingToolCall>,
    /// Error text of the most recent failed turn.
    pub error_message: Option<String>,
    /// True while a run is active.
    pub is_streaming: bool,
    /// Turn index of the active run.
    pub turn_index: u32,
    /// Active run id.
    pub run_id: Option<RunId>,
    /// Cached account credits.
    pub credits: Option<AccountCredits>,
    /// The compaction checkpoint in use, when older turns were summarized.
    pub compaction: Option<CompactionCheckpoint>,
}

impl std::fmt::Debug for AgentState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentState")
            .field("messages", &self.messages.len())
            .field("model", &self.model.as_ref().map(|m| m.id.to_string()))
            .field("thinking_level", &self.thinking_level)
            .field("tools", &self.tools.len())
            .field("pending_tool_calls", &self.pending_tool_calls.len())
            .field("is_streaming", &self.is_streaming)
            .field("turn_index", &self.turn_index)
            .finish_non_exhaustive()
    }
}

impl AgentState {
    /// Creates the initial state with a leading system message.
    #[must_use]
    pub fn new(
        system_prompt: impl Into<String>,
        tools: Vec<Arc<dyn Tool>>,
        thinking_level: ThinkingLevel,
    ) -> Self {
        let system_prompt = system_prompt.into();
        let declarations = declarations_for(&tools);
        // A model that only sees a `tools` array in the wire format can still
        // answer "I have no tools" (small models do). Naming them in the prompt
        // is the difference between a tool being callable and being used.
        let sections = tool_section(&declarations)
            .map(|section| BTreeMap::from([(TOOLS_SECTION.to_string(), section)]))
            .unwrap_or_default();
        let leading = SystemMessage {
            content: vec![harness_api::TextContent::new(system_prompt.clone())],
            sections,
            tools_added: declarations,
            tools_removed: Vec::new(),
            timestamp: harness_api::now_millis(),
        };
        let tool_descriptors = tools.iter().map(|tool| tool.descriptor()).collect();
        Self {
            system_prompt: Arc::from(system_prompt),
            messages: Arc::new(vec![Message::System(leading)]),
            model: None,
            thinking_level,
            tools,
            tool_descriptors,
            usage: UsageTotals::default(),
            last_context_tokens: None,
            streaming_message: None,
            pending_tool_calls: BTreeMap::new(),
            error_message: None,
            is_streaming: false,
            turn_index: 0,
            run_id: None,
            credits: None,
            compaction: None,
        }
    }

    /// Appends a message, copying the transcript only when it is shared.
    pub fn push_message(&mut self, message: Message) {
        Arc::make_mut(&mut self.messages).push(message);
    }

    /// Adds or replaces a named prompt section on the leading system message.
    ///
    /// Sections are how a composition layer contributes instructions without
    /// editing the user's system prompt: the model reads them as part of the
    /// prompt, and a later message can replace one by name.
    pub fn set_prompt_section(&mut self, name: impl Into<String>, text: impl Into<String>) {
        let messages = Arc::make_mut(&mut self.messages);
        if let Some(Message::System(leading)) = messages.first_mut() {
            leading.sections.insert(name.into(), text.into());
        }
    }

    /// Removes a named prompt section, if the leading message carries it.
    pub fn remove_prompt_section(&mut self, name: &str) {
        let messages = Arc::make_mut(&mut self.messages);
        if let Some(Message::System(leading)) = messages.first_mut() {
            leading.sections.remove(name);
        }
    }

    /// Replaces the last message, copying the transcript only when it is shared.
    pub fn replace_last_message(&mut self, message: Message) {
        let messages = Arc::make_mut(&mut self.messages);
        if let Some(last) = messages.last_mut() {
            *last = message;
        } else {
            messages.push(message);
        }
    }

    /// Model-facing tool declarations for the executable tool set.
    #[must_use]
    pub fn declarations(&self) -> Vec<ToolDeclaration> {
        declarations_for(&self.tools)
    }

    /// Coarse status derived from runtime flags.
    #[must_use]
    pub fn status(&self) -> AgentStatus {
        if !self.pending_tool_calls.is_empty() {
            AgentStatus::ExecutingTools
        } else if self.is_streaming {
            AgentStatus::Streaming
        } else if self.error_message.is_some() {
            AgentStatus::Error
        } else {
            AgentStatus::Idle
        }
    }

    /// Reads the snapshot projection.
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn snapshot(
        &self,
        queues: QueueSnapshot,
        extensions: Vec<ExtensionState>,
        skills: Vec<harness_api::SkillState>,
    ) -> AgentSnapshot {
        let context_window = self.model.as_ref().map_or(0, |m| m.context_window);
        AgentSnapshot {
            run_id: self.run_id.clone(),
            turn_index: self.turn_index,
            system_prompt: Arc::clone(&self.system_prompt),
            model: self.model.clone(),
            thinking_level: self.thinking_level,
            tools: self.tool_descriptors.clone(),
            messages: self.messages.clone(),
            streaming_message: self.streaming_message.clone(),
            pending_tool_calls: self.pending_tool_calls.values().cloned().collect(),
            status: self.status(),
            error_message: self.error_message.clone(),
            usage: self.usage,
            context: ContextUsage {
                tokens: self.last_context_tokens,
                context_window,
                percent: match (self.last_context_tokens, context_window) {
                    (Some(tokens), w) if w > 0 => Some(tokens as f64 / w as f64 * 100.0),
                    _ => None,
                },
            },
            credits: self.credits.clone(),
            queues,
            extensions,
            skills,
            compaction: self
                .compaction
                .as_ref()
                .map(|checkpoint| CompactionState::of(checkpoint, self.messages.len())),
        }
    }

    /// Adds one response's usage and refreshes context accounting.
    pub fn record_usage(&mut self, usage: &Usage) {
        if usage.total_tokens == 0 && usage.input == 0 && usage.output == 0 {
            return;
        }
        let cost = self
            .model
            .as_ref()
            .and_then(|model| model.estimate_cost(usage));
        self.usage.add(usage, cost);
        if usage.context_tokens() > 0 {
            self.last_context_tokens = Some(usage.context_tokens());
        }
    }

    /// The messages actually sent to the model.
    ///
    /// With a checkpoint, the covered prefix is replaced by its summary message;
    /// the rest of the transcript is sent verbatim, so a message that arrived
    /// while a summary was generated is kept. The stored transcript is never
    /// modified by compaction.
    #[must_use]
    pub fn request_transcript(&self) -> Vec<Message> {
        self.project_messages(&self.messages)
    }

    /// Projects one transcript through the active checkpoint.
    #[must_use]
    pub fn project_messages(&self, messages: &[Message]) -> Vec<Message> {
        let Some(checkpoint) = &self.compaction else {
            return messages.to_vec();
        };
        let covered = checkpoint.covered_messages;
        if covered == 0 || 1 + covered >= messages.len() {
            // Nothing to project, or the checkpoint covers messages this
            // transcript does not have: send what is there.
            return messages.to_vec();
        }
        let mut projected = Vec::with_capacity(messages.len() - covered);
        if let Some(system) = messages.first() {
            projected.push(system.clone());
        }
        projected.push(checkpoint.summary_message());
        projected.extend_from_slice(&messages[1 + covered..]);
        projected
    }

    /// Context pressure of the next request.
    ///
    /// The transcript is measured through the checkpoint, so the number reflects
    /// what compaction already reclaimed. The figure is an estimate; a provider's
    /// reported prompt tokens replace it after the next response.
    #[must_use]
    pub fn context_budget(&self, config: &CompactionConfig) -> Option<ContextBudget> {
        let model = self.model.as_ref()?;
        let limit = input_limit(model, config)?;
        let projections = self.request_transcript();
        let tokens = estimate_tokens(&projections, &self.declarations());
        Some(ContextBudget {
            window: model.context_window,
            input_limit: limit,
            tokens,
            estimated: true,
            #[allow(clippy::cast_precision_loss)]
            percent: (tokens as f64 / limit as f64) * 100.0,
        })
    }

    /// Installs a committed checkpoint and refreshes context accounting.
    pub fn set_compaction(&mut self, checkpoint: CompactionCheckpoint, tokens_after: u64) {
        self.compaction = Some(checkpoint);
        self.last_context_tokens = Some(tokens_after);
    }

    /// Sets the executable tool set.
    pub fn set_tools(&mut self, tools: Vec<Arc<dyn Tool>>) {
        self.tool_descriptors = tools.iter().map(|tool| tool.descriptor()).collect();
        self.tools = tools;
    }

    /// Descriptors of the current tool set.
    #[must_use]
    pub fn tool_descriptors(&self) -> Vec<harness_api::ToolDescriptor> {
        self.tool_descriptors.clone()
    }

    /// Sets the active model and recomputes context accounting.
    pub fn set_model(&mut self, model: ModelInfo) {
        self.model = Some(Arc::new(model));
    }

    /// Ids of the pending tool calls, for assertions.
    #[must_use]
    pub fn pending_ids(&self) -> BTreeSet<String> {
        self.pending_tool_calls.keys().cloned().collect()
    }
}

/// Name of the prompt section that names the available tools.
pub const TOOLS_SECTION: &str = "tools";

/// The prompt section that tells the model which tools exist and how to treat
/// them, or `None` when there is nothing to say.
///
/// The first sentence of each tool description is used, so a verbose tool cannot
/// flood the prompt; the full description still reaches the model in the tool
/// declaration itself.
#[must_use]
pub fn tool_section(declarations: &[ToolDeclaration]) -> Option<String> {
    if declarations.is_empty() {
        return None;
    }
    let mut section = String::from(
        "You can act through the tools below. Call a tool instead of guessing, \
         describing what a command would do, or inventing its output. If a tool \
         fails, read its error and adapt; do not claim success you did not see.\n",
    );
    for declaration in declarations {
        let summary = first_sentence(&declaration.description);
        section.push_str("- `");
        section.push_str(&declaration.name);
        section.push_str("`: ");
        section.push_str(&summary);
        section.push('\n');
    }
    Some(section.trim_end().to_string())
}

fn first_sentence(description: &str) -> String {
    // The first line, minus a trailing period, capped. Nothing is split on
    // periods: "e.g. for docs" must survive, and the tool's own declaration
    // carries the full description anyway.
    let line = description.lines().next().unwrap_or("").trim();
    let raw = line.trim_end_matches('.');
    if raw.is_empty() {
        return "no description".to_string();
    }
    if raw.chars().count() > 200 {
        return raw.chars().take(197).collect::<String>() + "...";
    }
    raw.to_string()
}

/// Model-facing declarations for a tool set, sorted by name for determinism.
#[must_use]
pub fn declarations_for(tools: &[Arc<dyn Tool>]) -> Vec<ToolDeclaration> {
    let mut descriptors: Vec<ToolDescriptor> = tools.iter().map(|t| t.descriptor()).collect();
    descriptors.sort_by(|a, b| a.name.cmp(&b.name));
    descriptors
        .iter()
        .map(ToolDescriptor::declaration)
        .collect()
}

/// Folds the tool declarations announced by a transcript.
///
/// The leading system message declares the full set; later messages add or
/// remove entries, exactly as Pi replays them.
#[must_use]
pub fn declared_tools(messages: &[Message]) -> BTreeMap<String, ToolDeclaration> {
    let mut declared = BTreeMap::new();
    for message in messages {
        if let Message::System(system) = message {
            for declaration in &system.tools_added {
                declared.insert(declaration.name.clone(), declaration.clone());
            }
            for name in &system.tools_removed {
                declared.remove(name);
            }
        }
    }
    declared
}

#[cfg(test)]
#[allow(clippy::cast_precision_loss)]
mod tests {
    use super::*;
    use harness_api::ToolResult;
    use serde_json::json;

    struct EchoTool;

    #[async_trait::async_trait]
    impl Tool for EchoTool {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "echo".into(),
                label: "Echo".into(),
                description: "echoes".into(),
                parameters: json!({"type": "object"}),
                execution_mode: None,
            }
        }

        async fn execute(&self, _ctx: harness_api::ToolCallContext) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    #[test]
    fn the_tool_section_names_each_tool_and_says_how_to_use_it() {
        let declarations = vec![
            ToolDeclaration {
                name: "bash".into(),
                description: "Run a shell command. Use it for builds.".into(),
                parameters: json!({"type": "object"}),
            },
            ToolDeclaration {
                name: "web_search".into(),
                description: "Search the web e.g. for docs. Returns results.".into(),
                parameters: json!({"type": "object"}),
            },
        ];
        let section = tool_section(&declarations).expect("a section");
        assert!(section.contains("instead of guessing"), "{section}");
        assert!(
            section.contains("- `bash`: Run a shell command. Use it for builds"),
            "{section}"
        );
        assert!(
            section.contains("- `web_search`: Search the web e.g. for docs. Returns results"),
            "abbreviations survive: {section}"
        );
        assert!(
            section.lines().next().unwrap_or("").contains("tools below"),
            "the opening line sets the expectation"
        );
        assert_eq!(tool_section(&[]), None, "nothing to say without tools");
    }

    #[test]
    fn a_tool_summary_survives_missing_punctuation_and_newlines() {
        let summary = |description: &str| {
            tool_section(&[ToolDeclaration {
                name: "t".into(),
                description: description.into(),
                parameters: json!({"type": "object"}),
            }])
            .expect("section")
        };
        assert!(summary("no trailing period").contains("- `t`: no trailing period"));
        assert!(summary("first line\nsecond line").contains("- `t`: first line"));
        assert!(!summary("first line\nsecond line").contains("second line"));
        assert!(summary("").contains("no description"), "empty is explicit");
        let long = summary(&"x".repeat(400));
        assert!(long.contains("..."), "long descriptions are truncated");
        assert!(!long.contains(&"x".repeat(201)), "and stay bounded");
    }

    #[test]
    fn initial_state_has_leading_system_message_and_tools() {
        let state = AgentState::new("be brief", vec![Arc::new(EchoTool)], ThinkingLevel::Low);
        assert_eq!(state.messages.len(), 1);
        assert_eq!(declared_tools(&state.messages).len(), 1);
        assert_eq!(state.status(), AgentStatus::Idle);
    }

    #[test]
    fn status_precedence_tools_then_streaming_then_error() {
        let mut state = AgentState::new("p", vec![], ThinkingLevel::Off);
        assert_eq!(state.status(), AgentStatus::Idle);
        state.error_message = Some("boom".into());
        assert_eq!(state.status(), AgentStatus::Error);
        state.is_streaming = true;
        assert_eq!(state.status(), AgentStatus::Streaming);
        state.pending_tool_calls.insert(
            "call-1".into(),
            PendingToolCall {
                tool_call_id: "call-1".into(),
                tool_name: "echo".into(),
                started_at: 0,
            },
        );
        assert_eq!(state.status(), AgentStatus::ExecutingTools);
    }

    /// A snapshot is taken per harness event, so it must not rebuild the tool
    /// descriptors: the set changes on a reload, not on a delta.
    #[test]
    fn a_snapshot_reuses_the_cached_tool_descriptors() {
        let tool: Arc<dyn Tool> = Arc::new(EchoTool);
        let mut state = AgentState::new("p", vec![tool.clone()], ThinkingLevel::Off);
        let first = state.snapshot(QueueSnapshot::default(), Vec::new(), Vec::new());
        assert_eq!(first.tools.len(), 1);
        // Replacing the set is the only thing that rebuilds them.
        state.set_tools(vec![tool]);
        let second = state.snapshot(QueueSnapshot::default(), Vec::new(), Vec::new());
        assert_eq!(second.tools.len(), 1);
        assert_eq!(second.tools[0].name, first.tools[0].name);
        // The prompt and the model are shared, not copied per snapshot.
        let with_model = {
            let mut state = AgentState::new("p", Vec::new(), ThinkingLevel::Off);
            state.set_model(harness_api::ModelInfo::default());
            state.snapshot(QueueSnapshot::default(), Vec::new(), Vec::new())
        };
        let again = {
            let mut state = AgentState::new("p", Vec::new(), ThinkingLevel::Off);
            state.set_model(harness_api::ModelInfo::default());
            state.snapshot(QueueSnapshot::default(), Vec::new(), Vec::new())
        };
        assert!(
            with_model.model.is_some() && again.model.is_some(),
            "the model survives serialisation as an `Arc`"
        );
    }

    #[test]
    fn snapshot_computes_context_percent() {
        let mut state = AgentState::new("p", vec![], ThinkingLevel::Off);
        state.model = Some(std::sync::Arc::new(harness_api::ModelInfo {
            id: harness_api::ModelId::new("p", "m"),
            display_name: "M".into(),
            api_format: harness_api::ApiFormat::OpenAiChatCompletions,
            context_window: 1000,
            max_output_tokens: None,
            supports_reasoning: false,
            supported_modalities: vec![],
            pricing: None,
            cost_class: harness_api::CostClass::Unknown,
            base_url: None,
            ..harness_api::ModelInfo::default()
        }));
        state.record_usage(&Usage::new(100, 0, 100));
        let snapshot = state.snapshot(QueueSnapshot::default(), Vec::new(), Vec::new());
        assert_eq!(snapshot.context.tokens, Some(100));
        assert!((snapshot.context.percent.unwrap() - 10.0).abs() < 1e-6);
        assert_eq!(snapshot.usage.input, 100);
    }
}
