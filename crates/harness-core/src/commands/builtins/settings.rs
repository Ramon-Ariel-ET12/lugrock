//! `/settings`.

use async_trait::async_trait;

use crate::api::{Command, CommandContext, CommandDescriptor, CommandOutcome};

// ---------------------------------------------------------------- /settings

/// `/settings` — view and change the application's persisted settings.
///
/// With no arguments and an interface attached it asks, through the ordinary
/// interaction contract, which setting to change and then for its value. With
/// arguments it applies them directly, which is what a headless run uses.
pub struct SettingsCommand;

#[async_trait]
impl Command for SettingsCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("settings", "view and change application settings")
            .with_usage("/settings [key [value]]")
            .with_argument_hint("[key] [value]")
            .with_details(&[
                "/settings                  pick a setting (lists when headless)",
                "/settings <key>            show one setting",
                "/settings <key> <value>    change one (an empty value clears it)",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let args = &context.args;
        match (args.first().map(str::to_string), args.tokens().len()) {
            (None, _) => pick_setting(&context).await,
            (Some(key), 1) => {
                let settings = context.api.settings();
                match settings
                    .entries()
                    .into_iter()
                    .find(|entry| entry.key == key)
                {
                    Some(entry) => CommandOutcome::notices(vec![
                        format!("/settings {} = {}", entry.key, entry.value),
                        format!("  {}", entry.description),
                        format!("  accepts: {}", entry.kind),
                    ]),
                    None => CommandOutcome::error(format!(
                        "unknown setting `{key}`; known: {}",
                        crate::api::SETTING_KEYS.join(", ")
                    )),
                }
            }
            (Some(key), _) => {
                let value = args.rest_from(1);
                apply_setting(&context, &key, &value).await
            }
        }
    }
}

async fn pick_setting(context: &CommandContext) -> CommandOutcome {
    let settings = context.api.settings();
    let entries = settings.entries();
    let Some(frontend) = context.frontend.as_ref() else {
        let mut lines = vec!["application settings".to_string()];
        for entry in &entries {
            lines.push(format!(
                "  {:<30} {:<22} {}",
                entry.key, entry.value, entry.description
            ));
        }
        lines.push("change one with `/settings <key> <value>`".to_string());
        return CommandOutcome::notices(lines);
    };
    let options = entries
        .iter()
        .map(|entry| {
            crate::api::InteractionOption::new(entry.key, entry.label).described(format!(
                "{} · now {} · accepts {}",
                entry.description, entry.value, entry.kind
            ))
        })
        .collect::<Vec<_>>();
    let request = crate::api::InteractionRequest::select_one(
        crate::api::InteractionOrigin::new("/settings"),
        "Change a setting",
        crate::api::SelectSpec::one(options).searchable(),
    );
    let outcome = match frontend
        .request_interaction(request, context.cancel.clone())
        .await
    {
        Ok(outcome) => outcome,
        Err(error) => return CommandOutcome::error(format!("/settings: {error}")),
    };
    let Some(key) = outcome.selected() else {
        return CommandOutcome::notice("no setting was chosen");
    };
    let Some(entry) = entries.iter().find(|entry| entry.key == key.as_str()) else {
        return CommandOutcome::error(format!("unknown setting `{key}`"));
    };
    let value = match entry.kind {
        crate::api::SettingKind::Choice(values) => {
            let options = values
                .iter()
                .map(|value| crate::api::InteractionOption::new(*value, *value))
                .collect::<Vec<_>>();
            let request = crate::api::InteractionRequest::select_one(
                crate::api::InteractionOrigin::new("/settings"),
                format!("{}: {}", entry.label, entry.description),
                crate::api::SelectSpec::one(options),
            );
            match frontend
                .request_interaction(request, context.cancel.clone())
                .await
            {
                Ok(outcome) => outcome.selected().map(|option| option.as_str().to_string()),
                Err(error) => return CommandOutcome::error(format!("/settings: {error}")),
            }
        }
        crate::api::SettingKind::Bool => {
            let options = vec![
                crate::api::InteractionOption::new("true", "on"),
                crate::api::InteractionOption::new("false", "off"),
            ];
            let request = crate::api::InteractionRequest::select_one(
                crate::api::InteractionOrigin::new("/settings"),
                format!("{}: {}", entry.label, entry.description),
                crate::api::SelectSpec::one(options),
            );
            match frontend
                .request_interaction(request, context.cancel.clone())
                .await
            {
                Ok(outcome) => outcome.selected().map(|option| option.as_str().to_string()),
                Err(error) => return CommandOutcome::error(format!("/settings: {error}")),
            }
        }
        crate::api::SettingKind::Text => {
            let request = crate::api::InteractionRequest::text(
                crate::api::InteractionOrigin::new("/settings"),
                format!("{}: {}", entry.label, entry.description),
                crate::api::TextSpec::new(entry.label)
                    .with_placeholder(entry.value.clone())
                    .described(entry.description),
            );
            match frontend
                .request_interaction(request, context.cancel.clone())
                .await
            {
                Ok(outcome) => match outcome.answer() {
                    Some(crate::api::InteractionAnswer::Text { value }) => Some(value.clone()),
                    _ => None,
                },
                Err(error) => return CommandOutcome::error(format!("/settings: {error}")),
            }
        }
    };
    let Some(value) = value else {
        return CommandOutcome::notice(format!("`{}` was left unchanged", entry.label));
    };
    apply_setting(context, entry.key, &value).await
}

async fn apply_setting(context: &CommandContext, key: &str, value: &str) -> CommandOutcome {
    match context.api.update_setting(key, value).await {
        Ok(settings) => {
            let entry = settings
                .entries()
                .into_iter()
                .find(|entry| entry.key == key);
            let rendered = entry
                .as_ref()
                .map_or_else(|| "(cleared)".to_string(), |entry| entry.value.clone());
            let note = if entry.is_some_and(|entry| entry.restart) {
                " (takes effect on the next start)"
            } else {
                ""
            };
            CommandOutcome::notice(format!("set `{key}` to {rendered}{note}"))
        }
        Err(error) => CommandOutcome::error(format!("/settings {key}: {error}")),
    }
}
