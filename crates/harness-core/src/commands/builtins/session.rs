//! `/session` and its aliases.

use async_trait::async_trait;

use crate::api::{Command, CommandContext, CommandDescriptor, CommandOutcome};

// ---------------------------------------------------------------- /session

/// `/session` — inspect and manage sessions.
///
/// `/resume`, `/sessions` and `/switch` are aliases on the same descriptor: one
/// implementation parses the subcommand, one path resolves an id, one calls
/// `resume_session`. (An interface that also offers a local picker — the TUI's
/// Ctrl+S — is drawing its own surface, not registering a second command.)
pub struct SessionCommand;

#[async_trait]
impl Command for SessionCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("session", "inspect or switch sessions")
            .with_aliases(&["resume", "sessions", "switch"])
            .with_usage("/session [list|new|info|rename|resume] [arguments]")
            .with_argument_hint("[list|new|info|rename <words>|<id>]")
            .with_details(&[
                "/session              pick a stored session (lists in a headless run)",
                "/session <id>         resume a session by id or unambiguous prefix",
                "/session list         list stored sessions",
                "/session info         describe the session in force",
                "/session new          start a new session",
                "/session rename <words>  name the session",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let first = context.args.first().map(str::to_string);
        match first.as_deref() {
            Some("list" | "ls") => list_sessions(&context),
            Some("new") => match context.api.new_session().await {
                Ok(summary) => CommandOutcome::notice(format!(
                    "started `{}` — the previous session is stored",
                    summary.id()
                )),
                Err(error) => CommandOutcome::error(format!("cannot start a session: {error}")),
            },
            Some("info") => session_info(&context),
            Some("rename") => {
                let name = context.args.rest_from(1);
                if name.trim().is_empty() {
                    return CommandOutcome::error("/session rename needs a name");
                }
                match context.api.rename_session(name.trim()).await {
                    Ok(summary) => {
                        CommandOutcome::notice(format!("renamed to `{}`", summary.label()))
                    }
                    Err(error) => {
                        CommandOutcome::error(format!("cannot rename the session: {error}"))
                    }
                }
            }
            Some("resume") => {
                let rest = context.args.rest_from(1);
                if rest.trim().is_empty() {
                    pick_session(&context).await
                } else {
                    resume(&context, rest.trim()).await
                }
            }
            Some(_) => {
                let query = context.args.raw().trim().to_string();
                resume(&context, &query).await
            }
            None => {
                // `/resume` with no argument is the picker; `/session` with no
                // argument describes the current one.
                if context.invoked_as.as_deref() == Some("resume") {
                    pick_session(&context).await
                } else {
                    session_info(&context)
                }
            }
        }
    }
}

fn session_info(context: &CommandContext) -> CommandOutcome {
    let id = context.api.command_session_id();
    let snapshot = context.api.command_snapshot();
    let name = context.api.command_session_name();
    let mut lines = Vec::new();
    match id.as_deref() {
        Some(id) => {
            let summary = sessions_of(context)
                .into_iter()
                .find(|session| session.id() == id);
            lines.push(format!("session `{id}`"));
            if let Some(summary) = summary
                && !summary.meta.workspace.as_os_str().is_empty()
            {
                lines.push(format!("  workspace: {}", summary.meta.workspace.display()));
            }
        }
        None => lines.push("this runtime keeps no session id".to_string()),
    }
    if let Some(name) = name {
        lines.push(format!("  name: {name}"));
    }
    lines.push(format!(
        "  messages: {} · model: {}",
        snapshot.messages.len(),
        snapshot
            .model
            .as_ref()
            .map_or_else(|| "none".to_string(), |model| model.id.to_string())
    ));
    lines.push("  `/session list` lists stored sessions; `/resume` picks one".to_string());
    CommandOutcome::notices(lines)
}

fn session_rows(sessions: &[crate::api::SessionSummary], current: Option<&str>) -> Vec<String> {
    sessions
        .iter()
        .take(SESSION_ROWS)
        .map(|session| {
            let marker = if current == Some(session.id()) {
                "*"
            } else {
                " "
            };
            let title = session.meta.title.lines().next().unwrap_or("");
            format!(
                "{marker} {:<22} {:>4} msgs  {}",
                session.id(),
                session.meta.messages,
                if title.is_empty() {
                    "(untitled)".to_string()
                } else {
                    title.to_string()
                }
            )
        })
        .collect()
}

/// Rows `/session list` prints before it summarizes.
const SESSION_ROWS: usize = 10;

fn list_sessions(context: &CommandContext) -> CommandOutcome {
    let sessions = sessions_of(context);
    if sessions.is_empty() {
        return CommandOutcome::notice(
            "no stored sessions — this harness may be running without a session store",
        );
    }
    let current = context.api.command_session_id();
    let mut lines = vec![format!("{} stored session(s)", sessions.len())];
    lines.extend(session_rows(&sessions, current.as_deref()));
    if sessions.len() > SESSION_ROWS {
        lines.push(format!(
            "  +{} more — `/session <id>` resumes one",
            sessions.len() - SESSION_ROWS
        ));
    }
    CommandOutcome::notices(lines)
}

async fn pick_session(context: &CommandContext) -> CommandOutcome {
    let sessions = sessions_of(context);
    if sessions.is_empty() {
        return CommandOutcome::notice("no stored sessions to switch to");
    }
    let Some(frontend) = context.frontend.as_ref() else {
        return CommandOutcome::notices({
            let mut lines =
                vec!["no interface is attached to pick a session; use `/session <id>`".to_string()];
            lines.extend(session_rows(&sessions, None));
            lines
        });
    };
    let current = context.api.command_session_id();
    let options = sessions
        .iter()
        .map(|session| {
            let title = session.meta.title.lines().next().unwrap_or("(untitled)");
            let mut option = crate::api::InteractionOption::new(
                session.id(),
                format!("{}  ·  {title}", session.id()),
            )
            .described(format!(
                "{} messages · {}",
                session.meta.messages,
                session.meta.workspace.display()
            ))
            .in_section(if Some(session.id()) == current.as_deref() {
                "current"
            } else {
                "stored"
            });
            if Some(session.id()) == current.as_deref() {
                option = option.default_selected();
            }
            option
        })
        .collect::<Vec<_>>();
    let request = crate::api::InteractionRequest::select_one(
        crate::api::InteractionOrigin::new("/resume"),
        "Switch session",
        crate::api::SelectSpec::one(options).searchable(),
    )
    .with_description("The chosen session is loaded in this process; its workspace moves with it.");
    let outcome = match frontend
        .request_interaction(request, context.cancel.clone())
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => return CommandOutcome::error(format!("/resume: {error}")),
    };
    let Some(selected) = outcome.selected() else {
        return CommandOutcome::notice("no session was chosen");
    };
    resume(context, selected.as_str()).await
}

async fn resume(context: &CommandContext, query: &str) -> CommandOutcome {
    let sessions = sessions_of(context);
    let resolved = resolve_session_id(&sessions, query);
    let id = match resolved {
        Ok(id) => id,
        Err(message) => return CommandOutcome::error(message),
    };
    let Some(frontend) = context.frontend.as_ref() else {
        return CommandOutcome::error(
            "this runtime cannot switch sessions: no interface is attached",
        );
    };
    match frontend.resume_session(&id).await {
        Ok(summary) => CommandOutcome::notice(format!(
            "resumed `{}` in {}",
            summary.id(),
            summary.meta.workspace.display()
        )),
        Err(error) => CommandOutcome::error(format!("cannot resume `{query}`: {error}")),
    }
}

/// Stored sessions, through the frontend's full interface when one is attached.
fn sessions_of(context: &CommandContext) -> Vec<crate::api::SessionSummary> {
    context
        .frontend
        .as_ref()
        .map_or_else(Vec::new, |frontend| frontend.sessions())
}

fn resolve_session_id(
    sessions: &[crate::api::SessionSummary],
    query: &str,
) -> Result<String, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("/session needs an id (run `/session list`)".to_string());
    }
    if let Some(exact) = sessions.iter().find(|session| session.id() == query) {
        return Ok(exact.id().to_string());
    }
    let matches = sessions
        .iter()
        .filter(|session| session.id().starts_with(query))
        .collect::<Vec<_>>();
    match matches.as_slice() {
        [only] => Ok(only.id().to_string()),
        [] => Err(format!(
            "no session matches `{query}` ({} stored; run `/session list`)",
            sessions.len()
        )),
        many => Err(format!(
            "`{query}` is ambiguous: {}",
            many.iter()
                .take(5)
                .map(|session| session.id())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}
