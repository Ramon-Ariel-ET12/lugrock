//! The launcher's kernel boundary, exercised for real.
//!
//! These tests spawn the actual `own-harness-sandbox` binary and check the
//! properties the policy relies on: writes inside the granted roots succeed,
//! writes outside fail, `/dev/null` keeps working, and `--no-network` refuses a
//! TCP connection. When the running kernel has no usable Landlock the test
//! reports that instead of pretending it passed.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The launcher under test.
fn launcher() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_own-harness-sandbox"))
}

/// Set to `1` to make the launcher tests fail instead of skipping when the kernel
/// cannot enforce the boundary.
///
/// The default is to skip, because most containers and CI runners have no Landlock
/// ABI. A skip is a silent hole, though: a job that is *supposed* to exercise the
/// sandbox must not report green while testing nothing, so that job sets this and
/// the skip becomes a failure.
pub const REQUIRE_LANDLOCK_ENV: &str = "GUARDRAILS_REQUIRE_LANDLOCK";

/// True when the kernel can enforce the boundary on this machine.
///
/// Panics when it cannot and the environment demands it.
fn available() -> bool {
    let available = probe();
    assert!(
        available || !requires_landlock(),
        "{REQUIRE_LANDLOCK_ENV}=1 but this kernel cannot enforce the boundary; \
         the launcher tests would have tested nothing"
    );
    available
}

/// True when the environment demands a real boundary.
fn requires_landlock() -> bool {
    std::env::var_os(REQUIRE_LANDLOCK_ENV).is_some_and(|value| value == "1")
}

fn probe() -> bool {
    match Command::new(launcher()).arg("--probe").output() {
        Ok(output) if output.status.success() => true,
        Ok(output) => {
            eprintln!(
                "skipping the launcher tests: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            false
        }
        Err(error) => {
            eprintln!("skipping the launcher tests: {error}");
            false
        }
    }
}

struct Sandbox(PathBuf);

impl Sandbox {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "guardrails-launcher-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos())
        ));
        std::fs::create_dir_all(path.join("allowed")).expect("allowed dir");
        Self(path)
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(sandbox: &Sandbox, extra: &[&str], script: &str) -> std::process::Output {
    let allowed = sandbox.0.join("allowed");
    let mut command = Command::new(launcher());
    command.arg("--write").arg(&allowed);
    for arg in extra {
        command.arg(arg);
    }
    command.arg("--").arg("sh").arg("-c").arg(script);
    command.output().expect("launcher runs")
}

fn text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn the_probe_reports_the_kernel_boundary() {
    if !available() {
        return;
    }
    let output = Command::new(launcher())
        .arg("--probe")
        .output()
        .expect("probe runs");
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout).to_lowercase();
    assert!(text.contains("landlock"), "{text}");
}

#[test]
fn a_write_inside_the_granted_root_succeeds() {
    if !available() {
        return;
    }
    let sandbox = Sandbox::new("inside");
    let target = sandbox.0.join("allowed/file.txt");
    let output = run(
        &sandbox,
        &[],
        &format!(
            "echo good > {} && cat {}",
            target.display(),
            target.display()
        ),
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(std::fs::read_to_string(&target).expect("written"), "good\n");
}

#[test]
fn a_write_outside_the_granted_root_is_refused_by_the_kernel() {
    if !available() {
        return;
    }
    let sandbox = Sandbox::new("outside");
    let target = sandbox.0.join("outside.txt");
    let output = run(&sandbox, &[], &format!("echo nope > {}", target.display()));
    assert!(
        !output.status.success(),
        "the write must fail: {}",
        text(&output)
    );
    assert!(
        !target.exists(),
        "the kernel must not have created the file"
    );
}

#[test]
fn the_devices_a_shell_needs_still_work() {
    if !available() {
        return;
    }
    let sandbox = Sandbox::new("devnull");
    let output = run(&sandbox, &[], "echo hidden >/dev/null && echo visible");
    assert!(output.status.success(), "{}", text(&output));
    assert!(String::from_utf8_lossy(&output.stdout).contains("visible"));
}

#[test]
fn no_network_refuses_a_tcp_connection() {
    if !available() {
        return;
    }
    let sandbox = Sandbox::new("network");
    let output = run(&sandbox, &["--no-network"], "exec 3<>/dev/tcp/1.1.1.1/80");
    assert!(
        !output.status.success(),
        "the connection must fail: {}",
        text(&output)
    );
    let message = text(&output).to_lowercase();
    assert!(
        message.contains("permission denied") || message.contains("not permitted"),
        "{message}"
    );
}

#[test]
fn an_environment_variable_can_be_passed_through() {
    if !available() {
        return;
    }
    let sandbox = Sandbox::new("env");
    let dir = sandbox.0.join("allowed").display().to_string();
    let output = run(
        &sandbox,
        &["--env", &format!("TMPDIR={dir}")],
        "echo $TMPDIR",
    );
    assert!(output.status.success(), "{}", text(&output));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), dir);
}

#[test]
fn a_usage_error_is_exit_64_and_the_program_is_not_run() {
    let output = Command::new(launcher())
        .arg("--not-a-flag")
        .output()
        .expect("launcher runs");
    assert_eq!(output.status.code(), Some(64));
}

#[cfg(unix)]
#[test]
fn a_missing_granted_directory_is_not_created() {
    if !available() {
        return;
    }
    let sandbox = Sandbox::new("missing");
    let missing = sandbox.0.join("does-not-exist");
    let output = Command::new(launcher())
        .arg("--write")
        .arg(&missing)
        .arg("--")
        .arg("true")
        .output()
        .expect("launcher runs");
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        !Path::new(&missing).exists(),
        "the launcher must not create directories"
    );
}
