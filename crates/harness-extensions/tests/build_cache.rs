//! The build cache against a real `cargo`.
//!
//! The unit tests cover the decisions; these cover the thing a decision is worth
//! nothing without — a package compiles, the cache is reused, a change produces a
//! new build, and the package it came from is byte-identical afterwards.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use harness_extensions::Source;
use harness_extensions::build::{BuildError, Builder};
use harness_extensions::discovery::Roots;
use harness_extensions::manifest;
use harness_extensions::trust::TrustStore;

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "harness-build-it-{label}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The tests shell out to the real toolchain, so they are skipped where there is
/// none — the unit tests already cover every branch that does not need it.
fn cargo_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        std::process::Command::new("cargo")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

fn roots(root: &Path) -> Roots {
    Roots {
        system: root.join("system"),
        user: root.join("user"),
        extra: Vec::new(),
        cache: root.join("cache"),
        config: root.join("config"),
        sdk: root.join("sdk"),
    }
}

/// Writes a source package with one binary target named after the id.
fn write_package(root: &Path, source: Source, id: &str, body: &str) -> PathBuf {
    let base = match source {
        Source::System => root.join("system"),
        Source::User => root.join("user"),
    };
    let dir = base.join(id);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join(manifest::MANIFEST_FILE),
        format!(
            "[extension]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\n\
             description = \"test package\"\napi_version = \"{}\"\n\
             capabilities = [\"provider\"]\n\n[build]\nentry = \"Cargo.toml\"\n",
            harness_api::API_VERSION
        ),
    )
    .unwrap();
    std::fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[package]\nname = \"{id}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [[bin]]\nname = \"{id}\"\npath = \"src/main.rs\"\n\n[workspace]\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.join("src/main.rs"), body).unwrap();
    dir
}

fn load(dir: &Path, source: Source) -> manifest::Manifest {
    let id = dir.file_name().unwrap().to_str().unwrap();
    manifest::load(dir, id, source, harness_api::API_VERSION).unwrap()
}

fn tree(dir: &Path) -> Vec<(PathBuf, std::time::SystemTime, Vec<u8>)> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let entry = entry.unwrap();
            let metadata = std::fs::symlink_metadata(entry.path()).unwrap();
            if metadata.is_dir() {
                stack.push(entry.path());
            } else {
                files.push((
                    entry.path(),
                    metadata.modified().unwrap(),
                    std::fs::read(entry.path()).unwrap_or_default(),
                ));
            }
        }
    }
    files.sort();
    files
}

#[test]
fn a_system_package_builds_runs_and_is_reused_from_the_cache() {
    if !cargo_available() {
        eprintln!("skipped: no cargo in PATH");
        return;
    }
    let root = scratch("cache");
    let roots = roots(&root);
    let dir = write_package(
        &root,
        Source::System,
        "hello-pkg",
        "fn main() { println!(\"hello from the package\"); }",
    );
    let package = load(&dir, Source::System);
    let before = tree(&dir);

    let first = Builder::new().prepare(&package, &roots, None).unwrap();
    assert!(first.built, "the first preparation compiles");
    let output = std::process::Command::new(&first.executable)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "hello from the package"
    );
    assert!(first.executable.starts_with(&roots.cache));

    let second = Builder::new().prepare(&package, &roots, None).unwrap();
    assert!(!second.built, "an unchanged package is not rebuilt");
    assert_eq!(first.executable, second.executable);

    // The package directory is exactly as the package manager installed it.
    assert_eq!(before, tree(&dir));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_changed_package_gets_a_new_build_and_keeps_the_old_one() {
    if !cargo_available() {
        eprintln!("skipped: no cargo in PATH");
        return;
    }
    let root = scratch("changed");
    let roots = roots(&root);
    let dir = write_package(
        &root,
        Source::System,
        "hello-pkg",
        "fn main() { println!(\"one\"); }",
    );
    let package = load(&dir, Source::System);
    let first = Builder::new().prepare(&package, &roots, None).unwrap();

    std::fs::write(dir.join("src/main.rs"), "fn main() { println!(\"two\"); }").unwrap();
    let second = Builder::new().prepare(&package, &roots, None).unwrap();
    assert!(second.built);
    assert_ne!(first.executable, second.executable);
    assert!(
        first.executable.exists(),
        "the previous build stays until it is cleaned"
    );
    let output = std::process::Command::new(&second.executable)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "two");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_broken_package_reports_the_compiler_error_and_leaves_no_marker() {
    if !cargo_available() {
        eprintln!("skipped: no cargo in PATH");
        return;
    }
    let root = scratch("broken");
    let roots = roots(&root);
    let dir = write_package(&root, Source::System, "broken-pkg", "fn main() { nope }");
    let package = load(&dir, Source::System);
    let error = Builder::new().prepare(&package, &roots, None).unwrap_err();
    let BuildError::Failed { output, .. } = &error else {
        panic!("expected a build failure, got {error}");
    };
    assert!(output.contains("nope"), "{output}");
    // The cache does not claim this build is usable.
    for entry in std::fs::read_dir(&roots.cache).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_dir() {
            assert!(!entry.path().join(".built").exists());
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_build_that_writes_more_than_a_pipe_buffer_does_not_deadlock() {
    if !cargo_available() {
        eprintln!("skipped: no cargo in PATH");
        return;
    }
    let root = scratch("noisy");
    let roots = roots(&root);
    let dir = write_package(&root, Source::System, "noisy-pkg", "fn main() {}");
    // A build script whose stderr is far larger than a pipe buffer. Reading the
    // output only after the child exits would deadlock: the child blocks on
    // `write` while the parent waits for it to exit.
    std::fs::write(
        dir.join("build.rs"),
        "fn main() {\n    let line = \"x\".repeat(200);\n    for _ in 0..40_000 {\n        eprintln!(\"{line}\");\n    }\n}\n",
    )
    .unwrap();
    let package = load(&dir, Source::System);
    let prepared = Builder::new()
        .with_timeout(std::time::Duration::from_secs(120))
        .prepare(&package, &roots, None)
        .expect("a noisy build still finishes");
    assert!(prepared.built);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_package_that_uses_the_installed_contract_builds() {
    if !cargo_available() {
        eprintln!("skipped: no cargo in PATH");
        return;
    }
    let root = scratch("sdk");
    let roots = roots(&root);
    // The contract the package compiles against, copied out of this workspace:
    // the package must build against a *read-only* SDK outside itself.
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("harness-api");
    for file in ["Cargo.toml", "src/lib.rs", "src/interaction.rs"] {
        let destination = roots.sdk.join("harness-api").join(file);
        std::fs::create_dir_all(destination.parent().unwrap()).unwrap();
        std::fs::copy(source.join(file), &destination).unwrap();
    }
    // A minimal contract, so the test does not depend on the crate's internals.
    std::fs::write(
        roots.sdk.join("harness-api/src/lib.rs"),
        "pub const API_VERSION: &str = \"1\";\n",
    )
    .unwrap();
    std::fs::write(
        roots.sdk.join("harness-api/Cargo.toml"),
        "[package]\nname = \"harness-api\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();

    let dir = write_package(
        &root,
        Source::System,
        "uses-sdk",
        "fn main() { println!(\"{}\", harness_api::API_VERSION); }",
    );
    std::fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"uses-sdk\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [[bin]]\nname = \"uses-sdk\"\npath = \"src/main.rs\"\n\n\
         [dependencies]\nharness-api = { path = \"sdk/harness-api\" }\n\n[workspace]\n",
    )
    .unwrap();
    let package = load(&dir, Source::System);
    let prepared = Builder::new().prepare(&package, &roots, None).unwrap();
    let output = std::process::Command::new(&prepared.executable)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        harness_api::API_VERSION
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_user_package_is_rebuilt_only_after_it_is_approved() {
    if !cargo_available() {
        eprintln!("skipped: no cargo in PATH");
        return;
    }
    let root = scratch("approval");
    let roots = roots(&root);
    let dir = write_package(
        &root,
        Source::User,
        "user-pkg",
        "fn main() { println!(\"trusted\"); }",
    );
    let package = load(&dir, Source::User);

    let error = Builder::new().prepare(&package, &roots, None).unwrap_err();
    assert!(matches!(error, BuildError::Untrusted { .. }));
    assert!(!roots.cache.join("user-pkg").exists() || !dir.join("target").exists());

    let mut store = TrustStore::load(&roots.config).unwrap();
    // The approval is the hash the builder will build from — content, contract
    // version and toolchain — never a guess about the bytes.
    let approved = Builder::new().fingerprint(&package).unwrap();
    store.trust("user-pkg", &approved.hash).unwrap();
    let prepared = Builder::new()
        .prepare(&package, &roots, Some(&store))
        .unwrap();
    assert!(prepared.built);
    std::fs::remove_dir_all(&root).unwrap();
}
