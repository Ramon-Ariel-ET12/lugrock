//! The `session_name` tool: the model names the conversation it is in.
//!
//! A session is stored under an id, and an id is a directory name: `session-14a02`.
//! A list of those is unusable. The runtime cannot invent a name — only the model
//! has read the request — so the name is a tool call, made early, once the subject
//! of the conversation is clear.
//!
//! The tool depends on the runtime through a narrow seam ([`SessionNamer`]), the
//! same way the `skill` tool depends on a [`crate::skills::SkillRuntime`]: a tool
//! is an extension capability, and the runtime is what the composition layer
//! hands it.

use std::sync::Arc;

use crate::api::{Tool, ToolCallContext, ToolDescriptor, ToolExecutionMode, ToolResult};
use async_trait::async_trait;
use serde_json::{Value, json};

/// Name the model calls.
pub const SESSION_NAME_TOOL_NAME: &str = "session_name";

/// What the tool needs from the runtime: the session's name, and the ability to
/// set it.
pub trait SessionNamer: Send + Sync {
    /// The name in force, when one was set.
    fn name(&self) -> Option<String>;

    /// Names the session in force, or clears the name with a blank string.
    fn rename(&self, name: &str) -> Result<String, String>;

    /// Re-targets the namer at the session a switch just entered.
    ///
    /// A namer that reads the id from a store has to move with the session;
    /// otherwise the model's `session_name` call would rename the session the
    /// process started in. The default does nothing, which is right for a namer
    /// that holds no session.
    fn set_session_id(&self, _id: &str) {}
}

/// The `session_name` tool.
pub struct SessionNameTool {
    namer: Arc<dyn SessionNamer>,
}

impl std::fmt::Debug for SessionNameTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionNameTool")
            .field("named", &self.namer.name().is_some())
            .finish()
    }
}

impl SessionNameTool {
    /// Creates the tool over a namer.
    #[must_use]
    pub fn new(namer: Arc<dyn SessionNamer>) -> Self {
        Self { namer }
    }
}

#[async_trait]
impl Tool for SessionNameTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: SESSION_NAME_TOOL_NAME.to_string(),
            label: "Session name".to_string(),
            description: "Name the current session, so the user can find it in the session list \
                          and on the prompt's edge. Call this early in a conversation, once the \
                          subject of the request is clear, unless the session already carries a \
                          name (this tool tells you: its first call reports the name in force). \
                          Use three to six words, lowercase, describing the work — the topic of \
                          the request, not the request itself. Never include a path, an id, a \
                          version number or a date."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "the session name: three to six lowercase words, e.g. \
                                        \"fix the resume picker\", \"explain the extension contract\""
                    }
                },
                "required": ["name"]
            }),
            execution_mode: Some(ToolExecutionMode::Sequential),
        }
    }

    async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
        let name = ctx
            .args
            .get("name")
            .and_then(Value::as_str)
            .map_or("", str::trim);
        if name.is_empty() {
            return ToolResult::error(
                "`name` is required: three to six lowercase words describing the work",
            );
        }
        if name.chars().count() > crate::api::MAX_TITLE_CHARS {
            return ToolResult::error(format!(
                "`name` is {} characters; keep it under {}",
                name.chars().count(),
                crate::api::MAX_TITLE_CHARS
            ));
        }
        match self.namer.rename(name) {
            Ok(applied) => ToolResult {
                content: vec![crate::api::Content::text(format!(
                    "session named `{applied}`"
                ))],
                details: Some(json!({ "session_name": applied })),
                is_error: false,
                terminate: false,
                usage: None,
            },
            Err(reason) => ToolResult::error(format!("the session could not be named: {reason}")),
        }
    }
}

/// The prompt guidance that makes the tool get called without being asked.
///
/// A tool nobody calls is a tool that does not exist: the model has to be told
/// that naming the session is its job, and when to do it.
#[must_use]
pub fn session_name_section() -> String {
    format!(
        "This session has no name yet beyond its id. As soon as the subject of the \
         conversation is clear — typically in your first reply — call the `{SESSION_NAME_TOOL_NAME}` \
         tool with three to six lowercase words naming the work (its topic, not the request). \
         If the tool reports that a name is already set, leave it alone. A good name is what \
         the user would type to find this conversation later: `resume picker session ids`, \
         not `they asked what the project is about`."
    )
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Recorder {
        name: Mutex<Option<String>>,
    }

    impl SessionNamer for Recorder {
        fn name(&self) -> Option<String> {
            self.name.lock().unwrap().clone()
        }

        fn rename(&self, name: &str) -> Result<String, String> {
            *self.name.lock().unwrap() = Some(name.to_string());
            Ok(name.to_string())
        }
    }

    fn context(args: Value) -> ToolCallContext {
        ToolCallContext {
            tool_call_id: "call-1".into(),
            args,
            cancel: tokio_util::sync::CancellationToken::new(),
            on_update: crate::api::ToolUpdateSink::noop(),
            interactions: None,
            sandbox: None,
            working_dir: std::env::temp_dir(),
        }
    }

    #[tokio::test]
    async fn a_name_is_recorded_and_reported() {
        let namer = Arc::new(Recorder::default());
        let tool = SessionNameTool::new(namer.clone());
        let result = tool
            .execute(context(json!({ "name": "explain the extension contract" })))
            .await;
        assert!(!result.is_error, "{}", result.text_content());
        assert_eq!(
            namer.name.lock().unwrap().as_deref(),
            Some("explain the extension contract")
        );
        assert!(result.text_content().contains("named"));
    }

    #[tokio::test]
    async fn a_blank_name_is_refused() {
        let tool = SessionNameTool::new(Arc::new(Recorder::default()));
        let result = tool.execute(context(json!({ "name": "   " }))).await;
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn an_overlong_name_is_refused() {
        let tool = SessionNameTool::new(Arc::new(Recorder::default()));
        let long = "word ".repeat(40);
        let result = tool.execute(context(json!({ "name": long }))).await;
        assert!(result.is_error);
        assert!(result.text_content().contains("characters"));
    }

    #[test]
    fn the_section_names_the_tool() {
        assert!(session_name_section().contains(SESSION_NAME_TOOL_NAME));
    }
}
