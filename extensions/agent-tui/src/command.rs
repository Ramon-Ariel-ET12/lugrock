//! Slash commands typed into the prompt line.
//!
//! A line that starts with `/` is a command, never a prompt. Unknown commands
//! are reported instead of being sent to the model.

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
    /// A `/name` the interface does not know.
    Unknown(String),
}

/// Every command, with the one-line description shown in `/help` and in the
/// completion list. The name is what the user types, including the slash.
pub const COMMANDS: [(&str, &str); 4] = [
    (
        "/reload",
        "re-run the extension lifecycle (shutdown, initialize, register)",
    ),
    ("/tools", "list the tools the model can call"),
    ("/help", "show this list"),
    ("/quit", "leave the interface"),
];

/// Lines of the `/help` output.
pub const HELP_LINES: [&str; 5] = [
    "/reload   re-run the extension lifecycle (shutdown, initialize, register)",
    "/tools    list the tools the model can call",
    "/help     show this list",
    "/quit     leave the interface",
    "enter     send a prompt, or queue it as steering while a run is active",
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
    Some(match name {
        "/reload" => Command::Reload,
        "/tools" | "/tool" => Command::Tools,
        "/help" | "/?" => Command::Help,
        "/quit" | "/q" | "/exit" => Command::Quit,
        other => Command::Unknown(other.to_string()),
    })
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
    fn unknown_commands_are_reported_not_sent_to_the_model() {
        assert_eq!(
            parse("/model gpt"),
            Some(Command::Unknown("/model".to_string()))
        );
    }
}
