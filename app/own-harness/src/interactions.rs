//! Commands that consume the interaction API.
//!
//! These are the composition layer's consumers, not part of the core: they show
//! the two ways a feature asks for input without owning a dialog.
//!
//! * `/model` is the real one: model selection used to be a command-line flag
//!   only, and now the live catalog is a single-choice interaction the shared
//!   component renders. The command only turns the answer into `set_model`.
//! * `/interact` is the reference consumer: one command per interaction kind, so
//!   every shape the contract supports can be exercised (and end-to-end tested)
//!   without a second selection dialog anywhere in the interface.
//!
//! Neither command renders anything. A frontend that can present
//! `InteractionKind` accepts the request and returns an answer; a frontend that
//! cannot refuses it explicitly, and the command reports that instead of guessing.

use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{
    Command, CommandContext, CommandDescriptor, CommandOutcome, ConfirmSpec, FormField, FormSpec,
    InteractionAnswer, InteractionOption, InteractionOrigin, InteractionOutcome,
    InteractionRequest, InteractionSeverity, ModelId, NotesSpec, OptionId, SelectSpec, TextSpec,
};

/// Every command this module contributes, in `/help` order.
#[must_use]
pub fn commands() -> Vec<Arc<dyn Command>> {
    vec![Arc::new(ModelCommand), Arc::new(InteractCommand)]
}

/// `/model` — pick from the live catalog through the interaction API.
pub struct ModelCommand;

#[async_trait]
impl Command for ModelCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("model", "select the model the harness uses")
            .with_argument_hint("")
            .with_details(&["Opens one single-choice interaction over the provider catalogs."])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let api = &context.api;
        let mut models = api.models().await;
        if models.is_empty() {
            return CommandOutcome::error("no provider registered a model");
        }
        models.sort_by_key(|model| model.id.to_string());
        let current = api.snapshot().model.map(|model| model.id);
        let options = models
            .iter()
            .map(|model| {
                let mut option = InteractionOption::new(
                    model.id.to_string(),
                    format!("{}  ({})", model.display_name, model.id.model),
                )
                .described(format!(
                    "{} · context {} · {}",
                    model.id.provider,
                    tokens(model.context_window),
                    cost_label(model.cost_class)
                ));
                if current.as_ref() == Some(&model.id) {
                    option = option.default_selected();
                }
                option
            })
            .collect::<Vec<_>>();
        let request = InteractionRequest::select_one(
            InteractionOrigin::new("/model"),
            "Select a model",
            SelectSpec::one(options)
                .with_notes(NotesSpec::new().with_placeholder("why this model? (optional)")),
        )
        .with_description(
            "The choice is resolved through the provider registry, exactly like `--model`.",
        );
        let outcome = match api
            .request_interaction(request, context.cancel.clone())
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => return CommandOutcome::error(format!("/model: {error}")),
        };
        let Some(selected) = outcome.selected() else {
            return cancelled(&outcome);
        };
        let Some(id) = ModelId::parse(selected.as_str()) else {
            return CommandOutcome::error(format!("/model: `{selected}` is not a model id"));
        };
        match api.set_model(id).await {
            Ok(model) => {
                let notes = notes_of(&outcome);
                let suffix = notes.map_or_else(String::new, |notes| format!(" — {notes}"));
                CommandOutcome::notice(format!(
                    "model set to {} ({}){suffix}",
                    model.display_name, model.id
                ))
            }
            Err(error) => CommandOutcome::error(format!("/model: {error}")),
        }
    }
}

/// `/interact` — one request per interaction kind, for reference and tests.
pub struct InteractCommand;

#[async_trait]
impl Command for InteractCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new(
            "interact",
            "reference consumer of the interaction API (select, multi, confirm, text, form, permission)",
        )
        .with_argument_hint("select|multi|confirm|text|form|permission")
        .with_details(&[
            "Each subcommand asks the frontend for one interaction kind and reports the answer.",
            "`permission` is a simulated tool decision: nothing is executed.",
        ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let origin = InteractionOrigin::new("/interact");
        let request = match context.args.first().unwrap_or("select") {
            "select" => InteractionRequest::select_one(
                origin,
                "Pick one option",
                SelectSpec::one(vec![
                    InteractionOption::new("alpha", "Alpha").described("the first choice"),
                    InteractionOption::new("beta", "Beta")
                        .described("the second choice")
                        .default_selected(),
                    InteractionOption::new("gamma", "Gamma").disabled("not available here"),
                ]),
            )
            .with_description("Single selection with a disabled option and a preselected default."),
            "multi" => InteractionRequest::select_many(
                origin,
                "Pick some options",
                SelectSpec::many(vec![
                    InteractionOption::new("read", "Read").described("read files"),
                    InteractionOption::new("write", "Write").described("write files"),
                    InteractionOption::new("bash", "Bash").described("run commands"),
                    InteractionOption::new("net", "Network").disabled("blocked by policy"),
                ])
                .bounds(1, Some(3))
                .with_notes(NotesSpec::new().with_placeholder("additional requirements")),
            )
            .with_description("At least one, at most three, notes optional."),
            "confirm" => InteractionRequest::confirm(
                origin,
                "Proceed with the operation?",
                ConfirmSpec::new("Proceed", "Cancel")
                    .dangerous()
                    .detail("simulated operation: rm -rf build/"),
            )
            .without_cancel(),
            "text" => InteractionRequest::text(
                origin,
                "Describe the change",
                TextSpec::new("message")
                    .with_placeholder("one line, please")
                    .described("What should the model do next?")
                    .with_max_chars(80),
            ),
            "form" => InteractionRequest::form(
                origin,
                "Configure the run",
                FormSpec::new(vec![
                    FormField::text("branch", "Branch")
                        .with_default("main")
                        .with_placeholder("main"),
                    FormField::text("note", "Commit note").optional(),
                    FormField::select(
                        "mode",
                        "Mode",
                        vec![
                            InteractionOption::new("fast", "Fast").described("skip formatting"),
                            InteractionOption::new("safe", "Safe")
                                .described("format and test")
                                .default_selected(),
                        ],
                    )
                    .with_default_option("safe"),
                ]),
            )
            .with_description("Several fields answered at once."),
            "permission" => InteractionRequest::select_one(
                origin,
                "Run this command?",
                SelectSpec::one(vec![
                    InteractionOption::new("allow-once", "Allow once")
                        .described("run this one command")
                        .default_selected(),
                    InteractionOption::new("allow-session", "Allow for this session")
                        .described("stop asking about `bash` in this session"),
                    InteractionOption::new("reject", "Reject")
                        .described("block the command and tell the model why"),
                ])
                .with_notes(NotesSpec::new().with_placeholder("reason (sent to the model)")),
            )
            .with_description("Simulated tool permission request. Nothing is executed.")
            .with_severity(InteractionSeverity::Danger)
            .without_cancel(),
            other => {
                return CommandOutcome::error(format!(
                    "/interact: unknown kind `{other}` (select, multi, confirm, text, form, permission)"
                ));
            }
        };
        let kind = request.kind();
        match context
            .api
            .request_interaction(request, context.cancel.clone())
            .await
        {
            Ok(outcome) => report(kind, &outcome),
            Err(error) => CommandOutcome::error(format!("/interact {kind}: {error}")),
        }
    }
}

/// Formats any resolved interaction as one notice line.
///
/// This is the whole of what a consumer has to do with an answer: match the
/// answer kind and act on it. Nothing here looks at a terminal.
#[must_use]
pub fn report(kind: harness_api::InteractionKind, outcome: &InteractionOutcome) -> CommandOutcome {
    match outcome.answer() {
        Some(InteractionAnswer::Selected { option, notes }) => {
            let mut text = format!("{kind}: {option}");
            if let Some(notes) = notes {
                let _ = write!(text, " · notes: {notes}");
            }
            CommandOutcome::notice(text)
        }
        Some(InteractionAnswer::SelectedMany { options, notes }) => {
            let ids = options
                .iter()
                .map(OptionId::as_str)
                .collect::<Vec<_>>()
                .join(", ");
            let mut text = format!("{kind}: {ids}");
            if let Some(notes) = notes {
                let _ = write!(text, " · notes: {notes}");
            }
            CommandOutcome::notice(text)
        }
        Some(InteractionAnswer::Confirmed { accepted }) => {
            CommandOutcome::notice(format!("{kind}: {}", if *accepted { "yes" } else { "no" }))
        }
        Some(InteractionAnswer::Text { value }) => {
            CommandOutcome::notice(format!("{kind}: {value}"))
        }
        Some(InteractionAnswer::Form { values }) => {
            let pairs = values
                .iter()
                .map(|(field, value)| format!("{field}={value}"))
                .collect::<Vec<_>>()
                .join(" · ");
            CommandOutcome::notice(format!("{kind}: {pairs}"))
        }
        Some(InteractionAnswer::Cancelled { reason }) => {
            let mut outcome = cancelled(outcome);
            if let Some(reason) = reason {
                outcome.notices.push(format!("reason: {reason}"));
            }
            outcome
        }
        None => cancelled(outcome),
    }
}

fn cancelled(outcome: &InteractionOutcome) -> CommandOutcome {
    match outcome.cancellation() {
        Some(reason) => CommandOutcome::notice(format!("interaction cancelled ({reason})")),
        None => CommandOutcome::notice("interaction ended without an answer"),
    }
}

fn notes_of(outcome: &InteractionOutcome) -> Option<&str> {
    match outcome.answer()? {
        InteractionAnswer::Selected { notes, .. }
        | InteractionAnswer::SelectedMany { notes, .. } => notes.as_deref(),
        _ => None,
    }
}

fn cost_label(cost: harness_api::CostClass) -> &'static str {
    match cost {
        harness_api::CostClass::VerifiedFree => "free",
        harness_api::CostClass::Priced => "priced",
        harness_api::CostClass::Unknown => "price unknown",
    }
}

fn tokens(count: u64) -> String {
    if count >= 1_000_000 {
        format!(
            "{}.{:01}m",
            count / 1_000_000,
            (count % 1_000_000) / 100_000
        )
    } else if count >= 1000 {
        format!("{}k", count / 1000)
    } else {
        count.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{InteractionKind, InteractionOutcome};

    #[test]
    fn the_commands_are_named_and_documented() {
        let descriptors = commands()
            .iter()
            .map(|command| command.descriptor())
            .collect::<Vec<_>>();
        assert_eq!(descriptors[0].name, "model");
        assert_eq!(descriptors[1].name, "interact");
        assert!(
            descriptors[1]
                .argument_hint
                .as_deref()
                .is_some_and(|hint| hint.contains("permission"))
        );
    }

    #[test]
    fn reports_name_the_answer_without_any_ui() {
        let selected = InteractionOutcome::responded(InteractionAnswer::selected("beta"));
        assert_eq!(
            report(InteractionKind::SelectOne, &selected).notices,
            vec!["select_one: beta"]
        );

        let many = InteractionOutcome::responded(InteractionAnswer::selected_many_with_notes(
            vec!["read".into(), "bash".into()],
            "careful",
        ));
        assert_eq!(
            report(InteractionKind::SelectMany, &many).notices,
            vec!["select_many: read, bash · notes: careful"]
        );

        let cancelled = InteractionOutcome::cancelled(harness_api::CancellationReason::User);
        assert_eq!(
            report(InteractionKind::Confirm, &cancelled).notices,
            vec!["interaction cancelled (user)"]
        );
    }

    #[test]
    fn tokens_are_short() {
        assert_eq!(tokens(900), "900");
        assert_eq!(tokens(262_144), "262k");
        assert_eq!(tokens(1_000_000), "1.0m");
    }
}
