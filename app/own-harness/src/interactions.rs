//! The commands that consume the interaction and mode contracts.
//!
//! `/model` and `/mode` used to be command-line flags only. Each asks the
//! frontend for a choice through the shared contract and turns the answer into
//! `set_model` / `set_mode`; neither renders anything. A frontend that cannot
//! present a single choice refuses the request explicitly and the command reports
//! that instead of guessing.

use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{
    Command, CommandContext, CommandDescriptor, CommandOutcome, InteractionOption,
    InteractionOrigin, InteractionOutcome, InteractionRequest, ModelId, NotesSpec, SelectSection,
    SelectSpec, ThinkingLevel,
};

/// Every command this module contributes, in `/help` order.
#[must_use]
pub fn commands() -> Vec<Arc<dyn Command>> {
    vec![Arc::new(ModelCommand), Arc::new(ModeCommand)]
}

/// `/model` — pick from the live catalog through the interaction API.
pub struct ModelCommand;

#[async_trait]
impl Command for ModelCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("model", "select the model the harness uses")
            .with_argument_hint("")
            .with_details(&[
                "Opens one single-choice interaction over the provider catalogs.",
                "Type to search; the models are grouped by provider.",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let Some(api) = context.frontend.as_ref() else {
            return CommandOutcome::error("this command needs the frontend interface");
        };
        let mut models = api.models().await;
        if models.is_empty() {
            return CommandOutcome::error("no provider registered a model");
        }
        // One section per provider, so a second provider slots in as a second
        // heading without touching the picker. The search line covers the label,
        // the id, the description and the heading, so typing `command-code` or
        // `flint` narrows the list either way.
        models.sort_by_key(|model| (model.id.provider.to_string(), model.id.to_string()));
        let mut sections = Vec::new();
        for model in &models {
            let provider = model.id.provider.to_string();
            if !sections
                .iter()
                .any(|section: &SelectSection| section.id == provider)
            {
                sections.push(SelectSection::new(provider, model.id.provider.to_string()));
            }
        }
        let current = api.snapshot().model.map(|model| model.id.clone());
        let options = models
            .iter()
            .map(|model| {
                let mut option = InteractionOption::new(
                    model.id.to_string(),
                    format!("{}  ({})", model.display_name, model.id.model),
                )
                .described(format!(
                    "context {} · {}",
                    tokens(model.context_window),
                    cost_label(model.cost_class)
                ))
                .in_section(model.id.provider.to_string());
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
                .with_sections(sections)
                .searchable()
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
        let model = match api.set_model(id).await {
            Ok(model) => model,
            Err(error) => return CommandOutcome::error(format!("/model: {error}")),
        };
        // The effort travels with the model in a session, so choosing a model is
        // choosing both. The level is asked for every model: the catalog does not
        // publish which ones reason, and a model that cannot ignores it.
        let mut thinking = None;
        if let Some(level) = ask_thinking_level(api, context.cancel.clone()).await {
            api.set_thinking_level(level);
            thinking = Some(level);
        }
        let notes = notes_of(&outcome);
        let mut report = format!("model set to {} ({})", model.display_name, model.id);
        if let Some(level) = thinking {
            let _ = write!(report, " · thinking {}", level.as_str());
        }
        if let Some(notes) = notes {
            let _ = write!(report, " — {notes}");
        }
        CommandOutcome::notice(report)
    }
}

/// Asks for the reasoning level, when the model the user just picked can reason.
///
/// `None` means "leave it as it is": a dismissed prompt must not silently change
/// how hard the model thinks.
async fn ask_thinking_level(
    api: &std::sync::Arc<dyn harness_api::FrontendApi + Send + Sync>,
    cancel: tokio_util::sync::CancellationToken,
) -> Option<ThinkingLevel> {
    let current = api.snapshot().thinking_level;
    let options = ThinkingLevel::ALL
        .iter()
        .map(|level| {
            let name = level.as_str();
            let mut option =
                InteractionOption::new(name, capitalised(name)).described(describe(*level));
            if *level == current {
                option = option.default_selected();
            }
            option
        })
        .collect::<Vec<_>>();
    let request = InteractionRequest::select_one(
        InteractionOrigin::new("/model"),
        "Reasoning effort",
        SelectSpec::one(options),
    )
    .with_description(
        "How much thinking the model spends before it answers; a model that cannot reason ignores it.",
    );
    let outcome = api.request_interaction(request, cancel).await.ok()?;
    let selected = outcome.selected()?;
    selected.as_str().parse().ok()
}

fn capitalised(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

fn describe(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "answer without reasoning",
        ThinkingLevel::Minimal => "the smallest reasoning budget",
        ThinkingLevel::Low => "a short look before answering",
        ThinkingLevel::Medium => "the usual effort (a good default)",
        ThinkingLevel::High => "think harder; slower and costlier",
        ThinkingLevel::XHigh => "very deep reasoning, on models that allow it",
        ThinkingLevel::Max => "the largest budget a model allows",
    }
}

/// `/mode` — pick one of the modes an extension offers.
///
/// The command does not know what a mode *means*: Guardrails' `plan`/`auto` are
/// the same to it as any mode an extension adds later. It asks, then switches.
pub struct ModeCommand;

#[async_trait]
impl Command for ModeCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("mode", "switch the session mode")
            .with_argument_hint("")
            .with_details(&[
                "Opens one single-choice interaction over the modes the extensions offer.",
                "Shift+Tab cycles the same list without opening the picker.",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let Some(api) = context.frontend.as_ref() else {
            return CommandOutcome::error("this command needs the frontend interface");
        };
        let modes = api.modes();
        if modes.is_empty() {
            return CommandOutcome::error("no extension offers modes in this runtime");
        }
        let current = api.active_mode().map(|mode| mode.id);
        let options = modes
            .iter()
            .map(|mode| {
                let mut option = InteractionOption::new(mode.id.clone(), mode.name.clone())
                    .described(if mode.description.is_empty() {
                        "no description".to_string()
                    } else {
                        mode.description.clone()
                    });
                if current.as_deref() == Some(mode.id.as_str()) {
                    option = option.default_selected();
                }
                option
            })
            .collect::<Vec<_>>();
        let request = InteractionRequest::select_one(
            InteractionOrigin::new("/mode"),
            "Select a mode",
            SelectSpec::one(options),
        )
        .with_description("Which rules and boundaries apply to this session.");
        let outcome = match api
            .request_interaction(request, context.cancel.clone())
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => return CommandOutcome::error(format!("/mode: {error}")),
        };
        let Some(selected) = outcome.selected() else {
            return cancelled(&outcome);
        };
        match api.set_mode(selected.as_str()).await {
            Ok(mode) => {
                let suffix = if mode.description.is_empty() {
                    String::new()
                } else {
                    format!(" — {}", mode.description)
                };
                CommandOutcome::notice(format!("mode set to {}{suffix}", mode.name))
            }
            Err(error) => CommandOutcome::error(format!("/mode: {error}")),
        }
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
        harness_api::InteractionAnswer::Selected { notes, .. }
        | harness_api::InteractionAnswer::SelectedMany { notes, .. } => notes.as_deref(),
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
    use harness_api::InteractionKind;

    #[test]
    fn the_commands_are_registered_and_documented() {
        let descriptors = commands()
            .iter()
            .map(|command| command.descriptor())
            .collect::<Vec<_>>();
        assert_eq!(descriptors.len(), 2);
        assert_eq!(descriptors[0].name, "model");
        assert_eq!(descriptors[1].name, "mode");
        for descriptor in &descriptors {
            assert!(
                descriptor
                    .details
                    .iter()
                    .any(|line| line.contains("single-choice") || line.contains("Shift+Tab")),
                "`/{}` explains itself: {:?}",
                descriptor.name,
                descriptor.details
            );
        }
    }

    #[test]
    fn tokens_are_short() {
        assert_eq!(tokens(900), "900");
        assert_eq!(tokens(262_144), "262k");
        assert_eq!(tokens(1_000_000), "1.0m");
    }

    #[test]
    fn the_kind_of_the_model_request_is_a_single_choice() {
        assert_eq!(
            InteractionRequest::select_one(
                InteractionOrigin::new("/model"),
                "Select a model",
                SelectSpec::one(vec![InteractionOption::new("a", "A")]),
            )
            .kind(),
            InteractionKind::SelectOne
        );
    }
}
