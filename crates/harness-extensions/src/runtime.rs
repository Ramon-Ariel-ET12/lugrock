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

use crate::build::{BuildError, Builder, Prepared};
use crate::discovery::{Diagnostic, Discovery, Roots, Severity, discover};
use crate::fingerprint::Fingerprint;
use crate::manifest::{Manifest, Origin, Source};
use crate::trust::{TrustError, TrustStore};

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
                path: self.roots.config.join(crate::trust::TRUST_FILE),
                message: format!("{error}; no extension is trusted until it is fixed"),
            });
        }
        all
    }

    /// Every discovered package with its readiness, in id order. Never compiles.
    #[must_use]
    pub fn states(&self) -> Vec<PackageState> {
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
    #[must_use]
    pub fn readiness(&self, package: &Manifest) -> Readiness {
        match &package.origin {
            Origin::Prebuilt { binary } => Readiness::Prebuilt(package.dir.join(binary)),
            Origin::Source { .. } => {
                let Ok(fingerprint) = self.builder.fingerprint(package) else {
                    return Readiness::Invalid;
                };
                if let Some(executable) = cached_executable(&self.roots, package, &fingerprint) {
                    return Readiness::Cached(executable);
                }
                if package.source == Source::User {
                    let trust = self.trust.lock().ok();
                    let trusted = trust
                        .as_ref()
                        .is_some_and(|store| store.is_trusted(&package.id, &fingerprint.hash));
                    if trusted {
                        return Readiness::NotBuilt;
                    }
                    let changed = trust.as_ref().is_some_and(|store| {
                        store.changed_since_approval(&package.id, &fingerprint.hash)
                    });
                    return if changed {
                        Readiness::ChangedSinceApproval {
                            hash: fingerprint.short().to_string(),
                        }
                    } else {
                        Readiness::Untrusted {
                            hash: fingerprint.short().to_string(),
                        }
                    };
                }
                Readiness::NotBuilt
            }
        }
    }

    /// Makes a package runnable, compiling only when this source is new.
    ///
    /// # Errors
    ///
    /// Fails when the package is unknown, untrusted, or does not build.
    pub fn prepare(&self, id: &str) -> Result<Prepared, BuildError> {
        let package = self.manifest(id).ok_or_else(|| BuildError::Unreadable {
            path: self.roots.user.join(id),
            message: format!("no extension `{id}` is discovered"),
        })?;
        let trust = self.trust.lock().ok();
        self.builder
            .prepare(&package, &self.roots, trust.as_deref())
    }

    /// Approves a user package's current sources, then prepares it.
    ///
    /// A system package needs no approval: it is installed by the distribution
    /// package. Approving one is refused rather than silently recorded, so the
    /// trust file only ever means "the user read this source".
    ///
    /// # Errors
    ///
    /// Fails when the package is unknown, is a system package, or does not build.
    pub fn approve(&self, id: &str) -> Result<Prepared, TrustThenBuild> {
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
        if matches!(package.origin, Origin::Prebuilt { .. }) {
            return Err(TrustThenBuild {
                id: id.to_string(),
                error: format!("extension `{id}` ships a prebuilt binary; it needs no approval"),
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
            path: self.roots.config.join(crate::trust::TRUST_FILE),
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
        let _ = writeln!(
            out,
            "extensions: {} system, {} user",
            self.roots.system.display(),
            self.roots.user.display()
        );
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

/// The build tree a fingerprint already has, when it is complete.
fn cached_executable(
    roots: &Roots,
    package: &Manifest,
    fingerprint: &Fingerprint,
) -> Option<PathBuf> {
    if matches!(package.origin, Origin::Prebuilt { .. }) {
        return None;
    }
    let build_dir = roots.build_dir(&package.id, fingerprint.short());
    if !build_dir.join(".built").is_file() {
        return None;
    }
    let executable = build_dir
        .join("target")
        .join("release")
        .join(package.executable());
    executable.is_file().then_some(executable)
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
