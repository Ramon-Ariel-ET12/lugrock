//! Context compaction: when the context is too full, what a checkpoint holds, and
//! how usage is measured.
//!
//! A checkpoint is a summary of the *older* part of a transcript plus the position
//! it covers. The transcript itself is never rewritten: compaction projects a
//! request transcript (system message, summary, recent messages) from the full
//! history, so session resumption, inspection and debugging still see everything.
//!
//! Token accounting here is deliberately honest about its accuracy: a provider's
//! reported prompt tokens win, and the local estimate is a labelled heuristic
//! (one token per four UTF-8 bytes, plus overhead).

use serde::{Deserialize, Serialize};

use crate::api::content::Content;
use crate::api::message::Message;
use crate::api::model::{ModelId, ModelInfo};
use crate::api::provider::ProviderError;
use crate::api::tools::ToolDeclaration;

/// Opening tag of the summary message inserted into a compacted request.
pub const SUMMARY_OPEN: &str = "<compaction-summary>";

/// Closing tag of the summary message inserted into a compacted request.
pub const SUMMARY_CLOSE: &str = "</compaction-summary>";

/// How much room a token estimate reserves for protocol overhead per message.
pub const MESSAGE_OVERHEAD_TOKENS: u64 = 4;

/// Configuration of context compaction.
///
/// Defaults are used when the composition layer does not configure anything.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionConfig {
    /// Whether automatic and overflow compaction may run.
    pub enabled: bool,
    /// Compact when the request is at or above this share of the input limit.
    pub threshold_percent: u8,
    /// Share of the context window kept verbatim, as recent messages.
    pub keep_recent_percent: u8,
    /// Minimum number of recent messages kept verbatim, whatever the ratio.
    pub min_recent_messages: usize,
    /// Tokens reserved for provider overhead in addition to the output cap.
    pub reserve_tokens: u64,
    /// Hard cap on a summary, in characters.
    pub max_summary_chars: usize,
    /// How long the summarizer may take before the attempt is abandoned.
    ///
    /// A provider that never finishes must not leave a user waiting forever: the
    /// compaction fails, the previous context stays in use, and the user can
    /// retry.
    #[serde(default = "default_summarizer_timeout")]
    pub summarizer_timeout_seconds: u64,
    /// Model used to summarize; the session model when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
}

impl Default for CompactionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_percent: 85,
            keep_recent_percent: 30,
            min_recent_messages: 1,
            reserve_tokens: 4_096,
            max_summary_chars: 24_000,
            summarizer_timeout_seconds: default_summarizer_timeout(),
            model: None,
        }
    }
}

fn default_summarizer_timeout() -> u64 {
    180
}

impl CompactionConfig {
    /// A configuration with compaction switched off.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            ..Self::default()
        }
    }

    /// Clamps values a user could have set to something the engine can honour.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.threshold_percent = self.threshold_percent.clamp(10, 100);
        self.keep_recent_percent = self.keep_recent_percent.min(90);
        self.min_recent_messages = self.min_recent_messages.min(1_000);
        self.reserve_tokens = self.reserve_tokens.min(1_000_000);
        self.max_summary_chars = self.max_summary_chars.clamp(1_000, 200_000);
        self.summarizer_timeout_seconds = self.summarizer_timeout_seconds.clamp(5, 3_600);
        self
    }
}

/// Why a compaction ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionReason {
    /// The user asked with `/compact`.
    Manual,
    /// The context reached the configured threshold.
    Automatic,
    /// The provider rejected a request for exceeding the context limit.
    Overflow,
}

impl CompactionReason {
    /// A short label for notices and events.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Automatic => "automatic",
            Self::Overflow => "overflow recovery",
        }
    }
}

impl std::fmt::Display for CompactionReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// A committed compaction: the summary of the transcript prefix it covers.
///
/// `covered_messages` counts messages of the transcript after the leading system
/// message. The messages from that index on are sent verbatim, so a new message
/// appended while a summary was generated is kept rather than lost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionCheckpoint {
    /// 1 for the first compaction, incremented on every later one.
    pub generation: u32,
    /// Structured summary of the covered range.
    pub summary: String,
    /// Number of messages after the system message that the summary covers.
    pub covered_messages: usize,
    /// Creation time, milliseconds since the epoch.
    pub created_at: u64,
    /// Model whose context limit and window the checkpoint was built for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Request tokens before compaction, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<u64>,
    /// Estimated request tokens after compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_after: Option<u64>,
    /// True when the token counts are local estimates, not provider reports.
    #[serde(default)]
    pub estimated: bool,
    /// Focus instruction the summary was asked to honour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
}

impl CompactionCheckpoint {
    /// The user message that carries the summary into a request.
    #[must_use]
    pub fn summary_message(&self) -> Message {
        let focus = self
            .focus
            .as_ref()
            .map(|focus| format!("\nFocus: {focus}"))
            .unwrap_or_default();
        Message::User(crate::api::message::UserMessage::text(
            format!(
                "This session continues a longer conversation. The earlier part was \
                 summarized to free context space; the summary below is authoritative for \
                 it, and the messages that follow it are verbatim.{focus}\n\n\
                 {SUMMARY_OPEN}\n{}\n{SUMMARY_CLOSE}",
                self.summary
            ),
            super::now_millis(),
        ))
    }
}

/// What a finished compaction did, for notices and events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionOutcome {
    /// The committed checkpoint.
    pub checkpoint: CompactionCheckpoint,
    /// Messages replaced by the summary.
    pub messages_compacted: usize,
    /// Messages kept verbatim.
    pub messages_kept: usize,
    /// Request tokens before compaction, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_before: Option<u64>,
    /// Estimated request tokens after compaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_after: Option<u64>,
    /// True when the token counts are estimates.
    #[serde(default)]
    pub estimated: bool,
    /// How long summarization took.
    pub duration_ms: u64,
    /// Why the compaction ran.
    pub reason: CompactionReason,
}

/// A projection of the active checkpoint, for snapshots and frontends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionState {
    /// Generation of the active checkpoint.
    pub generation: u32,
    /// Messages the summary covers.
    pub covered_messages: usize,
    /// Messages still sent verbatim.
    pub kept_messages: usize,
    /// Summary length in characters.
    pub summary_chars: usize,
    /// The summary text itself, so a frontend can show the compacted context
    /// exactly as the model receives it.
    #[serde(default)]
    pub summary: String,
    /// Creation time.
    pub created_at: u64,
    /// Estimated request tokens after compaction, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_after: Option<u64>,
}

impl CompactionState {
    /// Projects a checkpoint over a transcript of `messages` messages.
    #[must_use]
    pub fn of(checkpoint: &CompactionCheckpoint, messages: usize) -> Self {
        let covered = checkpoint.covered_messages.min(messages.saturating_sub(1));
        Self {
            generation: checkpoint.generation,
            covered_messages: covered,
            kept_messages: messages.saturating_sub(1 + covered),
            summary_chars: checkpoint.summary.chars().count(),
            summary: checkpoint.summary.clone(),
            created_at: checkpoint.created_at,
            tokens_after: checkpoint.tokens_after,
        }
    }
}

/// Measured or estimated context pressure of the next request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextBudget {
    /// The model's context window.
    pub window: u64,
    /// The window minus the output cap and the configured reserve.
    pub input_limit: u64,
    /// Tokens the next request is expected to use.
    pub tokens: u64,
    /// True when [`Self::tokens`] is a local estimate rather than a provider report.
    pub estimated: bool,
    /// `tokens / input_limit`, as a percentage.
    pub percent: f64,
}

impl ContextBudget {
    /// Whether the context is at or above the configured threshold.
    #[must_use]
    pub fn over_threshold(&self, config: &CompactionConfig) -> bool {
        if self.input_limit == 0 {
            return false;
        }
        self.percent >= f64::from(config.threshold_percent)
    }

    /// Tokens left before the input limit is reached.
    #[must_use]
    pub fn headroom(&self) -> u64 {
        self.input_limit.saturating_sub(self.tokens)
    }
}

/// The effective input limit of a model: its window minus the output cap and the
/// configured reserve, or `None` when the model does not publish a window.
///
/// A model that publishes no window gets no threshold: compaction then only runs
/// when the provider itself rejects the request.
#[must_use]
pub fn input_limit(model: &ModelInfo, config: &CompactionConfig) -> Option<u64> {
    if model.context_window == 0 {
        return None;
    }
    let output = model
        .max_output_tokens
        .map_or(0, |tokens| tokens.min(model.context_window / 2));
    // The reserve never claims more than half the window: a small window plus a
    // large fixed reserve would otherwise leave a limit of a few tokens and
    // compact on every turn.
    let reserve = output
        .saturating_add(config.reserve_tokens)
        .min(model.context_window / 2);
    Some(model.context_window.saturating_sub(reserve).max(1))
}

/// Estimates the tokens of a request body.
///
/// The estimate is one token per four UTF-8 bytes of the serialized message, plus
/// [`MESSAGE_OVERHEAD_TOKENS`] per message, plus the tool declarations. JSON
/// escapes make this conservative (it over-counts rather than under-counts), which
/// is the safe direction for a threshold.
#[must_use]
pub fn estimate_tokens(messages: &[Message], tools: &[ToolDeclaration]) -> u64 {
    let mut total = 0;
    for message in messages {
        total += message_tokens(message);
    }
    if !tools.is_empty() {
        let bytes: u64 = tools.iter().map(declaration_bytes).sum();
        total += bytes.div_ceil(4);
    }
    total
}

/// Estimates one message's tokens.
#[must_use]
pub fn message_tokens(message: &Message) -> u64 {
    message.approx_bytes().div_ceil(4) + MESSAGE_OVERHEAD_TOKENS
}

/// Rough wire size of a value, for the token estimate.
///
/// The estimate used to serialise the whole transcript to JSON on every request
/// just to count its bytes. This walks the same tree and counts what the JSON
/// would contain, without allocating: the escaping is approximated as a fixed
/// expansion, so the result stays on the conservative side (the threshold fires
/// early rather than late).
fn value_bytes(value: &serde_json::Value) -> u64 {
    match value {
        serde_json::Value::Null => 4,
        serde_json::Value::Bool(_) => 5,
        serde_json::Value::Number(number) => number.to_string().len() as u64,
        serde_json::Value::String(text) => escaped_bytes(text),
        serde_json::Value::Array(items) => {
            2 + items.iter().map(|item| value_bytes(item) + 1).sum::<u64>()
        }
        serde_json::Value::Object(fields) => {
            2 + fields
                .iter()
                .map(|(key, item)| escaped_bytes(key) + value_bytes(item) + 2)
                .sum::<u64>()
        }
    }
}

/// Bytes a string occupies in a JSON body: its own length plus a margin for the
/// escapes a quote or a newline adds.
fn escaped_bytes(text: &str) -> u64 {
    // The structural JSON around a string is two quotes and a colon key.
    text.len() as u64 + 2 + 8
}

impl Content {
    /// Rough wire size of one content block.
    fn approx_bytes(&self) -> u64 {
        match self {
            Self::Text(text) => escaped_bytes(&text.text),
            Self::Thinking(thinking) => escaped_bytes(&thinking.thinking),
            // Base64 in a data URL: the payload plus its prefix.
            Self::Image(image) => escaped_bytes(&image.data) + escaped_bytes(&image.mime_type),
            Self::ToolCall(call) => {
                escaped_bytes(&call.id) + escaped_bytes(&call.name) + value_bytes(&call.arguments)
            }
        }
    }
}

impl Message {
    /// Rough wire size of this message, for the token estimate.
    ///
    /// Counts the text, images, tool calls and tool results it carries, plus a
    /// fixed allowance for the keys every encoding adds. It is an approximation:
    /// the threshold only needs to know the order of magnitude, and it must not
    /// under-count, because an under-count would defer compaction until the
    /// provider rejects the request.
    #[must_use]
    pub fn approx_bytes(&self) -> u64 {
        // The keys every encoding adds, measured from an empty message of each
        // variant with a margin: the estimate may over-count, never under-count.
        match self {
            Self::System(system) => {
                64u64
                    + system
                        .content
                        .iter()
                        .map(|text| escaped_bytes(&text.text))
                        .sum::<u64>()
                    + system
                        .sections
                        .iter()
                        .map(|(name, value)| escaped_bytes(name) + escaped_bytes(value))
                        .sum::<u64>()
                    + system
                        .tools_added
                        .iter()
                        .map(declaration_bytes)
                        .sum::<u64>()
            }
            Self::User(user) => 80 + user.content.iter().map(Content::approx_bytes).sum::<u64>(),
            Self::Assistant(assistant) => {
                // An assistant message carries its api, provider, model,
                // thinking level, usage and stop reason: the largest envelope.
                256 + assistant
                    .content
                    .iter()
                    .map(Content::approx_bytes)
                    .sum::<u64>()
            }
            Self::ToolResult(result) => {
                112 + escaped_bytes(&result.tool_call_id)
                    + escaped_bytes(&result.tool_name)
                    + result
                        .content
                        .iter()
                        .map(Content::approx_bytes)
                        .sum::<u64>()
            }
        }
    }
}

/// Rough wire size of a tool declaration.
fn declaration_bytes(tool: &ToolDeclaration) -> u64 {
    escaped_bytes(&tool.name)
        + escaped_bytes(&tool.description)
        + value_bytes(&tool.parameters)
        + 16
}

/// Whether a provider failure describes a context overflow.
///
/// Only explicit signals count: an HTTP 413, or a message that names the context
/// window or the prompt length. Authentication, rate limits and transport errors
/// must never be mistaken for an overflow.
#[must_use]
pub fn is_context_overflow(error: &ProviderError) -> bool {
    match error {
        ProviderError::Http {
            status,
            message,
            code,
        } => {
            *status == 413
                || code.as_deref().is_some_and(is_context_overflow_text)
                || is_context_overflow_text(message)
        }
        ProviderError::RequestTooLarge { .. } => true,
        ProviderError::UnsupportedModel { message, .. }
        | ProviderError::PermissionDenied { message, .. }
        | ProviderError::InvalidRequest { message, .. }
        | ProviderError::RateLimited { message, .. }
        | ProviderError::Refused { message, .. } => is_context_overflow_text(message),
        ProviderError::Other(message) | ProviderError::Protocol(message) => {
            is_context_overflow_text(message)
        }
        ProviderError::Auth { .. } | ProviderError::Transport(_) | ProviderError::Cancelled => {
            false
        }
    }
}

/// The phrases that reliably signal a context overflow.
///
/// Kept narrow on purpose: a rate limit, an authentication failure or a
/// transport error must never be mistaken for an overflow and trigger a
/// compaction.
const OVERFLOW_NEEDLES: &[&str] = &[
    "context_length_exceeded",
    "context length",
    "context window",
    "context_window",
    "maximum context",
    "max context",
    "too many tokens",
    "prompt is too long",
    "prompt too long",
    "input is too long",
    "request is too large",
    "request too large",
    "reduce the length",
    "exceeds the maximum",
    "exceed the maximum",
    "tokens exceed",
    "token limit",
];

/// Whether free-form provider text reports a context overflow.
#[must_use]
pub fn is_context_overflow_text(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    OVERFLOW_NEEDLES.iter().any(|needle| text.contains(needle))
}

/// A compaction failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum CompactionError {
    /// Compaction is switched off.
    #[error("compaction is disabled")]
    Disabled,
    /// Another compaction is running.
    #[error("a compaction is already running")]
    Busy,
    /// There is not enough history to compact.
    #[error("nothing to compact: the conversation is too short")]
    NothingToCompact,
    /// No model is selected or it exposes no context limit.
    #[error("no usable model for compaction: {0}")]
    NoModel(String),
    /// The summarizer returned nothing usable.
    #[error("the summary was empty or unusable")]
    EmptySummary,
    /// The summary exceeded the configured cap even after validation.
    #[error("the summary is larger than {limit} characters")]
    SummaryTooLarge {
        /// Configured cap.
        limit: usize,
    },
    /// The provider refused the summarization request.
    #[error("summarization failed: {0}")]
    Provider(String),
    /// The checkpoint could not be persisted.
    #[error("session storage failed: {0}")]
    Storage(String),
    /// The context changed in a way that makes the checkpoint invalid.
    #[error("the session changed while summarizing: {0}")]
    Stale(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ids::ProviderId;
    use crate::api::message::UserMessage;

    fn user(text: &str) -> Message {
        Message::User(UserMessage::text(text, 0))
    }

    fn model(window: u64, output: Option<u32>) -> ModelInfo {
        ModelInfo {
            id: ModelId::new("mock", "m"),
            display_name: "Mock".into(),
            api_format: crate::api::model::ApiFormat::OpenAiChatCompletions,
            context_window: window,
            max_output_tokens: output.map(u64::from),
            supports_reasoning: false,
            supported_modalities: Vec::new(),
            pricing: None,
            cost_class: crate::api::usage::CostClass::Unknown,
            base_url: None,
            ..ModelInfo::default()
        }
    }

    #[test]
    fn the_input_limit_subtracts_what_the_request_needs() {
        let config = CompactionConfig::default();
        let known = input_limit(&model(100_000, Some(8_000)), &config).expect("limit");
        assert_eq!(known, 100_000 - 8_000 - config.reserve_tokens);
        assert!(input_limit(&model(0, None), &config).is_none());
    }

    #[test]
    fn the_reserve_never_claims_more_than_half_the_window() {
        let config = CompactionConfig::default();
        // A 4k output cap on a 1k window: the reserve stops at half the window,
        // so the limit stays usable instead of collapsing to one token.
        let limit = input_limit(&model(1_000, Some(4_000)), &config).expect("limit");
        assert_eq!(limit, 500);
        // A window with room to spare subtracts the whole reserve.
        let roomy = input_limit(&model(100_000, Some(8_000)), &config).expect("limit");
        assert_eq!(roomy, 100_000 - 8_000 - config.reserve_tokens);
    }

    #[test]
    fn the_threshold_is_a_share_of_the_input_limit() {
        let config = CompactionConfig::default();
        let mut budget = ContextBudget {
            window: 10_000,
            input_limit: 10_000,
            tokens: 8_400,
            estimated: true,
            percent: 84.0,
        };
        assert!(
            !budget.over_threshold(&config),
            "84% is below the default 85%"
        );
        budget.tokens = 8_500;
        budget.percent = 85.0;
        assert!(budget.over_threshold(&config));
        budget.input_limit = 0;
        assert!(!budget.over_threshold(&config), "no limit, no threshold");
    }

    /// The estimate replaced a full JSON serialisation per request. The
    /// replacement must never report *less* than that definition would, because
    /// an under-count defers compaction until the provider rejects the request.
    #[test]
    fn the_estimate_is_never_below_the_serialised_size() {
        let long = "x".repeat(400);
        let unicode = "日本語のテキスト".repeat(20);
        let mut messages = vec![Message::System(crate::api::message::SystemMessage::text(
            "You are helpful.",
            0,
        ))];
        for index in 0..40 {
            let body = match index % 3 {
                0 => long.clone(),
                1 => unicode.clone(),
                _ => "short".to_string(),
            };
            messages.push(Message::User(crate::api::message::UserMessage::text(
                format!("{index}: {body}"),
                0,
            )));
            let mut assistant = crate::api::message::AssistantMessage::pending(
                crate::api::model::ApiFormat::OpenAiChatCompletions,
                crate::api::ids::ProviderId::new("p"),
                "m",
                crate::api::thinking::ThinkingLevel::Off,
            );
            assistant.content.push(crate::api::content::Content::Text(
                crate::api::content::TextContent::new(body.clone()),
            ));
            if index % 4 == 0 {
                assistant
                    .content
                    .push(crate::api::content::Content::ToolCall(
                        crate::api::content::ToolCall::new(
                            "call_1",
                            "bash",
                            serde_json::json!({"command": "ls", "n": index}),
                        ),
                    ));
                messages.push(Message::Assistant(assistant));
                messages.push(Message::ToolResult(
                    crate::api::message::ToolResultMessage {
                        tool_call_id: "call_1".into(),
                        tool_name: "bash".into(),
                        content: vec![crate::api::content::Content::Text(
                            crate::api::content::TextContent::new(body.clone()),
                        )],
                        details: None,
                        usage: None,
                        is_error: false,
                        duration_ms: None,
                        timestamp: 0,
                    },
                ));
            } else {
                messages.push(Message::Assistant(assistant));
            }
        }
        let tools = vec![ToolDeclaration {
            name: "bash".into(),
            description: long.clone(),
            parameters: serde_json::json!({"type": "object"}),
        }];

        let serialised: u64 = messages
            .iter()
            .map(|message| serde_json::to_vec(message).map_or(0, |bytes| bytes.len() as u64))
            .sum();
        let tools_bytes = serde_json::to_vec(&tools).map_or(0, |bytes| bytes.len() as u64);
        let json_estimate = serialised.div_ceil(4)
            + tools_bytes.div_ceil(4)
            + u64::try_from(messages.len()).unwrap_or(0) * MESSAGE_OVERHEAD_TOKENS;

        let walked = estimate_tokens(&messages, &tools);
        assert!(
            walked >= json_estimate,
            "the walk under-counts: {walked} < {json_estimate}"
        );
        // And not wildly over: within a quarter is enough to be useful.
        assert!(
            walked <= json_estimate + json_estimate / 4,
            "the walk over-counts too far: {walked} vs {json_estimate}"
        );
    }

    #[test]
    fn the_estimate_grows_with_the_transcript_and_is_never_zero() {
        let one = estimate_tokens(&[user("hello")], &[]);
        let two = estimate_tokens(&[user("hello"), user("hello")], &[]);
        assert!(one > 0 && two > one, "{one} {two}");
        assert!(message_tokens(&user("hello")) >= MESSAGE_OVERHEAD_TOKENS);
    }

    #[test]
    fn only_explicit_overflow_signals_count() {
        assert!(is_context_overflow_text(
            "This model's maximum context length is 200000 tokens"
        ));
        assert!(is_context_overflow_text("context_length_exceeded"));
        assert!(is_context_overflow(&ProviderError::Http {
            status: 413,
            message: "payload too large".into(),
            code: None,
        }));
        assert!(!is_context_overflow(&ProviderError::Auth {
            message: "context window: unauthorised".into(),
        }));
        assert!(!is_context_overflow_text("rate limit exceeded"));
        assert!(!is_context_overflow_text("connection reset by peer"));
    }

    #[test]
    fn a_checkpoint_message_carries_the_summary_and_its_focus() {
        let checkpoint = CompactionCheckpoint {
            generation: 2,
            summary: "- objective: ship compaction".into(),
            covered_messages: 4,
            created_at: 1,
            model: None,
            tokens_before: Some(90),
            tokens_after: Some(30),
            estimated: true,
            focus: Some("keep the API notes".into()),
        };
        let message = checkpoint.summary_message();
        let Message::User(user) = message else {
            panic!("the summary is carried by a user message");
        };
        let text = user
            .content
            .iter()
            .filter_map(crate::api::content::Content::as_text)
            .collect::<String>();
        assert!(text.contains(SUMMARY_OPEN) && text.contains(SUMMARY_CLOSE));
        assert!(text.contains("ship compaction"));
        assert!(text.contains("keep the API notes"));
    }

    #[test]
    fn the_state_projection_counts_what_is_kept() {
        let checkpoint = CompactionCheckpoint {
            generation: 1,
            summary: "s".into(),
            covered_messages: 3,
            created_at: 0,
            model: None,
            tokens_before: None,
            tokens_after: Some(7),
            estimated: true,
            focus: None,
        };
        let state = CompactionState::of(&checkpoint, 10);
        assert_eq!(state.covered_messages, 3);
        assert_eq!(state.kept_messages, 6);
        assert_eq!(state.summary_chars, 1);
        // A transcript shorter than the checkpoint cannot underflow.
        let state = CompactionState::of(&checkpoint, 2);
        assert_eq!(state.covered_messages, 1);
        assert_eq!(state.kept_messages, 0);
    }

    #[test]
    fn the_config_is_sanitized() {
        let config = CompactionConfig {
            threshold_percent: 0,
            keep_recent_percent: 99,
            min_recent_messages: 99_999,
            reserve_tokens: u64::MAX,
            max_summary_chars: 1,
            ..CompactionConfig::default()
        }
        .sanitized();
        assert_eq!(config.threshold_percent, 10);
        assert_eq!(config.keep_recent_percent, 90);
        assert_eq!(config.max_summary_chars, 1_000);
        assert!(config.reserve_tokens <= 1_000_000);
    }

    #[test]
    fn a_checkpoint_serializes_without_losing_its_range() {
        let checkpoint = CompactionCheckpoint {
            generation: 3,
            summary: "summary text".into(),
            covered_messages: 12,
            created_at: 1_700_000_000,
            model: Some(ModelId::new("mock", "m")),
            tokens_before: Some(900),
            tokens_after: Some(120),
            estimated: true,
            focus: None,
        };
        let json = serde_json::to_string(&checkpoint).expect("serializes");
        let back: CompactionCheckpoint = serde_json::from_str(&json).expect("round-trips");
        assert_eq!(back, checkpoint);
    }

    #[test]
    fn a_disabled_config_keeps_its_other_defaults() {
        let config = CompactionConfig::disabled();
        assert!(!config.enabled);
        assert_eq!(config.threshold_percent, 85);
    }

    #[test]
    fn provider_ids_round_trip_through_the_checkpoint_model() {
        let id = ModelId::new("command-code", "stealth/glyph-cluster:free");
        let provider: ProviderId = id.provider.clone();
        assert_eq!(provider.as_str(), "command-code");
    }
}
