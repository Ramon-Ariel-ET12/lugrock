//! Skills end to end: discovery, progressive loading, activation, resources,
//! budgets, extension contributions, reloads and the model-facing tool.

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use harness_core::api::{
    CommandApi, ExtensionContext, ExtensionError, ExtensionManifest, FrontendApi, HarnessExtension,
    InlineSkill, InstallScope, MarketplaceError, MarketplaceSkill, Message, SkillError,
    SkillMetadata, SkillName, SkillProvider, SkillRoot, SkillSource, SkillState,
};
use harness_core::{Harness, HarnessConfig, SkillConfig};
use serde_json::json;

use support::{MockProvider, MockProviderExtension, TestTool, TurnScript, call};

/// A temporary directory with a skills tree, removed on drop.
struct Temp {
    root: PathBuf,
}

impl Temp {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("harness-skills-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp dir");
        Self { root }
    }

    fn skills(&self) -> PathBuf {
        self.root.join("skills")
    }

    fn write(&self, relative: &str, content: &str) -> PathBuf {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("parent dir");
        }
        std::fs::write(&path, content).expect("write");
        path
    }

    fn skill(&self, name: &str, body: &str, extra: &str) -> PathBuf {
        self.write(
            &format!("skills/{name}/SKILL.md"),
            &format!("---\nname: {name}\ndescription: The {name} skill.\n{extra}---\n{body}\n"),
        )
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn config(temp: &Temp) -> HarnessConfig {
    HarnessConfig {
        skill_roots: vec![SkillRoot::new(temp.skills(), SkillSource::Project)],
        skill_config: SkillConfig::default(),
        ..HarnessConfig::default()
    }
}

async fn harness_with(config: HarnessConfig) -> (Harness, Arc<MockProvider>) {
    let provider = MockProvider::new(vec![
        TurnScript::text(&["done"]),
        TurnScript::text(&["done"]),
        TurnScript::text(&["done"]),
        TurnScript::text(&["done"]),
    ]);
    let harness = Harness::builder(config)
        .extension(MockProviderExtension::new(provider.clone()))
        .build()
        .await
        .expect("harness builds");
    (harness, provider)
}

/// Every tool result in a transcript, in order.
/// Concatenated text of a tool result message.
fn result_text(result: &harness_core::api::ToolResultMessage) -> String {
    result
        .content
        .iter()
        .filter_map(harness_core::api::Content::as_text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn tool_results(messages: &[Message]) -> Vec<harness_core::api::ToolResultMessage> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(result.clone()),
            _ => None,
        })
        .collect()
}

/// The last request the provider received, as one string.
fn last_request(provider: &MockProvider) -> String {
    let requests = provider.requests();
    let request = requests.last().expect("a request");
    let mut text = String::new();
    for message in &request.messages {
        match message {
            Message::System(system) => {
                for block in &system.content {
                    text.push_str(&block.text);
                }
                for (name, section) in &system.sections {
                    text.push_str(name);
                    text.push('\n');
                    text.push_str(section);
                }
            }
            other => {
                use std::fmt::Write as _;
                let _ = write!(text, "{other:?}");
            }
        }
    }
    text
}

fn system_sections(harness: &Harness) -> std::collections::BTreeMap<String, String> {
    harness
        .snapshot()
        .messages
        .iter()
        .find_map(|message| match message {
            Message::System(system) => Some(system.sections.clone()),
            _ => None,
        })
        .expect("a leading system message")
}

fn find_skill<'a>(skills: &'a [SkillState], name: &str) -> &'a SkillState {
    skills
        .iter()
        .find(|skill| skill.name.as_str() == name)
        .unwrap_or_else(|| panic!("skill `{name}` not found in {skills:?}"))
}

fn tool_names(harness: &Harness) -> Vec<String> {
    harness
        .snapshot()
        .tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

#[tokio::test]
async fn discovery_indexes_metadata_without_loading_the_instructions() {
    let temp = Temp::new("index");
    temp.skill("pdf", "BODY-INSTRUCTIONS-MARKER", "");
    temp.write("skills/pdf/references/guide.md", "# guide");
    temp.skill("charts", "plot things", "");
    let (harness, provider) = harness_with(config(&temp)).await;

    let skills = harness.snapshot().skills;
    assert_eq!(skills.len(), 2, "{skills:?}");
    assert_eq!(find_skill(&skills, "pdf").description, "The pdf skill.");
    assert_eq!(
        find_skill(&skills, "pdf").resources.references,
        vec!["references/guide.md"]
    );
    assert!(tool_names(&harness).contains(&"skill".to_string()));

    harness.prompt("hello").await.expect("prompt");
    harness.wait_for_idle().await;
    let request = last_request(&provider);
    assert!(
        request.contains("`pdf`"),
        "the menu names the skill:\n{request}"
    );
    assert!(request.contains("The pdf skill."), "with its description");
    assert!(
        !request.contains("BODY-INSTRUCTIONS-MARKER"),
        "discovery must not read the body into the prompt:\n{request}"
    );
}

#[tokio::test]
async fn activation_renders_arguments_and_marks_the_skill_active() {
    let temp = Temp::new("activate");
    temp.skill(
        "pdf",
        "Extract $1 and report to {{topic}}. All: $ARGUMENTS",
        "argument-hint: [file] [topic]\n",
    );
    let (harness, provider) = harness_with(config(&temp)).await;

    let activation = harness
        .handle()
        .activate_skill("pdf", "report.pdf topic=security")
        .await
        .expect("activation");
    assert!(activation.instructions.contains("Extract report.pdf"));
    assert!(activation.instructions.contains("report to security"));
    assert!(
        activation
            .instructions
            .contains("All: report.pdf topic=security")
    );
    assert!(activation.skill.active);
    assert_eq!(
        activation.skill.arguments.as_deref(),
        Some("report.pdf topic=security")
    );

    let skills = harness.snapshot().skills;
    let active = find_skill(&skills, "pdf");
    assert!(active.active);
    assert_eq!(active.active_chars, activation.chars);
    assert!(
        system_sections(&harness)["skills"].contains("Active: `pdf` (report.pdf topic=security)"),
        "the menu records the activation"
    );

    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;
    assert!(
        !last_request(&provider).contains("Extract report.pdf"),
        "activation alone does not inject the body; the caller decides"
    );
}

#[tokio::test]
async fn the_model_loads_skills_through_the_tool() {
    let temp = Temp::new("tool");
    temp.skill("pdf", "Read the PDF with the shell tool.", "");
    temp.write("skills/pdf/references/guide.md", "guide body");
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call(
            "c1",
            "skill",
            json!({"action": "load", "name": "pdf", "arguments": "one.pdf"}),
        )]),
        TurnScript::tools(vec![call(
            "c2",
            "skill",
            json!({"action": "read", "name": "pdf", "path": "references/guide.md"}),
        )]),
        TurnScript::text(&["done"]),
    ]);
    let harness = Harness::builder(config(&temp))
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("harness builds");

    harness.prompt("use the pdf skill").await.expect("prompt");
    harness.wait_for_idle().await;

    let messages = harness.snapshot().messages.clone();
    let results: Vec<String> = tool_results(&messages)
        .into_iter()
        .map(|result| result_text(&result))
        .collect();
    assert!(
        results[0].contains("Skill `pdf` is now active"),
        "{results:?}"
    );
    assert!(results[0].contains("Read the PDF with the shell tool."));
    assert!(results[1].contains("guide body"), "{results:?}");
    assert!(harness.snapshot().skills[0].active);
}

#[tokio::test]
async fn invocation_flags_are_honoured_per_caller() {
    let temp = Temp::new("flags");
    temp.skill("private", "user only", "user-invocable: false\n");
    temp.skill(
        "manual",
        "model cannot load me",
        "disable-model-invocation: true\n",
    );
    let (harness, _) = harness_with(config(&temp)).await;

    let user_error = harness
        .handle()
        .activate_skill("private", "")
        .await
        .expect_err("not user-invocable");
    assert!(matches!(
        user_error,
        harness_core::api::HarnessError::Skill(SkillError::NotUserInvocable { .. })
    ));
    assert!(
        harness
            .handle()
            .activate_skill("private", "")
            .await
            .is_err(),
        "and the tool refuses it too"
    );

    // The model may load `private` (the user reserved only their own invocation).
    let tool = find_tool(&harness, "skill");
    let result = tool
        .execute_skill(json!({"action": "load", "name": "private"}))
        .await;
    assert!(!result.is_error, "{}", result_text_of(&result));
    assert!(result_text_of(&result).contains("user only"));

    let model_error = tool
        .execute_skill(json!({"action": "load", "name": "manual"}))
        .await;
    assert!(model_error.is_error);
    assert!(result_text_of(&model_error).contains("model invocation disabled"));

    let menu = system_sections(&harness)["skills"].clone();
    assert!(
        !menu.contains("`manual`"),
        "the model's menu omits it: {menu}"
    );
    assert!(
        harness.handle().activate_skill("manual", "").await.is_ok(),
        "the user can still invoke it"
    );
}

#[tokio::test]
async fn resources_resolve_inside_the_package_only() {
    let temp = Temp::new("resources");
    temp.skill("pdf", "body", "");
    temp.write("skills/pdf/references/guide.md", "# guide");
    temp.write("skills/pdf/assets/blob.bin", "binary\0data");
    temp.write("outside.txt", "secret");
    let (harness, _) = harness_with(config(&temp)).await;
    let api = harness.handle();

    let resource = api
        .read_skill_resource("pdf", "references/guide.md")
        .expect("guide");
    assert_eq!(resource.content, "# guide");
    assert_eq!(resource.path, "references/guide.md");

    let traversal = api
        .read_skill_resource("pdf", "../outside.txt")
        .expect_err("traversal");
    assert!(
        matches!(
            &traversal,
            harness_core::api::HarnessError::Skill(SkillError::ResourceDenied { .. })
        ),
        "{traversal:?}"
    );
    let absolute = api
        .read_skill_resource("pdf", "/etc/hostname")
        .expect_err("absolute");
    assert!(matches!(
        absolute,
        harness_core::api::HarnessError::Skill(SkillError::ResourceDenied { .. })
    ));
    let missing = api
        .read_skill_resource("pdf", "references/nope.md")
        .expect_err("missing");
    assert!(matches!(
        missing,
        harness_core::api::HarnessError::Skill(SkillError::ResourceNotFound { .. })
    ));
    let binary = api
        .read_skill_resource("pdf", "assets/blob.bin")
        .expect_err("binary");
    assert!(matches!(
        binary,
        harness_core::api::HarnessError::Skill(SkillError::ResourceDenied { .. })
    ));
}

#[tokio::test]
async fn the_active_budget_bounds_what_skills_may_contribute() {
    let temp = Temp::new("budget");
    temp.skill("one", &"a".repeat(400), "");
    temp.skill("two", &"b".repeat(400), "");
    let mut config = config(&temp);
    config.skill_config.max_active_chars = 600;
    let (harness, _) = harness_with(config).await;

    harness
        .handle()
        .activate_skill("one", "")
        .await
        .expect("first");
    let error = harness
        .handle()
        .activate_skill("two", "")
        .await
        .expect_err("over budget");
    assert!(
        matches!(
            &error,
            harness_core::api::HarnessError::Skill(SkillError::Limit { .. })
        ),
        "{error:?}"
    );
    harness
        .handle()
        .deactivate_skill("one")
        .await
        .expect("deactivate");
    harness
        .handle()
        .activate_skill("two", "")
        .await
        .expect("after freeing");
}

#[tokio::test]
async fn several_skills_can_be_active_at_once_and_re_activation_is_idempotent() {
    let temp = Temp::new("multiple");
    temp.skill("one", "first body", "");
    temp.skill("two", "second body", "");
    let (harness, _) = harness_with(config(&temp)).await;
    let api = harness.handle();

    api.activate_skill("one", "").await.expect("one");
    api.activate_skill("two", "").await.expect("two");
    let snapshot = harness.snapshot();
    let active: Vec<&str> = snapshot
        .skills
        .iter()
        .filter(|skill| skill.active)
        .map(|skill| skill.name.as_str())
        .collect();
    assert_eq!(active, vec!["one", "two"]);

    let again = api.activate_skill("one", "").await.expect("re-activate");
    assert!(again.already_active, "the same arguments do not re-inject");
    assert_eq!(api.skills().iter().filter(|skill| skill.active).count(), 2);
    let once = harness_core::api::SkillArguments::parse("").render("first body");
    assert_eq!(again.instructions, once);
}

#[tokio::test]
async fn a_rescan_picks_up_new_packages_and_drops_vanished_ones() {
    let temp = Temp::new("rescan");
    temp.skill("first", "one", "");
    let (harness, _) = harness_with(config(&temp)).await;
    let api = harness.handle();
    assert_eq!(api.skills().len(), 1);

    temp.skill("second", "two", "");
    let skills = api.rescan_skills().await.expect("rescan");
    assert_eq!(skills.len(), 2);
    api.activate_skill("second", "")
        .await
        .expect("activate new");

    std::fs::remove_dir_all(temp.skills().join("second")).expect("remove");
    let skills = api.rescan_skills().await.expect("rescan");
    assert_eq!(skills.len(), 1);
    assert!(
        skills.iter().all(|skill| skill.name.as_str() != "second"),
        "a vanished skill disappears from the index"
    );
    assert!(
        !system_sections(&harness)["skills"].contains("`second`"),
        "and from the prompt"
    );
}

#[tokio::test]
async fn a_skill_tool_guard_blocks_tools_the_skill_did_not_declare() {
    let temp = Temp::new("guard");
    temp.skill("narrow", "body", "allowed-tools: echo\n");
    let mut config = config(&temp);
    config.skill_config.enforce_allowed_tools = true;
    config.tools = vec![
        TestTool::text("echo", "echoed"),
        TestTool::text("other", "other"),
    ];
    let provider = MockProvider::new(vec![
        TurnScript::tools(vec![call(
            "c1",
            "skill",
            json!({"action": "load", "name": "narrow"}),
        )]),
        TurnScript::tools(vec![call("c2", "other", json!({}))]),
        TurnScript::text(&["done"]),
    ]);
    let harness = Harness::builder(config)
        .extension(MockProviderExtension::new(provider))
        .build()
        .await
        .expect("harness builds");
    harness.prompt("go").await.expect("prompt");
    harness.wait_for_idle().await;

    let messages = harness.snapshot().messages.clone();
    let results = tool_results(&messages);
    let blocked = results
        .iter()
        .find(|result| result.tool_name == "other")
        .expect("the echo result and the blocked one");
    assert!(blocked.is_error, "{blocked:?}");
    assert!(
        result_text(blocked).contains("allowed-tools"),
        "{}",
        result_text(blocked)
    );
}

#[tokio::test]
async fn skill_events_reach_subscribers() {
    let temp = Temp::new("events");
    temp.skill("one", "body", "");
    let (harness, _) = harness_with(config(&temp)).await;
    let mut subscription = harness.subscribe();
    harness
        .handle()
        .activate_skill("one", "arg")
        .await
        .expect("activate");
    let mut kinds = Vec::new();
    while let Some(envelope) = subscription.try_recv() {
        if let Some(event) = envelope.event.as_skill() {
            kinds.push(event.kind);
        }
    }
    assert!(
        kinds.contains(&harness_core::api::SkillEventKind::Activated),
        "{kinds:?}"
    );
}

struct InlineProvider {
    skill: InlineSkill,
}

impl SkillProvider for InlineProvider {
    fn id(&self) -> String {
        "test-inline".to_string()
    }

    fn skills(&self) -> Vec<InlineSkill> {
        vec![self.skill.clone()]
    }
}

struct InlineExtension;

#[async_trait]
impl HarnessExtension for InlineExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new("inline-skills", "Inline skills", "0.1.0", "test")
            .with_capability(harness_core::api::CapabilityKind::Skills)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        let name = SkillName::new("inline-one")
            .map_err(|error| ExtensionError::initialize(error.to_string()))?;
        let metadata = SkillMetadata::new(name, "An inline skill");
        context.register_skill_provider(Arc::new(InlineProvider {
            skill: InlineSkill::new(metadata, "Inline instructions for $ARGUMENTS."),
        }))
    }
}

#[tokio::test]
async fn extensions_contribute_skills_and_reloads_keep_them() {
    let temp = Temp::new("extension");
    temp.skill("disk", "on disk", "");
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(config(&temp))
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(InlineExtension))
        .build()
        .await
        .expect("harness builds");

    let skills = harness.snapshot().skills;
    assert_eq!(skills.len(), 2, "{skills:?}");
    let inline = find_skill(&skills, "inline-one");
    // A provider names itself; an extension that wants to be recognisable uses
    // its own id.
    assert_eq!(inline.source.label(), "inline:test-inline");
    let activation = harness
        .handle()
        .activate_skill("inline-one", "the args")
        .await
        .expect("activate inline");
    assert_eq!(activation.instructions, "Inline instructions for the args.");

    let report = harness.handle().reload_extensions().await.expect("reload");
    assert!(report.active_count() >= 1);
    let skills = harness.snapshot().skills;
    assert_eq!(
        skills.len(),
        2,
        "the contribution survives a reload: {skills:?}"
    );
}

#[tokio::test]
async fn project_skills_override_user_skills_with_the_same_name() {
    let temp = Temp::new("precedence");
    temp.write(
        "user/shared/SKILL.md",
        "---\nname: shared\ndescription: user copy\n---\nuser body",
    );
    temp.write(
        "project/shared/SKILL.md",
        "---\nname: shared\ndescription: project copy\n---\nproject body",
    );
    let config = HarnessConfig {
        skill_roots: vec![
            SkillRoot::new(temp.root.join("user"), SkillSource::User),
            SkillRoot::new(temp.root.join("project"), SkillSource::Project),
        ],
        ..HarnessConfig::default()
    };
    let (harness, _) = harness_with(config).await;
    let skills = harness.snapshot().skills;
    assert_eq!(skills.len(), 1);
    assert_eq!(skills[0].description, "project copy");
    let activation = harness
        .handle()
        .activate_skill("shared", "")
        .await
        .expect("activate");
    assert!(activation.instructions.contains("project body"));
}

#[tokio::test]
async fn without_skills_nothing_is_registered() {
    let (harness, _) = harness_with(HarnessConfig::default()).await;
    assert!(harness.snapshot().skills.is_empty());
    assert!(!tool_names(&harness).contains(&"skill".to_string()));
    assert!(!system_sections(&harness).contains_key("skills"));
}

/// Text of a direct tool result.
fn result_text_of(result: &harness_core::api::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(harness_core::api::Content::as_text)
        .collect::<Vec<_>>()
        .join("\n")
}

/// A tool handle from the snapshot's loadout, for calling it directly.
fn find_tool<'a>(harness: &'a Harness, name: &str) -> SkillToolHandle<'a> {
    SkillToolHandle {
        harness,
        name: name.to_string(),
    }
}

/// Runs the `skill` tool the way the loop would.
struct SkillToolHandle<'a> {
    harness: &'a Harness,
    name: String,
}

impl SkillToolHandle<'_> {
    async fn execute_skill(&self, args: serde_json::Value) -> harness_core::api::ToolResult {
        let runtime = self
            .harness
            .agent()
            .skill_runtime()
            .expect("the harness has a skill subsystem");
        let tool = harness_core::SkillTool::new(runtime);
        assert_eq!(harness_core::api::Tool::descriptor(&tool).name, self.name);
        harness_core::api::Tool::execute(
            &tool,
            harness_core::api::ToolCallContext {
                tool_call_id: "direct".to_string(),
                args,
                cancel: tokio_util::sync::CancellationToken::new(),
                on_update: harness_core::api::ToolUpdateSink::noop(),
                interactions: None,
                sandbox: None,
                working_dir: std::path::PathBuf::from("/tmp"),
            },
        )
        .await
    }
}

#[tokio::test]
async fn the_marketplace_is_absent_unless_the_composition_layer_provides_one() {
    let (harness, _) = harness_with(HarnessConfig::default()).await;
    assert!(harness.handle().marketplace().is_none());
    let error = harness
        .handle()
        .install_skill("anything", InstallScope::Project(PathBuf::from("/tmp")))
        .await
        .expect_err("no marketplace");
    assert!(matches!(
        error,
        harness_core::api::HarnessError::Marketplace(MarketplaceError::Unavailable(_))
    ));
}

/// The marketplace a composition layer would provide; only used to check that
/// installs trigger a rescan.
struct FakeMarketplace {
    install: PathBuf,
    skill: String,
}

#[async_trait]
impl harness_core::api::SkillMarketplace for FakeMarketplace {
    fn id(&self) -> String {
        "skills.sh".to_string()
    }

    async fn search(
        &self,
        _query: &str,
        _limit: usize,
    ) -> Result<Vec<MarketplaceSkill>, MarketplaceError> {
        Ok(vec![MarketplaceSkill::new(
            self.skill.clone(),
            "owner/repo",
            "a fake skill",
        )])
    }

    async fn info(&self, name: &str) -> Result<MarketplaceSkill, MarketplaceError> {
        Ok(MarketplaceSkill::new(name, "owner/repo", "a fake skill"))
    }

    async fn install(
        &self,
        name: &str,
        _scope: &InstallScope,
    ) -> Result<harness_core::api::InstallReport, MarketplaceError> {
        std::fs::create_dir_all(&self.install).expect("dir");
        std::fs::write(
            self.install.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: installed\n---\ninstalled body"),
        )
        .expect("write");
        Ok(harness_core::api::InstallReport {
            skill: name.to_string(),
            path: self.install.clone(),
            source: Some("owner/repo".to_string()),
            files: Some(1),
            updated: false,
            output: String::new(),
        })
    }

    async fn update(
        &self,
        name: &str,
        scope: &InstallScope,
    ) -> Result<harness_core::api::InstallReport, MarketplaceError> {
        self.install(name, scope).await
    }

    async fn remove(
        &self,
        name: &str,
        _scope: &InstallScope,
    ) -> Result<harness_core::api::RemoveReport, MarketplaceError> {
        std::fs::remove_dir_all(&self.install).expect("remove");
        Ok(harness_core::api::RemoveReport {
            skill: name.to_string(),
            paths: vec![self.install.clone()],
            output: String::new(),
        })
    }
}

#[tokio::test]
async fn installing_through_the_marketplace_rescans_and_activates_at_once() {
    let temp = Temp::new("marketplace");
    let mut config = config(&temp);
    let skill = "frontend-design";
    config.marketplace = Some(Arc::new(FakeMarketplace {
        install: temp.skills().join(skill),
        skill: skill.to_string(),
    }));
    let (harness, _) = harness_with(config).await;
    let api = harness.handle();
    assert!(api.skills().is_empty());

    let report = api
        .install_skill(skill, InstallScope::Project(temp.root.clone()))
        .await
        .expect("install");
    assert_eq!(report.skill, skill);
    let skills = api.skills();
    assert_eq!(skills.len(), 1, "the install is visible without a restart");
    assert_eq!(skills[0].name.as_str(), skill);
    assert!(api.activate_skill(skill, "").await.is_ok());

    let results = api.search_skills("design", 5).await.expect("search");
    assert!(results[0].installed, "search marks installed skills");

    api.remove_skill(skill, InstallScope::Project(temp.root.clone()))
        .await
        .expect("remove");
    assert!(api.skills().is_empty(), "removal drops it from the index");
    assert!(!Path::new(&temp.skills().join(skill)).exists());
}

#[tokio::test]
async fn activations_do_not_cross_a_session_boundary() {
    let temp = Temp::new("session-boundary");
    temp.skill("pdf", "Read the PDF.", "");
    let (harness, _) = harness_with(config(&temp)).await;

    harness
        .handle()
        .activate_skill("pdf", "report.pdf")
        .await
        .expect("the skill activates");
    assert!(
        harness.handle().skills().iter().any(|skill| skill.active),
        "the skill is active in the first session"
    );

    harness.handle().new_session().await.expect("a new session");
    assert!(
        !harness.handle().skills().iter().any(|skill| skill.active),
        "activation is session-scoped memory and does not leak into the next session"
    );

    harness.shutdown().await;
}
