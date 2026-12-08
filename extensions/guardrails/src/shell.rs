//! The `bash` tool: one shell command per call.
//!
//! It lives in the guardrails extension on purpose: the component that decides
//! whether a command may run is the component that runs it. The runtime still
//! enforces the decision first (the gateway runs before this tool), and the
//! kernel boundary the policy computed arrives here as
//! [`harness_sdk::ToolCallContext::sandbox`].
//!
//! Design decisions that a user of the tool should know:
//!
//! * **A failing command is an error result.** `is_error` is set when the exit
//!   code is non-zero, or when the command could not run to completion (spawn
//!   failure, timeout, abort). The output and the exit code are returned either
//!   way, so the model can read what happened and recover.
//! * **Output is bounded.** A run can print gigabytes; each stream is drained and
//!   counted, and only the first `max_output_bytes` are kept (the middle is
//!   elided so both the beginning and the final error survive).
//! * **Nothing is left running.** The child is spawned with `kill_on_drop`, so a
//!   timeout or an abort kills and reaps it.
//! * **The shell is not interactive.** stdin is `/dev/null`, the pager is `cat`,
//!   and `GIT_TERMINAL_PROMPT` is off so a command cannot hang waiting for input.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use async_trait::async_trait;
use harness_sdk::{
    SandboxSpec, Tool, ToolCallContext, ToolDescriptor, ToolExecutionMode, ToolResult,
};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

/// Default wall-clock limit of one command.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);
/// Hard upper bound a caller can request.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(600);
/// Default number of output bytes kept and returned.
pub const DEFAULT_MAX_OUTPUT: usize = 32 * 1024;
/// Upper bound of the configurable output cap.
pub const MAX_MAX_OUTPUT: usize = 256 * 1024;

/// Configuration of the tool, resolved by the extension from the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashConfig {
    /// Shell binary.
    pub shell: String,
    /// Default working directory; the process directory when `None`.
    pub cwd: Option<PathBuf>,
    /// Default command timeout.
    pub timeout: Duration,
    /// Bytes of output kept in the result.
    pub max_output_bytes: usize,
}

impl Default for BashConfig {
    fn default() -> Self {
        Self {
            shell: "bash".to_string(),
            cwd: None,
            timeout: DEFAULT_TIMEOUT,
            max_output_bytes: DEFAULT_MAX_OUTPUT,
        }
    }
}

impl BashConfig {
    /// Reads `HARNESS_BASH_SHELL`, `HARNESS_BASH_CWD`, `HARNESS_BASH_TIMEOUT_MS`
    /// and `HARNESS_BASH_MAX_OUTPUT`.
    ///
    /// Invalid numbers fall back to the default with a warning instead of
    /// failing the extension: a bad tuning knob must not cost the tool.
    #[must_use]
    pub fn from_env() -> Self {
        let mut config = Self::default();
        if let Ok(shell) = std::env::var("HARNESS_BASH_SHELL")
            && !shell.trim().is_empty()
        {
            config.shell = shell.trim().to_string();
        }
        if let Ok(cwd) = std::env::var("HARNESS_BASH_CWD")
            && !cwd.trim().is_empty()
        {
            config.cwd = Some(PathBuf::from(cwd.trim()));
        }
        if let Ok(value) = std::env::var("HARNESS_BASH_TIMEOUT_MS") {
            match value.trim().parse::<u64>() {
                Ok(ms) if ms > 0 => {
                    config.timeout = Duration::from_millis(ms).min(MAX_TIMEOUT);
                }
                _ => tracing::warn!(%value, "ignoring HARNESS_BASH_TIMEOUT_MS"),
            }
        }
        if let Ok(value) = std::env::var("HARNESS_BASH_MAX_OUTPUT") {
            match value.trim().parse::<usize>() {
                Ok(bytes) if bytes > 0 => {
                    config.max_output_bytes = bytes.min(MAX_MAX_OUTPUT);
                }
                _ => tracing::warn!(%value, "ignoring HARNESS_BASH_MAX_OUTPUT"),
            }
        }
        config
    }
}

/// The tool itself.
#[derive(Debug, Clone)]
pub struct BashTool {
    config: BashConfig,
}

impl BashTool {
    /// Creates the tool from a configuration.
    #[must_use]
    pub fn new(config: BashConfig) -> Self {
        Self { config }
    }

    /// Creates the tool from the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(BashConfig::from_env())
    }

    /// The configuration in use.
    #[must_use]
    pub fn config(&self) -> &BashConfig {
        &self.config
    }
}

/// One stream, captured as a head and a tail so the middle can be elided.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Captured {
    /// First bytes of the stream.
    head: Vec<u8>,
    /// Last bytes of the stream, filled once the head is full.
    tail: Vec<u8>,
    /// Total bytes the command wrote, including the elided middle.
    total: usize,
}

impl Captured {
    fn kept(&self) -> usize {
        self.head.len() + self.tail.len()
    }

    fn elided(&self) -> usize {
        self.total.saturating_sub(self.kept())
    }
}

/// What one execution produced, before it becomes a [`ToolResult`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    stdout: Captured,
    stderr: Captured,
    exit_code: Option<i32>,
    duration_ms: u64,
}

/// Arguments of one call, validated.
struct Args {
    command: String,
    timeout: Duration,
    cwd: Option<PathBuf>,
}

fn parse_args(args: &Value, config: &BashConfig) -> Result<Args, String> {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|command| !command.is_empty())
        .ok_or_else(|| "`command` is required and must be a non-empty string".to_string())?
        .to_string();

    let timeout = match args.get("timeout_ms") {
        None | Some(Value::Null) => config.timeout,
        Some(value) => {
            let ms = value
                .as_u64()
                .ok_or_else(|| "`timeout_ms` must be a positive integer".to_string())?;
            Duration::from_millis(ms.max(1)).min(MAX_TIMEOUT)
        }
    };

    let cwd = match args.get("cwd") {
        None | Some(Value::Null) => config.cwd.clone(),
        Some(value) => {
            let path = value
                .as_str()
                .ok_or_else(|| "`cwd` must be a string".to_string())?;
            if path.trim().is_empty() {
                config.cwd.clone()
            } else {
                let path = PathBuf::from(path);
                Some(match &config.cwd {
                    Some(base) if path.is_relative() => base.join(path),
                    _ => path,
                })
            }
        }
    };

    Ok(Args {
        command,
        timeout,
        cwd,
    })
}

fn validate_cwd(cwd: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    let Some(cwd) = cwd else {
        return Ok(None);
    };
    let metadata = std::fs::metadata(&cwd).map_err(|error| {
        format!(
            "working directory `{}` is not usable: {error}",
            cwd.display()
        )
    })?;
    if !metadata.is_dir() {
        return Err(format!(
            "working directory `{}` is not a directory",
            cwd.display()
        ));
    }
    Ok(Some(cwd))
}

/// Reads a stream to the end, keeping a head and a tail window.
///
/// The stream is always drained even when the window is full: stopping would
/// block the child on a full pipe.
async fn drain<R: AsyncRead + Unpin>(
    mut reader: R,
    head_limit: usize,
    tail_limit: usize,
) -> Captured {
    let mut captured = Captured::default();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => {
                captured.total = captured.total.saturating_add(read);
                let mut written = 0;
                if captured.head.len() < head_limit {
                    let room = head_limit - captured.head.len();
                    written = read.min(room);
                    captured.head.extend_from_slice(&buffer[..written]);
                }
                let rest = &buffer[written..read];
                if !rest.is_empty() && tail_limit > 0 {
                    captured.tail.extend_from_slice(rest);
                    if captured.tail.len() > tail_limit {
                        let excess = captured.tail.len() - tail_limit;
                        captured.tail.drain(..excess);
                    }
                }
            }
            // A closed pipe mid-read is not a tool failure; the output collected
            // so far is still the answer.
            Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => break,
            Err(_) => break,
        }
    }
    captured
}

/// Names a child may see. Anything else the harness holds is not passed on.
pub const ENVIRONMENT_ALLOWLIST: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "TERM", "TMPDIR", "PWD", "SHELL", "LANG", "LC_ALL",
    "LC_CTYPE",
];

/// Gives a child the constructed environment this tool runs commands under.
///
/// The allowlist above is copied from the harness, and three variables are set so
/// a command cannot hang on a pager or a credential prompt. Everything else —
/// `CMD_API_KEY` and any other secret in the harness's environment — is dropped.
pub fn apply_environment(command: &mut std::process::Command) {
    command.env_clear();
    for name in ENVIRONMENT_ALLOWLIST {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .env("GIT_TERMINAL_PROMPT", "0");
}

/// Runs one command to completion or until the timeout/cancel fires.
async fn run(
    args: &Args,
    config: &BashConfig,
    sandbox: Option<&SandboxSpec>,
    cancel: &CancellationToken,
) -> Result<Outcome, String> {
    let started = Instant::now();
    let head_limit = config.max_output_bytes * 3 / 5;
    let tail_limit = config.max_output_bytes - head_limit;
    // A policy that imposed an OS-level boundary hands it over as a launcher:
    // the child runs `<launcher> <args…> -- shell -c command`, the launcher
    // applies the restriction to itself and execs the shell. A launcher failure
    // is reported, never traded for an unconstrained run.
    let mut command = if let Some(spec) = sandbox {
        let mut sandboxed = Command::new(&spec.launcher);
        sandboxed
            .args(&spec.launcher_args)
            .arg("--")
            .arg(&config.shell)
            .arg("-c")
            .arg(&args.command);
        sandboxed
    } else {
        let mut plain = Command::new(&config.shell);
        plain.arg("-c").arg(&args.command);
        plain
    };
    // The child gets a constructed environment, not an inherited one. A shell
    // inherits everything the harness holds — including the provider key — and a
    // command that never touches a path (`printenv | base64`) carries no shape
    // the output filter would catch, so the value would reach the transcript and
    // the next provider request.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_environment(command.as_std_mut());
    if let Some(cwd) = &args.cwd {
        command.current_dir(cwd);
    }

    let mut child = command
        .spawn()
        .map_err(|error| format!("could not start `{}`: {error}", config.shell))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "child process exposed no stdout".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "child process exposed no stderr".to_string())?;

    // The child is owned by this future: when the timeout or the cancellation
    // branch wins, dropping the future drops the child, and `kill_on_drop` kills
    // and reaps it.
    let run = async move {
        let (stdout, stderr) = tokio::join!(
            drain(stdout, head_limit, tail_limit),
            drain(stderr, head_limit, tail_limit)
        );
        let status = child.wait().await;
        (stdout, stderr, status)
    };

    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            return Err("Operation aborted".to_string());
        }
        () = tokio::time::sleep(args.timeout) => {
            return Err(format!(
                "command timed out after {:.1}s and was killed",
                args.timeout.as_secs_f64()
            ));
        }
        result = run => result,
    };

    let (stdout, stderr, status) = result;
    let exit_code = status
        .as_ref()
        .ok()
        .and_then(std::process::ExitStatus::code);
    if let Err(error) = &status {
        return Err(format!("could not wait for the command: {error}"));
    }
    Ok(Outcome {
        stdout,
        stderr,
        exit_code,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// Renders one captured stream, marking the elided middle.
fn captured_text(captured: &Captured) -> String {
    let head = String::from_utf8_lossy(&captured.head);
    let head = head.trim_end();
    let tail = String::from_utf8_lossy(&captured.tail);
    let tail = tail.trim_end();
    if captured.elided() == 0 {
        return format!("{head}{tail}");
    }
    format!("{head}\n… [{} bytes elided] …\n{tail}", captured.elided())
}

/// Renders the outcome as the text the model reads.
fn render(outcome: &Outcome, limit: usize) -> String {
    let mut text = String::new();
    for captured in [&outcome.stdout, &outcome.stderr] {
        let part = captured_text(captured);
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(part);
    }
    if text.is_empty() {
        text.push_str("(no output)");
    }

    // Two streams can each fit the window and still exceed it together; the
    // combined text keeps its head (what was attempted) and tail (the failure).
    if text.len() > limit {
        let head = limit * 3 / 5;
        let tail = limit - head;
        text = format!(
            "{}\n… [{} bytes elided] …\n{}",
            head_of(&text, head),
            text.len() - head - tail,
            tail_of(&text, tail)
        );
    }

    match outcome.exit_code {
        Some(0) => {}
        Some(code) => {
            use std::fmt::Write as _;
            let _ = write!(text, "\n[exit code {code}]");
        }
        None => text.push_str("\n[terminated by signal]"),
    }
    text
}

fn head_of(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn tail_of(text: &str, bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(bytes);
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[async_trait]
impl Tool for BashTool {
    fn descriptor(&self) -> ToolDescriptor {
        ToolDescriptor {
            name: "bash".to_string(),
            label: "Bash".to_string(),
            description: format!(
                "Run a shell command with `{} -c` and return its output. Use it for \
                 everything a shell does: reading and searching files, editing with \
                 standard tools, running tests and builds, inspecting the system. \
                 Output is capped at {} bytes (the middle is elided) and a command is \
                 killed after {}s unless `timeout_ms` asks for another limit (max {}s). \
                 A non-zero exit code is reported as an error result with the code in \
                 the output.",
                self.config.shell,
                self.config.max_output_bytes,
                self.config.timeout.as_secs(),
                MAX_TIMEOUT.as_secs(),
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "Shell command to run, exactly as typed in a terminal."
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": u64::try_from(MAX_TIMEOUT.as_millis()).unwrap_or(u64::MAX),
                        "description": "Kill the command after this many milliseconds."
                    },
                    "cwd": {
                        "type": "string",
                        "description": "Working directory; defaults to the session directory."
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }),
            // Shell commands have side effects and are often sequential by
            // nature (`cd x && make`), so one at a time keeps them predictable.
            execution_mode: Some(ToolExecutionMode::Sequential),
        }
    }

    async fn execute(&self, ctx: ToolCallContext) -> ToolResult {
        let args = match parse_args(&ctx.args, &self.config) {
            Ok(args) => args,
            Err(error) => return ToolResult::error(error),
        };
        let mut args = args;
        args.cwd = match validate_cwd(args.cwd) {
            Ok(cwd) => cwd,
            Err(error) => return ToolResult::error(error),
        };
        // A call with no directory runs in the session's workspace, not in
        // whatever directory the harness process happened to start in.
        if args.cwd.is_none() {
            args.cwd = match validate_cwd(Some(ctx.working_dir.clone())) {
                Ok(cwd) => cwd,
                Err(error) => return ToolResult::error(error),
            };
        }

        let sandbox = ctx.sandbox.as_ref();
        // Boxed because the child-process machinery inside `run` makes the
        // future large; the lint is about stack pressure, not behaviour.
        match Box::pin(run(&args, &self.config, sandbox, &ctx.cancel)).await {
            Ok(outcome) => {
                let text = render(&outcome, self.config.max_output_bytes);
                let is_error = outcome.exit_code != Some(0);
                ToolResult {
                    content: vec![harness_sdk::Content::text(text)],
                    details: Some(json!({
                        "command": args.command,
                        "cwd": args.cwd.as_ref().map(|path| path.display().to_string()),
                        "exit_code": outcome.exit_code,
                        "duration_ms": outcome.duration_ms,
                        "stdout_bytes": outcome.stdout.total,
                        "stderr_bytes": outcome.stderr.total,
                        "truncated": outcome.stdout.elided() + outcome.stderr.elided() > 0,
                        "timed_out": false,
                        "sandbox": sandbox.map(|spec| spec.label.clone()),
                    })),
                    is_error,
                    terminate: false,
                    usage: None,
                }
            }
            Err(error) => {
                let aborted = error == "Operation aborted";
                let mut result = ToolResult::error(error);
                result.details = Some(json!({
                    "command": args.command,
                    "aborted": aborted,
                    "sandbox": sandbox.map(|spec| spec.label.clone()),
                }));
                result
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_sdk::ToolUpdateSink;
    use tokio_util::sync::CancellationToken;

    fn tool() -> BashTool {
        BashTool::new(BashConfig {
            max_output_bytes: 4096,
            ..BashConfig::default()
        })
    }

    fn context(args: Value) -> ToolCallContext {
        ToolCallContext {
            tool_call_id: "call-1".into(),
            args,
            cancel: CancellationToken::new(),
            on_update: ToolUpdateSink::noop(),
            interactions: None,
            sandbox: None,
            // Tests keep the process directory as the session directory; the
            // fallback itself has its own test.
            working_dir: std::env::current_dir().unwrap_or_else(|_| "/".into()),
        }
    }

    async fn run_args(args: Value) -> ToolResult {
        tool().execute(context(args)).await
    }

    /// The child must not see a secret the harness holds.
    ///
    /// `printenv` is the shortest exfiltration path: it touches no path, so the
    /// analyzer has no path effect to judge, and its output carries no token
    /// shape for the filter. The defence is the constructed environment, so the
    /// property to assert is that the environment handed to the child is exactly
    /// the allowlist — a variable outside it is never passed on, whatever its
    /// value is in the harness.
    #[tokio::test]
    async fn the_child_environment_is_the_allowlist() {
        let mut command = std::process::Command::new("/bin/true");
        apply_environment(&mut command);
        let env: std::collections::BTreeMap<_, _> = command
            .get_envs()
            .map(|(name, value)| {
                (
                    name.to_string_lossy().to_string(),
                    value.map(|value| value.to_string_lossy().to_string()),
                )
            })
            .collect();

        for name in env.keys() {
            assert!(
                ENVIRONMENT_ALLOWLIST.contains(&name.as_str())
                    || matches!(name.as_str(), "PAGER" | "GIT_PAGER" | "GIT_TERMINAL_PROMPT"),
                "`{name}` is not part of the child environment contract"
            );
        }
        assert_eq!(env.get("PAGER").cloned().flatten().as_deref(), Some("cat"));
        // A secret the harness holds is not in the list, so it is dropped even
        // when it is set in the process environment.
        assert!(!env.contains_key("CMD_API_KEY"));
        assert!(!env.contains_key("CMD_ALLOW_PAID"));

        // And a command that prints the environment sees only what the tool
        // constructs: the tool's own output cannot contain the key.
        let result = run_args(json!({"command": "printenv; true"})).await;
        let printed = result.text_content();
        // The shell itself adds `SHLVL` and `_`; what matters is that nothing
        // the harness holds leaks. Every harness secret is checked by name, and
        // every line the shell printed must have come from what was handed over.
        for line in printed.lines() {
            let name = line.split('=').next().unwrap_or_default();
            assert!(
                ENVIRONMENT_ALLOWLIST.contains(&name)
                    || matches!(
                        name,
                        "PAGER" | "GIT_PAGER" | "GIT_TERMINAL_PROMPT" | "SHLVL" | "_"
                    ),
                "the child printed `{name}`, which is not in the allowlist"
            );
        }
    }

    #[test]
    fn the_descriptor_declares_the_shell_contract() {
        let descriptor = tool().descriptor();
        assert_eq!(descriptor.name, "bash");
        assert_eq!(
            descriptor.execution_mode,
            Some(ToolExecutionMode::Sequential)
        );
        assert_eq!(
            descriptor.parameters["required"],
            json!(["command"]),
            "the command is the only required argument"
        );
        assert!(descriptor.description.contains("bash -c"));
    }

    #[tokio::test]
    async fn a_command_returns_its_stdout() {
        let result = run_args(json!({"command": "echo hello bash"})).await;
        assert!(!result.is_error);
        assert_eq!(result.text_content(), "hello bash");
        let details = result.details.expect("details");
        assert_eq!(details["exit_code"], 0);
        assert_eq!(details["stderr_bytes"], 0);
    }

    #[tokio::test]
    async fn stderr_is_returned_with_stdout() {
        let result = run_args(json!({"command": "echo out; echo err >&2"})).await;
        assert!(!result.is_error);
        assert_eq!(result.text_content(), "out\nerr");
        assert_eq!(result.details.expect("details")["stderr_bytes"], 4);
    }

    #[tokio::test]
    async fn a_non_zero_exit_is_an_error_with_its_code() {
        let result = run_args(json!({"command": "echo before; exit 3"})).await;
        assert!(result.is_error, "a failing command is reported as an error");
        assert_eq!(result.text_content(), "before\n[exit code 3]");
        assert_eq!(result.details.expect("details")["exit_code"], 3);
    }

    #[tokio::test]
    async fn silent_success_says_so() {
        let result = run_args(json!({"command": "true"})).await;
        assert!(!result.is_error);
        assert_eq!(result.text_content(), "(no output)");
    }

    #[tokio::test]
    async fn the_session_directory_is_the_default() {
        let dir = std::env::temp_dir();
        let mut ctx = context(json!({"command": "pwd"}));
        ctx.working_dir = dir.clone();
        let result = tool().execute(ctx).await;
        assert!(!result.is_error, "{}", result.text_content());
        assert_eq!(
            std::fs::canonicalize(result.text_content().trim()).ok(),
            std::fs::canonicalize(&dir).ok()
        );
        assert_eq!(
            result.details.expect("details")["cwd"],
            dir.display().to_string()
        );
    }

    #[tokio::test]
    async fn a_missing_session_directory_is_reported_not_ignored() {
        let mut ctx = context(json!({"command": "true"}));
        ctx.working_dir = std::path::PathBuf::from("/nonexistent/own-harness-session");
        let result = tool().execute(ctx).await;
        assert!(result.is_error);
        assert!(
            result.text_content().contains("not usable"),
            "{}",
            result.text_content()
        );
    }

    #[tokio::test]
    async fn the_working_directory_is_honoured() {
        let dir = std::env::temp_dir();
        let result = run_args(json!({"command": "pwd", "cwd": dir.display().to_string()})).await;
        assert!(!result.is_error);
        assert_eq!(
            std::fs::canonicalize(result.text_content().trim()).ok(),
            std::fs::canonicalize(&dir).ok()
        );
    }

    #[tokio::test]
    async fn an_unusable_working_directory_is_rejected_before_running() {
        let result = run_args(json!({"command": "echo nope", "cwd": "/definitely/not/here"})).await;
        assert!(result.is_error);
        assert!(result.text_content().contains("not usable"));
    }

    #[tokio::test]
    async fn a_missing_command_is_rejected() {
        let result = run_args(json!({})).await;
        assert!(result.is_error);
        assert!(result.text_content().contains("`command` is required"));

        let result = run_args(json!({"command": "   "})).await;
        assert!(result.is_error, "blank commands are not commands");
    }

    #[tokio::test]
    async fn a_bad_timeout_is_rejected() {
        let result = run_args(json!({"command": "true", "timeout_ms": "soon"})).await;
        assert!(result.is_error);
        assert!(result.text_content().contains("timeout_ms"));
    }

    #[tokio::test]
    async fn a_timeout_kills_the_command() {
        let started = Instant::now();
        let result = run_args(json!({"command": "sleep 5", "timeout_ms": 150})).await;
        assert!(result.is_error);
        assert!(result.text_content().contains("timed out"));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the child must be killed, not awaited"
        );
    }

    #[tokio::test]
    async fn cancellation_stops_the_command() {
        let ctx = context(json!({"command": "sleep 30"}));
        let cancel = ctx.cancel.clone();
        let handle = tokio::spawn(async move {
            let started = Instant::now();
            let result = tool().execute(ctx).await;
            (result, started.elapsed())
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        cancel.cancel();
        let (result, elapsed) = handle.await.expect("task");
        assert!(result.is_error);
        assert_eq!(result.text_content(), "Operation aborted");
        assert!(
            elapsed < Duration::from_secs(3),
            "abort must kill the child"
        );
    }

    #[tokio::test]
    async fn huge_output_is_truncated_in_the_middle_and_killed_off() {
        // ~1 MiB through a 4 KiB window.
        let result = run_args(json!({
            "command": "head -c 1048576 /dev/zero | tr '\\0' 'a'; echo; echo TAIL_MARKER"
        }))
        .await;
        assert!(!result.is_error);
        let text = result.text_content();
        assert!(
            text.contains("bytes elided"),
            "the middle is elided: {text:?}"
        );
        assert!(text.contains("TAIL_MARKER"), "the tail survives truncation");
        assert!(
            text.len() < 8192,
            "the result stays small: {} bytes",
            text.len()
        );
        let details = result.details.expect("details");
        assert_eq!(details["truncated"], true);
        assert!(details["stdout_bytes"].as_u64().unwrap_or(0) > 1_000_000);
    }

    #[tokio::test]
    async fn a_bad_shell_is_a_tool_error_not_a_panic() {
        let broken = BashTool::new(BashConfig {
            shell: "/definitely/missing/shell".into(),
            ..BashConfig::default()
        });
        let result = broken.execute(context(json!({"command": "echo hi"}))).await;
        assert!(result.is_error);
        assert!(result.text_content().contains("could not start"));
    }

    #[test]
    fn config_clamps_out_of_range_knobs() {
        let config = BashConfig {
            max_output_bytes: MAX_MAX_OUTPUT,
            ..BashConfig::default()
        };
        assert_eq!(config.max_output_bytes, 262_144);
        assert_eq!(
            parse_args(&json!({"command": "x", "timeout_ms": 10_000_000}), &config)
                .expect("args")
                .timeout,
            MAX_TIMEOUT
        );
    }
}
