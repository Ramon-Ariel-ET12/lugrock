//! Where packages come from, and which one wins.
//!
//! Two roots are searched independently — the package's read-only system
//! directory and the user's configuration directory. They are never linked or
//! copied into each other, so a package upgrade or removal cannot touch a user's
//! extension, and one user's extension directory is never visible to another.
//!
//! Precedence is by id: a user package overrides a system package with the same
//! id, and the override is reported. Everything else is independent.

use std::path::{Path, PathBuf};

use crate::extensions::loading::manifest::{self, Manifest, ManifestError, Source};

/// Directories the extension system reads and writes.
///
/// The system root holds executables, so it lives under `/usr/lib`; the SDK a
/// package compiles against is data, so it lives under `/usr/share`. They are
/// resolved separately: one prefix with two children would force the SDK into
/// the executable directory (or the other way round).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots {
    /// Read-only packages installed by the distribution package.
    pub system: PathBuf,
    /// Packages the user installed or wrote.
    pub user: PathBuf,
    /// Further user roots, searched after [`Roots::user`].
    ///
    /// A development or test seam (`--extension-dir`): every directory here is
    /// treated exactly like the user's own, so a package found in one needs
    /// approval before it compiles.
    pub extra: Vec<PathBuf>,
    /// Build trees and executables
    /// (`<cache dir>/own-harness/extensions/<id>/<fingerprint>`). Never inside
    /// either extension root.
    pub cache: PathBuf,
    /// The configuration directory (`credentials.json`, sessions, …).
    pub config: PathBuf,
    /// Copies of the contract an extension compiles against.
    pub sdk: PathBuf,
}

/// Environment overrides, so the whole layout is reproducible in a test.
pub const CONFIG_DIR_ENV: &str = "HARNESS_CONFIG_DIR";
/// Cache directory override.
pub const CACHE_DIR_ENV: &str = "HARNESS_CACHE_DIR";
/// System extension root override.
pub const SYSTEM_EXTENSIONS_ENV: &str = "HARNESS_SYSTEM_EXTENSIONS";
/// Contract source directory override.
pub const SDK_DIR_ENV: &str = "HARNESS_SDK_DIR";

/// Where the distribution package installs its bundled extension packages.
pub const SYSTEM_EXTENSIONS: &str = "/usr/lib/own-harness/extensions";

/// Where the distribution package installs the contract and the protocol an
/// extension compiles against.
pub const SYSTEM_SDK: &str = "/usr/share/own-harness/sdk";

impl Roots {
    /// Resolves the layout from the environment and the defaults.
    ///
    /// `config` is passed in because the application already resolved it (an
    /// environment file may have redirected it): one caller, one answer.
    #[must_use]
    pub fn resolve(config: PathBuf) -> Self {
        let system = std::env::var_os(SYSTEM_EXTENSIONS_ENV)
            .filter(|value| !value.is_empty())
            .map_or_else(|| PathBuf::from(SYSTEM_EXTENSIONS), PathBuf::from);
        let cache = std::env::var_os(CACHE_DIR_ENV)
            .filter(|value| !value.is_empty())
            .map_or_else(default_cache_dir, PathBuf::from);
        let sdk = std::env::var_os(SDK_DIR_ENV)
            .filter(|value| !value.is_empty())
            .map_or_else(|| PathBuf::from(SYSTEM_SDK), PathBuf::from);
        Self {
            system,
            user: config.join("extensions"),
            extra: Vec::new(),
            cache,
            config,
            sdk,
        }
    }

    /// The build tree of one package at one fingerprint.
    #[must_use]
    pub fn build_dir(&self, id: &str, fingerprint: &str) -> PathBuf {
        self.cache.join(id).join(fingerprint)
    }
}

fn default_cache_dir() -> PathBuf {
    let base = if let Some(dir) = std::env::var_os("XDG_CACHE_HOME")
        && !dir.is_empty()
    {
        PathBuf::from(dir)
    } else if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        PathBuf::from(home).join(".cache")
    } else {
        PathBuf::from("cache")
    };
    base.join("own-harness").join("extensions")
}

/// How much a diagnostic matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// Worth knowing, nothing to fix.
    Note,
    /// Something was ignored.
    Warning,
    /// A package cannot be used.
    Error,
}

impl Severity {
    /// The word a listing prints.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

/// One thing discovery wants the user to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// How much it matters.
    pub severity: Severity,
    /// The root it came from, when it came from one.
    pub source: Option<Source>,
    /// The path it concerns.
    pub path: PathBuf,
    /// What happened.
    pub message: String,
}

impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let origin = self
            .source
            .map_or_else(|| "-".to_string(), |source| source.as_str().to_string());
        write!(
            f,
            "{} [{origin}] {}: {}",
            self.severity.as_str(),
            self.path.display(),
            self.message
        )
    }
}

/// Packages found in both roots, in id order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// Usable packages, one per id, user shadowing system.
    pub packages: Vec<Manifest>,
    /// Everything that could not be loaded or that the user should know.
    pub diagnostics: Vec<Diagnostic>,
}

impl Discovery {
    /// Looks up a package by id.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Manifest> {
        self.packages.iter().find(|package| package.id == id)
    }

    /// Ids in discovery order.
    #[must_use]
    pub fn ids(&self) -> Vec<&str> {
        self.packages
            .iter()
            .map(|package| package.id.as_str())
            .collect()
    }

    /// Diagnostics at error severity.
    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.severity == Severity::Error)
    }
}

/// Reads both roots. A missing root is a note, never an error.
///
/// The system root is only ever opened for reading: nothing in this module (or
/// the build that follows) writes there, whether or not the caller could.
#[must_use]
pub fn discover(roots: &Roots) -> Discovery {
    let mut discovery = Discovery::default();
    let api_version = crate::api::API_VERSION;
    let mut found: Vec<Manifest> = Vec::new();

    let mut search: Vec<(Source, &PathBuf)> = vec![(Source::System, &roots.system)];
    search.push((Source::User, &roots.user));
    search.extend(roots.extra.iter().map(|root| (Source::User, root)));

    for (source, root) in search {
        match std::fs::read_dir(root) {
            Ok(entries) => {
                let mut dirs: Vec<PathBuf> = Vec::new();
                for entry in entries {
                    match entry {
                        Ok(entry) => dirs.push(entry.path()),
                        Err(error) => discovery.diagnostics.push(Diagnostic {
                            severity: Severity::Warning,
                            source: Some(source),
                            path: root.clone(),
                            message: format!("one directory entry could not be read: {error}"),
                        }),
                    }
                }
                dirs.sort();
                for dir in dirs {
                    collect(
                        &dir,
                        source,
                        api_version,
                        &mut found,
                        &mut discovery.diagnostics,
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                discovery.diagnostics.push(Diagnostic {
                    severity: Severity::Note,
                    source: Some(source),
                    path: root.clone(),
                    message: "no extensions installed here".to_string(),
                });
            }
            Err(error) => discovery.diagnostics.push(Diagnostic {
                severity: Severity::Warning,
                source: Some(source),
                path: root.clone(),
                message: format!("the extension directory could not be read: {error}"),
            }),
        }
    }

    // User packages shadow system packages with the same id. The filesystem
    // decides, not a field: the id must equal the directory name.
    for package in found {
        match discovery
            .packages
            .iter()
            .position(|existing| existing.id == package.id)
        {
            Some(index) if discovery.packages[index].source >= package.source => {
                discovery.diagnostics.push(Diagnostic {
                    severity: Severity::Warning,
                    source: Some(package.source),
                    path: package.dir.clone(),
                    message: format!(
                        "duplicate extension id `{}`; keeping {}",
                        package.id,
                        discovery.packages[index].dir.display()
                    ),
                });
            }
            Some(index) => {
                let shadowed = discovery.packages.swap_remove(index);
                discovery.diagnostics.push(Diagnostic {
                    severity: Severity::Note,
                    source: Some(package.source),
                    path: package.dir.clone(),
                    message: format!(
                        "extension `{}` overrides the {} package at {}",
                        package.id,
                        shadowed.source.as_str(),
                        shadowed.dir.display()
                    ),
                });
                discovery.packages.push(package);
            }
            None => discovery.packages.push(package),
        }
    }
    discovery
        .packages
        .sort_by(|left, right| left.id.cmp(&right.id));
    discovery
}

fn collect(
    dir: &Path,
    source: Source,
    api_version: &str,
    found: &mut Vec<Manifest>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let Some(name) = dir.file_name().and_then(|name| name.to_str()) else {
        diagnostics.push(Diagnostic {
            severity: Severity::Warning,
            source: Some(source),
            path: dir.to_path_buf(),
            message: "the directory name is not valid UTF-8, so it cannot be an extension id"
                .to_string(),
        });
        return;
    };
    if name.starts_with('.') {
        return;
    }
    let is_dir = std::fs::metadata(dir).is_ok_and(|metadata| metadata.is_dir());
    if !is_dir {
        return;
    }
    match manifest::load(dir, name, source, api_version) {
        Ok(package) => found.push(package),
        Err(error) => diagnostics.push(ManifestError::into_diagnostic(error, source)),
    }
}

impl ManifestError {
    /// The reason on its own.
    ///
    /// [`Diagnostic`] prints the path itself, so the message it carries must not
    /// repeat it.
    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::Unreadable { message, .. }
            | Self::Malformed { message, .. }
            | Self::Invalid { message, .. } => message,
        }
    }

    fn into_diagnostic(self, source: Source) -> Diagnostic {
        let path = match &self {
            Self::Unreadable { path, .. }
            | Self::Malformed { path, .. }
            | Self::Invalid { path, .. } => path.clone(),
        };
        Diagnostic {
            severity: Severity::Error,
            source: Some(source),
            path,
            message: self.reason().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-discovery-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn roots(label: &str) -> Roots {
        let root = scratch(label);
        Roots {
            system: root.join("system"),
            user: root.join("user"),
            extra: Vec::new(),
            cache: root.join("cache"),
            config: root.join("config"),
            sdk: root.join("sdk"),
        }
    }

    fn package(root: &Path, id: &str, api_version: &str) -> PathBuf {
        let dir = root.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(manifest::MANIFEST_FILE),
            format!(
                "[extension]\nid = \"{id}\"\nname = \"{id}\"\nversion = \"1.0.0\"\n\
                 description = \"d\"\napi_version = \"{api_version}\"\n\
                 capabilities = [\"provider\"]\n\n[build]\nentry = \"Cargo.toml\"\n"
            ),
        )
        .unwrap();
        dir
    }

    fn api() -> &'static str {
        crate::api::API_VERSION
    }

    #[test]
    fn both_roots_are_read_and_a_user_package_overrides_a_system_one() {
        let roots = roots("override");
        package(&roots.system, "alpha", api());
        package(&roots.user, "alpha", api());
        package(&roots.user, "beta", api());
        let discovery = discover(&roots);
        assert_eq!(discovery.ids(), vec!["alpha", "beta"]);
        assert_eq!(discovery.get("alpha").unwrap().source, Source::User);
        assert!(
            discovery
                .diagnostics
                .iter()
                .any(|d| d.message.contains("overrides"))
        );
        std::fs::remove_dir_all(roots.system.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_missing_root_is_a_note_not_a_failure() {
        let roots = roots("missing");
        let discovery = discover(&roots);
        assert!(discovery.packages.is_empty());
        assert_eq!(discovery.errors().count(), 0);
        assert_eq!(
            discovery
                .diagnostics
                .iter()
                .filter(|d| d.severity == Severity::Note)
                .count(),
            2
        );
        std::fs::remove_dir_all(roots.system.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_broken_package_is_reported_and_the_rest_still_load() {
        let roots = roots("broken");
        package(&roots.user, "good", api());
        let broken = roots.user.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join(manifest::MANIFEST_FILE), "[extension\n").unwrap();
        // A stray file is not an extension and is not an error.
        std::fs::write(roots.user.join("README.md"), "notes").unwrap();
        // A hidden directory is skipped entirely.
        std::fs::create_dir_all(roots.user.join(".git")).unwrap();
        let discovery = discover(&roots);
        assert_eq!(discovery.ids(), vec!["good"]);
        assert_eq!(discovery.errors().count(), 1);
        assert!(
            discovery
                .errors()
                .next()
                .unwrap()
                .path
                .ends_with("manifest.toml")
        );
        std::fs::remove_dir_all(roots.user.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_incompatible_package_is_an_error_until_it_is_rebuilt() {
        let roots = roots("api");
        package(&roots.user, "old", "0");
        let discovery = discover(&roots);
        assert!(discovery.packages.is_empty());
        let error = discovery.errors().next().unwrap();
        assert!(error.message.contains("api_version"), "{error}");
        std::fs::remove_dir_all(roots.user.parent().unwrap()).unwrap();
    }

    #[test]
    fn discovery_never_writes_to_the_system_root() {
        let roots = roots("readonly");
        let dir = package(&roots.system, "sys", api());
        let before = snapshot(&dir);
        let discovery = discover(&roots);
        assert_eq!(discovery.ids(), vec!["sys"]);
        assert_eq!(before, snapshot(&dir));
        std::fs::remove_dir_all(roots.system.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_layout_follows_the_environment() {
        let config = scratch("layout").join("cfg");
        let roots = Roots::resolve(config.clone());
        assert_eq!(roots.user, config.join("extensions"));
        assert_eq!(roots.system, PathBuf::from(SYSTEM_EXTENSIONS));
        assert_eq!(roots.sdk, PathBuf::from(SYSTEM_SDK));
        assert!(roots.build_dir("x", "abc").starts_with(&roots.cache));
        assert_eq!(
            roots.build_dir("x", "abc"),
            roots.cache.join("x").join("abc")
        );
        std::fs::remove_dir_all(config.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_cache_is_a_subdirectory_of_the_cache_home() {
        let cache = default_cache_dir();
        assert!(
            cache.ends_with("own-harness/extensions"),
            "the build cache is <cache home>/own-harness/extensions, got {}",
            cache.display()
        );
    }

    fn snapshot(dir: &Path) -> Vec<(PathBuf, std::time::SystemTime, Vec<u8>)> {
        let mut files = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(next) = stack.pop() {
            for entry in std::fs::read_dir(&next).unwrap() {
                let entry = entry.unwrap();
                let metadata = entry.metadata().unwrap();
                if metadata.is_dir() {
                    stack.push(entry.path());
                } else {
                    files.push((
                        entry.path(),
                        metadata.modified().unwrap(),
                        std::fs::read(entry.path()).unwrap(),
                    ));
                }
            }
        }
        files.sort();
        files
    }
}
