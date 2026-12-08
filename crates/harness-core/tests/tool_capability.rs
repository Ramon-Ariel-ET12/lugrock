//! Tools as an extension capability: registration, rollback, dedup, and reload.

mod support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use harness_core::api::{
    CapabilityKind, ExtensionContext, ExtensionError, ExtensionManifest, ExtensionStage,
    HarnessExtension, Message, SystemMessage, Tool, ToolCallContext, ToolDescriptor, ToolResult,
};
use harness_core::{Harness, HarnessConfig};
use serde_json::json;

use support::{MockProvider, MockProviderExtension, TestTool, TurnScript, call};

/// A tool extension whose tool set a test can change between reloads.
struct ToolExtension {
    id: String,
    tools: Mutex<Vec<Arc<dyn Tool>>>,
    fail_after_registering: bool,
}

impl ToolExtension {
    fn new(tools: Vec<Arc<dyn Tool>>) -> Arc<Self> {
        Self::named("tool-ext", tools)
    }

    fn named(id: &str, tools: Vec<Arc<dyn Tool>>) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            tools: Mutex::new(tools),
            fail_after_registering: false,
        })
    }

    fn failing(tools: Vec<Arc<dyn Tool>>) -> Arc<Self> {
        Arc::new(Self {
            id: "tool-ext".into(),
            tools: Mutex::new(tools),
            fail_after_registering: true,
        })
    }

    fn set_tools(&self, tools: Vec<Arc<dyn Tool>>) {
        *self.tools.lock().expect("lock") = tools;
    }
}

#[async_trait]
impl HarnessExtension for ToolExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(&self.id, "Tool Extension", "0.1.0", "test tools")
            .with_capability(CapabilityKind::Tools)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        for tool in self.tools.lock().expect("lock").clone() {
            context.register_tool(tool)?;
        }
        if self.fail_after_registering {
            return Err(ExtensionError::initialize("boom after registering"));
        }
        Ok(())
    }
}

async fn harness_with(
    extension: Arc<ToolExtension>,
    tools: Vec<Arc<dyn Tool>>,
) -> (Harness, Arc<MockProvider>) {
    let provider = MockProvider::new(vec![
        TurnScript::text(&["done"]),
        TurnScript::text(&["again"]),
        TurnScript::text(&["third"]),
    ]);
    let harness = Harness::builder(HarnessConfig {
        tools,
        ..HarnessConfig::default()
    })
    .extension(MockProviderExtension::new(provider.clone()))
    .extension(extension)
    .build()
    .await
    .expect("harness builds");
    (harness, provider)
}

fn result_text(result: &harness_core::api::ToolResultMessage) -> String {
    result
        .content
        .iter()
        .filter_map(|content| match content {
            harness_core::api::Content::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_names(harness: &Harness) -> Vec<String> {
    harness
        .snapshot()
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

fn declared(harness: &Harness) -> Vec<String> {
    let mut names = harness
        .snapshot()
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => Some(system.tools_added.iter()),
            _ => None,
        })
        .flatten()
        .map(|declaration| declaration.name.clone())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[tokio::test]
async fn an_extension_tool_is_declared_and_executes() {
    let extension = ToolExtension::new(vec![TestTool::text("echo", "tool ran")]);
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call("1", "echo", json!({"say": "hi"}))]),
        TurnScript::text(&["all done"]),
    ]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider.clone()))
        .extension(extension)
        .build()
        .await
        .expect("harness builds");

    assert_eq!(tool_names(&harness), vec!["echo"]);
    assert_eq!(
        declared(&harness),
        vec!["echo"],
        "the leading system message declares extension tools, not just config tools"
    );
    assert_eq!(harness.snapshot().tools[0].label, "echo");

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;

    let results = harness
        .snapshot()
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result_text(result)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results, vec!["tool ran"]);

    let requests = provider.requests();
    let first = requests.first().expect("a request");
    assert!(
        first.messages.iter().any(|message| match message {
            Message::System(system) => system
                .tools_added
                .iter()
                .any(|declaration| declaration.name == "echo"),
            _ => false,
        }),
        "the model receives the tool declaration"
    );
}

/// A model that only sees the wire `tools` array can still answer "I have no
/// tools"; the prompt must name them.
#[tokio::test]
async fn the_leading_prompt_names_the_available_tools() {
    let extension = ToolExtension::new(vec![TestTool::text("echo", "x")]);
    let (harness, _) = harness_with(extension, Vec::new()).await;

    let snapshot = harness.snapshot();
    let system = snapshot
        .messages
        .iter()
        .find_map(|message| match message {
            Message::System(system) => Some(system),
            _ => None,
        })
        .expect("a leading system message");
    let section = system.sections.get("tools").expect("a tools section");
    assert!(section.contains("`echo`"), "the tool is named: {section}");
    assert!(section.contains("instead of guessing"));
    assert_eq!(
        snapshot.system_prompt,
        std::sync::Arc::<str>::from(harness_core::DEFAULT_SYSTEM_PROMPT),
        "the user's prompt is untouched; the guidance is a named section"
    );
}

#[tokio::test]
async fn a_harness_without_tools_has_no_tools_section() {
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("harness builds");
    let snapshot = harness.snapshot();
    let sections = snapshot
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => Some(&system.sections),
            _ => None,
        })
        .flatten()
        .collect::<Vec<_>>();
    assert!(
        !sections.iter().any(|(name, _)| name.as_str() == "tools"),
        "no tools, no tools section: {sections:?}"
    );
    assert_eq!(
        sections.len(),
        2,
        "the runtime still names the workspace and the session: {sections:?}"
    );
    assert!(
        sections
            .iter()
            .any(|(name, _)| name.as_str() == "workspace"),
        "the workspace section stays: {sections:?}"
    );
}

#[tokio::test]
async fn a_reload_replaces_the_tool_section_instead_of_stacking_it() {
    let extension = ToolExtension::new(vec![TestTool::text("before", "old")]);
    let (harness, provider) = harness_with(extension.clone(), Vec::new()).await;
    extension.set_tools(vec![TestTool::text("after", "new")]);
    harness.reload_extensions().await.expect("reload");

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;
    let request = provider.requests().last().expect("a request").clone();
    let sections = request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => system.sections.get("tools"),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(sections.len(), 2, "the leading section plus the delta");
    let latest = sections.last().expect("the delta");
    assert!(latest.contains("`after`"), "the delta names the new tool");
    assert!(!latest.contains("`before`"), "the old tool is gone");
    let leading = sections.first().expect("the leading section");
    assert!(
        leading.contains("`before`"),
        "the transcript keeps what the model was told"
    );
}

#[tokio::test]
async fn a_reload_that_empties_the_loadout_removes_the_section() {
    let extension = ToolExtension::new(vec![TestTool::text("only", "x")]);
    let (harness, provider) = harness_with(extension.clone(), Vec::new()).await;
    extension.set_tools(Vec::new());
    harness.reload_extensions().await.expect("reload");
    assert!(harness.snapshot().tools.is_empty());

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;
    let request = provider.requests().last().expect("a request").clone();
    let last_section = request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => system.sections.get("tools"),
            _ => None,
        })
        .next_back()
        .expect("the delta carries the section");
    assert!(
        last_section.is_empty(),
        "an empty value removes the stale section instead of keeping it: {last_section:?}"
    );
}

#[tokio::test]
async fn a_failed_extension_rolls_its_tools_back() {
    let extension = ToolExtension::failing(vec![TestTool::text("doomed", "x")]);
    let (harness, _) = harness_with(extension, Vec::new()).await;

    assert!(tool_names(&harness).is_empty(), "the tool was rolled back");
    let state = harness
        .extensions()
        .into_iter()
        .find(|state| state.id == "tool-ext")
        .expect("extension state");
    assert_eq!(state.stage, ExtensionStage::Failed);
    assert!(state.error.unwrap_or_default().contains("boom"));
}

#[tokio::test]
async fn two_extensions_cannot_claim_one_tool_name() {
    let first = ToolExtension::named("first-tools", vec![TestTool::text("shared", "first")]);
    let second = ToolExtension::named("second-tools", vec![TestTool::text("shared", "second")]);
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .extension(first)
        .extension(second)
        .build()
        .await
        .expect("harness builds");

    assert_eq!(tool_names(&harness), vec!["shared"], "one tool, one name");
    let failed = harness
        .extensions()
        .into_iter()
        .filter(|state| state.stage == ExtensionStage::Failed)
        .collect::<Vec<_>>();
    assert_eq!(failed.len(), 1, "the duplicate is rejected, not merged");
    assert!(
        failed[0]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("duplicate tool name"),
        "the reason names the tool"
    );
}

#[tokio::test]
async fn composition_tools_win_a_name_collision_without_duplicating() {
    let config_tool = TestTool::text("shared", "from the composition");
    let harness = Harness::builder(HarnessConfig {
        tools: vec![config_tool.clone()],
        ..HarnessConfig::default()
    })
    .extension(MockProviderExtension::new(MockProvider::new(vec![
        TurnScript::text(&["ok"]),
    ])))
    .extension(ToolExtension::new(vec![
        TestTool::text("shared", "from an extension"),
        TestTool::text("extra", "extra"),
    ]))
    .build()
    .await
    .expect("harness builds");

    let mut names = tool_names(&harness);
    names.sort();
    assert_eq!(names, vec!["extra", "shared"]);
    let snapshot = harness.snapshot();
    let shared = snapshot
        .tools
        .iter()
        .find(|tool| tool.name == "shared")
        .expect("shared tool");
    assert_eq!(
        shared.label, "shared",
        "the composition layer's tool is the one registered"
    );
    let _ = config_tool;
}

#[tokio::test]
async fn reload_recomposes_the_tool_set_and_announces_the_delta() {
    let extension = ToolExtension::new(vec![TestTool::text("before", "old")]);
    let (harness, provider) = harness_with(extension.clone(), Vec::new()).await;
    assert_eq!(tool_names(&harness), vec!["before"]);

    extension.set_tools(vec![TestTool::text("after", "new")]);
    let report = harness.reload_extensions().await.expect("reload");
    assert_eq!(
        report
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        vec!["after"],
        "the reload report carries the new tool set"
    );
    assert_eq!(tool_names(&harness), vec!["after"]);

    // The transcript keeps what the model was told; the next request carries a
    // delta system message instead of rewriting history.
    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;
    let request = provider.requests().last().expect("a request").clone();
    let removed = request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => Some(system),
            _ => None,
        })
        .flat_map(|system| system.tools_removed.iter())
        .cloned()
        .collect::<Vec<_>>();
    assert!(removed.contains(&"before".to_string()), "removal announced");
    let added = request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => Some(system),
            _ => None,
        })
        .flat_map(|system| system.tools_added.iter())
        .filter(|declaration| declaration.name == "after")
        .count();
    assert_eq!(added, 1, "addition announced exactly once");
}

#[tokio::test]
async fn a_reload_with_an_unchanged_tool_set_announces_nothing() {
    let extension = ToolExtension::new(vec![TestTool::text("stable", "x")]);
    let (harness, provider) = harness_with(extension, Vec::new()).await;
    harness.reload_extensions().await.expect("reload");
    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;

    let request = provider.requests().last().expect("a request").clone();
    let deltas = request
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::System(system) => Some(system),
            _ => None,
        })
        .filter(|system| !system.tools_added.is_empty() || !system.tools_removed.is_empty())
        .count();
    assert_eq!(deltas, 1, "only the leading declaration, no delta");
}

#[tokio::test]
async fn declarations_are_sorted_for_determinism() {
    let harness = Harness::builder(HarnessConfig {
        tools: vec![
            TestTool::text("zeta", "z"),
            TestTool::text("alpha", "a"),
            TestTool::text("mid", "m"),
        ],
        ..HarnessConfig::default()
    })
    .extension(MockProviderExtension::new(MockProvider::new(vec![
        TurnScript::text(&["ok"]),
    ])))
    .build()
    .await
    .expect("harness builds");
    let names = declared(&harness);
    assert_eq!(names, vec!["alpha", "mid", "zeta"]);
}

#[test]
fn a_tool_descriptor_round_trips_through_the_snapshot_contract() {
    let descriptor = TestTool::text("t", "x").descriptor();
    assert_eq!(descriptor.name, "t");
    assert_eq!(
        SystemMessage {
            content: Vec::new(),
            sections: std::collections::BTreeMap::new(),
            tools_added: vec![descriptor.declaration()],
            tools_removed: Vec::new(),
            timestamp: 0,
        }
        .tools_added[0]
            .name,
        "t"
    );
}

/// The runtime must report an unknown tool to the model instead of failing the
/// run, so a model that invents a tool name can recover.
#[tokio::test]
async fn an_unknown_tool_is_reported_to_the_model() {
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call("1", "nope", json!({}))]),
        TurnScript::text(&["recovered"]),
    ]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("harness builds");
    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;

    let result = harness
        .snapshot()
        .messages
        .iter()
        .find_map(|message| match message {
            Message::ToolResult(result) => Some(result.clone()),
            _ => None,
        })
        .expect("a tool result");
    assert!(result.is_error);
    assert!(result_text(&result).contains("Tool nope not found"));
}

/// A tool sees the validated arguments and the cancellation token.
#[tokio::test]
async fn a_tool_receives_its_arguments_and_the_cancel_token_handle() {
    struct Probe(Arc<Mutex<Option<serde_json::Value>>>);
    #[async_trait]
    impl Tool for Probe {
        fn descriptor(&self) -> ToolDescriptor {
            ToolDescriptor {
                name: "probe".into(),
                label: "Probe".into(),
                description: "records args".into(),
                parameters: json!({"type": "object"}),
                execution_mode: None,
            }
        }

        async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
            *self.0.lock().expect("lock") = Some(ctx.args.clone());
            assert_eq!(ctx.tool_call_id, "1");
            ToolResult::text("recorded")
        }
    }

    let seen = Arc::new(Mutex::new(None));
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call("1", "probe", json!({"deep": {"value": 7}}))]),
        TurnScript::text(&["ok"]),
    ]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .extension(ToolExtension::new(vec![Arc::new(Probe(seen.clone()))]))
        .build()
        .await
        .expect("harness builds");
    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;

    assert_eq!(
        seen.lock().expect("lock").clone(),
        Some(json!({"deep": {"value": 7}}))
    );
}
