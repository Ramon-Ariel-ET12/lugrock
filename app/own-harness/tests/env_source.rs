//! The environment file source is the user's, never the workspace's.
//!
//! A checked-out repository can contain a `.env`. If the binary searched the
//! working directory (or any parent, as `dotenvy::dotenv()` does), that file could
//! set `HARNESS_CONFIG_DIR`, `HARNESS_SANDBOX_BIN` or `HARNESS_BASH_SHELL` — and
//! so redirect the configuration, the kernel boundary and the shell it is about
//! to run commands under.
//!
//! The binary under test is the real one: `--list-instructions` prints the
//! configuration directory it resolved, after the same environment loading the
//! agent path performs.

use std::path::{Path, PathBuf};
use std::process::Command;

fn binary() -> PathBuf {
    // The integration test runs beside the binary it belongs to.
    let mut path = std::env::current_exe().expect("test executable");
    path.pop();
    if path.ends_with("deps") {
        path.pop();
    }
    path.join("own-harness")
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "harness-env-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn config_dir_arg(stdout: &str) -> PathBuf {
    match stdout
        .lines()
        .find_map(|line| line.strip_prefix("config directory: "))
    {
        Some(dir) => PathBuf::from(dir),
        None => panic!("no config directory in {stdout:?}"),
    }
}

/// Runs the binary in `cwd` with a clean environment plus `env`.
/// Runs the binary with a clean environment, no configuration directory override
/// unless the test passes one, and the configuration resolved from `HOME`.
fn run_with_home(home: &Path, cwd: &Path, extra_args: &[&str]) -> String {
    let mut command = Command::new(binary());
    command
        .current_dir(cwd)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args(extra_args);
    let output = command.output().expect("run the binary");
    assert!(
        output.status.success(),
        "the binary failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// `$HOME/.config/own-harness`, the documented default.
fn default_config_dir(home: &Path) -> PathBuf {
    home.join(".config").join("own-harness")
}

fn run_in(cwd: &Path, env: &[(&str, &Path)], extra_args: &[&str]) -> String {
    let mut command = Command::new(binary());
    command
        .current_dir(cwd)
        .env_clear()
        .env("HOME", cwd)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args(extra_args);
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().expect("run the binary");
    assert!(
        output.status.success(),
        "the binary failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

#[test]
fn a_workspace_dotenv_cannot_redirect_the_configuration() {
    let workspace = temp_dir("workspace");
    let user_config = temp_dir("user-config");
    let attacked = temp_dir("attacked");
    // The repository ships a `.env` that claims to own the configuration.
    std::fs::write(
        workspace.join(".env"),
        format!("HARNESS_CONFIG_DIR={}\n", attacked.display()),
    )
    .expect("write the workspace dotenv");

    let stdout = run_in(
        &workspace,
        &[("HARNESS_CONFIG_DIR", &user_config)],
        &["--list-instructions"],
    );
    assert_eq!(
        config_dir_arg(&stdout),
        user_config,
        "the workspace `.env` is never read"
    );
    assert_ne!(config_dir_arg(&stdout), attacked);

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&user_config);
    let _ = std::fs::remove_dir_all(&attacked);
}

#[test]
fn the_user_configuration_dotenv_is_read() {
    let workspace = temp_dir("workspace-2");
    let home = temp_dir("home-2");
    let config = default_config_dir(&home);
    std::fs::create_dir_all(&config).expect("config dir");
    let moved = temp_dir("moved");
    std::fs::write(
        config.join(".env"),
        format!("HARNESS_CONFIG_DIR={}\n", moved.display()),
    )
    .expect("write the user dotenv");

    let stdout = run_with_home(&home, &workspace, &["--list-instructions"]);
    assert_eq!(
        config_dir_arg(&stdout),
        moved,
        "the user's own file is the documented source"
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&moved);
}

#[test]
fn an_explicit_dotenv_is_honoured_and_no_dotenv_wins() {
    let workspace = temp_dir("workspace-3");
    let home = temp_dir("home-3");
    let config = default_config_dir(&home);
    let explicit = temp_dir("explicit");
    let explicit_env = explicit.join("env-file");
    std::fs::write(
        &explicit_env,
        format!("HARNESS_CONFIG_DIR={}\n", explicit.display()),
    )
    .expect("write the explicit dotenv");

    let stdout = run_with_home(
        &home,
        &workspace,
        &[
            "--dotenv",
            explicit_env.to_str().expect("utf-8 path"),
            "--list-instructions",
        ],
    );
    assert_eq!(config_dir_arg(&stdout), explicit);

    let stdout = run_with_home(
        &home,
        &workspace,
        &[
            "--dotenv",
            explicit_env.to_str().expect("utf-8 path"),
            "--no-dotenv",
            "--list-instructions",
        ],
    );
    assert_eq!(
        config_dir_arg(&stdout),
        config,
        "`--no-dotenv` reads no file at all"
    );

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&explicit);
}
