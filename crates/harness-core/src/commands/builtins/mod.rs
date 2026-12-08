//! The commands the harness itself provides.
//!
//! These need runtime access (the lifecycle, the tool loadout, the skill
//! marketplace, the request dump), so they live beside the runtime instead of in
//! a frontend. They are registered through the same [`crate::api::Command`]
//! contract an extension uses: a frontend cannot tell them apart, and an
//! extension can add its own without the interface changing.

use std::fmt::Write as _;
use std::sync::Arc;

use crate::api::{
    Command, CommandArgs, CommandContext, CommandDescriptor, CommandOutcome, FrontendApi,
};
use async_trait::async_trait;

use crate::runtime::context_dump;

/// Every command the harness registers at build time.
#[must_use]
pub fn builtin_commands() -> Vec<Arc<dyn Command>> {
    vec![
        Arc::new(ReloadCommand),
        Arc::new(ToolsCommand),
        Arc::new(SkillsCommand),
        Arc::new(CompactCommand),
        Arc::new(ContextCommand),
        Arc::new(ClearCommand),
        Arc::new(RenameCommand),
        Arc::new(SessionCommand),
        Arc::new(SettingsCommand),
        Arc::new(QuitCommand),
    ]
}

/// `/reload` — re-runs the extension lifecycle.
pub struct ReloadCommand;

#[async_trait]
impl Command for ReloadCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new(
            "reload",
            "re-run the extension lifecycle (shutdown, initialize, register)",
        )
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        match context.api.reload_extensions().await {
            Ok(report) => {
                let failures = report.failures();
                let model = report
                    .model
                    .as_ref()
                    .map_or_else(|| "none".to_string(), |model| model.display_name.clone());
                let mut summary = format!(
                    "reloaded {} extension(s), {} model(s), model {model} ({} ms)",
                    report.active_count(),
                    report.models.len(),
                    report.duration_ms
                );
                if !failures.is_empty() {
                    let names = failures
                        .iter()
                        .map(|(id, error)| format!("{id}: {error}"))
                        .collect::<Vec<_>>()
                        .join("; ");
                    let _ = write!(summary, " — failed: {names}");
                }
                CommandOutcome::notice(summary)
            }
            Err(error) => CommandOutcome::error(format!("/reload failed: {error}")),
        }
    }
}

/// `/compact` — summarizes the older part of the conversation.
pub struct CompactCommand;

#[async_trait]
impl Command for CompactCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("compact", "summarize older turns to free context space")
            .with_usage("/compact [focus instructions…]")
            .with_argument_hint("optional focus for the summary")
            .with_details(&[
                "The summary replaces the older part of the conversation in future requests.",
                "The original transcript is kept: the session file still holds every message.",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let focus = context.args.raw().to_string();
        let focus = (!focus.is_empty()).then_some(focus);
        let requested = focus.clone().unwrap_or_else(|| "no focus".to_string());
        match context.api.compact(focus).await {
            Ok(outcome) => {
                let before = outcome
                    .tokens_before
                    .map_or_else(|| "unknown".to_string(), |tokens| tokens.to_string());
                let after = outcome
                    .tokens_after
                    .map_or_else(|| "unknown".to_string(), |tokens| tokens.to_string());
                let saved = outcome
                    .tokens_before
                    .zip(outcome.tokens_after)
                    .map_or(0, |(before, after)| before.saturating_sub(after));
                let mut notice = format!(
                    "compacted {} message(s), kept {} verbatim; context {} → {} tokens \
                     ({} reclaimed{}, generation {}, {} ms)",
                    outcome.messages_compacted,
                    outcome.messages_kept,
                    before,
                    after,
                    saved,
                    if outcome.estimated { ", estimated" } else { "" },
                    outcome.checkpoint.generation,
                    outcome.duration_ms
                );
                if let Some(focus) = outcome.checkpoint.focus.as_deref() {
                    let _ = write!(notice, " — focus: {focus}");
                }
                CommandOutcome::notice(notice)
            }
            Err(error) => CommandOutcome::error(format!("/compact ({requested}) failed: {error}")),
        }
    }
}

/// `/tools` — lists what the model can call.
pub struct ToolsCommand;

#[async_trait]
impl Command for ToolsCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("tools", "list the tools the model can call").with_alias("tool")
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let tools = context.api.command_snapshot().tools;
        if tools.is_empty() {
            return CommandOutcome::notice(
                "no tools registered — the model can only answer from memory",
            );
        }
        let names = tools
            .iter()
            .map(|tool| format!("{} ({})", tool.name, tool.label))
            .collect::<Vec<_>>()
            .join(", ");
        let noun = if tools.len() == 1 { "tool" } else { "tools" };
        CommandOutcome::notice(format!("{} {noun}: {names}", tools.len()))
    }
}

/// Skills listed by `/skills` before it summarizes the rest.
const SKILL_ROWS: usize = 6;

/// `/skills` — lists, searches, inspects, installs, updates and removes skills.
pub struct SkillsCommand;

#[async_trait]
impl Command for SkillsCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new(
            "skills",
            "list skills; search, info, update, remove, or a name to install",
        )
        .with_alias("skill")
        .with_usage("/skills [search|info|update|remove] <name>")
        .with_argument_hint("[search|info|update|remove] <name>")
        .with_details(&[
            "/skills <name>              install a skill from skills.sh",
            "/skills search|info|update|remove <name>",
        ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let args = &context.args;
        let Some(first) = args.first().map(str::to_string) else {
            return list_skills(context.api.as_ref());
        };
        let rest = args.rest_from(1);
        match first.as_str() {
            "list" | "ls" => list_skills(context.api.as_ref()),
            "search" | "find" => search(&context, &rest).await,
            "info" | "show" => info(&context, &rest).await,
            "update" | "upgrade" => update(&context, &rest).await,
            "remove" | "rm" | "uninstall" => remove(&context, &rest).await,
            _ => install(&context, args.raw()).await,
        }
    }
}

fn list_skills(api: &dyn crate::api::CommandApi) -> CommandOutcome {
    let skills = api.skills();
    let diagnostics = api.skill_diagnostics();
    let mut lines = Vec::new();
    if skills.is_empty() {
        lines.push(
            "no skills installed — `/skills <name>` installs one from skills.sh, \
             `/skills search <query>` looks them up"
                .to_string(),
        );
    } else {
        let active = skills.iter().filter(|skill| skill.active).count();
        let noun = if skills.len() == 1 { "skill" } else { "skills" };
        lines.push(format!(
            "{} {noun} · {active} active · marketplace skills.sh",
            skills.len()
        ));
        // The transcript is shared with the conversation, so the list is a
        // summary: active skills first, then the rest up to the cap.
        let mut ordered = skills.iter().collect::<Vec<_>>();
        ordered.sort_by_key(|skill| !skill.active);
        for skill in ordered.iter().take(SKILL_ROWS) {
            lines.push(format!(
                "{}{} [{}] {}",
                if skill.active { "* " } else { "  " },
                skill.name,
                skill.source.label(),
                skill.description.lines().next().unwrap_or("")
            ));
        }
        if ordered.len() > SKILL_ROWS {
            lines.push(format!(
                "  +{} more — `/skills info <name>` shows one",
                ordered.len() - SKILL_ROWS
            ));
        }
    }
    for diagnostic in diagnostics {
        lines.push(format!("warning: {diagnostic}"));
    }
    if !skills.is_empty() {
        lines.push("activate one with `/skill:<name> [arguments]`".to_string());
    }
    CommandOutcome::notices(lines)
}

async fn search(context: &CommandContext, query: &str) -> CommandOutcome {
    if query.trim().is_empty() {
        return CommandOutcome::error("/skills search needs a query");
    }
    match context.api.search_skills(query, 10).await {
        Ok(results) if results.is_empty() => {
            CommandOutcome::notice(format!("skills.sh has no match for `{query}`"))
        }
        Ok(results) => {
            let mut lines = vec![format!(
                "skills.sh: {} result(s) for `{query}` — install with `/skills <name>`",
                results.len()
            )];
            for skill in results {
                let installs = skill
                    .installs
                    .map_or_else(String::new, |count| format!(" · {count} installs"));
                let description = if skill.description.trim().is_empty() {
                    skill.source.clone()
                } else {
                    first_line(&skill.description, 120)
                };
                lines.push(format!(
                    "  {}{} — {description}{installs}",
                    skill.name,
                    if skill.installed { " (installed)" } else { "" },
                ));
            }
            CommandOutcome::notices(lines)
        }
        Err(error) => CommandOutcome::error(format!("/skills search failed: {error}")),
    }
}

async fn info(context: &CommandContext, name: &str) -> CommandOutcome {
    let name = name.trim();
    if name.is_empty() {
        return CommandOutcome::error("/skills info needs a name");
    }
    if let Some(skill) = context
        .api
        .skills()
        .into_iter()
        .find(|skill| skill.name.as_str() == name)
    {
        let mut lines = vec![format!("{} [{}]", skill.name, skill.source.label())];
        lines.push(format!("  {}", first_line(&skill.description, 120)));
        if let Some(root) = &skill.root {
            lines.push(format!("  root: {}", root.display()));
        }
        lines.push(format!(
            "  {}{}",
            skill.resources.summary(),
            if skill.allowed_tools.is_empty() {
                String::new()
            } else {
                format!(" · allowed-tools: {}", skill.allowed_tools.join(", "))
            }
        ));
        lines.push(format!(
            "  user-invocable: {} · model-invocable: {} · {}",
            skill.user_invocable,
            !skill.disable_model_invocation,
            if skill.active { "active" } else { "not active" }
        ));
        for diagnostic in &skill.diagnostics {
            lines.push(format!("  warning: {diagnostic}"));
        }
        return CommandOutcome::notices(lines);
    }
    match context.api.skill_info(name).await {
        Ok(skill) => {
            let mut lines = vec![format!("{} — not installed (skills.sh)", skill.name)];
            if let Some(publisher) = &skill.publisher {
                lines.push(format!("  publisher: {publisher}"));
            }
            lines.push(format!("  source: {}", skill.source));
            if let Some(repository) = &skill.repository {
                lines.push(format!("  repository: {repository}"));
            }
            if let Some(homepage) = &skill.homepage {
                lines.push(format!("  page: {homepage}"));
            }
            if !skill.description.trim().is_empty() {
                lines.push(format!("  {}", first_line(&skill.description, 120)));
            }
            lines.push(format!("  install with `/skills {}`", skill.name));
            CommandOutcome::notices(lines)
        }
        Err(error) => CommandOutcome::error(format!("/skills info failed: {error}")),
    }
}

async fn install(context: &CommandContext, name: &str) -> CommandOutcome {
    let name = name.trim();
    if name.is_empty() {
        return CommandOutcome::error("/skills needs a skill name");
    }
    let Some(scope) = context.scope() else {
        return CommandOutcome::error(
            "/skills cannot install: the harness was started without an install scope",
        );
    };
    let mut lines = vec![format!(
        "installing `{name}` from skills.sh ({}…)",
        scope.label()
    )];
    match context.api.install_skill(name, scope).await {
        Ok(report) => {
            lines.push(format!(
                "installed `{}` ({} file(s)) into {}{}",
                report.skill,
                report.files.unwrap_or(0),
                report.path.display(),
                if report.updated {
                    ", replacing the previous copy"
                } else {
                    ""
                }
            ));
            lines.push(format!(
                "{} skill(s) available now — `/skill:{}` activates it",
                context.api.skills().len(),
                report.skill
            ));
            CommandOutcome::notices(lines)
        }
        Err(error) => CommandOutcome::error(format!("/skills {name} failed: {error}")),
    }
}

async fn update(context: &CommandContext, name: &str) -> CommandOutcome {
    let name = name.trim();
    if name.is_empty() {
        return CommandOutcome::error("/skills update needs a name");
    }
    let Some(scope) = context.scope() else {
        return CommandOutcome::error(
            "/skills cannot update: the harness was started without an install scope",
        );
    };
    match context.api.update_skill(name, scope).await {
        Ok(report) => CommandOutcome::notice(format!(
            "updated `{}` ({} file(s)) in {}",
            report.skill,
            report.files.unwrap_or(0),
            report.path.display()
        )),
        Err(error) => CommandOutcome::error(format!("/skills update {name} failed: {error}")),
    }
}

async fn remove(context: &CommandContext, name: &str) -> CommandOutcome {
    let name = name.trim();
    if name.is_empty() {
        return CommandOutcome::error("/skills remove needs a name");
    }
    let Some(scope) = context.scope() else {
        return CommandOutcome::error(
            "/skills cannot remove: the harness was started without an install scope",
        );
    };
    match context.api.remove_skill(name, scope).await {
        Ok(report) => {
            let paths = report
                .paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            CommandOutcome::notice(format!("removed `{}` from {paths}", report.skill))
        }
        Err(error) => CommandOutcome::error(format!("/skills remove {name} failed: {error}")),
    }
}

/// `/context` — writes what is sent to the model as markdown.
pub struct ContextCommand;

#[async_trait]
impl Command for ContextCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new(
            "context",
            "write what is sent to the model (prompt, sections, tools, transcript) as markdown",
        )
        .with_usage("/context")
        .with_details(&["/context writes a file and names the path in the transcript"])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let snapshot = context.api.command_snapshot();
        let markdown = context_dump::request_markdown(&snapshot);
        let directory = context
            .export_dir
            .clone()
            .unwrap_or_else(std::env::temp_dir);
        // The dump holds the system prompt and the whole transcript, so the file
        // is written atomically with user-only permissions instead of whatever
        // the umask happens to be. The directory is made private only when it did
        // not exist: an existing one (`$TMPDIR`, a shared export directory) is
        // not this command's to re-permission.
        let fresh = !directory.exists();
        if let Err(error) = std::fs::create_dir_all(&directory) {
            return CommandOutcome::error(format!(
                "/context could not create {}: {error}",
                directory.display()
            ));
        }
        if fresh && let Err(error) = crate::storage::create_private_dir(&directory) {
            return CommandOutcome::error(format!(
                "/context could not create {}: {error}",
                directory.display()
            ));
        }
        let path = directory.join("request.md");
        if let Err(error) = crate::storage::write_atomic(&path, markdown.as_bytes()) {
            return CommandOutcome::error(format!(
                "/context could not write {}: {error}",
                path.display()
            ));
        }
        let lines = markdown.lines().count();
        CommandOutcome::notices(vec![
            format!("request written to {} ({lines} lines)", path.display()),
            "it holds the system prompt and its sections, the tools, and the transcript"
                .to_string(),
        ])
    }
}

/// `/quit` — leaves the interface.
/// `/clear` — start a new session, keeping the current one stored.
pub struct ClearCommand;

#[async_trait]
impl Command for ClearCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new(
            "clear",
            "start a new session; the current one is stored and can be resumed",
        )
        .with_aliases(&["new"])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        match context.api.new_session().await {
            // The new session has no name, so its id is the only thing to report;
            // the model names it on the first reply.
            Ok(summary) => CommandOutcome::notice(format!(
                "started `{}` — the previous session is stored; /resume lists it",
                summary.id()
            )),
            Err(error) => CommandOutcome {
                error: Some(format!("cannot start a new session: {error}")),
                ..CommandOutcome::default()
            },
        }
    }
}

/// `/rename` — name the current session by hand.
pub struct RenameCommand;

#[async_trait]
impl Command for RenameCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("rename", "name the current session")
            .with_usage("/rename [words…]")
            .with_argument_hint("the new name; omit to see it, or pass `` to clear it")
            .with_details(&[
                "The model names a session itself, early in the conversation; this renames it after that.",
                "The name lives in the session's metadata, so /resume shows it without loading a transcript.",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let name = context.args.raw().trim().to_string();
        if name.is_empty() {
            return match context.api.command_session_name() {
                Some(label) => CommandOutcome::notice(format!("this session is called `{label}`")),
                None => CommandOutcome::notice(
                    "this session has no name yet — `/rename <words>` to set one",
                ),
            };
        }
        match context.api.rename_session(&name).await {
            Ok(summary) => CommandOutcome::notice(format!("renamed to `{}`", summary.label())),
            Err(error) => CommandOutcome::error(format!("cannot rename the session: {error}")),
        }
    }
}

pub struct QuitCommand;

#[async_trait]
impl Command for QuitCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("quit", "leave the interface").with_aliases(&["q", "exit"])
    }

    async fn execute(&self, _context: CommandContext) -> CommandOutcome {
        CommandOutcome::quit()
    }
}

fn first_line(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > max {
        line.chars().take(max.saturating_sub(3)).collect::<String>() + "..."
    } else {
        line.to_string()
    }
}

/// Builds a context for direct use in tests.
#[must_use]
pub fn test_context(api: Arc<dyn FrontendApi>, args: &str) -> CommandContext {
    CommandContext {
        api: api.clone(),
        frontend: Some(api),
        args: CommandArgs::parse(args),
        cancel: tokio_util::sync::CancellationToken::new(),
        install_scope: None,
        export_dir: None,
        invoked_as: None,
    }
}

mod session;
mod settings;

pub use self::session::SessionCommand;
pub use self::settings::SettingsCommand;
