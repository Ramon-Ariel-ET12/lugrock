//! Composition layer: the only crate that knows both the harness and the
//! extensions. It wires them together; neither extension knows the other, and
//! the harness knows neither of them.

use std::io::Write;
use std::path::{Path, PathBuf};

mod credentials;
mod designs;
mod extensions_cmd;
mod instructions;
mod interactions;
mod marketplace;
mod session_cli;
mod skills;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use harness_core::{Harness, HarnessBuilder, HarnessConfig};
use harness_sdk::{FrontendApi, ModelId, ThinkingLevel};

/// Terminal agent harness: composes the provider, TUI and guardrails extensions.
#[derive(Debug, Parser)]
#[command(
    name = "own-harness",
    version,
    about = "Provider-agnostic agent harness whose providers are extension packages",
    long_about = None
)]
// The flags are independent switches a CLI is expected to have; a state machine
// would be worse for the caller.
#[allow(clippy::struct_excessive_bools)]
struct Args {
    /// Model to select, as `provider/model` (default: the provider's verified-free model).
    #[arg(long)]
    model: Option<String>,

    /// Thinking level: off, minimal, low, medium, high, xhigh, max.
    #[arg(long, default_value = "off")]
    thinking: String,

    /// Print the available models and exit.
    #[arg(long)]
    list_models: bool,

    /// Run without the terminal interface: send one prompt and print the answer.
    #[arg(long)]
    no_tui: bool,

    /// Prompt used with `--no-tui` (default: read one line from stdin).
    #[arg(long)]
    prompt: Option<String>,

    /// System prompt override.
    #[arg(long)]
    system_prompt: Option<String>,

    /// Write logs to this file instead of stderr (the TUI needs this).
    #[arg(long)]
    log_file: Option<PathBuf>,

    /// Glyph pack: `nerd` (default) or `ascii` for terminals without a patched font.
    #[arg(long, value_name = "PACK")]
    icons: Option<String>,

    /// Presentation design: `cards` (default: a frame for what the model is sent,
    /// a filled band for what it is not) or `claude` (marker lines).
    #[arg(long, value_name = "DESIGN")]
    design: Option<String>,

    /// Do not load `AGENTS.md` instructions into the prompt.
    #[arg(long)]
    no_instructions: bool,

    /// Print the instruction files that apply here and exit.
    #[arg(long)]
    list_instructions: bool,

    /// Do not discover skills.
    #[arg(long)]
    no_skills: bool,

    /// Extra skill directory, searched before the standard ones (repeatable).
    #[arg(long = "skills-dir", value_name = "DIR")]
    skills_dirs: Vec<PathBuf>,

    /// Print the discovered skills and search roots, then exit.
    #[arg(long)]
    list_skills: bool,

    /// Where `/skills <name>` installs: `project` (default) or `global`.
    #[arg(long, value_name = "SCOPE", default_value = "project")]
    skills_scope: String,

    /// Directory sessions are written to.
    ///
    /// Each session is a directory: `<dir>/<id>/session.json` (the whole
    /// transcript and its compaction checkpoint) and `meta.json` (the title and
    /// timestamps a session list reads). Defaults to `<config dir>/sessions`.
    #[arg(long, value_name = "DIR")]
    session_dir: Option<PathBuf>,

    /// Keep the session in memory only: nothing is written to disk.
    #[arg(long)]
    no_session_store: bool,

    /// Do not compact the context automatically when it fills up.
    ///
    /// `/compact` still works: the switch only governs automatic compaction and
    /// overflow recovery.
    #[arg(long)]
    no_compaction: bool,

    /// Compact when the request reaches this share of the model's input limit.
    #[arg(long, value_name = "PERCENT", default_value = "85")]
    compaction_threshold: u8,

    /// Share of the context window kept verbatim as recent messages.
    #[arg(long, value_name = "PERCENT", default_value = "30")]
    compaction_keep: u8,

    /// Read environment variables from this file before anything else.
    ///
    /// The default source is `<config dir>/.env`, the user's own file. The
    /// working directory is never searched: a repository's `.env` is not trusted
    /// input, because it could point the configuration directory, the sandbox
    /// launcher or the shell at files it ships.
    #[arg(long, value_name = "PATH")]
    dotenv: Option<PathBuf>,

    /// Do not read any environment file.
    #[arg(long)]
    no_dotenv: bool,

    /// Security mode for this session: `plan`, `auto`, or a mode file by name.
    /// Overrides the `mode:` setting in the Guardrails configuration.
    #[arg(long, value_name = "MODE")]
    guardrails_mode: Option<String>,

    /// Session id: it names the session's temporary workspace and is forwarded to
    /// providers. Reusing an id resumes the same scratch directory.
    #[arg(long, value_name = "ID")]
    session_id: Option<String>,

    /// Print the stored sessions and exit.
    ///
    /// Reads the same directory the interface writes to (`--session-dir`, or
    /// `<config dir>/sessions`): id, workspace, last activity, message count and
    /// title, newest first. `/resume` shows the same rows in the interface.
    #[arg(long)]
    list_sessions: bool,

    /// Resume a stored session (id or unambiguous prefix) in its own workspace.
    ///
    /// The process moves to the directory the session belongs to before anything
    /// reads the working directory, so instructions, the Guardrails search paths
    /// and the session workspace all follow it. A session another live process
    /// holds, and a session whose directory is gone, are refused rather than
    /// redirected.
    #[arg(long, value_name = "ID")]
    resume: Option<String>,

    /// Interface to open: the id of a registered frontend (for example `agent-tui`).
    ///
    /// Without it the bare positional argument, then `config.toml`, then the only
    /// registered frontend is used. `--no-tui` still means "no interface".
    #[arg(long, value_name = "ID")]
    frontend: Option<String>,

    /// The frontend to open, as a bare argument (`own-harness agent-tui`).
    #[arg(value_name = "FRONTEND")]
    frontend_name: Option<String>,

    /// Print the discovered extensions and their readiness, then exit.
    ///
    /// Reads both roots (the package's `/usr/lib/own-harness/extensions` and the
    /// user's `<config dir>/extensions`). Nothing is compiled: a source package
    /// that has never been built says `not built`, and a user package that was
    /// never approved says `needs trust`.
    #[arg(long)]
    list_extensions: bool,

    /// Extra directory to discover extensions in, after the user's own.
    ///
    /// Both standard roots are still read first, so a package in the
    /// configuration directory wins over one with the same id here. Useful for
    /// developing a package outside the configuration directory; a package found
    /// here is treated as the user's own and needs approval.
    #[arg(long = "extension-dir", value_name = "DIR")]
    extension_dirs: Vec<PathBuf>,

    /// Where compiled extensions are cached (default: `<cache dir>/extensions`).
    #[arg(long, value_name = "DIR")]
    cache_dir: Option<PathBuf>,

    /// Approve a user extension so it may run (compiling it, when it is source).
    ///
    /// Repeatable. This is the same approval `/extensions trust <id>` records: it
    /// binds the package's content hash, so editing the sources asks again. The
    /// approval happens before the listing and before anything is hosted, so
    /// `--trust-extension demo --list-extensions` shows the new state.
    #[arg(long = "trust-extension", value_name = "ID")]
    trust_extensions: Vec<String>,

    /// Refuse to approve anything and do not compile user extensions.
    #[arg(long)]
    no_extensions: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = Args::parse();
    // No environment file is read from the working directory: a checked-out
    // repository can contain one, and it would be able to redirect the config
    // directory, the sandbox launcher and the shell before any of them is used.
    // The file that is read is the user's own, so it may still choose the
    // configuration directory; it is resolved again afterwards.
    load_environment(&args, &instructions::config_dir());
    let config_dir = instructions::config_dir();

    // In TUI mode stdout/stderr belong to the interface, so logs go to a file.
    // A relative path would write into whatever directory the user started the
    // interface from — which may be read-only, or another user's. The log
    // belongs beside the rest of the user's own state.
    let log_target = args.log_file.clone().or_else(|| {
        (!args.no_tui && !args.list_models && !args.list_extensions)
            .then(|| config_dir.join("own-harness.log"))
    });
    init_tracing(log_target.as_ref(), args.no_tui);

    // The extension set is discovered before anything opens, so a package that
    // cannot run is reported as a note rather than surfacing as a missing
    // capability later. Nothing here compiles or executes a package.
    let extensions = if args.no_extensions {
        None
    } else {
        let mut roots = harness_core::Roots::resolve(config_dir.clone());
        if let Some(cache) = &args.cache_dir {
            roots.cache.clone_from(cache);
        }
        let runtime = extensions_cmd::runtime(roots, &args.extension_dirs);
        Some(runtime)
    };
    if let Some(runtime) = &extensions {
        for diagnostic in runtime.diagnostics() {
            if diagnostic.severity >= harness_core::Severity::Warning {
                eprintln!("extensions: {diagnostic}");
            }
        }
        // Approving is explicit and happens where the user asked for it: it
        // compiles the package, which runs its build script.
        for id in &args.trust_extensions {
            match runtime.approve(id) {
                Ok(prepared) => {
                    println!("approved `{id}` · built {}", prepared.executable.display());
                }
                Err(error) => return Err(anyhow::anyhow!("{error}")),
            }
        }
        if args.list_extensions {
            print!("{}", runtime.listing());
            return Ok(());
        }
    } else if args.list_extensions {
        println!("extensions are disabled with --no-extensions");
        return Ok(());
    } else if !args.trust_extensions.is_empty() {
        bail!("`--trust-extension` cannot be used with `--no-extensions`");
    }

    // The interaction consumer lives here, not in the core: `/model` asks
    // through the public contract like any extension would.
    let mut config = HarnessConfig {
        commands: interactions::commands(extensions.clone()),
        ..HarnessConfig::default()
    };
    if let Some(prompt) = &args.system_prompt {
        config.system_prompt.clone_from(prompt);
    }

    // Instructions are the composition layer's job: the core takes named prompt
    // sections and does no file I/O of its own.
    // Sessions are inspectable and resumable without starting a provider: this
    // is the command line view of the picker, and `--resume` must move the
    // process before the working directory is read below.
    let session_store = session_cli::store(args.session_dir.as_deref(), &config_dir);
    if args.list_sessions {
        if args.no_session_store {
            bail!("`--list-sessions` needs the session store, but `--no-session-store` is set");
        }
        print!(
            "{}",
            session_cli::listing(&session_store).map_err(anyhow::Error::msg)?
        );
        return Ok(());
    }
    if let Some(query) = args.resume.clone() {
        if args.no_session_store {
            bail!("`--resume` needs the session store, but `--no-session-store` is set");
        }
        let resolved = session_cli::resolve(&session_store, &query, std::process::id())
            .map_err(anyhow::Error::msg)?;
        std::env::set_current_dir(&resolved.workspace)
            .with_context(|| format!("moving to {}", resolved.workspace.display()))?;
        eprintln!(
            "resumed session `{}` in {}",
            resolved.id,
            resolved.workspace.display()
        );
        args.session_id = Some(resolved.id);
    }
    let working_dir = std::env::current_dir().context("reading the working directory")?;
    let instruction_files = if args.no_instructions {
        Vec::new()
    } else {
        instructions::discover(&working_dir, &config_dir)
    };
    if args.list_instructions {
        println!("config directory: {}", config_dir.display());
        if instruction_files.is_empty() {
            println!("no AGENTS.md applies to {}", working_dir.display());
        }
        for file in &instruction_files {
            let scope = if file.global { "global" } else { "project" };
            let truncated = if file.truncated_bytes > 0 {
                format!(" ({} bytes left out)", file.truncated_bytes)
            } else {
                String::new()
            };
            println!(
                "{scope:<8} {} · {} bytes{truncated}",
                file.path.display(),
                file.content.len()
            );
        }
        return Ok(());
    }
    let instruction_names = instruction_files
        .iter()
        .map(|file| instructions::display_path(&file.path, &working_dir))
        .collect::<Vec<_>>();
    // The provider is what keeps the instructions current across `/reload`:
    // editing AGENTS.md and reloading must not need a restart.
    config.prompt_section_provider = Some(Arc::new(instructions::InstructionSections::new(
        working_dir.clone(),
        config_dir.clone(),
        !args.no_instructions,
    )));
    config.thinking_level = args
        .thinking
        .parse::<ThinkingLevel>()
        .map_err(|()| anyhow::anyhow!("unknown thinking level `{}`", args.thinking))?;

    let icons = match args.icons.as_deref() {
        Some(name) => Some(
            agent_tui::icons::IconPack::from_name(name)
                .with_context(|| format!("unknown icon pack `{name}` (use `nerd` or `ascii`)"))?,
        ),
        None => None,
    };
    let design = match args.design.as_deref() {
        Some(name) => Some(
            agent_tui::design::from_name(name)
                .or_else(|| designs::from_name(name))
                .with_context(|| {
                    let mut names = agent_tui::design::names().to_vec();
                    names.extend(designs::names());
                    format!("unknown design `{name}` (use `{}`)", names.join("` or `"))
                })?,
        ),
        None => None,
    };
    let scope = match args.skills_scope.as_str() {
        "project" => harness_sdk::InstallScope::Project(working_dir.clone()),
        "global" => harness_sdk::InstallScope::Global,
        other => bail!("unknown skills scope `{other}` (use `project` or `global`)"),
    };
    if !args.no_skills {
        let roots = skills::roots(&working_dir, &config_dir, &args.skills_dirs);
        if args.list_skills {
            return list_skills(&roots).await;
        }
        configure_skills(&mut config, roots, &working_dir, &config_dir, &scope);
    } else if args.list_skills {
        println!("skills are disabled with --no-skills");
        return Ok(());
    }

    config.working_dir = Some(working_dir.clone());
    config.config_dir = Some(config_dir.clone());
    config.session_id.clone_from(&args.session_id);
    config.compaction = harness_sdk::CompactionConfig {
        enabled: !args.no_compaction,
        threshold_percent: args.compaction_threshold,
        keep_recent_percent: args.compaction_keep,
        ..harness_sdk::CompactionConfig::default()
    }
    .sanitized();
    config.session_dir = if args.no_session_store {
        None
    } else {
        Some(
            args.session_dir
                .clone()
                .unwrap_or_else(|| config_dir.join("sessions")),
        )
    };
    tracing::info!(
        dir = ?config.session_dir,
        enabled = config.compaction.enabled,
        threshold = config.compaction.threshold_percent,
        "context compaction"
    );
    let guardrails = guardrails_extension(&args, &working_dir, &config_dir);
    let credentials = Arc::new(credentials::FileCredentialStore::open(&config_dir));
    tracing::debug!(path = %credentials.path().display(), "provider credentials");
    // Which interface a bare invocation opens. The setting lives in
    // `<config dir>/config.toml`; the flags override it, so a shell alias can
    // choose a different one without editing the file for every other terminal.
    let frontend = if args.no_tui {
        None
    } else {
        let settings =
            harness_core::config::SettingsStore::open(&config_dir).unwrap_or_else(|error| {
                eprintln!("settings: {error}; using the defaults");
                harness_core::config::SettingsStore::memory()
            });
        let available = vec![frontend_id().to_string()];
        Some(
            harness_core::config::resolve_frontend(
                args.frontend.as_deref(),
                args.frontend_name.as_deref(),
                settings.settings().frontend.as_deref(),
                &available,
            )
            .map_err(anyhow::Error::msg)?,
        )
    };
    tracing::info!(frontend = ?frontend, "interface selected");
    let harness = compose(
        config,
        Composition {
            interface: Interface {
                icons,
                design,
                instructions: instruction_names,
                frontend: frontend.clone(),
            },
            guardrails,
            credentials,
            extensions: extensions.clone(),
            config_dir: config_dir.clone(),
        },
    )
    .await
    .context("the harness could not start")?;

    if args.list_models {
        return list_models(&harness).await;
    }
    // A pinned model is validated at once, but "no model yet" is not an error
    // before the interface runs: signing in with `/login` is what produces the
    // first one, and the interface has to open for that to be possible.
    if let Some(requested) = args.model.as_deref() {
        select_model(&harness, Some(requested)).await?;
    }

    if args.no_tui {
        if harness.snapshot().model.is_none() {
            bail!(
                "no model is selected: no provider offers one. \
                 Run the interface and use /login to sign in, then /model to choose."
            );
        }
        let prompt = match args.prompt {
            Some(prompt) => prompt,
            None => read_stdin_prompt()?,
        };
        run_headless(&harness, &prompt).await
    } else {
        run_tui(&harness).await
    }
}

/// What the interface is given: the shipped frontend and its presentation.
struct Interface {
    icons: Option<agent_tui::icons::IconPack>,
    design: Option<Arc<dyn agent_tui::design::Design>>,
    instructions: Vec<String>,
    frontend: Option<String>,
}

/// Everything the composition needs that is not the agent's own configuration.
///
/// One struct rather than nine parameters: the pieces belong together, and a new
/// one is a field instead of a positional argument at a call site that is easy to
/// get wrong.
struct Composition {
    interface: Interface,
    guardrails: Arc<guardrails::GuardrailsExtension>,
    credentials: Arc<dyn harness_sdk::CredentialStore>,
    extensions: Option<Arc<harness_core::extensions::ExtensionRuntime>>,
    config_dir: PathBuf,
}

/// Builds a harness with the Provider, tools, Guardrails and Frontend
/// extensions registered.
async fn compose(mut config: HarnessConfig, composition: Composition) -> Result<Harness> {
    let Composition {
        interface,
        guardrails,
        credentials,
        extensions,
        config_dir,
    } = composition;
    let Interface {
        icons,
        design,
        instructions,
        frontend,
    } = interface;
    let config_dir = config_dir.as_path();
    // Every tool result passes through redaction when the policy enables it: a
    // secret the static analysis did not predict still must not reach the model.
    config.hooks.after_tool_call = Some(guardrails.redaction_hook());
    // This binary ships a security policy, so a policy that failed to load must
    // refuse tool calls instead of leaving the harness unguarded.
    config.require_tool_policy = true;
    // Credentials survive a restart, and a login at run time lands here.
    config.credential_store = Some(credentials);
    let builder: HarnessBuilder = Harness::builder(config);

    // Provider packages run out of process. The host extension rediscovers the
    // roots on every initialize, so `/reload` picks up a package that was
    // installed or edited while the application was running. A checkout with no
    // package installed gets the bundled provider — the same code, linked in
    // this time — through the same host, so a bare `cargo run` behaves as
    // before. `--no-extensions` registers the bundled provider directly.
    let fallback: Option<Arc<dyn harness_sdk::HarnessExtension>> =
        match command_code_provider_no_official::CommandCodeExtension::from_env() {
            Ok(extension) => Some(extension),
            Err(error) => {
                tracing::error!(%error, "the bundled provider is not configured");
                eprintln!(
                    "the bundled provider did not configure itself ({error}); \
                     the interface still opens"
                );
                None
            }
        };
    let provider_host = extensions.as_ref().map(|runtime| {
        Arc::new(harness_core::ProviderHost::new(
            runtime.clone(),
            config_dir.to_path_buf(),
            fallback.clone(),
        ))
    });
    let provider_extension: Option<Arc<dyn harness_sdk::HarnessExtension>> = match &provider_host {
        Some(host) => Some(host.clone()),
        None => fallback,
    };

    // The `bash` tool comes from the guardrails extension: the component that
    // decides whether a command may run is the component that runs it.
    let frontend = frontend.as_deref().map(|id| {
        debug_assert_eq!(id, frontend_id());
        agent_tui::AgentTui::with_config(agent_tui::TuiConfig {
            icons,
            design,
            instructions,
            ..agent_tui::TuiConfig::default()
        })
    });
    let guardrails_policy = guardrails.clone();
    let mut builder = builder;
    if let Some(provider) = provider_extension {
        builder = builder.extension(provider);
    }
    let builder = match frontend {
        Some(frontend) => builder.extension(frontend),
        None => builder,
    };
    let harness = builder
        .extension(guardrails)
        .build()
        .await
        .context("building the harness")?;

    for error in provider_host
        .as_ref()
        .map(|host| host.errors())
        .unwrap_or_default()
    {
        eprintln!("provider packages: {error}");
    }

    // The mode and the kernel boundary are reported before the interface starts:
    // "an empty permission layer" must never be silent.
    let report = guardrails_policy.guardrails().report();
    if let Some(error) = &report.error {
        eprintln!("guardrails is refusing every tool call: {error}");
    }
    if let Some(mode) = &report.mode {
        eprintln!(
            "guardrails: mode {} · sandbox {}",
            mode.name, report.sandbox
        );
    }

    let failed = harness
        .extensions()
        .into_iter()
        .filter(|state| state.stage == harness_sdk::ExtensionStage::Failed)
        .collect::<Vec<_>>();
    for extension in &failed {
        eprintln!(
            "extension `{}` failed to initialize: {}",
            extension.name,
            extension.error.as_deref().unwrap_or("unknown error")
        );
    }
    if !harness.extensions().is_empty() && failed.len() == harness.extensions().len() {
        bail!("every extension failed to initialize");
    }
    Ok(harness)
}

/// The id the shipped terminal frontend registers under.
///
/// Once a frontend can be an extension package, this list comes from discovery
/// instead; until then the composition is the only place that knows it, and the
/// selection above still validates against a list rather than a hard-coded
/// branch.
fn frontend_id() -> &'static str {
    "agent-tui"
}

/// Builds the Guardrails extension from the command line and the harness layout.
fn guardrails_extension(
    args: &Args,
    working_dir: &std::path::Path,
    config_dir: &std::path::Path,
) -> Arc<guardrails::GuardrailsExtension> {
    guardrails::GuardrailsExtension::new(guardrails::GuardrailsSettings {
        search: guardrails::SearchPaths {
            config_dir: config_dir.to_path_buf(),
            working_dir: working_dir.to_path_buf(),
        },
        mode: args.guardrails_mode.clone(),
        home: std::env::var_os("HOME").map(PathBuf::from),
    })
}

async fn list_models(harness: &Harness) -> Result<()> {
    let mut models = harness.models().await;
    if models.is_empty() {
        bail!(
            "no provider offers a model. \
             Open the interface and run /login to sign in to one."
        );
    }
    models.sort_by_key(|model| model.id.to_string());
    // The full provider-scoped id, because that is exactly what `--model` takes
    // (a bare `stealth/glyph-cluster:free` would parse the wrong provider).
    println!(
        "{:<44} {:<30} {:>9}  {:<9} ROUTE",
        "MODEL (for --model)", "DISPLAY NAME", "CONTEXT", "COST"
    );
    for model in models {
        println!(
            "{:<44} {:<30} {:>9}  {:<9} {}",
            model.id.to_string(),
            model.display_name,
            model.context_window,
            match model.cost_class {
                harness_sdk::CostClass::VerifiedFree => "free",
                harness_sdk::CostClass::Priced => "priced",
                harness_sdk::CostClass::Unknown => "unknown",
            },
            model.api_format
        );
    }
    Ok(())
}

async fn select_model(harness: &Harness, requested: Option<&str>) -> Result<()> {
    let Some(requested) = requested else {
        if harness.snapshot().model.is_none() {
            bail!(
                "no model is selected: no provider offers one. \
                 Open the interface and run /login to sign in, then /model to choose."
            );
        }
        return Ok(());
    };
    let id = ModelId::parse(requested)
        .with_context(|| format!("`{requested}` is not a `provider/model` id"))?;
    let model = harness
        .handle()
        .set_model(id)
        .await
        .with_context(|| format!("selecting `{requested}`"))?;
    tracing::info!(model = %model.id, "model selected from the command line");
    Ok(())
}

async fn run_tui(harness: &Harness) -> Result<()> {
    let result = harness.run().await;
    harness.shutdown().await;
    result.context("the terminal interface failed")?;
    Ok(())
}

async fn run_headless(harness: &Harness, prompt: &str) -> Result<()> {
    let handle = harness.handle();
    let mut subscription = handle.subscribe();
    handle.prompt(prompt.to_string()).await?;

    let mut answer = String::new();
    while let Some(envelope) = subscription.recv().await {
        let harness_sdk::HarnessEvent::Agent(event) = &envelope.event else {
            continue;
        };
        match event {
            harness_sdk::AgentEvent::MessageEnd { message } => {
                if let Some(assistant) = message.as_assistant() {
                    answer.push_str(&assistant.text_content());
                    if let Some(error) = &assistant.error_message {
                        eprintln!("error: {error}");
                    }
                }
            }
            harness_sdk::AgentEvent::AgentEnd { .. } => break,
            _ => {}
        }
    }
    handle.wait_for_idle().await;
    harness.shutdown().await;

    let snapshot = handle.snapshot();
    println!("{answer}");
    println!(
        "\nprovider={} model={} status={:?}",
        snapshot
            .model
            .as_ref()
            .map_or_else(|| "none".to_string(), |model| model.id.provider.to_string()),
        snapshot
            .model
            .as_ref()
            .map_or_else(|| "none".to_string(), |model| model.id.model.clone()),
        snapshot.status
    );
    println!(
        "input={} output={} cache_read={} cache_write={:?} total={} cost={:?} context={:?}",
        snapshot.usage.input,
        snapshot.usage.output,
        snapshot.usage.cache_read,
        snapshot.usage.cache_write,
        snapshot.usage.total_tokens,
        snapshot.usage.cost.map(|cost| cost.total),
        snapshot.context.percent
    );
    if let Some(error) = snapshot.error_message {
        bail!("run failed: {error}");
    }
    Ok(())
}

/// Registers skill discovery and the marketplace with the harness configuration.
fn configure_skills(
    config: &mut HarnessConfig,
    roots: Vec<harness_sdk::SkillRoot>,
    working_dir: &std::path::Path,
    config_dir: &std::path::Path,
    scope: &harness_sdk::InstallScope,
) {
    tracing::info!(
        roots = ?roots.iter().map(|root| root.path.display().to_string()).collect::<Vec<_>>(),
        "skill roots"
    );
    config.skill_roots = roots;
    config.skills_scope = Some(scope.clone());
    config.export_dir = Some(config_dir.join("exports"));
    tracing::info!(scope = %scope.label(), "skills marketplace");
    let marketplace = marketplace::SkillsSh::new(working_dir);
    config.marketplace = Some(Arc::new(marketplace));
}

/// Prints every discovered skill and the directories that were searched.
async fn list_skills(roots: &[harness_sdk::SkillRoot]) -> Result<()> {
    let bus = Arc::new(harness_core::EventBus::new(16));
    let runtime = harness_core::SkillRuntime::new(
        roots.to_vec(),
        Vec::new(),
        harness_core::SkillConfig::default(),
        bus,
    );
    runtime.discover().await;
    println!("skill roots:");
    for info in skills::describe(roots) {
        let state = if info.exists { "" } else { " (missing)" };
        println!("  {:<8} {}{state}", info.source, info.path.display());
    }
    let discovered = runtime.list();
    if discovered.is_empty() {
        println!("\nno skills found");
    } else {
        println!("\n{} skill(s):", discovered.len());
    }
    for skill in &discovered {
        let active = if skill.active { "*" } else { " " };
        println!(
            "{active} {:<24} {:<9} {}",
            skill.name.as_str(),
            skill.source.label(),
            skill.description.lines().next().unwrap_or("")
        );
        if let Some(root) = &skill.root {
            println!(
                "    {} · {}{}",
                root.display(),
                skill.resources.summary(),
                if skill.allowed_tools.is_empty() {
                    String::new()
                } else {
                    format!(" · tools: {}", skill.allowed_tools.join(", "))
                }
            );
        }
    }
    let diagnostics = runtime.diagnostics();
    if !diagnostics.is_empty() {
        println!("\ndiagnostics:");
        for diagnostic in diagnostics {
            println!("  {diagnostic}");
        }
    }
    Ok(())
}

fn read_stdin_prompt() -> Result<String> {
    eprint!("prompt> ");
    std::io::stderr().flush().ok();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let line = line.trim().to_string();
    if line.is_empty() {
        bail!("empty prompt");
    }
    Ok(line)
}

/// Reads the one environment file the user asked for.
///
/// Only two sources exist: an explicit `--dotenv PATH`, or the user's own
/// `<config dir>/.env`. Neither is searched for in the working directory or its
/// parents — `dotenvy::dotenv()` walks up from the cwd, which lets a repository
/// configure the security stack it is about to run under.
fn load_environment(args: &Args, config_dir: &Path) {
    if args.no_dotenv {
        return;
    }
    let path = args
        .dotenv
        .clone()
        .unwrap_or_else(|| config_dir.join(".env"));
    match dotenvy::from_path(&path) {
        Ok(()) => {}
        // A missing default is normal: most installs have no environment file.
        Err(dotenvy::Error::Io(error))
            if error.kind() == std::io::ErrorKind::NotFound && args.dotenv.is_none() => {}
        Err(error) => eprintln!("own-harness: could not read {}: {error}", path.display()),
    }
}

/// Installs the subscriber.
///
/// A log file that cannot be opened is reported once and logging is dropped:
/// starting the interface without a log is better than not starting it, and a
/// read-only working directory must not be fatal.
fn init_tracing(file: Option<&PathBuf>, stderr: bool) {
    let filter = tracing_subscriber::EnvFilter::try_from_env("HARNESS_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    match file {
        Some(path) => {
            let opened = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .map_or_else(|| Ok(()), std::fs::create_dir_all)
                .and_then(|()| {
                    std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(path)
                });
            match opened {
                Ok(file) => {
                    tracing_subscriber::fmt()
                        .with_env_filter(filter)
                        .with_ansi(false)
                        .with_writer(Arc::new(file))
                        .init();
                }
                Err(error) => {
                    eprintln!(
                        "own-harness: could not write {}: {error}; continuing without a log file",
                        path.display()
                    );
                    tracing_subscriber::fmt()
                        .with_env_filter(filter)
                        .with_writer(std::io::sink)
                        .init();
                }
            }
        }
        None if stderr => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::stderr)
                .init();
        }
        None => {
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(std::io::sink)
                .init();
        }
    }
}
