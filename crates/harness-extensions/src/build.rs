//! Compiling a source package into a cache the user owns.
//!
//! Three rules shape this module:
//!
//! * **The package directory is never written.** It may be root-owned, and it is
//!   the thing a package upgrade replaces; `cargo` writes a lock file next to the
//!   manifest, so the build happens in a copy under the cache.
//! * **A build is only ever reused for the exact sources it was made from.** The
//!   cache directory is named after the fingerprint, so a changed package gets a
//!   new directory and the old one is never mistaken for current.
//! * **Compiling is code execution**, so a user package must be approved first
//!   (see [`crate::trust`]); a system package is trusted by provenance.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::discovery::Roots;
use crate::fingerprint::{self, Fingerprint};
use crate::manifest::{Manifest, Origin, Source};

/// Name of the marker that says a build directory is complete.
const MARKER: &str = ".built";

/// Variables a build needs. Everything else is dropped, so a package inherits
/// the user's shell environment only through this list.
const ENVIRONMENT: [&str; 13] = [
    "PATH",
    "HOME",
    "USER",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
];

/// Longest a build may take before it is killed.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(900);

/// A package that is ready to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The executable to spawn.
    pub executable: PathBuf,
    /// The source identity, when the package was compiled.
    pub fingerprint: Option<Fingerprint>,
    /// True when this call compiled it, false when the cache already had it or
    /// the package ships a binary.
    pub built: bool,
}

/// What went wrong while preparing a package.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BuildError {
    /// A user package's sources were never approved.
    #[error(
        "extension `{id}` is not trusted: it compiles before it runs. \
         Approve it with `/extensions trust {id}` (source {hash})"
    )]
    Untrusted {
        /// The package.
        id: String,
        /// The content hash the approval would cover.
        hash: String,
    },
    /// The package changed since it was approved.
    #[error(
        "extension `{id}` changed since it was approved (now {hash}); \
         approve the new sources with `/extensions trust {id}`"
    )]
    ChangedSinceApproval {
        /// The package.
        id: String,
        /// The new content hash.
        hash: String,
    },
    /// The cache directory could not be created or written.
    #[error("{}: {message}", path.display())]
    Cache {
        /// The path.
        path: PathBuf,
        /// What the operating system said.
        message: String,
    },
    /// A file in the package could not be read.
    #[error("{}: {message}", path.display())]
    Unreadable {
        /// The path.
        path: PathBuf,
        /// What the operating system said.
        message: String,
    },
    /// The source could not be copied into the cache.
    #[error("{}: {message}", path.display())]
    Copy {
        /// The source path.
        path: PathBuf,
        /// What the operating system said.
        message: String,
    },
    /// `cargo` is not installed.
    #[error(
        "extension `{id}` is written in Rust and `cargo` is not installed; \
         install `rust` or use a package that ships a prebuilt binary"
    )]
    NoCargo {
        /// The package.
        id: String,
    },
    /// The build did not finish in time.
    #[error("extension `{id}` did not build within {}s and was stopped", timeout.as_secs())]
    Timeout {
        /// The package.
        id: String,
        /// The budget it exceeded.
        timeout: Duration,
    },
    /// The build failed.
    #[error("extension `{id}` failed to build:\n{output}")]
    Failed {
        /// The package.
        id: String,
        /// The tail of what `cargo` printed.
        output: String,
    },
    /// The build succeeded but produced no executable with the expected name.
    #[error(
        "extension `{id}` built, but no executable `{expected}` was produced in {}; \
         name the binary target after the extension id",
        dir.display()
    )]
    NoExecutable {
        /// The package.
        id: String,
        /// The name the host looked for.
        expected: String,
        /// Where it looked.
        dir: PathBuf,
    },
}

/// Compiles and caches packages.
#[derive(Debug, Clone)]
pub struct Builder {
    cargo: PathBuf,
    timeout: Duration,
    offline: bool,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    /// Uses `cargo` from `PATH`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cargo: PathBuf::from("cargo"),
            timeout: DEFAULT_TIMEOUT,
            offline: false,
        }
    }

    /// Uses a specific `cargo`.
    #[must_use]
    pub fn with_cargo(mut self, cargo: impl Into<PathBuf>) -> Self {
        self.cargo = cargo.into();
        self
    }

    /// Sets the build budget.
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Refuses to use the network while building (only useful for a package
    /// whose dependencies are already vendored or cached).
    #[must_use]
    pub fn offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self
    }

    /// Makes a package runnable, compiling it if this exact source is new.
    ///
    /// # Errors
    ///
    /// Fails when a user package is not trusted, when `cargo` is missing, when
    /// the build fails or times out, or when the cache cannot be written.
    pub fn prepare(
        &self,
        package: &Manifest,
        roots: &Roots,
        trust: Option<&crate::trust::TrustStore>,
    ) -> Result<Prepared, BuildError> {
        let Origin::Source { .. } = &package.origin else {
            let Origin::Prebuilt { binary } = &package.origin else {
                unreachable!("the manifest guarantees exactly one origin");
            };
            let executable = package.dir.join(binary);
            return Ok(Prepared {
                executable,
                fingerprint: None,
                built: false,
            });
        };

        let fingerprint = self.fingerprint(package)?;

        if package.source == Source::User {
            let store = trust.ok_or_else(|| BuildError::Untrusted {
                id: package.id.clone(),
                hash: fingerprint.short().to_string(),
            })?;
            if !store.is_trusted(&package.id, &fingerprint.hash) {
                return Err(
                    if store.changed_since_approval(&package.id, &fingerprint.hash) {
                        BuildError::ChangedSinceApproval {
                            id: package.id.clone(),
                            hash: fingerprint.short().to_string(),
                        }
                    } else {
                        BuildError::Untrusted {
                            id: package.id.clone(),
                            hash: fingerprint.short().to_string(),
                        }
                    },
                );
            }
        }

        let build_dir = roots.build_dir(&package.id, fingerprint.short());
        if let Some(executable) = cached(&build_dir) {
            return Ok(Prepared {
                executable,
                fingerprint: Some(fingerprint),
                built: false,
            });
        }

        // A half-finished directory from a killed build must not be reused.
        if build_dir.exists() {
            std::fs::remove_dir_all(&build_dir).map_err(|error| BuildError::Cache {
                path: build_dir.clone(),
                message: error.to_string(),
            })?;
        }
        std::fs::create_dir_all(&build_dir).map_err(|error| BuildError::Cache {
            path: build_dir.clone(),
            message: error.to_string(),
        })?;

        copy_tree(&package.dir, &build_dir)?;
        link_sdk(&build_dir, &roots.sdk)?;
        self.compile(package, &build_dir)?;

        let release = build_dir.join("target").join("release");
        let executable = release.join(package.executable());
        if !is_executable(&executable) {
            return Err(BuildError::NoExecutable {
                id: package.id.clone(),
                expected: package.executable().to_string(),
                dir: release,
            });
        }
        let marker = build_dir.join(MARKER);
        std::fs::write(&marker, fingerprint.hash.as_bytes()).map_err(|error| {
            BuildError::Cache {
                path: marker,
                message: error.to_string(),
            }
        })?;
        Ok(Prepared {
            executable,
            fingerprint: Some(fingerprint),
            built: true,
        })
    }

    fn compile(&self, package: &Manifest, build_dir: &Path) -> Result<(), BuildError> {
        if which(&self.cargo).is_none() {
            return Err(BuildError::NoCargo {
                id: package.id.clone(),
            });
        }
        let Origin::Source { entry } = &package.origin else {
            return Ok(());
        };
        let manifest_path = build_dir.join(entry);
        let mut command = std::process::Command::new(&self.cargo);
        command
            .arg("build")
            .arg("--release")
            .arg("--manifest-path")
            .arg(&manifest_path)
            .current_dir(build_dir)
            .env_clear()
            .env("CARGO_TARGET_DIR", build_dir.join("target"))
            .env("CARGO_TERM_COLOR", "never")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        if self.offline {
            command.env("CARGO_NET_OFFLINE", "true");
        }
        for name in ENVIRONMENT {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let child = command.spawn().map_err(|error| BuildError::Failed {
            id: package.id.clone(),
            output: format!("could not start `{}`: {error}", self.cargo.display()),
        })?;
        let output = wait_with_timeout(child, self.timeout).ok_or_else(|| BuildError::Timeout {
            id: package.id.clone(),
            timeout: self.timeout,
        })?;
        if !output.status.success() {
            return Err(BuildError::Failed {
                id: package.id.clone(),
                output: tail(&String::from_utf8_lossy(&output.stderr), 40),
            });
        }
        Ok(())
    }

    /// The source identity a package would be built from right now.
    ///
    /// `/extensions trust` records exactly this hash, so an approval covers the
    /// bytes that will be compiled and not a guess about them.
    ///
    /// # Errors
    ///
    /// Fails when a file in the package cannot be read.
    pub fn fingerprint(&self, package: &Manifest) -> Result<Fingerprint, BuildError> {
        fingerprint::of(&package.dir, &self.rustc_version()).map_err(|error| {
            BuildError::Unreadable {
                path: package.dir.clone(),
                message: error.to_string(),
            }
        })
    }

    /// The compiler version, part of every fingerprint.
    #[must_use]
    pub fn rustc_version(&self) -> String {
        std::process::Command::new("rustc")
            .arg("-V")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map_or_else(
                || "unknown-rustc".to_string(),
                |output| String::from_utf8_lossy(&output.stdout).trim().to_string(),
            )
    }
}

fn cached(build_dir: &Path) -> Option<PathBuf> {
    if !build_dir.join(MARKER).is_file() {
        return None;
    }
    let release = build_dir.join("target").join("release");
    let mut candidates = std::fs::read_dir(&release)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| is_executable(path));
    let first = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    Some(first)
}

fn copy_tree(from: &Path, to: &Path) -> Result<(), BuildError> {
    let failure = |path: &Path, error: std::io::Error| BuildError::Copy {
        path: path.to_path_buf(),
        message: error.to_string(),
    };
    std::fs::create_dir_all(to).map_err(|error| failure(to, error))?;
    for entry in std::fs::read_dir(from).map_err(|error| failure(from, error))? {
        let entry = entry.map_err(|error| failure(from, error))?;
        let path = entry.path();
        let name = entry.file_name();
        if name == "target" || name == ".git" || name == ".hg" {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| failure(&path, error))?;
        let destination = to.join(&name);
        if metadata.is_symlink() {
            // A link is recreated as a link, never followed: a package may not
            // pull a file from outside itself into the build.
            let target = std::fs::read_link(&path).map_err(|error| failure(&path, error))?;
            std::os::unix::fs::symlink(target, &destination)
                .map_err(|error| failure(&destination, error))?;
        } else if metadata.is_dir() {
            copy_tree(&path, &destination)?;
        } else if metadata.is_file() {
            std::fs::copy(&path, &destination).map_err(|error| failure(&path, error))?;
        }
    }
    Ok(())
}

/// Makes `sdk/harness-api` resolve to the installed contract.
fn link_sdk(build_dir: &Path, sdk: &Path) -> Result<(), BuildError> {
    let link = build_dir.join("sdk");
    if link.exists() {
        return Ok(());
    }
    if !sdk.is_dir() {
        // A package that vendors its own contract needs no link; one that asks
        // for `sdk/harness-api` fails its own build with a clear error.
        return Ok(());
    }
    std::os::unix::fs::symlink(sdk, &link).map_err(|error| BuildError::Cache {
        path: link,
        message: error.to_string(),
    })
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
}

fn which(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return program.is_file().then(|| program.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

fn wait_with_timeout(
    mut child: std::process::Child,
    timeout: Duration,
) -> Option<std::process::Output> {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return child.wait_with_output().ok(),
            Ok(None) => {}
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn tail(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{self, Source};

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-build-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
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

    fn package(root: &Path, source: Source, id: &str, build: &str) -> Manifest {
        let base = match source {
            Source::System => root.join("system"),
            Source::User => root.join("user"),
        };
        let dir = base.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(manifest::MANIFEST_FILE),
            format!(
                "[extension]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\n\
                 api_version = \"{}\"\ncapabilities = [\"provider\"]\n\n[build]\n{build}\n",
                harness_api::API_VERSION
            ),
        )
        .unwrap();
        manifest::load(&dir, id, source, harness_api::API_VERSION).unwrap()
    }

    fn shell_package(root: &Path, source: Source, id: &str) -> Manifest {
        use std::os::unix::fs::PermissionsExt as _;
        let base = match source {
            Source::System => root.join("system"),
            Source::User => root.join("user"),
        };
        std::fs::create_dir_all(base.join(id).join("bin")).unwrap();
        let binary = base.join(id).join("bin").join(id);
        std::fs::write(&binary, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        package(root, source, id, &format!("binary = \"bin/{id}\""))
    }

    fn trust(roots: &Roots, id: &str) -> crate::trust::TrustStore {
        let mut store = crate::trust::TrustStore::load(&roots.config).unwrap();
        let fingerprint = fingerprint::of(&roots.user.join(id), "").unwrap();
        store.trust(id, &fingerprint.hash).unwrap();
        store
    }

    #[test]
    fn a_prebuilt_package_needs_no_build_and_no_trust() {
        let root = scratch("prebuilt");
        let roots = roots(&root);
        let package = shell_package(&root, Source::User, "demo");
        let prepared = Builder::new().prepare(&package, &roots, None).unwrap();
        assert!(!prepared.built);
        assert!(prepared.fingerprint.is_none());
        assert!(prepared.executable.ends_with("bin/demo"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_user_source_package_is_refused_until_it_is_trusted() {
        let root = scratch("untrusted");
        let roots = roots(&root);
        let package = package(&root, Source::User, "demo", "entry = \"Cargo.toml\"");
        std::fs::write(package.dir.join("Cargo.toml"), "[package]").unwrap();
        let error = Builder::new().prepare(&package, &roots, None).unwrap_err();
        assert!(matches!(error, BuildError::Untrusted { .. }), "{error}");
        assert!(error.to_string().contains("/extensions trust demo"));

        let store = crate::trust::TrustStore::load(&roots.config).unwrap();
        let error = Builder::new()
            .prepare(&package, &roots, Some(&store))
            .unwrap_err();
        assert!(matches!(error, BuildError::Untrusted { .. }));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_system_source_package_is_trusted_by_provenance() {
        let root = scratch("system");
        let roots = roots(&root);
        let package = package(&root, Source::System, "demo", "entry = \"Cargo.toml\"");
        std::fs::write(package.dir.join("Cargo.toml"), "[package]").unwrap();
        // No trust store at all: the refusal must not be `Untrusted`.
        let error = Builder::new().prepare(&package, &roots, None).unwrap_err();
        assert!(!matches!(error, BuildError::Untrusted { .. }), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_changed_package_is_reported_as_changed() {
        let root = scratch("changed");
        let roots = roots(&root);
        let package = package(&root, Source::User, "demo", "entry = \"Cargo.toml\"");
        std::fs::write(package.dir.join("Cargo.toml"), "[package]").unwrap();
        let store = trust(&roots, "demo");
        std::fs::write(package.dir.join("new.rs"), "changed").unwrap();
        let error = Builder::new()
            .prepare(&package, &roots, Some(&store))
            .unwrap_err();
        assert!(
            matches!(error, BuildError::ChangedSinceApproval { .. }),
            "{error}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_missing_cargo_is_named() {
        let root = scratch("nocargo");
        let roots = roots(&root);
        let package = package(&root, Source::System, "demo", "entry = \"Cargo.toml\"");
        std::fs::write(package.dir.join("Cargo.toml"), "[package]").unwrap();
        let error = Builder::new()
            .with_cargo(root.join("no-such-cargo"))
            .prepare(&package, &roots, None)
            .unwrap_err();
        assert!(matches!(error, BuildError::NoCargo { .. }), "{error}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_source_directory_is_copied_not_written() {
        let root = scratch("copy");
        let roots = roots(&root);
        let dir = package_dir(&root, Source::System, "demo");
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
        let package = package(&root, Source::System, "demo", "entry = \"Cargo.toml\"");
        let before = std::fs::read(dir.join("src/main.rs")).unwrap();
        let _ = Builder::new()
            .with_cargo(root.join("no-such-cargo"))
            .prepare(&package, &roots, None);
        // The build failed for a missing compiler, but the tree was copied first;
        // the package directory itself never gained a lock file or a target dir.
        assert_eq!(before, std::fs::read(dir.join("src/main.rs")).unwrap());
        assert!(!dir.join("Cargo.lock").exists());
        assert!(!dir.join("target").exists());
        let hash = fingerprint::of(&dir, &Builder::new().rustc_version()).unwrap();
        let copy = roots.build_dir("demo", hash.short());
        assert!(copy.join("src/main.rs").is_file());
        assert!(copy.join("sdk").is_symlink() || !roots.sdk.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn package_dir(root: &Path, source: Source, id: &str) -> PathBuf {
        match source {
            Source::System => root.join("system").join(id),
            Source::User => root.join("user").join(id),
        }
    }
}
