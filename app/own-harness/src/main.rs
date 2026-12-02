//! Composition layer: the only crate that knows both the harness and the
//! extensions. It wires them together; neither extension knows the other, and
//! the harness knows neither of them.

use std::io::Write;
use std::path::PathBuf;

mod designs;
mod instructions;
mod marketplace;
mod skills;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use clap::Parser;
use harness_api::{FrontendApi, ModelId, ThinkingLevel};
use harness_core::{Harness, HarnessBuilder, HarnessConfig};

/// Terminal agent harness with the Command Code provider and TUI extensions.
#[derive(Debug, Parser)]
#[command(name = "own-harness", version, about)]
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

    /// Presentation design: `claude` (marker lines, default) or `cards` (framed blocks).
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

    /// Do not load a `.env` file from the working directory.
    #[arg(long)]
    no_dotenv: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if !args.no_dotenv {
        let _ = dotenvy::dotenv();
    }

    // In TUI mode stdout/stderr belong to the interface, so logs go to a file.
    let log_target = args
        .log_file
        .clone()
        .or_else(|| (!args.no_tui && !args.list_models).then(|| PathBuf::from("own-harness.log")));
    init_tracing(log_target.as_ref(), args.no_tui)?;

    let mut config = HarnessConfig::default();
    if let Some(prompt) = &args.system_prompt {
        config.system_prompt.clone_from(prompt);
    }

    // Instructions are the composition layer's job: the core takes named prompt
    // sections and does no file I/O of its own.
    let working_dir = std::env::current_dir().context("reading the working directory")?;
    let config_dir = instructions::config_dir();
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
        "project" => harness_api::InstallScope::Project(working_dir.clone()),
        "global" => harness_api::InstallScope::Global,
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

    let harness = compose(config, icons, design, instruction_names)
        .await
        .context("the harness could not start")?;

    if args.list_models {
        return list_models(&harness).await;
    }
    select_model(&harness, args.model.as_deref()).await?;

    if args.no_tui {
        let prompt = match args.prompt {
            Some(prompt) => prompt,
            None => read_stdin_prompt()?,
        };
        run_headless(&harness, &prompt).await
    } else {
        run_tui(&harness).await
    }
}

/// Builds a harness with the Provider and Frontend extensions registered.
async fn compose(
    config: HarnessConfig,
    icons: Option<agent_tui::icons::IconPack>,
    design: Option<Arc<dyn agent_tui::design::Design>>,
    instructions: Vec<String>,
) -> Result<Harness> {
    let builder: HarnessBuilder = Harness::builder(config);

    // The provider extension reads its own environment (CMD_API_KEY, CMD_ZDR,
    // CMD_MODELS_URL, CMD_MODEL and the paid-model opt-in).
    let provider = match command_code_provider_no_official::CommandCodeExtension::from_env() {
        Ok(extension) => extension,
        Err(error) => {
            // A provider that cannot be configured is still an extension failure:
            // the harness must come up and report it instead of exiting silently.
            tracing::error!(%error, "Command Code provider is not configured");
            bail!(
                "Command Code provider is not configured: {error}. \
                 Set CMD_API_KEY (and optional CMD_MODEL/CMD_ZDR) or skip it."
            );
        }
    };

    // Tools are extensions too: this one contributes `bash`, and another
    // extension could contribute `web_search` or `ask_user` the same way.
    let tools = tool_bash::BashToolsExtension::from_env();

    let frontend = agent_tui::AgentTui::with_config(agent_tui::TuiConfig {
        icons,
        design,
        instructions,
        ..agent_tui::TuiConfig::default()
    });
    let harness = builder
        .extension(provider)
        .extension(tools)
        .extension(frontend)
        .build()
        .await
        .context("building the harness")?;

    let failed = harness
        .extensions()
        .into_iter()
        .filter(|state| state.stage == harness_api::ExtensionStage::Failed)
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

async fn list_models(harness: &Harness) -> Result<()> {
    let mut models = harness.models().await;
    if models.is_empty() {
        bail!("no provider registered a model");
    }
    models.sort_by_key(|model| model.id.to_string());
    println!(
        "{:<28} {:<34} {:>9}  {:<9} ROUTE",
        "MODEL", "DISPLAY NAME", "CONTEXT", "COST"
    );
    for model in models {
        println!(
            "{:<28} {:<34} {:>9}  {:<9} {}",
            model.id.model,
            model.display_name,
            model.context_window,
            match model.cost_class {
                harness_api::CostClass::VerifiedFree => "free",
                harness_api::CostClass::Priced => "priced",
                harness_api::CostClass::Unknown => "unknown",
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
                "no model is selected: the provider registered none. \
                 Check CMD_MODEL or the catalog."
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
        let harness_api::HarnessEvent::Agent(event) = &envelope.event else {
            continue;
        };
        match event {
            harness_api::AgentEvent::MessageEnd { message } => {
                if let Some(assistant) = message.as_assistant() {
                    answer.push_str(&assistant.text_content());
                    if let Some(error) = &assistant.error_message {
                        eprintln!("error: {error}");
                    }
                }
            }
            harness_api::AgentEvent::AgentEnd { .. } => break,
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
    roots: Vec<harness_api::SkillRoot>,
    working_dir: &std::path::Path,
    config_dir: &std::path::Path,
    scope: &harness_api::InstallScope,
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
async fn list_skills(roots: &[harness_api::SkillRoot]) -> Result<()> {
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

fn init_tracing(file: Option<&PathBuf>, stderr: bool) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("HARNESS_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    match file {
        Some(path) => {
            let file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("opening log file {}", path.display()))?;
            tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(Arc::new(file))
                .init();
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
    Ok(())
}
