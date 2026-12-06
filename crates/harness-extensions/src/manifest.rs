//! One extension package: what `manifest.toml` says and how it is validated.
//!
//! A manifest is data, and a directory that carries one is an extension. The
//! rules here are the ones a package author gets wrong in silence otherwise:
//! the id names the directory (so precedence is decided by the filesystem, not
//! by a field), the contract version is declared and checked, and a source
//! entry never points outside the package.
//!
//! ```toml
//! [extension]
//! id = "command-code"
//! name = "Command Code provider"
//! version = "0.1.0"
//! description = "Models and streaming for Command Code."
//! api_version = "1"
//! capabilities = ["provider", "commands"]
//!
//! [build]
//! entry = "Cargo.toml"          # compiled into the cache
//! # binary = "bin/command-code" # or: run the prebuilt binary as-is
//! permissions = ["network"]     # a capability the host must grant
//! ```

use std::path::{Component, Path, PathBuf};

use harness_api::CapabilityKind;
use serde::Deserialize;

/// Where an extension package lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    /// `/usr/share/own-harness/extensions`, read-only, installed by the package.
    System,
    /// `~/.config/own-harness/extensions`, owned by the user.
    User,
}

impl Source {
    /// The word used in diagnostics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
        }
    }

    /// True for the root the application must never write to.
    #[must_use]
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::System)
    }
}

/// A permission a package may ask the host for before it runs.
///
/// Declared rather than inferred: a provider needs the network, a tool that
/// only reads files does not, and the host refuses an undeclared use instead of
/// silently granting whatever the process can reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    /// Outbound network access.
    Network,
    /// The credential store, through `provider.credential` only.
    Credentials,
    /// The interaction surface (asking the user).
    Interactions,
}

impl Permission {
    /// The word a manifest uses.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Network => "network",
            Self::Credentials => "credentials",
            Self::Interactions => "interactions",
        }
    }
}

/// How a package becomes an executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    /// Built from source into the user's cache.
    Source {
        /// The manifest of the crate, relative to the package.
        entry: PathBuf,
    },
    /// A binary the package ships, used as-is.
    Prebuilt {
        /// The executable, relative to the package.
        binary: PathBuf,
    },
}

/// A validated extension package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Unique id; identical to the directory name.
    pub id: String,
    /// Display name.
    pub name: String,
    /// Package version.
    pub version: String,
    /// One-line description.
    pub description: String,
    /// Contract version the package was built against.
    pub api_version: String,
    /// Capabilities it intends to register.
    pub capabilities: Vec<CapabilityKind>,
    /// What it asks the host to grant.
    pub permissions: Vec<Permission>,
    /// Source or prebuilt.
    pub origin: Origin,
    /// Directory the manifest was read from.
    pub dir: PathBuf,
    /// Which root it came from.
    pub source: Source,
}

impl Manifest {
    /// The executable name a source package produces.
    ///
    /// The package's own bin target may be named anything; the convention is the
    /// extension id, and `[[bin]]` is not interpreted here — the built binary is
    /// discovered in the target directory instead.
    #[must_use]
    pub fn executable(&self) -> &str {
        &self.id
    }

    /// True when the package asks for `permission`.
    #[must_use]
    pub fn has(&self, permission: Permission) -> bool {
        self.permissions.contains(&permission)
    }
}

/// Why a package could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    /// The file could not be read.
    #[error("{}: {message}", path.display())]
    Unreadable {
        /// The manifest.
        path: PathBuf,
        /// What the operating system said.
        message: String,
    },
    /// The file is not valid TOML or does not match the shape.
    #[error("{}: {message}", path.display())]
    Malformed {
        /// The manifest.
        path: PathBuf,
        /// The parse error.
        message: String,
    },
    /// The shape is valid but the values are not.
    #[error("{}: {message}", path.display())]
    Invalid {
        /// The manifest.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    extension: RawExtension,
    #[serde(default)]
    build: RawBuild,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExtension {
    id: String,
    name: String,
    version: String,
    #[serde(default)]
    description: String,
    api_version: String,
    capabilities: Vec<CapabilityKind>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBuild {
    #[serde(default)]
    entry: Option<String>,
    #[serde(default)]
    binary: Option<String>,
    #[serde(default)]
    permissions: Vec<Permission>,
}

/// Directory entry a package is looked up under.
pub const MANIFEST_FILE: &str = "manifest.toml";

/// Longest id that still leaves a usable file name and a column on screen.
pub const MAX_ID_LEN: usize = 64;

/// Parses and validates `<dir>/manifest.toml`.
///
/// `dir_name` is the directory the package was found in: the id must match it,
/// because the directory name is what decides precedence between the two roots.
///
/// # Errors
///
/// Fails with [`ManifestError`] for a missing, malformed or invalid manifest; a
/// caller turns that into a diagnostic for that package and keeps discovering.
pub fn load(
    dir: &Path,
    dir_name: &str,
    source: Source,
    api_version: &str,
) -> Result<Manifest, ManifestError> {
    let path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path).map_err(|error| ManifestError::Unreadable {
        path: path.clone(),
        message: error.to_string(),
    })?;
    let raw: RawManifest = toml::from_str(&text).map_err(|error| ManifestError::Malformed {
        path: path.clone(),
        message: error.to_string(),
    })?;
    validate(raw, dir, dir_name, source, api_version, &path)
}

fn invalid(path: &Path, message: impl Into<String>) -> ManifestError {
    ManifestError::Invalid {
        path: path.to_path_buf(),
        message: message.into(),
    }
}

fn validate(
    raw: RawManifest,
    dir: &Path,
    dir_name: &str,
    source: Source,
    api_version: &str,
    path: &Path,
) -> Result<Manifest, ManifestError> {
    let extension = raw.extension;
    if extension.id != dir_name {
        return Err(invalid(
            path,
            format!(
                "extension id `{}` does not match its directory `{dir_name}`; the directory name \
                 decides which root wins, so they must agree",
                extension.id
            ),
        ));
    }
    if extension.id.is_empty() || extension.id.len() > MAX_ID_LEN {
        return Err(invalid(
            path,
            format!("extension id must be 1..={MAX_ID_LEN} characters"),
        ));
    }
    if let Some(bad) = extension
        .id
        .chars()
        .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.')))
    {
        return Err(invalid(
            path,
            format!(
                "extension id `{}` may only contain lowercase letters, digits, `-`, `_` and `.` \
                 (found `{bad}`)",
                extension.id
            ),
        ));
    }
    if extension
        .id
        .chars()
        .next()
        .is_some_and(|c| !c.is_ascii_lowercase() && !c.is_ascii_digit())
    {
        return Err(invalid(
            path,
            format!(
                "extension id `{}` must start with a lowercase letter or a digit",
                extension.id
            ),
        ));
    }
    if extension.name.trim().is_empty() {
        return Err(invalid(path, "`extension.name` is empty"));
    }
    if extension.version.trim().is_empty() {
        return Err(invalid(path, "`extension.version` is empty"));
    }
    if extension.api_version != api_version {
        return Err(invalid(
            path,
            format!(
                "extension `{}` declares api_version `{}`, but this runtime speaks `{api_version}`",
                extension.id, extension.api_version
            ),
        ));
    }
    if extension.capabilities.is_empty() {
        return Err(invalid(
            path,
            "`extension.capabilities` is empty: an extension that registers nothing is not an \
             extension",
        ));
    }
    let mut capabilities = extension.capabilities;
    capabilities.sort_unstable_by_key(|kind| format!("{kind:?}"));
    capabilities.dedup();

    let origin = match (raw.build.entry.as_deref(), raw.build.binary.as_deref()) {
        (Some(entry), None) => Origin::Source {
            entry: checked_relative(entry, "`build.entry`")
                .map_err(|message| invalid(path, message))?,
        },
        (None, Some(binary)) => Origin::Prebuilt {
            binary: checked_relative(binary, "`build.binary`")
                .map_err(|message| invalid(path, message))?,
        },
        (None, None) => {
            return Err(invalid(
                path,
                "`[build]` must set exactly one of `entry` (compile from source) or `binary` \
                 (run a prebuilt executable)",
            ));
        }
        (Some(_), Some(_)) => {
            return Err(invalid(
                path,
                "`[build]` sets both `entry` and `binary`; pick one",
            ));
        }
    };
    if let Origin::Prebuilt { binary } = &origin
        && !dir.join(binary).is_file()
    {
        return Err(invalid(
            path,
            format!(
                "`build.binary` does not exist: {}",
                dir.join(binary).display()
            ),
        ));
    }

    let mut permissions = raw.build.permissions;
    permissions.sort_unstable();
    permissions.dedup();

    Ok(Manifest {
        id: extension.id,
        name: extension.name,
        version: extension.version,
        description: extension.description,
        api_version: extension.api_version,
        capabilities,
        permissions,
        origin,
        dir: dir.to_path_buf(),
        source,
    })
}

/// Checks that `relative` stays inside the package, and keeps it relative.
///
/// A manifest is untrusted data: `../..` or an absolute path must never let a
/// package name a file it does not own. The path stays relative because it is
/// resolved against the *copy* in the build cache, never against the package
/// directory — a build that wrote into the package would modify a root-owned
/// tree.
fn checked_relative(relative: &str, field: &str) -> Result<PathBuf, String> {
    let path = Path::new(relative);
    if path.is_absolute() {
        return Err(format!(
            "{field} must be relative to the package, not absolute"
        ));
    }
    if relative.trim().is_empty() {
        return Err(format!("{field} is empty"));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("{field} must stay inside the package"));
            }
        }
    }
    Ok(Path::new(relative).to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-manifest-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write(dir: &Path, body: &str) -> PathBuf {
        std::fs::write(dir.join(MANIFEST_FILE), body).unwrap();
        dir.to_path_buf()
    }

    fn source_manifest(id: &str, extra: &str) -> String {
        format!(
            "[extension]\nid = \"{id}\"\nname = \"N\"\nversion = \"0.1.0\"\n\
             api_version = \"{API}\"\ncapabilities = [\"provider\"]\n\n\
             [build]\nentry = \"Cargo.toml\"\n{extra}",
            API = harness_api::API_VERSION
        )
    }

    fn load_in(dir: &Path, name: &str) -> Result<Manifest, ManifestError> {
        load(dir, name, Source::User, harness_api::API_VERSION)
    }

    #[test]
    fn a_source_package_parses() {
        let dir = scratch("ok");
        write(
            &dir,
            &source_manifest("demo", "permissions = [\"network\"]\n"),
        );
        let manifest = load_in(&dir, "demo").unwrap();
        assert_eq!(manifest.id, "demo");
        assert_eq!(manifest.source, Source::User);
        assert_eq!(manifest.capabilities, vec![CapabilityKind::Provider]);
        assert_eq!(manifest.permissions, vec![Permission::Network]);
        assert!(matches!(manifest.origin, Origin::Source { .. }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_prebuilt_package_needs_its_binary() {
        let dir = scratch("prebuilt");
        write(
            &dir,
            &format!(
                "[extension]\nid = \"demo\"\nname = \"N\"\nversion = \"1\"\n\
                 api_version = \"{}\"\ncapabilities = [\"tools\"]\n\n\
                 [build]\nbinary = \"bin/demo\"\n",
                harness_api::API_VERSION
            ),
        );
        let error = load_in(&dir, "demo").unwrap_err();
        assert!(error.to_string().contains("does not exist"), "{error}");

        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/demo"), "#!/bin/sh\n").unwrap();
        assert!(load_in(&dir, "demo").is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_id_must_match_the_directory() {
        let dir = scratch("id");
        write(&dir, &source_manifest("demo", ""));
        let error = load_in(&dir, "other").unwrap_err();
        assert!(error.to_string().contains("does not match its directory"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_id_must_be_a_safe_directory_name() {
        let dir = scratch("unsafe-id");
        for id in ["Demo", "a b", "-x", "a/b", ""] {
            write(&dir, &source_manifest(id, ""));
            assert!(
                load_in(&dir, id).is_err(),
                "`{id}` should have been refused"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_different_api_version_is_refused_with_both_versions() {
        let dir = scratch("api");
        write(
            &dir,
            "[extension]\nid = \"demo\"\nname = \"N\"\nversion = \"1\"\n\
             api_version = \"99\"\ncapabilities = [\"provider\"]\n\n\
             [build]\nentry = \"Cargo.toml\"\n",
        );
        let error = load_in(&dir, "demo").unwrap_err();
        assert!(error.to_string().contains("`99`"), "{error}");
        assert!(error.to_string().contains(harness_api::API_VERSION));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_extension_that_registers_nothing_is_refused() {
        let dir = scratch("empty-caps");
        write(
            &dir,
            &format!(
                "[extension]\nid = \"demo\"\nname = \"N\"\nversion = \"1\"\n\
                 api_version = \"{}\"\ncapabilities = []\n\n\
                 [build]\nentry = \"Cargo.toml\"\n",
                harness_api::API_VERSION
            ),
        );
        assert!(load_in(&dir, "demo").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn exactly_one_origin_is_required() {
        let dir = scratch("origin");
        let base = format!(
            "[extension]\nid = \"demo\"\nname = \"N\"\nversion = \"1\"\n\
             api_version = \"{}\"\ncapabilities = [\"provider\"]\n\n",
            harness_api::API_VERSION
        );
        write(&dir, &format!("{base}[build]\n"));
        assert!(load_in(&dir, "demo").is_err());

        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::write(dir.join("bin/demo"), "").unwrap();
        write(
            &dir,
            &format!("{base}[build]\nentry = \"Cargo.toml\"\nbinary = \"bin/demo\"\n"),
        );
        let error = load_in(&dir, "demo").unwrap_err();
        assert!(error.to_string().contains("both"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_entry_cannot_escape_the_package() {
        let dir = scratch("escape");
        for entry in ["/etc/passwd", "../Cargo.toml", "a/../../b"] {
            write(
                &dir,
                &format!(
                    "[extension]\nid = \"demo\"\nname = \"N\"\nversion = \"1\"\n\
                     api_version = \"{}\"\ncapabilities = [\"provider\"]\n\n\
                     [build]\nentry = \"{entry}\"\n",
                    harness_api::API_VERSION
                ),
            );
            let error = load_in(&dir, "demo").unwrap_err();
            assert!(
                error.to_string().contains("stay inside") || error.to_string().contains("absolute"),
                "`{entry}`: {error}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_unknown_key_is_an_error_not_a_silence() {
        let dir = scratch("unknown");
        write(
            &dir,
            &source_manifest("demo", "").replace("[build]", "[build]\nentryy = \"x\""),
        );
        let text = format!(
            "[extension]\nid = \"demo\"\nname = \"N\"\nversion = \"1\"\n\
             api_version = \"{}\"\ncapabilities = [\"provider\"]\ntypo = true\n\n\
             [build]\nentry = \"Cargo.toml\"\n",
            harness_api::API_VERSION
        );
        write(&dir, &text);
        assert!(load_in(&dir, "demo").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn capabilities_and_permissions_are_deduplicated_and_sorted() {
        let dir = scratch("dedup");
        write(
            &dir,
            &format!(
                "[extension]\nid = \"demo\"\nname = \"N\"\nversion = \"1\"\n\
                 api_version = \"{}\"\n\
                 capabilities = [\"provider\", \"tools\", \"provider\"]\n\n\
                 [build]\nentry = \"Cargo.toml\"\n\
                 permissions = [\"network\", \"network\"]\n",
                harness_api::API_VERSION
            ),
        );
        let manifest = load_in(&dir, "demo").unwrap();
        assert_eq!(manifest.capabilities.len(), 2);
        assert_eq!(manifest.permissions, vec![Permission::Network]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_file_says_which_path() {
        let dir = scratch("missing");
        let error = load_in(&dir, "demo").unwrap_err();
        assert!(error.to_string().contains("manifest.toml"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn malformed_toml_is_reported_as_malformed() {
        let dir = scratch("malformed");
        write(&dir, "[extension\n");
        assert!(matches!(
            load_in(&dir, "demo"),
            Err(ManifestError::Malformed { .. })
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
