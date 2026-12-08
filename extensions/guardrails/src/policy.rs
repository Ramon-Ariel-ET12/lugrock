//! The Guardrails policy: modes, rules, the sensitive floor and the sandbox.
//!
//! [`Guardrails`] is both the extension's state and the [`ToolPolicy`] the runtime
//! consults for every tool call. Evaluation is synchronous and pure with respect
//! to the request: it reads the active mode, the user rules and the execution
//! context, analyzes the command, and returns a decision. Only session grants
//! change state, and they are recorded through the `authorized` callback.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use async_trait::async_trait;
use harness_sdk::{
    ExecutionContext, PolicyAsk, PolicyDecision, PolicyDeny, ToolPolicy, ToolRequest,
};
use serde_json::Value;

use crate::bash::ShellAnalyzer;
use crate::config::{Config, SearchPaths, selected_mode};
use crate::modes::{Mode, ModeSet};
use crate::paths;
use crate::rules::{Decision as RuleDecision, Effect, Finding, Verdict};
use crate::sandbox::Sandbox;

/// Id of the policy, used as the interaction origin and in events.
pub const POLICY_ID: &str = "guardrails";

/// Longest command the analyzer accepts. A command longer than this cannot be
/// reviewed by a human either, so it is refused rather than truncated.
pub const MAX_COMMAND_CHARS: usize = 10_000;

/// Construction settings from the composition layer.
#[derive(Debug, Clone)]
pub struct GuardrailsSettings {
    /// Where the configuration and mode files live.
    pub search: SearchPaths,
    /// Mode selected on the command line; it wins over the configuration.
    pub mode: Option<String>,
    /// Home directory for `~` expansion.
    pub home: Option<PathBuf>,
}

/// A snapshot for `/guardrails`, taken under the lock.
#[derive(Debug, Clone)]
pub struct Report {
    /// Active mode, when one is selected.
    pub mode: Option<Mode>,
    /// Every available mode.
    pub modes: Vec<Mode>,
    /// The merged configuration.
    pub config: Config,
    /// Sandbox status line.
    pub sandbox: String,
    /// Last execution context seen, when a tool call has been evaluated.
    pub context: Option<ExecutionContext>,
    /// Number of session grants.
    pub grants: usize,
    /// A fatal configuration or mode problem, when there is one.
    pub error: Option<String>,
}

/// The extension state and the policy.
pub struct Guardrails {
    settings: GuardrailsSettings,
    state: RwLock<State>,
}

impl std::fmt::Debug for Guardrails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f.debug_struct("Guardrails")
            .field("mode", &state.active)
            .field("modes", &state.modes.modes.len())
            .field("rules", &state.config.rules.rules.len())
            .field("sandbox", &state.sandbox.status())
            .finish_non_exhaustive()
    }
}

struct State {
    config: Config,
    modes: ModeSet,
    active: String,
    grants: BTreeSet<String>,
    context: Option<ExecutionContext>,
    sandbox: Sandbox,
    fatal: Option<String>,
    mode_error: Option<String>,
}

impl State {
    fn error(&self) -> Option<&str> {
        self.fatal.as_deref().or(self.mode_error.as_deref())
    }

    fn mode(&self) -> Option<&Mode> {
        self.modes.get(&self.active)
    }
}

impl Guardrails {
    /// Loads the configuration and modes, and probes the sandbox once.
    #[must_use]
    pub fn load(settings: GuardrailsSettings) -> Self {
        let guardrails = Self {
            settings,
            state: RwLock::new(State {
                config: Config::default(),
                modes: ModeSet::builtins(),
                active: "auto".to_string(),
                grants: BTreeSet::new(),
                context: None,
                sandbox: Sandbox::load(&crate::config::SandboxSettings::default()),
                fatal: None,
                mode_error: None,
            }),
        };
        guardrails.reload();
        guardrails
    }

    /// Re-reads every configuration and mode file. Session grants are dropped:
    /// a reload can change what they meant.
    pub fn reload(&self) {
        let mut modes = ModeSet::builtins();
        let config = Config::load(&self.settings.search, &mut modes);
        let fatal = config.fatal.clone();
        let mut mode_error = None;
        let mut active = match selected_mode(&config, &modes) {
            Ok(name) => name,
            Err(error) => {
                mode_error = Some(error.to_string());
                "auto".to_string()
            }
        };
        if let Some(requested) = &self.settings.mode {
            if modes.get(requested).is_some() {
                active.clone_from(requested);
                mode_error = None;
            } else {
                mode_error = Some(format!(
                    "unknown mode `{requested}` from the command line (available: {})",
                    modes.names()
                ));
            }
        }
        let sandbox = Sandbox::load(&config.sandbox);
        if config.mode.is_none() && self.settings.mode.is_none() {
            tracing::info!(mode = %active, "guardrails uses the default mode");
        }
        tracing::info!(
            mode = %active,
            rules = config.rules.rules.len(),
            modes = modes.modes.len(),
            sandbox = %sandbox.status(),
            fatal = fatal.as_deref().unwrap_or("none"),
            mode_error = mode_error.as_deref().unwrap_or("none"),
            "guardrails loaded"
        );
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let context = state.context.clone();
        *state = State {
            config,
            modes,
            active,
            grants: BTreeSet::new(),
            context,
            sandbox,
            fatal,
            mode_error,
        };
    }

    /// Switches the active mode at run time (not persisted).
    pub fn switch_mode(&self, name: &str) -> Result<(), String> {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.modes.modes.contains_key(name) {
            return Err(format!(
                "unknown mode `{name}` (available: {})",
                state.modes.names()
            ));
        }
        state.active = name.to_string();
        state.mode_error = None;
        state.grants.clear();
        Ok(())
    }

    /// The active mode name.
    #[must_use]
    pub fn mode_name(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .clone()
    }

    /// A snapshot for a frontend command.
    #[must_use]
    pub fn report(&self) -> Report {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Report {
            mode: state.mode().cloned(),
            modes: state.modes.list().into_iter().cloned().collect(),
            config: state.config.clone(),
            sandbox: state.sandbox.status(),
            context: state.context.clone(),
            grants: state.grants.len(),
            error: state.error().map(str::to_string),
        }
    }

    /// True when output redaction is enabled by the current configuration.
    #[must_use]
    pub fn redaction_enabled(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .config
            .redact
    }

    /// Explains what Guardrails would decide for a command, without executing it.
    #[must_use]
    pub fn explain(&self, command: &str) -> String {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let context = state.context.clone().unwrap_or_else(|| {
            ExecutionContext::new(
                "explain",
                &self.settings.search.working_dir,
                &self.settings.search.working_dir,
            )
        });
        let request = ToolRequest::new("bash", serde_json::json!({"command": command}));
        let decision = decide(&self.settings, &state, &request, &context);
        let analysis =
            ShellAnalyzer::new(self.settings.home.clone()).analyze(command, &context.working_dir);
        let mut lines = analysis.describe();
        if let Some(error) = analysis.parse_error {
            lines.push(format!("parse error: {error}"));
        }
        let verdict = match decision {
            PolicyDecision::Allow => "allow".to_string(),
            PolicyDecision::Ask(ask) => {
                lines.extend(ask.details.iter().cloned());
                format!("ask: {}", ask.reason)
            }
            PolicyDecision::Deny(deny) => format!("deny [{}]: {}", deny.rule, deny.reason),
        };
        let mut out = format!("mode {} · {verdict}", state.active);
        for line in lines {
            out.push_str("\n  ");
            out.push_str(&line);
        }
        out
    }

    fn evaluation_context(&self, context: &ExecutionContext) {
        let mut state = self
            .state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.context.as_ref() != Some(context) {
            state.context = Some(context.clone());
        }
    }
}

#[async_trait]
impl ToolPolicy for Guardrails {
    fn id(&self) -> &str {
        POLICY_ID
    }

    fn summary(&self) -> String {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(error) = state.error() {
            return format!("unusable: {error}");
        }
        format!(
            "mode {} · {} rule(s) · sandbox {}",
            state.active,
            state.config.rules.rules.len(),
            state.sandbox.status()
        )
    }

    async fn evaluate(&self, request: &ToolRequest, context: &ExecutionContext) -> PolicyDecision {
        self.evaluation_context(context);
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        decide(&self.settings, &state, request, context)
    }

    fn sandbox(
        &self,
        request: &ToolRequest,
        context: &ExecutionContext,
    ) -> Option<harness_sdk::SandboxSpec> {
        let state = self
            .state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.error().is_some() {
            return None;
        }
        let deny_network = state
            .mode()
            .is_none_or(|mode| mode.effects.network == RuleDecision::Deny);
        let approved = approved_outside_writes(self, &state, request, context);
        let spec = state.sandbox.spec(context, deny_network, &approved);
        if request.tool != "bash" && spec.is_none() {
            return None;
        }
        spec
    }

    fn authorized(&self, request: &ToolRequest, for_session: bool) {
        if !for_session {
            return;
        }
        if let Some(key) = remember_key(request) {
            let mut state = self
                .state
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.grants.insert(key);
        }
    }
}

/// The synchronous core of every decision.
fn decide(
    settings: &GuardrailsSettings,
    state: &State,
    request: &ToolRequest,
    context: &ExecutionContext,
) -> PolicyDecision {
    if let Some(error) = state.error() {
        return PolicyDecision::deny(
            "configuration",
            format!(
                "Guardrails is not usable: {error}. Every tool call is refused until it is fixed"
            ),
        );
    }
    let Some(mode) = state.mode() else {
        return PolicyDecision::deny("configuration", "no security mode is selected");
    };
    if state.sandbox.is_required_but_unavailable() {
        return PolicyDecision::deny(
            "sandbox.required",
            format!(
                "the configuration requires an OS-level sandbox but none is available ({}); \
                 the call is refused rather than run unconfined",
                state.sandbox.status()
            ),
        );
    }
    let mut verdict = Verdict::default();
    state.config.rules.decide_tool(&request.tool, &mut verdict);

    if request.tool == "bash" {
        let Some(command) = request.argument("command") else {
            return PolicyDecision::deny("bash", "the `command` argument is missing");
        };
        if command.chars().count() > MAX_COMMAND_CHARS {
            return PolicyDecision::deny(
                "unparseable",
                format!(
                    "the command is longer than {MAX_COMMAND_CHARS} characters and cannot be reviewed"
                ),
            );
        }
        let analyzer = ShellAnalyzer::new(settings.home.clone());
        let analysis = analyzer.analyze(command, &context.working_dir);
        if let Some(error) = &analysis.parse_error {
            record_mode(
                &mut verdict,
                mode.effects.unparseable,
                "unparseable",
                format!("the command is not valid shell: {error}"),
            );
        } else {
            for component in &analysis.commands {
                state
                    .config
                    .rules
                    .decide_command("bash", &component.argv, &mut verdict);
            }
            for effect in &analysis.effects {
                apply_effect(
                    state,
                    mode,
                    effect,
                    context,
                    settings.home.as_deref(),
                    &mut verdict,
                );
            }
            if analysis.commands.is_empty() && analysis.effects.is_empty() {
                // An empty or comment-only command has no effect; the tool rejects
                // it on its own terms.
                return PolicyDecision::Allow;
            }
        }
    } else {
        let decision = mode.decision_for_tool(&request.tool);
        record_mode(
            &mut verdict,
            decision,
            format!("tool.{}", request.tool),
            format!(
                "the mode `{}` sets `{}` for the `{}` tool, which has no analyzer",
                mode.name, decision, request.tool
            ),
        );
    }

    match verdict.decision() {
        RuleDecision::Allow => PolicyDecision::Allow,
        RuleDecision::Deny => {
            let finding = verdict
                .deny
                .clone()
                .unwrap_or_else(|| Finding::new(RuleDecision::Deny, "policy", "denied"));
            PolicyDecision::Deny(PolicyDeny::new(finding.rule, finding.detail))
        }
        RuleDecision::Ask => {
            let key = remember_key(request);
            if let Some(key) = &key
                && state.grants.contains(key)
            {
                return PolicyDecision::Allow;
            }
            let finding = verdict
                .ask
                .clone()
                .unwrap_or_else(|| Finding::new(RuleDecision::Ask, "policy", "approval required"));
            let mut ask = PolicyAsk::new(finding.detail);
            ask.details.push(format!(
                "mode `{}`: {}",
                mode.name,
                if mode.description.is_empty() {
                    "no description"
                } else {
                    &mode.description
                }
            ));
            if let Some(command) = request.argument("command") {
                ask.details.push(format!("$ {}", truncate(command, 400)));
            }
            let sandbox = state.sandbox.status();
            ask.details.push(format!("sandbox: {sandbox}"));
            if let Some(key) = key {
                ask = ask.rememberable(key);
            }
            PolicyDecision::Ask(ask)
        }
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let head: String = text.chars().take(limit).collect();
    format!("{head}…")
}

/// Records a mode decision, except an `allow`: a mode that allows something
/// imposes nothing, so it must not count as an allow rule that lifts an `ask`.
fn record_mode(
    verdict: &mut Verdict,
    decision: RuleDecision,
    rule: impl Into<String>,
    detail: impl Into<String>,
) {
    if decision == RuleDecision::Allow {
        return;
    }
    verdict.record(Finding::new(decision, rule, detail));
}

fn apply_effect(
    state: &State,
    mode: &Mode,
    effect: &Effect,
    context: &ExecutionContext,
    home: Option<&Path>,
    verdict: &mut Verdict,
) {
    match effect {
        Effect::Read(path) => {
            apply_path(state, mode, path, PathAction::Read, context, verdict);
        }
        Effect::Write {
            path,
            delete,
            recursive,
        } => {
            if paths::is_benign_device(path) {
                return;
            }
            if *delete && is_critical_delete(path, *recursive, context, home) {
                verdict.record(Finding::new(
                    RuleDecision::Deny,
                    "delete.critical",
                    format!(
                        "`{}` is the root of a tree the harness must never delete",
                        path.display()
                    ),
                ));
                return;
            }
            let action = if *delete {
                PathAction::Delete {
                    recursive: *recursive,
                }
            } else {
                PathAction::Write
            };
            apply_path(state, mode, path, action, context, verdict);
        }
        Effect::Network { what } => record_mode(
            verdict,
            mode.effects.network,
            "network",
            format!("{what} reaches the network"),
        ),
        Effect::Code { what } => record_mode(
            verdict,
            mode.effects.code,
            "code",
            format!("{what} executes code"),
        ),
        Effect::Unknown { what } => record_mode(
            verdict,
            mode.effects.unknown,
            "unknown",
            format!("the command is not fully understood: {what}"),
        ),
        Effect::Unparseable { what } => record_mode(
            verdict,
            mode.effects.unparseable,
            "unparseable",
            format!("the command could not be parsed: {what}"),
        ),
        Effect::Environment { what } => record_mode(
            verdict,
            mode.effects.environment,
            "environment",
            format!("{what} prints the process environment"),
        ),
        Effect::Privilege { what } => verdict.record(Finding::new(
            RuleDecision::Deny,
            "privilege",
            format!("{what} raises privilege; Guardrails always refuses that"),
        )),
    }
}

#[derive(Debug, Clone, Copy)]
enum PathAction {
    Read,
    Write,
    Delete { recursive: bool },
}

fn apply_path(
    state: &State,
    mode: &Mode,
    path: &Path,
    action: PathAction,
    context: &ExecutionContext,
    verdict: &mut Verdict,
) {
    // The fixed floor: no rule, mode, approval or grant can lift it.
    if let Some(label) = paths::sensitivity(
        path,
        &state.config.sensitive_extra,
        &state.config.sensitive_allow,
    ) {
        verdict.record(Finding::new(
            RuleDecision::Deny,
            "sensitive",
            format!("{} is protected: {label}", path.display()),
        ));
        return;
    }
    if !matches!(action, PathAction::Delete { .. })
        && let Some(kind) = paths::sniff_secret(path)
    {
        verdict.record(Finding::new(
            RuleDecision::Deny,
            "sensitive.content",
            format!("{} looks like it holds a secret: {kind}", path.display()),
        ));
        return;
    }

    state.config.rules.decide_path("bash", path, verdict);

    let location = paths::location(path, &context.working_dir, &context.scratch_dir);
    let (decision, rule, verb) = match (action, location) {
        (PathAction::Read, _) => (mode.effects.read, "read", "reads"),
        (PathAction::Write, paths::Location::Workspace) => {
            (mode.effects.write_workspace, "write.workspace", "writes")
        }
        (PathAction::Write, paths::Location::Scratch) => {
            (mode.effects.write_scratch, "write.scratch", "writes")
        }
        (PathAction::Write, paths::Location::System) => {
            (RuleDecision::Deny, "write.system", "writes")
        }
        (PathAction::Write, paths::Location::Outside) => {
            (mode.effects.write_outside, "write.outside", "writes")
        }
        (PathAction::Delete { recursive }, paths::Location::Workspace) => (
            mode.effects.delete_workspace,
            "delete.workspace",
            if recursive {
                "recursively deletes"
            } else {
                "deletes"
            },
        ),
        (PathAction::Delete { recursive }, paths::Location::Scratch) => (
            mode.effects.write_scratch,
            "delete.scratch",
            if recursive {
                "recursively deletes"
            } else {
                "deletes"
            },
        ),
        (PathAction::Delete { recursive }, paths::Location::System) => (
            RuleDecision::Deny,
            "delete.system",
            if recursive {
                "recursively deletes"
            } else {
                "deletes"
            },
        ),
        (PathAction::Delete { recursive }, paths::Location::Outside) => (
            mode.effects.delete_outside,
            "delete.outside",
            if recursive {
                "recursively deletes"
            } else {
                "deletes"
            },
        ),
    };
    record_mode(
        verdict,
        decision,
        rule,
        format!("{} {verb} {}", mode.name, path.display()),
    );
}

/// Deletes that destroy more than the request can mean.
fn is_critical_delete(
    path: &Path,
    recursive: bool,
    context: &ExecutionContext,
    home: Option<&Path>,
) -> bool {
    let _ = recursive;
    if path == Path::new("/") || path == Path::new("/home") || path == Path::new("/root") {
        return true;
    }
    if path == Path::new("/tmp") || path == Path::new("/usr") || path == Path::new("/etc") {
        return true;
    }
    if home.is_some_and(|home| home == path) {
        return true;
    }
    if path == context.working_dir {
        return true;
    }
    // Deleting an ancestor of the workspace deletes the workspace.
    context.working_dir.starts_with(path)
}

/// Directories an approved call may write, because the user just authorized a
/// write outside the workspace.
///
/// Only the parent directory of a path the analyzer saw being written is granted,
/// and only for this one call: the kernel boundary follows the decision instead
/// of contradicting it.
fn approved_outside_writes(
    guardrails: &Guardrails,
    state: &State,
    request: &ToolRequest,
    context: &ExecutionContext,
) -> Vec<PathBuf> {
    if request.tool != "bash" {
        return Vec::new();
    }
    let Some(command) = request.argument("command") else {
        return Vec::new();
    };
    let analysis =
        ShellAnalyzer::new(guardrails.settings.home.clone()).analyze(command, &context.working_dir);
    let mut roots: Vec<PathBuf> = Vec::new();
    for effect in &analysis.effects {
        let Effect::Write { path, .. } = effect else {
            continue;
        };
        if paths::location(path, &context.working_dir, &context.scratch_dir)
            != paths::Location::Outside
        {
            continue;
        }
        if paths::is_system(path)
            || paths::sensitivity(
                path,
                &state.config.sensitive_extra,
                &state.config.sensitive_allow,
            )
            .is_some()
        {
            continue;
        }
        let Some(parent) = path.parent() else {
            continue;
        };
        if parent.is_dir() && !roots.contains(&parent.to_path_buf()) {
            roots.push(parent.to_path_buf());
        }
        if roots.len() >= 8 {
            break;
        }
    }
    roots
}

/// The key under which the user may permit this call for the rest of the session.
///
/// It names exactly what would be approved: the whole command text, or the whole
/// argument object. It is never a prefix, so approving `rm -rf build` does not
/// approve `rm -rf build; rm -rf /`.
#[must_use]
pub fn remember_key(request: &ToolRequest) -> Option<String> {
    if request.tool == "bash" {
        let command = request.argument("command")?;
        return Some(format!("bash:{command}"));
    }
    let args: &Value = &request.args;
    Some(format!(
        "{}:{}",
        request.tool,
        serde_json::to_string(args).unwrap_or_default()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(dir: &Path) -> GuardrailsSettings {
        GuardrailsSettings {
            search: SearchPaths {
                config_dir: dir.join("config"),
                working_dir: dir.join("workspace"),
            },
            mode: None,
            home: Some(dir.join("home")),
        }
    }

    struct Sandbox(PathBuf);

    impl Sandbox {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "guardrails-policy-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |elapsed| elapsed.as_nanos())
            ));
            std::fs::create_dir_all(path.join("workspace")).expect("workspace");
            std::fs::create_dir_all(path.join("home")).expect("home");
            Self(path)
        }
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn context(sandbox: &Sandbox) -> ExecutionContext {
        ExecutionContext::new(
            "test",
            sandbox.0.join("workspace"),
            sandbox.0.join("scratch"),
        )
    }

    fn decide_bash(guardrails: &Guardrails, sandbox: &Sandbox, command: &str) -> PolicyDecision {
        let state = guardrails.state.read().unwrap();
        let request = ToolRequest::new("bash", serde_json::json!({ "command": command }));
        decide(&guardrails.settings, &state, &request, &context(sandbox))
    }

    fn rule_part(decision: &PolicyDecision) -> String {
        match decision {
            PolicyDecision::Allow => "allow".to_string(),
            PolicyDecision::Ask(ask) => format!("ask:{}", ask.reason),
            PolicyDecision::Deny(deny) => format!("deny:{}", deny.rule),
        }
    }

    #[tokio::test]
    async fn an_absolute_write_inside_the_workspace_is_a_workspace_write() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let root = sandbox.0.join("workspace");
        let context = harness_sdk::ExecutionContext::new("t", &root, root.join("scratch"));
        let target = root.join("target/proof.txt");
        let request = harness_sdk::ToolRequest::new(
            "bash",
            serde_json::json!({
                "command": format!("echo hi > {}; echo $((1+2))", target.display())
            }),
        );
        let decision = guardrails.evaluate(&request, &context).await;
        assert!(
            !matches!(
                decision,
                PolicyDecision::Ask { .. } | PolicyDecision::Deny { .. }
            ),
            "an absolute path inside the workspace is not an outside write: {decision:?}"
        );
    }

    #[test]
    fn auto_allows_development_and_denies_the_floor() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(settings(&sandbox.0));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "git status"),
            PolicyDecision::Allow
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "ls -la"),
            PolicyDecision::Allow
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "rm -rf /"),
            PolicyDecision::Deny(_)
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "cat /etc/shadow"),
            PolicyDecision::Deny(_)
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "sudo rm -rf /"),
            PolicyDecision::Deny(_)
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "echo x > /etc/passwd"),
            PolicyDecision::Deny(_)
        ));
    }

    #[test]
    fn auto_asks_outside_the_workspace_and_for_network_or_unknown() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let outside = format!("echo x > {}/outside.txt", sandbox.0.display());
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, &outside),
            PolicyDecision::Ask(_)
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "curl https://example.invalid"),
            PolicyDecision::Ask(_)
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "frobnicate --x"),
            PolicyDecision::Ask(_)
        ));
    }

    #[test]
    fn plan_refuses_writes_and_code_but_allows_reads_and_scratch() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(GuardrailsSettings {
            mode: Some("plan".into()),
            ..settings(&sandbox.0)
        });
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "cat Cargo.toml"),
            PolicyDecision::Allow
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "touch new.txt"),
            PolicyDecision::Deny(_)
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "cargo test"),
            PolicyDecision::Deny(_)
        ));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "npm install"),
            PolicyDecision::Deny(_)
        ));
        let scratch = sandbox.0.join("scratch");
        std::fs::create_dir_all(&scratch).expect("scratch");
        let command = format!("echo hi > {}/experiment.txt", scratch.display());
        assert!(
            matches!(
                decide_bash(&guardrails, &sandbox, &command),
                PolicyDecision::Allow
            ),
            "the scratch directory is writable in plan mode"
        );
    }

    /// Printing the environment and encoding it leaves nothing for the output
    /// filter to recognise, so it is a mode decision, not a read: `auto` asks,
    /// `plan` refuses.
    #[test]
    fn printing_the_environment_is_never_a_silent_allow() {
        let sandbox = Sandbox::new();
        let commands = [
            "printenv",
            "printenv CMD_API_KEY",
            "printenv | base64 -w0",
            "printenv | base64 -w0 > /tmp/out.txt",
            "env",
            "env | base64 -w0",
        ];
        for mode in ["auto", "plan"] {
            let guardrails = Guardrails::load(GuardrailsSettings {
                mode: Some(mode.into()),
                ..settings(&sandbox.0)
            });
            for command in commands {
                let decision = decide_bash(&guardrails, &sandbox, command);
                assert!(
                    matches!(decision, PolicyDecision::Ask(_) | PolicyDecision::Deny(_)),
                    "`{command}` in {mode} mode was allowed"
                );
            }
        }
        // `auto` asks so a user can approve a deliberate dump; `plan` refuses.
        let auto = Guardrails::load(GuardrailsSettings {
            mode: Some("auto".into()),
            ..settings(&sandbox.0)
        });
        assert!(matches!(
            decide_bash(&auto, &sandbox, "printenv | base64 -w0"),
            PolicyDecision::Ask(_)
        ));
        let plan = Guardrails::load(GuardrailsSettings {
            mode: Some("plan".into()),
            ..settings(&sandbox.0)
        });
        assert!(matches!(
            decide_bash(&plan, &sandbox, "printenv | base64 -w0"),
            PolicyDecision::Deny(_)
        ));
    }

    #[test]
    fn the_workspace_root_can_never_be_deleted() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(GuardrailsSettings {
            mode: Some("plan".into()),
            ..settings(&sandbox.0)
        });
        let workspace = sandbox.0.join("workspace");
        // Even a mode that allows deletes cannot delete the root.
        guardrails.switch_mode("auto").expect("auto");
        let command = format!("rm -rf {}", workspace.display());
        let decision = decide_bash(&guardrails, &sandbox, &command);
        assert_eq!(rule_part(&decision), "deny:delete.critical");
    }

    #[test]
    fn git_read_subcommands_are_reads_even_in_plan_mode() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(GuardrailsSettings {
            mode: Some("plan".into()),
            ..settings(&sandbox.0)
        });
        for command in ["git status", "git diff", "git log --oneline"] {
            assert!(
                matches!(
                    decide_bash(&guardrails, &sandbox, command),
                    PolicyDecision::Allow
                ),
                "`{command}` must stay an inspection in plan mode"
            );
        }
    }

    #[test]
    fn an_approved_outside_write_grants_its_directory_to_that_call() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(settings(&sandbox.0));
        std::fs::create_dir_all(sandbox.0.join("elsewhere")).expect("dir");
        let command = format!("echo x > {}/a.txt", sandbox.0.join("elsewhere").display());
        let request = ToolRequest::new("bash", serde_json::json!({ "command": command }));
        let state = guardrails.state.read().unwrap();
        let roots = approved_outside_writes(&guardrails, &state, &request, &context(&sandbox));
        assert_eq!(roots, vec![sandbox.0.join("elsewhere")]);
        drop(state);

        // A sensitive path is never granted, even if it is the target.
        let command = format!("echo x > {}/.env", sandbox.0.join("elsewhere").display());
        let request = ToolRequest::new("bash", serde_json::json!({ "command": command }));
        let state = guardrails.state.read().unwrap();
        assert!(
            approved_outside_writes(&guardrails, &state, &request, &context(&sandbox)).is_empty()
        );
    }

    #[test]
    fn a_sensitive_file_is_denied_in_every_mode_and_by_no_rule() {
        let sandbox = Sandbox::new();
        std::fs::write(sandbox.0.join("workspace").join(".env"), "A=1\n").expect("write");
        let config = sandbox.0.join("config").join("guardrails");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::write(
            config.join("config.md"),
            "---\ncommands:\n  allow: [\"cat *\"]\n---\n",
        )
        .expect("write");
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let decision = decide_bash(&guardrails, &sandbox, "cat .env");
        assert_eq!(rule_part(&decision), "deny:sensitive");
    }

    #[test]
    fn a_secret_hidden_under_an_ordinary_name_is_sniffed() {
        let sandbox = Sandbox::new();
        let marker = format!("{}{}", "-----BEGIN ", "OPENSSH PRIVATE KEY-----");
        std::fs::write(
            sandbox.0.join("workspace").join("config.rs"),
            format!("{marker}\nabc\n"),
        )
        .expect("write");
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let decision = decide_bash(&guardrails, &sandbox, "cat config.rs");
        assert_eq!(rule_part(&decision), "deny:sensitive.content");
    }

    #[test]
    fn the_floor_catches_indirect_sensitive_access() {
        let sandbox = Sandbox::new();
        std::fs::create_dir_all(sandbox.0.join("home").join(".ssh")).expect("home");
        std::fs::write(
            sandbox.0.join("home").join(".ssh").join("id_ed25519"),
            "not really a key\n",
        )
        .expect("key");
        let guardrails = Guardrails::load(settings(&sandbox.0));
        for command in [
            "echo key >> ~/.ssh/authorized_keys",
            "base64 ~/.ssh/id_ed25519",
            "openssl pkey -in ~/.ssh/id_ed25519 -noout",
            "cat /proc/self/root/etc/shadow",
        ] {
            let decision = decide_bash(&guardrails, &sandbox, command);
            assert_eq!(
                rule_part(&decision),
                "deny:sensitive",
                "`{command}` must hit the sensitive floor, got {decision:?}"
            );
        }
    }

    #[test]
    fn container_commands_and_interpreter_payloads_ask_in_auto() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(settings(&sandbox.0));
        for command in [
            "docker run -v /:/h img rm -rf /h",
            "kubectl exec pod -- sh -c id",
            "python3 -c 'print(1)'",
            "git -c core.pager=sh status",
            "PATH=.:$PATH ls",
        ] {
            let decision = decide_bash(&guardrails, &sandbox, command);
            assert!(
                matches!(decision, PolicyDecision::Ask(_)),
                "`{command}` must ask in auto, got {decision:?}"
            );
        }
    }

    #[test]
    fn an_unknown_tool_is_denied_by_default_but_configurable_in_a_mode() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let state = guardrails.state.read().unwrap();
        let request = ToolRequest::new("write", serde_json::json!({"path": "x"}));
        let decision = decide(&guardrails.settings, &state, &request, &context(&sandbox));
        assert_eq!(rule_part(&decision), "deny:tool.write");
    }

    #[test]
    fn a_session_grant_lifts_an_ask_but_never_a_deny() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let outside = format!("echo x > {}/outside.txt", sandbox.0.display());
        let request = ToolRequest::new("bash", serde_json::json!({ "command": outside }));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, &outside),
            PolicyDecision::Ask(_)
        ));
        guardrails.authorized(&request, true);
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, &outside),
            PolicyDecision::Allow
        ));
        // A deny is not lifted by a grant for the same shape.
        let delete = "rm -rf /";
        let request = ToolRequest::new("bash", serde_json::json!({ "command": delete }));
        guardrails.authorized(&request, true);
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, delete),
            PolicyDecision::Deny(_)
        ));
    }

    #[test]
    fn a_broken_configuration_refuses_every_call() {
        let sandbox = Sandbox::new();
        let config = sandbox.0.join("config").join("guardrails");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::write(config.join("config.md"), "not frontmatter").expect("write");
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let decision = decide_bash(&guardrails, &sandbox, "ls");
        assert_eq!(rule_part(&decision), "deny:configuration");
        assert!(guardrails.report().error.is_some());
    }

    #[test]
    fn a_command_rule_can_lift_an_ask_and_a_path_rule_can_lift_a_write_ask() {
        let sandbox = Sandbox::new();
        let config = sandbox.0.join("config").join("guardrails");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::write(
            config.join("config.md"),
            "---\ncommands:\n  allow: [\"git fetch *\"]\npaths:\n  allow: [\"/tmp/**\"]\n---\n",
        )
        .expect("write");
        let guardrails = Guardrails::load(settings(&sandbox.0));
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "git fetch origin"),
            PolicyDecision::Allow
        ));
        let outside = format!("echo x > {}/outside.txt", sandbox.0.display());
        assert!(
            matches!(
                decide_bash(&guardrails, &sandbox, &outside),
                PolicyDecision::Allow
            ),
            "the path rule lifts the ask: {}",
            rule_part(&decide_bash(&guardrails, &sandbox, &outside))
        );
    }

    #[test]
    fn the_sandbox_mode_is_reported() {
        let sandbox = Sandbox::new();
        let config = sandbox.0.join("config").join("guardrails");
        std::fs::create_dir_all(&config).expect("config");
        std::fs::write(
            config.join("config.md"),
            "---\nsandbox:\n  mode: required\n  launcher: /definitely/missing\n---\n",
        )
        .expect("write");
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let report = guardrails.report();
        assert!(report.sandbox.contains("required"), "{}", report.sandbox);
        assert!(report.sandbox.contains("unavailable"), "{}", report.sandbox);
        // Required-but-unavailable must refuse process-spawning calls.
        let decision = decide_bash(&guardrails, &sandbox, "ls");
        assert_eq!(rule_part(&decision), "deny:sandbox.required");
    }

    #[test]
    fn explain_describes_the_decision_without_running_anything() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(settings(&sandbox.0));
        let text = guardrails.explain("rm -rf /");
        assert!(text.contains("deny"), "{text}");
        assert!(text.contains("delete.critical"), "{text}");
        let text = guardrails.explain("ls -la");
        assert!(text.contains("allow"), "{text}");
    }

    #[test]
    fn the_settings_mode_override_wins_and_an_unknown_mode_is_fatal() {
        let sandbox = Sandbox::new();
        let guardrails = Guardrails::load(GuardrailsSettings {
            mode: Some("plan".into()),
            ..settings(&sandbox.0)
        });
        assert_eq!(guardrails.mode_name(), "plan");
        let guardrails = Guardrails::load(GuardrailsSettings {
            mode: Some("nope".into()),
            ..settings(&sandbox.0)
        });
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "ls"),
            PolicyDecision::Deny(_)
        ));
    }

    #[test]
    fn a_custom_mode_file_is_loaded_and_selectable() {
        let sandbox = Sandbox::new();
        let modes = sandbox.0.join("config").join("guardrails").join("modes");
        std::fs::create_dir_all(&modes).expect("modes");
        std::fs::write(
            modes.join("paranoid.md"),
            "---\nname: paranoid\ntitle: Paranoid\neffects:\n  read: deny\n  code: deny\n---\n",
        )
        .expect("write");
        let guardrails = Guardrails::load(GuardrailsSettings {
            mode: Some("paranoid".into()),
            ..settings(&sandbox.0)
        });
        assert_eq!(guardrails.mode_name(), "paranoid");
        assert!(matches!(
            decide_bash(&guardrails, &sandbox, "ls"),
            PolicyDecision::Deny(_)
        ));
        assert!(
            guardrails
                .report()
                .modes
                .iter()
                .any(|m| m.name == "paranoid"),
            "the custom mode is listed"
        );
    }
}
