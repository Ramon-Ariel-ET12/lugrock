//! The command that consumes the interaction API.
//!
//! `/model` used to be a command-line flag only. It now asks the frontend for a
//! choice through the shared contract and turns the answer into `set_model`; it
//! renders nothing. A frontend that cannot present a single choice refuses the
//! request explicitly and the command reports that instead of guessing.

use std::sync::Arc;

use async_trait::async_trait;
use harness_api::{
    Command, CommandContext, CommandDescriptor, CommandOutcome, InteractionOption,
    InteractionOrigin, InteractionOutcome, InteractionRequest, ModelId, NotesSpec, SelectSection,
    SelectSpec,
};

/// Every command this module contributes, in `/help` order.
#[must_use]
pub fn commands() -> Vec<Arc<dyn Command>> {
    vec![Arc::new(ModelCommand)]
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
        let api = &context.api;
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
        let current = api.snapshot().model.map(|model| model.id);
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
    fn the_model_command_is_registered_and_documented() {
        let descriptors = commands()
            .iter()
            .map(|command| command.descriptor())
            .collect::<Vec<_>>();
        assert_eq!(descriptors.len(), 1);
        assert_eq!(descriptors[0].name, "model");
        assert!(
            descriptors[0]
                .details
                .iter()
                .any(|line| line.contains("single-choice"))
        );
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
