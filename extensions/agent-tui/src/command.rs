//! Slash commands typed into the prompt line.
//!
//! A line that starts with `/` is a command, never a prompt. Unknown commands
//! are reported instead of being sent to the model. `/skill:<name>` is the
//! invocation form for a skill package; `/skills` manages them.

/// A `/skills` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillsCommand {
    /// List installed skills.
    List,
    /// Search the marketplace.
    Search(String),
    /// Inspect an installed or available skill.
    Info(String),
    /// Install a skill from the marketplace.
    Install(String),
    /// Update an installed skill.
    Update(String),
    /// Uninstall a skill.
    Remove(String),
}

/// A command the interface understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Re-run the extension lifecycle.
    Reload,
    /// List the tools the model can call.
    Tools,
    /// List the available commands.
    Help,
    /// Stop the interface.
    Quit,
    /// Manage skills: list, search, install, inspect, update, remove.
    Skills(SkillsCommand),
    /// Activate one skill with arguments and hand it to the model.
    Skill {
        /// Skill name, as typed.
        name: String,
        /// Everything after the name.
        arguments: String,
    },
    /// A `/name` the interface does not know.
    Unknown(String),
}

/// Every command, with the one-line description shown in `/help` and in the
/// completion list. The name is what the user types, including the slash.
pub const COMMANDS: [(&str, &str); 6] = [
    (
        "/reload",
        "re-run the extension lifecycle (shutdown, initialize, register)",
    ),
    ("/tools", "list the tools the model can call"),
    (
        "/skills",
        "list skills; `search`, `info`, `update`, `remove`, or a name to install",
    ),
    (
        "/skill:<name>",
        "activate a skill and send it to the model with arguments",
    ),
    ("/help", "show this list"),
    ("/quit", "leave the interface"),
];

/// Lines of the `/help` output.
pub const HELP_LINES: [&str; 8] = [
    "/reload   re-run the extension lifecycle (shutdown, initialize, register)",
    "/tools    list the tools the model can call",
    "/skills   list installed skills (marketplace: skills.sh)",
    "/skills <name>              install a skill from skills.sh",
    "/skills search|info|update|remove <name>",
    "/skill:<name> [arguments]   activate a skill and send it to the model",
    "/help     show this list",
    "/quit     leave the interface",
];

/// Every `/skills` subcommand, for completion.
pub const SKILLS_SUBCOMMANDS: [(&str, &str); 4] = [
    ("search", "search skills.sh"),
    ("info", "inspect an installed or available skill"),
    ("update", "update an installed skill"),
    ("remove", "uninstall a skill"),
];

/// Parses one input line.
///
/// Returns `None` when the line is a normal prompt.
#[must_use]
pub fn parse(input: &str) -> Option<Command> {
    let trimmed = input.trim();
    let name = trimmed.split_whitespace().next()?;
    if !name.starts_with('/') {
        return None;
    }
    if let Some(rest) = name.strip_prefix("/skill:") {
        // The name and its arguments as typed; validation belongs to the
        // runtime, which reports an unusable name as an error.
        let arguments = trimmed[name.len()..].trim().to_string();
        return Some(Command::Skill {
            name: rest.to_string(),
            arguments,
        });
    }
    Some(match name {
        "/reload" => Command::Reload,
        "/tools" | "/tool" => Command::Tools,
        "/skills" | "/skill" => Command::Skills(parse_skills(trimmed)),
        "/help" | "/?" => Command::Help,
        "/quit" | "/q" | "/exit" => Command::Quit,
        other => Command::Unknown(other.to_string()),
    })
}

fn parse_skills(trimmed: &str) -> SkillsCommand {
    let mut parts = trimmed.split_whitespace();
    let _ = parts.next();
    let Some(first) = parts.next() else {
        return SkillsCommand::List;
    };
    let rest = parts.collect::<Vec<_>>().join(" ");
    match first {
        "search" | "find" => SkillsCommand::Search(rest),
        "info" | "show" => SkillsCommand::Info(rest),
        "update" | "upgrade" => SkillsCommand::Update(rest),
        "remove" | "rm" | "uninstall" => SkillsCommand::Remove(rest),
        "list" | "ls" => SkillsCommand::List,
        name => {
            // `/skills <name>` installs; keep any extra words with the name so
            // the marketplace reports them instead of silently dropping them.
            SkillsCommand::Install(if rest.is_empty() {
                name.to_string()
            } else {
                format!("{name} {rest}")
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_not_a_command() {
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("hello /reload"), None);
        assert_eq!(parse("  plain text  "), None);
        assert_eq!(parse(""), None);
    }

    #[test]
    fn known_commands_are_recognised() {
        assert_eq!(parse("/reload"), Some(Command::Reload));
        assert_eq!(parse("/tools"), Some(Command::Tools));
        assert_eq!(parse("/reload   "), Some(Command::Reload));
        assert_eq!(parse("/help"), Some(Command::Help));
        assert_eq!(parse("/?"), Some(Command::Help));
        assert_eq!(parse("/quit"), Some(Command::Quit));
        assert_eq!(parse("/q"), Some(Command::Quit));
        assert_eq!(parse("/exit"), Some(Command::Quit));
    }

    #[test]
    fn skills_subcommands_are_parsed() {
        assert_eq!(parse("/skills"), Some(Command::Skills(SkillsCommand::List)));
        assert_eq!(
            parse("/skills ls"),
            Some(Command::Skills(SkillsCommand::List))
        );
        assert_eq!(
            parse("/skills search pdf ascii"),
            Some(Command::Skills(SkillsCommand::Search("pdf ascii".into())))
        );
        assert_eq!(
            parse("/skills info pdf-tools"),
            Some(Command::Skills(SkillsCommand::Info("pdf-tools".into())))
        );
        assert_eq!(
            parse("/skills update frontend-design"),
            Some(Command::Skills(SkillsCommand::Update(
                "frontend-design".into()
            )))
        );
        assert_eq!(
            parse("/skills rm playwright-cli"),
            Some(Command::Skills(SkillsCommand::Remove(
                "playwright-cli".into()
            )))
        );
        assert_eq!(
            parse("/skills frontend-design"),
            Some(Command::Skills(SkillsCommand::Install(
                "frontend-design".into()
            )))
        );
    }

    #[test]
    fn skill_invocation_keeps_name_and_arguments_apart() {
        assert_eq!(
            parse("/skill:pdf-tools report.pdf summarize"),
            Some(Command::Skill {
                name: "pdf-tools".into(),
                arguments: "report.pdf summarize".into(),
            })
        );
        assert_eq!(
            parse("/skill:frontend-design"),
            Some(Command::Skill {
                name: "frontend-design".into(),
                arguments: String::new(),
            })
        );
        // A task description may start with a slash-prefixed word; it belongs to
        // the skill, not to the interface.
        assert_eq!(
            parse("/skill:x"),
            Some(Command::Skill {
                name: "x".into(),
                arguments: String::new(),
            })
        );
    }

    #[test]
    fn unknown_commands_are_reported_not_sent_to_the_model() {
        assert_eq!(
            parse("/model gpt"),
            Some(Command::Unknown("/model".to_string()))
        );
    }
}
