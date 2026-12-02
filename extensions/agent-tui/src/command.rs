//! Slash commands typed into the prompt line.
//!
//! The interface only parses: `/name arguments` is dispatched to the command the
//! runtime registered under that name, and `/skill:<name>` is the one syntax the
//! interface owns, because it activates a skill and hands the instructions to the
//! model rather than running a command. Unknown names are reported by the
//! runtime, so an extension's command works exactly like a built-in one.

use harness_api::{SkillCommand, parse_skill_command};

/// A line the interface understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invocation {
    /// `/name arguments` — resolved against the runtime's command registry.
    Slash {
        /// Name as typed, without the slash.
        name: String,
        /// Everything after the name.
        arguments: String,
    },
    /// `/skill:<name> [arguments]` — activate a skill.
    Skill(SkillCommand),
    /// `/skill:<something>` whose name is unusable.
    InvalidSkill(String),
}

/// Parses one input line.
///
/// Returns `None` when the line is a normal prompt.
#[must_use]
pub fn parse(input: &str) -> Option<Invocation> {
    let trimmed = input.trim();
    let first = trimmed.split_whitespace().next()?;
    if !first.starts_with('/') {
        return None;
    }
    if first.starts_with(harness_api::SKILL_COMMAND_PREFIX) {
        return Some(match parse_skill_command(trimmed) {
            Some(Ok(command)) => Invocation::Skill(command),
            Some(Err(error)) => Invocation::InvalidSkill(error.to_string()),
            None => Invocation::InvalidSkill("empty skill name".to_string()),
        });
    }
    let name = first.trim_start_matches('/').to_string();
    let arguments = trimmed[first.len()..].trim().to_string();
    Some(Invocation::Slash { name, arguments })
}

/// Lines of the local `/help` output that no command descriptor covers.
///
/// `/help` itself and the `/skill:` syntax belong to the interface: the first is
/// how the list is shown, and the second is not a command.
pub const LOCAL_HELP_LINES: [&str; 2] = [
    "/skill:<name> [arguments]   activate a skill and send it to the model",
    "/help                       show this list",
];

/// Commands the interface owns, appended to the runtime's registry.
///
/// A frontend command is one whose work only the frontend can do: `/resume`
/// presents the session picker it draws (Ctrl+S does the same), while the
/// runtime still owns listing, claiming and loading the session itself. They are
/// descriptors like any other, so completion and `/help` never need a special
/// case.
#[must_use]
pub fn local_commands() -> Vec<harness_api::CommandDescriptor> {
    vec![
        harness_api::CommandDescriptor::new("resume", "list the stored sessions and switch to one")
            .with_aliases(&["sessions", "switch"])
            .with_usage("/resume [id]")
            .with_argument_hint("[id]"),
    ]
}

/// Whether `name` reaches a frontend-owned command.
#[must_use]
pub fn is_local(name: &str) -> bool {
    local_commands()
        .iter()
        .any(|command| command.name == name || command.aliases.iter().any(|alias| alias == name))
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
    fn a_slash_line_becomes_a_named_invocation() {
        assert_eq!(
            parse("/reload"),
            Some(Invocation::Slash {
                name: "reload".into(),
                arguments: String::new(),
            })
        );
        assert_eq!(
            parse("/skills search pdf"),
            Some(Invocation::Slash {
                name: "skills".into(),
                arguments: "search pdf".into(),
            })
        );
        assert_eq!(
            parse("  /help   "),
            Some(Invocation::Slash {
                name: "help".into(),
                arguments: String::new(),
            })
        );
    }

    #[test]
    fn skill_invocation_keeps_name_and_arguments_apart() {
        assert_eq!(
            parse("/skill:pdf-tools report.pdf summarize"),
            Some(Invocation::Skill(SkillCommand {
                name: harness_api::SkillName::new("pdf-tools").expect("name"),
                arguments: harness_api::SkillArguments::parse("report.pdf summarize"),
            }))
        );
    }

    #[test]
    fn an_unusable_skill_name_is_reported_as_a_skill_error() {
        assert!(matches!(
            parse("/skill:Bad Name"),
            Some(Invocation::InvalidSkill(_))
        ));
    }
}
