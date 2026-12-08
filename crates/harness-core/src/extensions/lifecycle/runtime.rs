//! The extension set as the application uses it: discover, decide, prepare,
//! report.
//!
//! One object owns the roots, the build cache and the trust store, so the listing
//! (`--list-extensions`), the `/extensions` command and the host that spawns a
//! package all read the same answer. Nothing here spawns a process; it decides
//! what *could* run and why it could not.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};

use crate::extensions::discovery::{Diagnostic, Discovery, Roots, Severity, discover};
use crate::extensions::loading::build::{BuildError, Builder, Prepared};
use crate::extensions::loading::fingerprint::Fingerprint;
use crate::extensions::loading::manifest::{Manifest, Origin, Source};
use crate::extensions::loading::trust::{TrustError, TrustStore};

/// Why a package is not ready to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Readiness {
    /// A prebuilt executable the package ships.
    Prebuilt(PathBuf),
    /// A build tree this exact source already has.
    Cached(PathBuf),
    /// A source package that has never been built here.
    NotBuilt,
    /// A user package with no approval.
    Untrusted {
        /// The hash an approval would cover.
        hash: String,
    },
    /// A user package whose sources changed after approval.
    ChangedSinceApproval {
        /// The hash the current sources have.
        hash: String,
    },
    /// Its manifest could not be used, so it is not in the discovered set.
    Invalid,
}

impl Readiness {
    /// The word a listing prints.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Prebuilt(_) => "prebuilt",
            Self::Cached(_) => "built",
            Self::NotBuilt => "not built",
            Self::Untrusted { .. } => "needs trust",
            Self::ChangedSinceApproval { .. } => "changed",
            Self::Invalid => "invalid",
        }
    }

    /// True when the package can run without compiling anything now.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Prebuilt(_) | Self::Cached(_))
    }
}

/// One line of `--list-extensions` and of `/extensions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageState {
    /// The package.
    pub manifest: Manifest,
    /// Whether it can run now, and if not why.
    pub readiness: Readiness,
}

/// The extension set, shared by the application and its commands.
#[derive(Debug)]
pub struct ExtensionRuntime {
    roots: Roots,
    builder: Builder,
    trust: Mutex<TrustStore>,
    trust_error: Option<String>,
    discovery: RwLock<Discovery>,
}

impl ExtensionRuntime {
    /// Discovers both roots and loads the approvals.
    #[must_use]
    pub fn load(roots: Roots) -> Self {
        let (trust, trust_error) = match TrustStore::load(&roots.config) {
            Ok(store) => (store, None),
            Err(error) => (
                TrustStore::load_or_empty(&roots.config),
                Some(format!("{error}")),
            ),
        };
        let discovery = discover(&roots);
        Self {
            roots,
            builder: Builder::new(),
            trust: Mutex::new(trust),
            trust_error,
            discovery: RwLock::new(discovery),
        }
    }

    /// Replaces the builder (a test, or a specific `cargo`).
    #[must_use]
    pub fn with_builder(mut self, builder: Builder) -> Self {
        self.builder = builder;
        self
    }

    /// The directories in use.
    #[must_use]
    pub fn roots(&self) -> &Roots {
        &self.roots
    }

    /// Re-reads both roots. Cheap enough to call on every `/reload`.
    pub fn rediscover(&self) {
        let discovery = discover(&self.roots);
        if let Ok(mut current) = self.discovery.write() {
            *current = discovery;
        }
    }

    /// Diagnostics, including a broken trust file.
    #[must_use]
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        let mut all = self
            .discovery
            .read()
            .map(|discovery| discovery.diagnostics.clone())
            .unwrap_or_default();
        if let Some(error) = &self.trust_error {
            all.push(Diagnostic {
                severity: Severity::Warning,
                source: None,
                path: self
                    .roots
                    .config
                    .join(crate::extensions::loading::trust::TRUST_FILE),
                message: format!("{error}; no extension is trusted until it is fixed"),
            });
        }
        all
    }

    /// Every discovered package with its readiness, in id order. Never compiles.
    ///
    /// Both roots are re-read first: a package installed while the application is
    /// running appears here without a restart, and `/extensions` answers with
    /// what is on disk now. Reading directories and hashing sources is all that
    /// happens — nothing is built or executed.
    #[must_use]
    pub fn states(&self) -> Vec<PackageState> {
        self.rediscover();
        let Ok(discovery) = self.discovery.read() else {
            return Vec::new();
        };
        discovery
            .packages
            .iter()
            .map(|package| PackageState {
                manifest: package.clone(),
                readiness: self.readiness(package),
            })
            .collect()
    }

    /// One package, by id.
    #[must_use]
    pub fn manifest(&self, id: &str) -> Option<Manifest> {
        self.discovery
            .read()
            .ok()
            .and_then(|discovery| discovery.get(id).cloned())
    }

    /// Computes what would have to happen for a package to run — without doing
    /// it, and without writing anything.
    ///
    /// Approval comes before the build cache for a user package: forgetting an
    /// approval must be visible as `needs trust` even when a build of exactly
    /// those sources is still on disk, because it is the approval that decides
    /// whether the package may run.
    #[must_use]
    pub fn readiness(&self, package: &Manifest) -> Readiness {
        match &package.origin {
            Origin::Prebuilt { binary } => {
                if package.source == Source::System {
                    return Readiness::Prebuilt(package.dir.join(binary));
                }
                let Ok(fingerprint) = self.builder.fingerprint(package) else {
                    return Readiness::Invalid;
                };
                self.approval(package, &fingerprint)
                    .unwrap_or(Readiness::Prebuilt(package.dir.join(binary)))
            }
            Origin::Source { .. } => {
                let Ok(fingerprint) = self.builder.fingerprint(package) else {
                    return Readiness::Invalid;
                };
                if let Some(readiness) = self.approval(package, &fingerprint) {
                    return readiness;
                }
                if let Some(executable) = cached_executable(&self.roots, package, &fingerprint) {
                    return Readiness::Cached(executable);
                }
                Readiness::NotBuilt
            }
        }
    }

    /// `Some(why it is not approved)` for a user package without a current
    /// approval; `None` when it may run (system provenance or a matching hash).
    fn approval(&self, package: &Manifest, fingerprint: &Fingerprint) -> Option<Readiness> {
        if package.source == Source::System {
            return None;
        }
        let trust = self.trust.lock().ok();
        if trust
            .as_ref()
            .is_some_and(|store| store.is_trusted(&package.id, &fingerprint.hash))
        {
            return None;
        }
        let changed = trust
            .as_ref()
            .is_some_and(|store| store.changed_since_approval(&package.id, &fingerprint.hash));
        Some(if changed {
            Readiness::ChangedSinceApproval {
                hash: fingerprint.short().to_string(),
            }
        } else {
            Readiness::Untrusted {
                hash: fingerprint.short().to_string(),
            }
        })
    }

    /// Makes a package runnable, compiling only when this source is new.
    ///
    /// # Errors
    ///
    /// Fails when the package is unknown, unapproved, or does not build.
    pub fn prepare(&self, id: &str) -> Result<Prepared, BuildError> {
        self.rediscover();
        let package = self.manifest(id).ok_or_else(|| BuildError::Unreadable {
            path: self.roots.user.join(id),
            message: format!("no extension `{id}` is discovered"),
        })?;
        let trust = self.trust.lock().ok();
        self.builder
            .prepare(&package, &self.roots, trust.as_deref())
    }

    /// Approves a user package (source or prebuilt), then prepares it.
    ///
    /// A system package needs no approval: it is installed by the distribution
    /// package. Approving one is refused rather than silently recorded, so the
    /// trust file only ever means "the user approved these files".
    ///
    /// # Errors
    ///
    /// Fails when the package is unknown, is a system package, or does not build.
    pub fn approve(&self, id: &str) -> Result<Prepared, TrustThenBuild> {
        self.rediscover();
        let package = self.manifest(id).ok_or_else(|| TrustThenBuild {
            id: id.to_string(),
            error: format!("no extension `{id}` is discovered"),
        })?;
        if package.source == Source::System {
            return Err(TrustThenBuild {
                id: id.to_string(),
                error: format!(
                    "extension `{id}` is installed system-wide by the package manager; \
                     it needs no approval"
                ),
            });
        }
        let fingerprint = self
            .builder
            .fingerprint(&package)
            .map_err(|error| TrustThenBuild {
                id: id.to_string(),
                error: format!("{error}"),
            })?;
        {
            let mut trust = self.trust.lock().map_err(|_| TrustThenBuild {
                id: id.to_string(),
                error: "the trust store is unavailable".to_string(),
            })?;
            trust
                .trust(&package.id, &fingerprint.hash)
                .map_err(|error: TrustError| TrustThenBuild {
                    id: id.to_string(),
                    error: format!("{error}"),
                })?;
        }
        self.prepare(id).map_err(|error| TrustThenBuild {
            id: id.to_string(),
            error: format!("{error}"),
        })
    }

    /// Drops an approval.
    ///
    /// # Errors
    ///
    /// Fails when the trust file cannot be written.
    pub fn forget(&self, id: &str) -> Result<(), TrustError> {
        let mut trust = self.trust.lock().map_err(|_| TrustError::Unwritable {
            path: self
                .roots
                .config
                .join(crate::extensions::loading::trust::TRUST_FILE),
            message: "the trust store is unavailable".to_string(),
        })?;
        trust.forget(id)
    }

    /// Ids the user approved.
    #[must_use]
    pub fn approved(&self) -> Vec<String> {
        self.trust
            .lock()
            .map(|store| store.approved().into_iter().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// The rows `--list-extensions` prints.
    #[must_use]
    pub fn listing(&self) -> String {
        let states = self.states();
        let mut out = String::new();
        let _ = writeln!(out, "system: {}", self.roots.system.display());
        let _ = writeln!(out, "user:   {}", self.roots.user.display());
        for extra in &self.roots.extra {
            let _ = writeln!(out, "extra:  {}", extra.display());
        }
        if states.is_empty() {
            out.push_str("no extension is installed in either directory\n");
        }
        for state in &states {
            let capabilities = state
                .manifest
                .capabilities
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(",");
            let _ = writeln!(
                out,
                "{:<20} {:<9} {:<10} {:<9} {}",
                state.manifest.id,
                state.manifest.version,
                state.manifest.source.as_str(),
                state.readiness.as_str(),
                capabilities
            );
            if let Some(note) = readiness_note(&state.readiness, &state.manifest) {
                let _ = writeln!(out, "{:<20} {note}", "");
            }
        }
        for diagnostic in self.diagnostics() {
            let _ = writeln!(out, "{diagnostic}");
        }
        out
    }
}

/// An approval was refused or the build after it failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("extension `{id}`: {error}")]
pub struct TrustThenBuild {
    /// The package.
    pub id: String,
    /// What went wrong.
    pub error: String,
}

/// The build tree a fingerprint already has, when it is complete and names this
/// package's executable.
fn cached_executable(
    roots: &Roots,
    package: &Manifest,
    fingerprint: &Fingerprint,
) -> Option<PathBuf> {
    if matches!(package.origin, Origin::Prebuilt { .. }) {
        return None;
    }
    let build_dir = roots.build_dir(&package.id, fingerprint.short());
    crate::extensions::loading::build::cached_for(package, &build_dir, &fingerprint.hash)
}

fn readiness_note(readiness: &Readiness, manifest: &Manifest) -> Option<String> {
    match readiness {
        Readiness::Untrusted { hash } => Some(format!(
            "not trusted: /extensions trust {} (source {hash})",
            manifest.id
        )),
        Readiness::ChangedSinceApproval { hash } => Some(format!(
            "changed since approval (now {hash}): /extensions trust {}",
            manifest.id
        )),
        Readiness::Invalid => Some("the manifest could not be read".to_string()),
        _ => None,
    }
}

/// True when `path` is inside `root`, for the read-only assertion in tests.
#[must_use]
pub fn is_within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::loading::manifest::{self, MANIFEST_FILE};
    use std::os::unix::fs::PermissionsExt as _;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-runtime-{label}-{}-{}",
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

    /// A user source package whose build tree is already complete.
    fn built_package(roots: &Roots) -> (Manifest, Fingerprint) {
        let dir = roots.user.join("demo");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(MANIFEST_FILE),
            format!(
                "[extension]\nid = \"demo\"\nname = \"Demo\"\nversion = \"1.0.0\"\n\
                 api_version = \"{}\"\ncapabilities = [\"provider\"]\n\n\
                 [build]\nentry = \"Cargo.toml\"\n",
                crate::api::API_VERSION
            ),
        )
        .unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        let package = manifest::load(&dir, "demo", Source::User, crate::api::API_VERSION).unwrap();
        let fingerprint = Builder::new().fingerprint(&package).unwrap();
        let build = roots.build_dir("demo", fingerprint.short());
        let executable = build.join("target/release/demo");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::write(&executable, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(build.join(".built"), &fingerprint.hash).unwrap();
        (package, fingerprint)
    }

    #[test]
    fn a_forgotten_approval_hides_a_build_that_is_still_on_disk() {
        let root = scratch("forget");
        let roots = roots(&root);
        let (package, fingerprint) = built_package(&roots);
        let mut store = TrustStore::load(&roots.config).unwrap();
        store.trust("demo", &fingerprint.hash).unwrap();

        let runtime = ExtensionRuntime::load(roots.clone());
        assert!(matches!(runtime.readiness(&package), Readiness::Cached(_)));

        runtime.forget("demo").unwrap();
        assert!(
            matches!(runtime.readiness(&package), Readiness::Untrusted { .. }),
            "the approval decides, not the directory in the cache"
        );
        assert!(matches!(
            runtime.prepare("demo"),
            Err(BuildError::Untrusted { .. })
        ));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_listing_rediscovers_a_package_added_after_load() {
        let root = scratch("rediscover");
        let roots = roots(&root);
        let runtime = ExtensionRuntime::load(roots.clone());
        assert!(runtime.states().is_empty());

        let dir = roots.user.join("late");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(MANIFEST_FILE),
            format!(
                "[extension]\nid = \"late\"\nname = \"Late\"\nversion = \"1.0.0\"\n\
                 api_version = \"{}\"\ncapabilities = [\"provider\"]\n\n\
                 [build]\nentry = \"Cargo.toml\"\n",
                crate::api::API_VERSION
            ),
        )
        .unwrap();
        assert_eq!(runtime.states().len(), 1);
        assert_eq!(runtime.states()[0].manifest.id, "late");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
