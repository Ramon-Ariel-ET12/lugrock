//! `/guardrails`: inspect and change the security policy from the interface.
//!
//! The command holds the extension's state directly (the composition layer wires
//! the same `Arc`), so it can show the mode, the rules, the sandbox status and the
//! session grants, and it can explain a command without running it. Explaining is
//! the important one: it makes a decision inspectable before it is enforced.

use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{Command, CommandContext, CommandDescriptor, CommandOutcome};

use crate::policy::Guardrails;

/// The `/guardrails` command.
pub struct GuardrailsCommand {
    guardrails: Arc<Guardrails>,
}

impl GuardrailsCommand {
    /// A command over one extension's state.
    #[must_use]
    pub fn new(guardrails: Arc<Guardrails>) -> Self {
        Self { guardrails }
    }
}

#[async_trait]
impl Command for GuardrailsCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new(
            "guardrails",
            "show the security mode and rules, switch mode, or explain a command",
        )
        .with_aliases(&["guard", "permissions"])
        .with_argument_hint("status | modes | mode <name> | explain <command> | reload")
        .with_details(&[
            "`/guardrails` shows the active mode, the rules, the sandbox and the session grants.",
            "`/guardrails mode plan` switches the mode for this session; a custom mode is a Markdown file in `guardrails/modes/`.",
            "`/guardrails explain rm -rf /` shows the decision and the effects, without running anything.",
            "`/guardrails reload` re-reads the configuration and mode files.",
        ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        self.run(&context.args)
    }
}

impl GuardrailsCommand {
    /// The subcommand dispatch, without a frontend, so it is testable on its own.
    fn run(&self, args: &harness_api::CommandArgs) -> CommandOutcome {
        let arguments = args.raw().trim().to_string();
        let first = args.first().unwrap_or("status").to_string();
        match first.as_str() {
            "status" | "" => CommandOutcome::notices(status_lines(&self.guardrails)),
            "modes" => {
                let mut lines = vec!["security modes:".to_string()];
                for mode in self.guardrails.report().modes {
                    lines.push(format!(
                        "  {:<12} {:<12} {}{}",
                        mode.name,
                        mode.source,
                        mode.description,
                        if mode.tools.is_empty() {
                            String::new()
                        } else {
                            format!(" · tools: {}", mode.tools.len())
                        }
                    ));
                }
                CommandOutcome::notices(lines)
            }
            "mode" => {
                let Some(name) = args.tokens().get(1) else {
                    let mut lines = vec!["usage: /guardrails mode <name>".to_string()];
                    lines.push(format!(
                        "available: {}",
                        self.guardrails
                            .report()
                            .modes
                            .iter()
                            .map(|mode| mode.name.clone())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                    return CommandOutcome::notices(lines);
                };
                match self.guardrails.switch_mode(name) {
                    Ok(()) => {
                        let report = self.guardrails.report();
                        let mut lines = vec![format!("guardrails mode set to `{name}`")];
                        if let Some(mode) = report.mode {
                            if !mode.description.is_empty() {
                                lines.push(mode.description.clone());
                            }
                            lines.push(format!(
                                "effects: {}",
                                mode.effects
                                    .entries()
                                    .iter()
                                    .map(|(name, decision)| format!("{name}={decision}"))
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            ));
                        }
                        lines.push("session grants were cleared".to_string());
                        CommandOutcome::notices(lines)
                    }
                    Err(error) => CommandOutcome::error(format!("/guardrails mode: {error}")),
                }
            }
            "explain" => {
                let command = arguments
                    .strip_prefix("explain")
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                if command.is_empty() {
                    return CommandOutcome::error("usage: /guardrails explain <command>");
                }
                let explanation = self.guardrails.explain(&command);
                CommandOutcome::notices(explanation.lines().map(str::to_string).collect())
            }
            "reload" => {
                self.guardrails.reload();
                let mut lines = vec!["guardrails configuration reloaded".to_string()];
                lines.extend(status_lines(&self.guardrails));
                CommandOutcome::notices(lines)
            }
            "help" => CommandOutcome::notices(vec![
                "/guardrails                     show the policy".to_string(),
                "/guardrails modes               list the security modes".to_string(),
                "/guardrails mode <name>         switch the mode for this session".to_string(),
                "/guardrails explain <command>   show what the policy would decide".to_string(),
                "/guardrails reload              re-read config.md and modes/".to_string(),
            ]),
            other => CommandOutcome::error(format!(
                "/guardrails: unknown subcommand `{other}` (status, modes, mode <name>, explain <command>, reload)"
            )),
        }
    }
}

/// The status lines, shared by `status` and `reload`.
fn status_lines(guardrails: &Guardrails) -> Vec<String> {
    let report = guardrails.report();
    let mut lines = Vec::new();
    if let Some(error) = &report.error {
        lines.push(format!("GUARDRAILS IS REFUSING EVERY CALL: {error}"));
    }
    let mode = report.mode.as_ref();
    match mode {
        Some(mode) => {
            lines.push(format!(
                "effects: {}",
                mode.effects
                    .entries()
                    .iter()
                    .map(|(name, decision)| format!("{name}={decision}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
            lines.push(format!(
                "unknown tools: {} (no analyzer)",
                mode.decision_for_tool("*")
            ));
        }
        None => lines.push("no mode selected".to_string()),
    }
    lines.push(format!("sandbox: {}", report.sandbox));
    lines.push(format!(
        "rules: {} · config files: {}",
        report.config.rules.rules.len(),
        report.config.sources.len()
    ));
    lines.push(format!(
        "sensitive: built-in floor + {} configured pattern(s)",
        report.config.sensitive_extra.len()
    ));
    lines.push(format!("session grants: {}", report.grants));
    if let Some(context) = &report.context {
        lines.push(format!("workspace: {}", context.working_dir.display()));
        lines.push(format!("scratch: {}", context.scratch_dir.display()));
    }
    lines.push(format!(
        "redaction: {}",
        if report.config.redact { "on" } else { "off" }
    ));
    for diagnostic in report.config.diagnostics.iter().take(5) {
        lines.push(format!("diagnostic: {diagnostic}"));
    }
    // The active mode is the last line: a long notice block scrolls its first
    // lines off the screen, and the mode is what the user must see.
    if let Some(mode) = mode {
        lines.push(format!(
            "mode {} ({}) · {}",
            mode.name,
            mode.source,
            if mode.description.is_empty() {
                "no description"
            } else {
                &mode.description
            }
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SearchPaths;
    use crate::policy::GuardrailsSettings;

    fn guardrails(dir: &std::path::Path) -> Arc<Guardrails> {
        std::fs::create_dir_all(dir.join("workspace")).expect("workspace");
        Arc::new(Guardrails::load(GuardrailsSettings {
            search: SearchPaths {
                config_dir: dir.join("config"),
                working_dir: dir.join("workspace"),
            },
            mode: None,
            home: None,
        }))
    }

    fn args(args: &str) -> harness_api::CommandArgs {
        harness_api::CommandArgs::parse(args)
    }

    #[test]
    fn status_names_the_mode_and_the_sandbox() {
        let dir = std::env::temp_dir().join(format!("guardrails-command-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let command = GuardrailsCommand::new(guardrails(&dir));
        let outcome = command.run(&args(""));
        let text = outcome.notices.join("\n");
        assert!(text.contains("mode auto"), "{text}");
        assert!(text.contains("sandbox:"), "{text}");
        assert!(text.contains("session grants: 0"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn explain_shows_a_denial_without_executing() {
        let dir =
            std::env::temp_dir().join(format!("guardrails-command-explain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let command = GuardrailsCommand::new(guardrails(&dir));
        let outcome = command.run(&args("explain rm -rf /"));
        let text = outcome.notices.join("\n");
        assert!(text.contains("deny"), "{text}");
        assert!(text.contains("delete.critical"), "{text}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_unknown_mode_is_an_error_and_switching_works() {
        let dir =
            std::env::temp_dir().join(format!("guardrails-command-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = guardrails(&dir);
        let command = GuardrailsCommand::new(state.clone());
        let error = command.run(&args("mode nope"));
        assert!(error.error.is_some());
        let switched = command.run(&args("mode plan"));
        assert!(switched.error.is_none());
        assert_eq!(state.mode_name(), "plan");
        std::fs::remove_dir_all(&dir).ok();
    }
}
