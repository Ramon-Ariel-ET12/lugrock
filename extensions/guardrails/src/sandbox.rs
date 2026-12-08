//! The OS-level boundary, and how a policy describes it to a tool.
//!
//! Permission rules answer *which tool call may run*; they cannot stop the
//! program once it runs. The second layer is the kernel: a small launcher
//! (`own-harness-sandbox`) applies a Landlock ruleset to itself and then `exec`s
//! the command, so the whole process tree inherits the restriction:
//!
//! * reads are allowed everywhere (the static analyzer and output redaction are
//!   what protect secrets; Landlock cannot subtract a subtree from a read grant),
//! * writes are allowed only in the workspace, the session scratch directory and
//!   an explicit cache list,
//! * TCP/UDP is refused when the mode denies network access,
//! * `no_new_privs` is set, so the child cannot regain privilege through a
//!   setuid binary.
//!
//! The boundary is reported, never assumed: when no launcher is available the
//! policy says so, and `sandbox.mode: required` turns that into a refusal instead
//! of a silent downgrade.

use std::path::{Path, PathBuf};
use std::process::Command;

use harness_sdk::{ExecutionContext, SandboxSpec};

use crate::config::{SandboxMode, SandboxSettings};

/// Name of the launcher binary, installed beside the harness or in its
/// directory under `/usr/lib`.
pub const LAUNCHER: &str = "own-harness-sandbox";

/// Where the distribution package installs the launcher: a helper the runtime
/// spawns, not a command a user runs.
pub const LAUNCHER_DIR: &str = "/usr/lib/own-harness";

/// How the boundary was resolved at load time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Availability {
    /// The launcher exists and reported the kernel support.
    Available(String),
    /// The launcher is missing, not executable, or the kernel refuses.
    Unavailable(String),
    /// The user turned the boundary off.
    Off,
}

/// The resolved sandbox configuration.
#[derive(Debug, Clone)]
pub struct Sandbox {
    settings: SandboxSettings,
    launcher: Option<PathBuf>,
    availability: Availability,
}

impl Sandbox {
    /// Resolves the launcher and probes the kernel once.
    #[must_use]
    pub fn load(settings: &SandboxSettings) -> Self {
        if settings.mode == SandboxMode::Off {
            return Self {
                settings: settings.clone(),
                launcher: None,
                availability: Availability::Off,
            };
        }
        let launcher = settings
            .launcher
            .clone()
            .or_else(default_launcher)
            .filter(|path| is_executable(path));
        let availability = match &launcher {
            Some(path) => probe(path),
            None => Availability::Unavailable(format!(
                "no `{LAUNCHER}` next to the harness binary; the static policy is the only layer"
            )),
        };
        Self {
            settings: settings.clone(),
            launcher,
            availability,
        }
    }

    /// What the load-time probe found.
    #[must_use]
    pub fn availability(&self) -> &Availability {
        &self.availability
    }

    /// A one-line status for `/guardrails`.
    #[must_use]
    pub fn status(&self) -> String {
        match &self.availability {
            Availability::Available(detail) => {
                format!("{} ({detail})", self.settings.mode.as_str())
            }
            Availability::Unavailable(reason) => {
                format!("{} · unavailable: {reason}", self.settings.mode.as_str())
            }
            Availability::Off => "off".to_string(),
        }
    }

    /// True when a boundary will actually be applied.
    #[must_use]
    pub fn is_enforced(&self) -> bool {
        matches!(self.availability, Availability::Available(_))
    }

    /// True when the configuration requires a boundary and none is available.
    #[must_use]
    pub fn is_required_but_unavailable(&self) -> bool {
        self.settings.mode == SandboxMode::Required && !self.is_enforced()
    }

    /// The boundary to apply to a process-spawning call, or `None`.
    ///
    /// `deny_network` comes from the mode: a mode that denies network access gets
    /// a kernel-level network boundary, not a promise. `extra_writes` are rises the
    /// user just approved for *this* call (a write outside the workspace): without
    /// them the kernel would refuse the very command the policy allowed.
    #[must_use]
    pub fn spec(
        &self,
        context: &ExecutionContext,
        deny_network: bool,
        extra_writes: &[PathBuf],
    ) -> Option<SandboxSpec> {
        let launcher = self.launcher.as_ref()?;
        if !self.is_enforced() {
            return None;
        }
        let mut args: Vec<String> = Vec::new();
        for path in write_roots(context, &self.settings.extra_write)
            .into_iter()
            .chain(extra_writes.iter().cloned())
        {
            args.push("--write".to_string());
            args.push(path.display().to_string());
        }
        args.push("--env".to_string());
        args.push(format!("TMPDIR={}", context.scratch_dir.display()));
        let network = self
            .settings
            .network
            .map_or(deny_network, |allowed| !allowed);
        if network {
            args.push("--no-network".to_string());
        }
        let network_label = if network { "denied" } else { "allowed" };
        let label =
            format!("landlock · writes: workspace, scratch, caches · network: {network_label}");
        Some(SandboxSpec::new(launcher, args, label))
    }
}

/// Write roots: the workspace, the scratch directory, the configured extras and
/// the package caches builds need.
fn write_roots(context: &ExecutionContext, extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut roots = vec![context.working_dir.clone(), context.scratch_dir.clone()];
    roots.extend(extra.iter().cloned());
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        for candidate in [
            home.join(".cargo/registry"),
            home.join(".cargo/git"),
            home.join(".rustup"),
            home.join(".cache"),
            home.join(".npm"),
            home.join(".local/share/pnpm"),
        ] {
            if candidate.is_dir() && !roots.contains(&candidate) {
                roots.push(candidate);
            }
        }
    }
    roots
}

/// The launcher shipped beside the running binary, or installed as a helper
/// under [`LAUNCHER_DIR`].
#[must_use]
pub fn default_launcher() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("HARNESS_SANDBOX_BIN") {
        return Some(PathBuf::from(explicit));
    }
    if let Some(exe) = std::env::current_exe().ok()
        && let Some(dir) = exe.parent()
    {
        let candidate = dir.join(LAUNCHER);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    let installed = Path::new(LAUNCHER_DIR).join(LAUNCHER);
    installed.exists().then(|| installed.clone())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Asks the launcher what the kernel supports.
///
/// A launcher that was just written (a build, an update) can report `ETXTBSY`
/// for a moment while another thread still holds it; that is transient, so the
/// probe retries it instead of reporting the boundary as unavailable.
fn probe(launcher: &Path) -> Availability {
    let mut attempt = 0;
    loop {
        match probe_once(launcher) {
            Ok(output) => return classify(output),
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy && attempt < 3 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => {
                return Availability::Unavailable(format!(
                    "the launcher {} could not run: {error}",
                    launcher.display()
                ));
            }
        }
    }
}

fn probe_once(launcher: &Path) -> std::io::Result<std::process::Output> {
    Command::new(launcher).arg("--probe").output()
}

fn classify(output: std::process::Output) -> Availability {
    match output {
        output if output.status.success() => {
            let detail = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if detail.is_empty() {
                Availability::Available("kernel boundary available".to_string())
            } else {
                Availability::Available(detail)
            }
        }
        output => {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Availability::Unavailable(if detail.is_empty() {
                format!("the launcher exited with {}", output.status)
            } else {
                detail
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes the tests that write an executable and run it.
    ///
    /// A `fork` from another thread while the script is still open for writing
    /// makes the `exec` fail with `ETXTBSY`; holding this lock for the pair of
    /// operations removes the race instead of retrying it.
    static LAUNCHER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn context() -> ExecutionContext {
        ExecutionContext::new("test", "/work/project", "/tmp/own-harness-1000/test")
    }

    #[test]
    fn turning_the_sandbox_off_reports_it_and_applies_nothing() {
        let sandbox = Sandbox::load(&SandboxSettings {
            mode: SandboxMode::Off,
            ..SandboxSettings::default()
        });
        assert_eq!(sandbox.status(), "off");
        assert!(!sandbox.is_enforced());
        assert!(sandbox.spec(&context(), true, &[]).is_none());
    }

    #[test]
    fn a_missing_launcher_is_reported_and_required_mode_refuses() {
        let sandbox = Sandbox::load(&SandboxSettings {
            mode: SandboxMode::Required,
            launcher: Some(PathBuf::from("/definitely/missing/launcher")),
            ..SandboxSettings::default()
        });
        assert!(!sandbox.is_enforced());
        assert!(sandbox.is_required_but_unavailable());
        assert!(sandbox.status().contains("unavailable"));
        assert!(sandbox.spec(&context(), true, &[]).is_none());
    }

    #[test]
    fn the_spec_names_the_write_roots_and_the_network_boundary() {
        let _serial = LAUNCHER_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!("guardrails-sandbox-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let launcher = dir.join(LAUNCHER);
        std::fs::write(&launcher, "#!/bin/sh\necho 'landlock abi 10'\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let sandbox = Sandbox::load(&SandboxSettings {
            mode: SandboxMode::Preferred,
            launcher: Some(launcher.clone()),
            ..SandboxSettings::default()
        });
        assert!(sandbox.is_enforced(), "{}", sandbox.status());
        assert!(sandbox.status().contains("abi 10"));
        let spec = sandbox
            .spec(&context(), true, &[PathBuf::from("/tmp/approved-dir")])
            .expect("spec");
        assert!(
            spec.launcher_args
                .iter()
                .any(|arg| arg == "/tmp/approved-dir"),
            "an approved outside path is granted to this call: {:?}",
            spec.launcher_args
        );
        assert_eq!(spec.launcher, launcher);
        assert!(spec.launcher_args.iter().any(|arg| arg == "/work/project"));
        assert!(spec.launcher_args.contains(&"--no-network".to_string()));
        assert!(
            spec.launcher_args
                .iter()
                .any(|arg| arg == "TMPDIR=/tmp/own-harness-1000/test")
        );
        assert!(spec.label.contains("network: denied"));

        let open = sandbox.spec(&context(), false, &[]).expect("spec");
        assert!(!open.launcher_args.contains(&"--no-network".to_string()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_launcher_that_refuses_the_probe_is_unavailable() {
        let _serial = LAUNCHER_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = std::env::temp_dir().join(format!("guardrails-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let launcher = dir.join(LAUNCHER);
        std::fs::write(
            &launcher,
            "#!/bin/sh\necho 'landlock is not enabled' >&2\nexit 125\n",
        )
        .expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
        }
        let sandbox = Sandbox::load(&SandboxSettings {
            mode: SandboxMode::Preferred,
            launcher: Some(launcher),
            ..SandboxSettings::default()
        });
        assert!(!sandbox.is_enforced());
        assert!(
            sandbox.status().contains("not enabled"),
            "{}",
            sandbox.status()
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
