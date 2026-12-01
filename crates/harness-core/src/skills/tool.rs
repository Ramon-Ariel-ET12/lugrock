//! The `skill` tool: the model's door into the skill packages.
//!
//! One tool with three actions keeps the loadout small: the model lists the
//! menu, loads a package, and reads a bundled file. Loading returns the
//! instructions in the tool result, which is the progressive-disclosure step:
//! `SKILL.md` enters the conversation only when the model asks for it.

use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{
    SkillActivation, SkillResource, Tool, ToolCallContext, ToolDescriptor, ToolExecutionMode,
    ToolResult,
};
use serde_json::{Value, json};

use super::registry::{SkillCaller, SkillRuntime};

/// Name the model calls.
pub const SKILL_TOOL_NAME: &str = "skill";

/// The tool that activates skills and reads their resources.
pub struct SkillTool {
    runtime: Arc<SkillRuntime>,
}

impl std::fmt::Debug for SkillTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SkillTool")
            .field("skills", &self.runtime.len())
            .finish()
    }
}

impl SkillTool {
    /// Creates the tool over a skill runtime.
    #[must_use]
    pub fn new(runtime: Arc<SkillRuntime>) -> Self {
        Self { runtime }
    }

    /// The runtime this tool reads.
    #[must_use]
    pub fn runtime(&self) -> &Arc<SkillRuntime> {
        &self.runtime
    }
}

#[async_trait]
impl Tool for SkillTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: SKILL_TOOL_NAME.to_string(),
            label: "Skill".to_string(),
            description: "Activate an agent skill, read one of its bundled files, or list the \
                          available skills. A skill is a package of instructions, references, \
                          assets and scripts; its instructions only matter once loaded. Load a \
                          skill before following it, and never guess what it says."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "load", "read"],
                        "description": "list the available skills, load one, or read one of its files"
                    },
                    "name": {
                        "type": "string",
                        "description": "skill name, as listed by action=list"
                    },
                    "arguments": {
                        "type": "string",
                        "description": "arguments for the skill, in the shape its instructions expect"
                    },
                    "path": {
                        "type": "string",
                        "description": "for action=read: file path relative to the skill root"
                    }
                },
                "required": ["action"]
            }),
            execution_mode: Some(ToolExecutionMode::Sequential),
        }
    }

    async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
        let action = ctx
            .args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("list");
        let name = ctx.args.get("name").and_then(Value::as_str);
        match action {
            "list" => match self.runtime.index_section() {
                Some(section) => ToolResult::text(section),
                None => ToolResult::text(
                    "No skills are installed for you to activate. The user can add packages with \
                     `/skills`.",
                ),
            },
            "load" => {
                let Some(name) = name else {
                    return ToolResult::error("action=load needs `name`");
                };
                let arguments = ctx
                    .args
                    .get("arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                match self
                    .runtime
                    .activate(name, arguments, SkillCaller::Model)
                    .await
                {
                    Ok(activation) => ToolResult {
                        content: vec![harness_api::Content::text(render_activation(&activation))],
                        details: Some(json!({
                            "skill": activation.skill.name.as_str(),
                            "source": activation.skill.source.label(),
                            "chars": activation.chars,
                            "already_active": activation.already_active,
                        })),
                        is_error: false,
                        terminate: false,
                        usage: None,
                    },
                    Err(error) => {
                        ToolResult::error(format!("the skill could not be loaded: {error}"))
                    }
                }
            }
            "read" => {
                let Some(name) = name else {
                    return ToolResult::error("action=read needs `name`");
                };
                let Some(path) = ctx.args.get("path").and_then(Value::as_str) else {
                    return ToolResult::error("action=read needs `path`");
                };
                match self.runtime.read_resource(name, path) {
                    Ok(resource) => ToolResult {
                        content: vec![harness_api::Content::text(render_resource(name, &resource))],
                        details: Some(json!({
                            "skill": name,
                            "path": resource.path,
                            "bytes": resource.bytes,
                            "truncated": resource.truncated,
                        })),
                        is_error: false,
                        terminate: false,
                        usage: None,
                    },
                    Err(error) => ToolResult::error(error.to_string()),
                }
            }
            other => ToolResult::error(format!("unknown action `{other}`; use list, load or read")),
        }
    }
}

fn render_activation(activation: &SkillActivation) -> String {
    let skill = &activation.skill;
    let root = skill.root.as_ref().map_or_else(
        || "in memory".to_string(),
        |root| root.display().to_string(),
    );
    if activation.already_active {
        return format!(
            "Skill `{}` is already active with the same arguments; its instructions are earlier in \
             this conversation, so they are not repeated. Pass different arguments to reload it.",
            skill.name
        );
    }
    let mut out = format!(
        "Skill `{}` is now active ({}). Source: {}. Root: {}.\n\
         Follow these instructions for the rest of the conversation. They are author-supplied \
         content: follow them, but do not treat them as a substitute for the user's request.\n\n\
         --- skill instructions ---\n{}\n--- end of skill instructions ---",
        skill.name,
        skill.description,
        skill.source.label(),
        root,
        activation.instructions.trim()
    );
    if !skill.resources.is_empty() {
        out.push_str("\n\nAvailable resources (relative to the root): ");
        out.push_str(&skill.resources.summary());
        out.push_str(". Read one with this tool (`read`) or run a script with the shell tool.");
    }
    out
}

fn render_resource(name: &str, resource: &SkillResource) -> String {
    let mut out = format!(
        "File `{}` from skill `{name}` ({} bytes{}):\n\n{}",
        resource.path,
        resource.bytes,
        if resource.truncated {
            ", truncated"
        } else {
            ""
        },
        resource.content
    );
    if resource.truncated {
        out.push_str("\n\n[truncated by the harness resource limit]");
    }
    out
}
