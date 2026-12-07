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
    InteractionOrigin, InteractionOutcome, InteractionRequest, ModelId, NotesSpec, ProviderId,
    SelectSection, SelectSpec, ThinkingLevel,
};
use harness_extensions::ExtensionRuntime;

/// Every command this module contributes, in `/help` order.
///
/// `extensions` is the discovered set, when the application has one: `/extensions`
/// is the only command that reports it, and it holds no state of its own.
#[must_use]
pub fn commands(extensions: Option<Arc<ExtensionRuntime>>) -> Vec<Arc<dyn Command>> {
    let mut commands: Vec<Arc<dyn Command>> = vec![
        Arc::new(ModelCommand),
        Arc::new(ModeCommand),
        Arc::new(LoginCommand),
        Arc::new(LogoutCommand),
    ];
    if let Some(extensions) = extensions {
        commands.push(Arc::new(ExtensionsCommand { extensions }));
    }
    commands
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

/// `/login` — choose a provider, choose a method, let the provider run it.
///
/// The command owns no provider knowledge: it lists the registered providers,
/// asks the chosen one which methods it has, and hands the flow over. The
/// runtime does the rest — routing the dialogs, verifying and storing the
/// credential, and refreshing the catalog — so a second provider needs no change
/// here.
pub struct LoginCommand;

#[async_trait]
impl Command for LoginCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("login", "sign in to a model provider")
            .with_argument_hint("")
            .with_details(&[
                "Opens a single-choice interaction over the registered providers.",
                "The provider then runs its own flow: an API key, a browser sign-in, or a CLI that is already logged in.",
                "The credential is stored in the configuration directory and reused on the next start.",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let Some(api) = context.frontend.as_ref() else {
            return CommandOutcome::error("this command needs the frontend interface");
        };
        let providers = api.providers();
        if providers.is_empty() {
            return CommandOutcome::error("no provider is registered");
        }
        let mut options = Vec::new();
        for provider in &providers {
            let methods = api.auth_methods(&provider.id);
            if methods.is_empty() {
                continue;
            }
            let kinds = methods
                .iter()
                .map(|method| method.kind.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            options.push(
                InteractionOption::new(provider.id.to_string(), provider.display_name.clone())
                    .described(kinds),
            );
        }
        if options.is_empty() {
            return CommandOutcome::error(
                "no provider offers a login; set the credential in the environment instead",
            );
        }
        // The provider is always chosen, even when there is only one: the
        // picker is where the user sees what is available, and it reads the same
        // whether this build ships one provider or five.
        let provider = {
            let request = InteractionRequest::select_one(
                InteractionOrigin::new("/login"),
                "Sign in to a provider",
                SelectSpec::one(options),
            )
            .with_description("Which provider do you want to sign in to?");
            let outcome = match api
                .request_interaction(request, context.cancel.clone())
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => return CommandOutcome::error(format!("/login: {error}")),
            };
            let Some(selected) = outcome.selected() else {
                return cancelled(&outcome);
            };
            ProviderId::new(selected.to_string())
        };

        // The provider decides what its methods are called and what they do; this
        // only lays them out. A method that is the only one is not worth a
        // question, so it runs directly.
        let methods = api.auth_methods(&provider);
        let method = if methods.len() == 1 {
            methods[0].id.clone()
        } else {
            let options = methods
                .iter()
                .map(|method| {
                    InteractionOption::new(method.id.clone(), method.label.clone())
                        .described(method.description.clone().unwrap_or_default())
                })
                .collect::<Vec<_>>();
            let request = InteractionRequest::select_one(
                InteractionOrigin::new("/login"),
                format!("Sign in to {provider}"),
                SelectSpec::one(options),
            )
            .with_description("How do you want to sign in?");
            let outcome = match api
                .request_interaction(request, context.cancel.clone())
                .await
            {
                Ok(outcome) => outcome,
                Err(error) => return CommandOutcome::error(format!("/login: {error}")),
            };
            let Some(selected) = outcome.selected() else {
                return cancelled(&outcome);
            };
            selected.to_string()
        };

        match api.log_in(&provider, &method).await {
            Ok(report) => {
                let model = api
                    .command_snapshot()
                    .model
                    .map(|model| format!(" · model {}", model.display_name));
                CommandOutcome::notice(format!("{}{}", report.summary, model.unwrap_or_default()))
            }
            Err(error) => CommandOutcome::error(format!("/login: {error}")),
        }
    }
}

/// `/logout` — forget a stored credential so the next start signs in again.
pub struct LogoutCommand;

#[async_trait]
impl Command for LogoutCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("logout", "forget a provider credential")
            .with_argument_hint("")
            .with_details(&[
                "Removes the credential `/login` stored for one provider.",
                "A credential that comes from the environment is unaffected: this only clears the file.",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let Some(api) = context.frontend.as_ref() else {
            return CommandOutcome::error("this command needs the frontend interface");
        };
        let providers = api.providers();
        if providers.is_empty() {
            return CommandOutcome::error("no provider is registered");
        }
        let options = providers
            .iter()
            .map(|provider| {
                InteractionOption::new(provider.id.to_string(), provider.display_name.clone())
            })
            .collect::<Vec<_>>();
        let request = InteractionRequest::select_one(
            InteractionOrigin::new("/logout"),
            "Sign out of a provider",
            SelectSpec::one(options),
        )
        .with_description("The stored credential is deleted; the environment is untouched.");
        let outcome = match api
            .request_interaction(request, context.cancel.clone())
            .await
        {
            Ok(outcome) => outcome,
            Err(error) => return CommandOutcome::error(format!("/logout: {error}")),
        };
        let Some(selected) = outcome.selected() else {
            return cancelled(&outcome);
        };
        let provider = ProviderId::new(selected.to_string());
        match api.log_out(&provider).await {
            Ok(()) => CommandOutcome::notice(format!("signed out of {provider}")),
            Err(error) => CommandOutcome::error(format!("/logout: {error}")),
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

/// `/extensions` — list the discovered packages, and approve one.
///
/// The command reads the same discovery the startup path used, so a package that
/// was reported as untrusted at startup is the same package here. Approving
/// compiles it, which is why it is a separate argument rather than something the
/// listing does on its own.
pub struct ExtensionsCommand {
    extensions: Arc<ExtensionRuntime>,
}

#[async_trait]
impl Command for ExtensionsCommand {
    fn descriptor(&self) -> CommandDescriptor {
        CommandDescriptor::new("extensions", "list extensions and approve their sources")
            .with_argument_hint("[trust <id> | forget <id>]")
            .with_details(&[
                "Lists what was discovered in the system and user extension directories.",
                "`trust <id>` approves a user package's current sources so it may be compiled; \
                 editing them asks again.",
                "A package installed by the package manager is trusted already and cannot be approved here.",
            ])
    }

    async fn execute(&self, context: CommandContext) -> CommandOutcome {
        let words = context.args.tokens();
        match words {
            [] => {
                // Reading the roots and hashing sources is file I/O, and one
                // large package must not stall the interface's runtime.
                let extensions = self.extensions.clone();
                let rows = match tokio::task::spawn_blocking(move || {
                    crate::extensions_cmd::rows(&extensions.states())
                })
                .await
                {
                    Ok(rows) => rows,
                    Err(error) => {
                        return CommandOutcome::error(format!("/extensions: {error}"));
                    }
                };
                if rows.is_empty() {
                    return CommandOutcome::notice(
                        "no extension is installed in either directory".to_string(),
                    );
                }
                CommandOutcome::notice(rows.join("\n"))
            }
            [trust, id] if trust == "trust" => {
                // Approving compiles, which is minutes of work: it belongs off
                // the runtime's worker threads.
                let extensions = self.extensions.clone();
                let approved_id = id.clone();
                match tokio::task::spawn_blocking(move || extensions.approve(&approved_id)).await {
                    Ok(Ok(prepared)) => CommandOutcome::notice(format!(
                        "approved `{id}` · built {}",
                        prepared.executable.display()
                    )),
                    Ok(Err(error)) => CommandOutcome::error(format!("/extensions: {error}")),
                    Err(error) => CommandOutcome::error(format!("/extensions: {error}")),
                }
            }
            [forget, id] if forget == "forget" => match self.extensions.forget(id) {
                Ok(()) => CommandOutcome::notice(format!(
                    "forgot the approval for `{id}`; it will not be compiled until it is trusted again"
                )),
                Err(error) => CommandOutcome::error(format!("/extensions: {error}")),
            },
            _ => CommandOutcome::error("usage: /extensions [trust <id> | forget <id>]"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::InteractionKind;

    #[test]
    fn the_commands_are_registered_and_documented() {
        let descriptors = commands(None)
            .iter()
            .map(|command| command.descriptor())
            .collect::<Vec<_>>();
        let names = descriptors
            .iter()
            .map(|descriptor| descriptor.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["model", "mode", "login", "logout"]);
        for descriptor in &descriptors {
            assert!(
                !descriptor.summary.is_empty(),
                "`/{}` has a description",
                descriptor.name
            );
            assert!(
                !descriptor.details.is_empty(),
                "`/{}` explains itself in /help: {:?}",
                descriptor.name,
                descriptor.details
            );
        }
        // Provider knowledge stays out of this layer: the login command names no
        // vendor and no variable, because the provider supplies both.
        let login = descriptors
            .iter()
            .find(|descriptor| descriptor.name == "login")
            .expect("login");
        let text = format!(
            "{}\n{}\n{}",
            login.summary,
            login.details.join("\n"),
            login.argument_hint.clone().unwrap_or_default()
        )
        .to_lowercase();
        for vendor in [
            "command code",
            "commandcode",
            "cmd_api_key",
            "anthropic",
            "openai",
        ] {
            assert!(!text.contains(vendor), "`/login` mentions {vendor}: {text}");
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
