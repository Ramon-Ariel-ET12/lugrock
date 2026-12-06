//! `own-harness-sandbox`: apply an OS-level boundary to itself, then `exec`.
//!
//! The tool layer spawns
//!
//! ```text
//! own-harness-sandbox [--write PATH]… [--env KEY=VALUE]… [--no-network] -- program args…
//! ```
//!
//! instead of the program directly. This process:
//!
//! 1. queries the Landlock ABI the running kernel supports and refuses to run
//!    when the kernel has no Landlock at all,
//! 2. builds a ruleset that grants **read and execute everywhere**, **write only
//!    under the requested paths** (plus the devices a shell needs), and, with
//!    `--no-network`, **no TCP or UDP** (ABI 4+ for TCP, 10+ for UDP),
//! 3. restricts itself (`no_new_privs` is set by the crate), refusing to continue
//!    unless the kernel enforced the full ruleset,
//! 4. `exec`s the program, so the restriction is inherited by the whole tree.
//!
//! It is a boundary, not a permission decision: it knows nothing about modes or
//! rules, and it never widens what it was told. Exit codes: `0` success or a
//! successful probe, `64` a usage error, `125` the boundary could not be
//! established (the caller must report that and not run the command).
//!
//! `--probe` prints `landlock abi N` and exits; the extension uses it once to
//! report whether the boundary is real.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

const EXIT_USAGE: u8 = 64;
const EXIT_UNAVAILABLE: u8 = 125;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.iter().any(|arg| arg == "--probe") {
        return probe();
    }
    match parse(&args) {
        Ok(plan) => run(plan),
        Err(error) => {
            eprintln!("own-harness-sandbox: {error}");
            eprintln!(
                "usage: own-harness-sandbox [--write PATH]... [--env KEY=VALUE]... \
                 [--no-network] -- PROGRAM [ARGS...]"
            );
            ExitCode::from(EXIT_USAGE)
        }
    }
}

struct Plan {
    writes: Vec<PathBuf>,
    env: Vec<(OsString, OsString)>,
    deny_network: bool,
    program: OsString,
    args: Vec<OsString>,
}

fn parse(args: &[OsString]) -> Result<Plan, String> {
    let mut plan = Plan {
        writes: Vec::new(),
        env: Vec::new(),
        deny_network: false,
        program: OsString::new(),
        args: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].to_string_lossy().to_string();
        match arg.as_str() {
            "--" => {
                let rest = &args[index + 1..];
                let Some((program, tail)) = rest.split_first() else {
                    return Err("no program after `--`".to_string());
                };
                plan.program.clone_from(program);
                plan.args = tail.to_vec();
                return Ok(plan);
            }
            "--write" => {
                let Some(path) = args.get(index + 1) else {
                    return Err("`--write` needs a path".to_string());
                };
                plan.writes.push(PathBuf::from(path));
                index += 2;
            }
            "--env" => {
                let Some(spec) = args.get(index + 1).and_then(|arg| arg.to_str()) else {
                    return Err("`--env` needs KEY=VALUE".to_string());
                };
                let Some((key, value)) = spec.split_once('=') else {
                    return Err(format!("`--env {spec}` is not KEY=VALUE"));
                };
                plan.env.push((OsString::from(key), OsString::from(value)));
                index += 2;
            }
            "--no-network" => {
                plan.deny_network = true;
                index += 1;
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    Err("missing `--` and a program".to_string())
}

#[cfg(target_os = "linux")]
fn probe() -> ExitCode {
    use landlock::{ABI, Access, AccessFs, Ruleset, RulesetAttr, RulesetStatus};

    // The crate masks features the running kernel does not support; a probe that
    // comes back `FullyEnforced` is the honest answer to "is the boundary real?".
    let created = Ruleset::default().handle_access(AccessFs::from_all(ABI::V10));
    let created = match created.and_then(Ruleset::create) {
        Ok(created) => created,
        Err(error) => {
            eprintln!("landlock is not available on this kernel: {error}");
            return ExitCode::from(EXIT_UNAVAILABLE);
        }
    };
    match created.restrict_self() {
        Ok(status) if status.ruleset == RulesetStatus::FullyEnforced => {
            println!("landlock fully enforced");
            ExitCode::SUCCESS
        }
        Ok(status) => {
            eprintln!(
                "landlock is only partially enforceable on this kernel ({:?})",
                status.ruleset
            );
            ExitCode::from(EXIT_UNAVAILABLE)
        }
        Err(error) => {
            eprintln!("landlock is not available on this kernel: {error}");
            ExitCode::from(EXIT_UNAVAILABLE)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn probe() -> ExitCode {
    eprintln!("the OS-level boundary is implemented for Linux only");
    ExitCode::from(EXIT_UNAVAILABLE)
}

#[cfg(target_os = "linux")]
fn run(plan: Plan) -> ExitCode {
    use std::os::unix::process::CommandExt as _;

    use landlock::{
        ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus,
        Scope, path_beneath_rules,
    };

    // Newest ABI this crate knows; unsupported rights are masked for the running
    // kernel and the enforcement check below refuses anything but a full ruleset.
    let abi = ABI::V10;
    let mut ruleset = match Ruleset::default().handle_access(AccessFs::from_all(abi)) {
        Ok(ruleset) => ruleset,
        Err(error) => {
            eprintln!("own-harness-sandbox: cannot declare the file rules: {error}");
            return ExitCode::from(EXIT_UNAVAILABLE);
        }
    };
    ruleset = match ruleset.scope(Scope::from_all(abi)) {
        Ok(ruleset) => ruleset,
        Err(error) => {
            eprintln!("own-harness-sandbox: cannot declare the scopes: {error}");
            return ExitCode::from(EXIT_UNAVAILABLE);
        }
    };
    if plan.deny_network {
        ruleset = match ruleset.handle_access(AccessNet::from_all(abi)) {
            Ok(ruleset) => ruleset,
            Err(error) => {
                eprintln!("own-harness-sandbox: cannot declare the network rules: {error}");
                return ExitCode::from(EXIT_UNAVAILABLE);
            }
        };
    }
    let mut created = match ruleset.create() {
        Ok(created) => created,
        Err(error) => {
            eprintln!("own-harness-sandbox: cannot create the ruleset: {error}");
            return ExitCode::from(EXIT_UNAVAILABLE);
        }
    };
    created = match created.add_rules(path_beneath_rules(["/"], AccessFs::from_read(abi))) {
        Ok(created) => created,
        Err(error) => {
            eprintln!("own-harness-sandbox: cannot grant read access: {error}");
            return ExitCode::from(EXIT_UNAVAILABLE);
        }
    };
    // The devices a shell needs to redirect to. `/dev/stdout` and `/dev/stderr`
    // are symlinks into `/proc` and cannot take a rule, so they are not listed.
    let devices = [
        "/dev/null",
        "/dev/zero",
        "/dev/full",
        "/dev/tty",
        "/dev/pts",
        "/dev/shm",
    ];
    let mut writable: Vec<PathBuf> = plan.writes.clone();
    writable.extend(devices.iter().map(PathBuf::from));
    for path in writable {
        if !path.exists() {
            continue;
        }
        // `path_beneath_rules` narrows the rights to what the path can actually
        // take (a device or regular file gets file rights only); asking for
        // directory rights on `/dev/null` silently degrades the ruleset.
        created = match created.add_rules(path_beneath_rules(
            [path.as_path()],
            AccessFs::from_all(abi),
        )) {
            Ok(created) => created,
            Err(error) => {
                eprintln!(
                    "own-harness-sandbox: cannot grant write access to {}: {error}",
                    path.display()
                );
                return ExitCode::from(EXIT_UNAVAILABLE);
            }
        };
    }

    let status = match created.restrict_self() {
        Ok(status) => status,
        Err(error) => {
            eprintln!("own-harness-sandbox: cannot restrict this process: {error}");
            return ExitCode::from(EXIT_UNAVAILABLE);
        }
    };
    if status.ruleset != RulesetStatus::FullyEnforced {
        eprintln!(
            "own-harness-sandbox: the kernel enforced the ruleset only partially ({:?}); \
             refusing to run the command",
            status.ruleset
        );
        return ExitCode::from(EXIT_UNAVAILABLE);
    }

    // The launcher starts from a clean environment and applies only what the
    // plan names: a caller that invoked the launcher directly must not hand the
    // command every secret it happens to hold.
    let mut command = std::process::Command::new(&plan.program);
    command.args(&plan.args);
    command.env_clear();
    for key in guardrails::shell::ENVIRONMENT_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for (key, value) in plan.env {
        command.env(key, value);
    }
    let error = command.exec();
    eprintln!(
        "own-harness-sandbox: cannot run {}: {error}",
        plan.program.to_string_lossy()
    );
    ExitCode::from(EXIT_UNAVAILABLE)
}

#[cfg(not(target_os = "linux"))]
fn run(_plan: Plan) -> ExitCode {
    eprintln!("own-harness-sandbox: the OS-level boundary is implemented for Linux only");
    ExitCode::from(EXIT_UNAVAILABLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn the_plan_is_parsed_before_the_program() {
        let plan = parse(&args(&[
            "--write",
            "/work",
            "--write",
            "/tmp/x",
            "--env",
            "TMPDIR=/tmp/x",
            "--no-network",
            "--",
            "bash",
            "-c",
            "ls",
        ]))
        .expect("parse");
        assert_eq!(plan.writes.len(), 2);
        assert!(plan.deny_network);
        assert_eq!(plan.env, vec![("TMPDIR".into(), "/tmp/x".into())]);
        assert_eq!(plan.program, OsString::from("bash"));
        assert_eq!(plan.args, args(&["-c", "ls"]));
    }

    #[test]
    fn a_program_is_required_and_unknown_flags_are_refused() {
        assert!(parse(&args(&["--write", "/tmp"])).is_err());
        assert!(parse(&args(&["--", "bash"])).is_ok());
        assert!(parse(&args(&["--explode", "--", "bash"])).is_err());
        assert!(parse(&args(&["--env", "nope", "--", "bash"])).is_err());
    }
}
