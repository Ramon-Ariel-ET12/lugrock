//! Slash commands as a capability: the built-in set, extension registration and
//! the outcomes a frontend renders.

mod support;

use std::sync::Arc;

use async_trait::async_trait;
use harness_core::api::{
    Command, CommandApi, CommandContext, CommandDescriptor, CommandOutcome, ExtensionContext,
    ExtensionError, ExtensionManifest, FrontendApi, HarnessExtension,
};
use harness_core::{Harness, HarnessConfig};

use support::{MockProvider, MockProviderExtension, TestTool, TurnScript};

async fn harness() -> (Harness, Arc<MockProvider>) {
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider.clone()))
        .build()
        .await
        .expect("harness builds");
    (harness, provider)
}

fn names(harness: &Harness) -> Vec<String> {
    harness
        .handle()
        .commands()
        .into_iter()
        .map(|command| command.name)
        .collect()
}

/// A command that only has the narrow surface must still run: the runtime hands
/// the built-ins a `CommandApi`, and nothing they need lives outside it.
#[tokio::test]
async fn a_command_runs_with_the_narrow_command_surface() {
    let (harness, _) = harness().await;
    for (name, args) in [("tools", ""), ("context", ""), ("skills", "list")] {
        let outcome = harness
            .handle()
            .run_command(name, args)
            .await
            .expect("runs");
        assert!(
            outcome.error.is_none(),
            "/{name} failed: {:?}",
            outcome.error
        );
    }
}

/// `/rename` reports, sets and clears the session's name through the same record
/// the model's tool writes.
#[tokio::test]
async fn rename_reports_sets_and_clears_the_session_name() {
    let root = std::env::temp_dir().join(format!(
        "harness-rename-command-{}",
        harness_core::api::now_millis()
    ));
    let root_for_config = root.clone();
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig {
        session_dir: Some(root_for_config),
        session_id: Some("rename-me".into()),
        ..HarnessConfig::default()
    })
    .extension(MockProviderExtension::new(provider))
    .build()
    .await
    .expect("harness builds");

    // Nothing named yet: the command says so instead of reporting an id.
    let outcome = harness
        .handle()
        .run_command("rename", "")
        .await
        .expect("runs");
    let text = outcome.notices.join("\n");
    assert!(text.contains("no name yet"), "{text}");

    let outcome = harness
        .handle()
        .run_command("rename", "session naming")
        .await
        .expect("runs");
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let text = outcome.notices.join("\n");
    assert!(text.contains("session naming"), "{text}");
    assert_eq!(
        harness.handle().session_name().as_deref(),
        Some("session naming")
    );

    // Reported back, then cleared with a blank name (the alias is the same one).
    let outcome = harness
        .handle()
        .run_command("rename", "")
        .await
        .expect("runs");
    assert!(
        outcome.notices.join("\n").contains("session naming"),
        "{:?}",
        outcome.notices
    );
    let handle = harness.handle();
    let api: &dyn FrontendApi = &handle;
    api.rename_session("").await.expect("clear the name");
    assert_eq!(harness.handle().session_name(), None);

    harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn the_harness_registers_its_commands_for_every_frontend() {
    let (harness, _) = harness().await;
    let mut registered = names(&harness);
    registered.sort();
    assert_eq!(
        registered,
        vec![
            "clear", "compact", "context", "quit", "reload", "rename", "session", "settings",
            "skills", "tools"
        ]
    );

    // `/resume` is an alias on the one `/session` descriptor: one implementation,
    // not a second registration.
    let descriptors = harness.handle().commands();
    let session = descriptors
        .iter()
        .find(|command| command.name == "session")
        .expect("session");
    assert!(session.aliases.iter().any(|alias| alias == "resume"));
    assert_eq!(
        descriptors
            .iter()
            .filter(|command| command.name == "session"
                || command.aliases.contains(&"resume".to_string()))
            .count(),
        1,
        "an alias must not produce a second command object"
    );

    let descriptors = harness.handle().commands();
    let reload = descriptors
        .iter()
        .find(|command| command.name == "reload")
        .expect("reload");
    assert!(reload.summary.contains("lifecycle"), "{reload:?}");
    assert!(reload.answers_to("reload"));
    let quit = descriptors
        .iter()
        .find(|command| command.name == "quit")
        .expect("quit");
    assert!(quit.answers_to("q"), "aliases reach the same command");
}

#[tokio::test]
async fn builtin_commands_answer_through_the_public_api() {
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig {
        tools: vec![TestTool::text("echo", "echoed")],
        ..HarnessConfig::default()
    })
    .extension(MockProviderExtension::new(provider))
    .build()
    .await
    .expect("harness builds");
    let api = harness.handle();

    let tools = api.run_command("tools", "").await.expect("tools");
    assert!(tools.notices[0].contains("1 tool: echo"), "{tools:?}");

    let reload = api.run_command("reload", "").await.expect("reload");
    assert!(reload.notices[0].contains("reloaded"), "{reload:?}");

    let quit = api.run_command("quit", "").await.expect("quit");
    assert!(quit.quit);

    let error = api
        .run_command("nope", "")
        .await
        .expect_err("unknown command");
    assert!(
        matches!(error, harness_core::api::HarnessError::UnknownCommand(ref name) if name == "nope"),
        "{error:?}"
    );
}

#[tokio::test]
async fn the_context_command_writes_the_request_as_markdown() {
    let temp = std::env::temp_dir().join(format!("harness-commands-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&temp);
    let provider = MockProvider::new(vec![TurnScript::text(&["an answer"])]);
    let harness = Harness::builder(HarnessConfig {
        system_prompt: "be brief".to_string(),
        prompt_sections: std::collections::BTreeMap::from([(
            "instructions".to_string(),
            "project rules here".to_string(),
        )]),
        export_dir: Some(temp.clone()),
        ..HarnessConfig::default()
    })
    .extension(MockProviderExtension::new(provider))
    .build()
    .await
    .expect("harness builds");
    harness.prompt("hello there").await.expect("prompt");
    harness.wait_for_idle().await;

    let outcome = harness
        .handle()
        .run_command("context", "")
        .await
        .expect("context");
    let file = temp.join("request.md");
    assert!(
        outcome.notices[0].contains(&file.display().to_string()),
        "{outcome:?}"
    );
    let markdown = std::fs::read_to_string(&file).expect("the dump exists");
    assert!(markdown.starts_with("# Request"), "{markdown}");
    assert!(markdown.contains("be brief"), "{markdown}");
    assert!(markdown.contains("### Section `instructions`"));
    assert!(markdown.contains("project rules here"));
    assert!(
        markdown.contains("hello there"),
        "the transcript is included"
    );
    assert!(markdown.contains("an answer"));
    let _ = std::fs::remove_dir_all(&temp);
}

struct EchoCommand {
    name: &'static str,
    alias: Option<&'static str>,
    panics: bool,
}

#[async_trait]
impl Command for EchoCommand {
    fn descriptor(&self) -> CommandDescriptor {
        let mut descriptor =
            CommandDescriptor::new(self.name, "an extension command").with_usage("/echo");
        if let Some(alias) = self.alias {
            descriptor = descriptor.with_alias(alias);
        }
        descriptor
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        assert!(!self.panics, "this command explodes");
        CommandOutcome::notice(format!("echo: {}", context.args.raw()))
    }
}

struct CommandExtension {
    id: &'static str,
    name: &'static str,
    alias: Option<&'static str>,
    panics: bool,
}

#[async_trait]
impl HarnessExtension for CommandExtension {
    fn manifest(&self) -> ExtensionManifest {
        ExtensionManifest::new(self.id, self.id, "0.1.0", "test commands")
            .with_capability(harness_core::api::CapabilityKind::Commands)
    }

    async fn initialize(&self, context: &ExtensionContext) -> Result<(), ExtensionError> {
        context.register_command(Arc::new(EchoCommand {
            name: self.name,
            alias: self.alias,
            panics: self.panics,
        }))
    }
}

#[tokio::test]
async fn an_extension_command_is_indistinguishable_from_a_builtin() {
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(CommandExtension {
            id: "echo-cmd",
            name: "echo",
            alias: Some("say"),
            panics: false,
        }))
        .build()
        .await
        .expect("harness builds");
    let api = harness.handle();

    let descriptors = api.commands();
    assert!(
        descriptors.iter().any(|command| command.name == "echo"),
        "{descriptors:?}"
    );
    let outcome = api.run_command("echo", "hello world").await.expect("echo");
    assert_eq!(outcome.notices, vec!["echo: hello world"]);
    // The alias answers too, which is what completion and `/help` rely on.
    let alias = api.run_command("say", "again").await.expect("alias");
    assert_eq!(alias.notices, vec!["echo: again"]);
    // The built-ins are still there.
    assert!(api.run_command("tools", "").await.is_ok());
}

#[tokio::test]
async fn a_duplicate_command_name_fails_the_second_extension() {
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(CommandExtension {
            id: "first",
            name: "shared",
            alias: None,
            panics: false,
        }))
        .extension(Arc::new(CommandExtension {
            id: "second",
            name: "shared",
            alias: None,
            panics: false,
        }))
        .build()
        .await
        .expect("harness builds");
    let states = harness.extensions();
    let first = states
        .iter()
        .find(|state| state.id == "first")
        .expect("first");
    let second = states
        .iter()
        .find(|state| state.id == "second")
        .expect("second");
    assert!(first.stage.is_usable());
    assert!(!second.stage.is_usable(), "{second:?}");
    assert!(
        second
            .error
            .as_deref()
            .is_some_and(|error| error.contains("duplicate command")),
        "{second:?}"
    );
    // The surviving command is callable exactly once.
    assert_eq!(
        harness
            .handle()
            .commands()
            .iter()
            .filter(|command| command.name == "shared")
            .count(),
        1
    );
}

#[tokio::test]
async fn an_alias_cannot_shadow_a_builtin_command() {
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(CommandExtension {
            id: "shadow",
            name: "mine",
            alias: Some("quit"),
            panics: false,
        }))
        .build()
        .await
        .expect("harness builds");
    let state = harness
        .extensions()
        .into_iter()
        .find(|state| state.id == "shadow")
        .expect("shadow");
    assert!(
        !state.stage.is_usable(),
        "aliases are part of the namespace"
    );
    // `/quit` still means quit.
    assert!(
        harness
            .handle()
            .run_command("quit", "")
            .await
            .expect("quit")
            .quit
    );
}

#[tokio::test]
async fn a_panicking_command_becomes_an_error_outcome() {
    let provider = MockProvider::new(vec![TurnScript::text(&["ok"])]);
    let harness = Harness::builder(HarnessConfig::default())
        .extension(MockProviderExtension::new(provider))
        .extension(Arc::new(CommandExtension {
            id: "boom",
            name: "boom",
            alias: None,
            panics: true,
        }))
        .build()
        .await
        .expect("harness builds");
    let outcome = harness
        .handle()
        .run_command("boom", "")
        .await
        .expect("runs");
    assert!(
        outcome
            .error
            .as_deref()
            .is_some_and(|error| error.contains("panicked")),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn settings_are_persisted_and_applied_live() {
    let root =
        std::env::temp_dir().join(format!("harness-settings-command-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let provider = MockProvider::new(Vec::new());
    let config = HarnessConfig {
        config_dir: Some(root.clone()),
        ..HarnessConfig::default()
    };
    let harness = Harness::builder(config)
        .extension(MockProviderExtension::new(provider.clone()))
        .build()
        .await
        .expect("harness builds");

    let outcome = harness
        .handle()
        .run_command("settings", "thinking high")
        .await
        .expect("the command runs");
    assert!(
        outcome.error.is_none(),
        "settings command failed: {outcome:?}"
    );
    assert!(
        outcome
            .notices
            .iter()
            .any(|notice| notice.contains("set `thinking` to high")),
        "{outcome:?}"
    );
    assert_eq!(
        harness.handle().snapshot().thinking_level,
        harness_core::api::ThinkingLevel::High,
        "the level takes effect in this run"
    );
    assert_eq!(
        harness.handle().settings().thinking,
        Some(harness_core::api::ThinkingLevel::High),
        "and is visible through the command surface"
    );

    // A second store over the same directory reads the persisted value.
    let reopened = harness_core::config::SettingsStore::open(&root).expect("reopen");
    assert_eq!(
        reopened.settings().thinking,
        Some(harness_core::api::ThinkingLevel::High)
    );

    let error = harness
        .handle()
        .run_command("settings", "thinking sideways")
        .await
        .expect("the command runs");
    assert!(error.error.is_some(), "an invalid value is refused");

    harness.shutdown().await;
    std::fs::remove_dir_all(&root).ok();
}

#[tokio::test]
async fn resume_is_an_alias_of_the_one_session_command() {
    let (harness, _) = harness().await;
    let descriptors = harness.handle().commands();
    let session = descriptors
        .iter()
        .find(|command| command.name == "session")
        .expect("session");
    assert!(session.aliases.iter().any(|alias| alias == "resume"));

    // `/session info` and `/resume <unknown>` both reach the same implementation;
    // an unknown id is reported, not panicked over.
    let info = harness
        .handle()
        .run_command("session", "info")
        .await
        .expect("session info");
    assert!(info.error.is_none(), "{info:?}");
    let missing = harness
        .handle()
        .run_command("resume", "does-not-exist")
        .await
        .expect("resume is dispatched");
    assert!(
        missing
            .error
            .as_deref()
            .is_some_and(|error| error.contains("does-not-exist")),
        "{missing:?}"
    );

    harness.shutdown().await;
}
