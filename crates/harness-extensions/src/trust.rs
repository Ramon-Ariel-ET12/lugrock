//! Which packages the user has agreed to run.
//!
//! A source package is compiled before it runs, and compiling runs its build
//! script and proc macros: it is code execution. So compilation is gated on a
//! record that binds the **content hash** the user approved to the package id.
//!
//! ```toml
//! [trust]
//! demo = "9f2c…"
//! ```
//!
//! Changing one byte of a trusted package invalidates the record, so an approval
//! covers what was read, not the name it was filed under. System packages are
//! installed by the distribution package and are trusted by provenance; this
//! file never mentions them.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// File name inside the configuration directory.
pub const TRUST_FILE: &str = "extensions.toml";

/// Why the trust file could not be read or written.
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    /// The file exists but is not valid.
    #[error("{}: {message}", path.display())]
    Malformed {
        /// The file.
        path: PathBuf,
        /// What is wrong.
        message: String,
    },
    /// The file or its directory could not be written.
    #[error("{}: {message}", path.display())]
    Unwritable {
        /// The file.
        path: PathBuf,
        /// What the operating system said.
        message: String,
    },
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct RawTrust {
    #[serde(default)]
    trust: BTreeMap<String, String>,
}

/// The user's approvals, one content hash per package id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustStore {
    path: PathBuf,
    trust: BTreeMap<String, String>,
}

impl TrustStore {
    /// Reads `<config>/extensions.toml`, treating a missing file as no approvals.
    ///
    /// A file that exists and cannot be parsed is an error rather than "nothing
    /// is trusted": the difference between "you approved nothing" and "your
    /// approvals were lost" decides whether something runs.
    ///
    /// # Errors
    ///
    /// Fails when the file exists but is unreadable or malformed.
    pub fn load(config_dir: &Path) -> Result<Self, TrustError> {
        let path = config_dir.join(TRUST_FILE);
        let trust = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let raw: RawTrust =
                    toml::from_str(&text).map_err(|error| TrustError::Malformed {
                        path: path.clone(),
                        message: error.to_string(),
                    })?;
                raw.trust
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => {
                return Err(TrustError::Malformed {
                    path,
                    message: error.to_string(),
                });
            }
        };
        Ok(Self { path, trust })
    }

    /// Like [`TrustStore::load`], but a broken file is reported and treated as
    /// "nothing is approved" instead of stopping the application.
    ///
    /// Used while the application is starting: refusing to open the interface
    /// because an approval file has a typo would leave the user with no way to
    /// run `/extensions`, which is where the fix is.
    #[must_use]
    pub fn load_or_empty(config_dir: &Path) -> Self {
        match Self::load(config_dir) {
            Ok(store) => store,
            Err(_) => Self {
                path: config_dir.join(TRUST_FILE),
                trust: BTreeMap::new(),
            },
        }
    }

    /// The file this store reads and writes.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// True when `id` was approved at exactly this content hash.
    #[must_use]
    pub fn is_trusted(&self, id: &str, hash: &str) -> bool {
        self.trust.get(id).is_some_and(|approved| approved == hash)
    }

    /// True when the package has an approval at some other content hash.
    #[must_use]
    pub fn changed_since_approval(&self, id: &str, hash: &str) -> bool {
        self.trust.get(id).is_some_and(|approved| approved != hash)
    }

    /// Records one approval, writing the file atomically.
    ///
    /// # Errors
    ///
    /// Fails when the directory or file cannot be written.
    pub fn trust(&mut self, id: &str, hash: &str) -> Result<(), TrustError> {
        self.trust.insert(id.to_string(), hash.to_string());
        self.save()
    }

    /// Drops one approval.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be written.
    pub fn forget(&mut self, id: &str) -> Result<(), TrustError> {
        self.trust.remove(id);
        self.save()
    }

    /// Every approved id, for a listing.
    #[must_use]
    pub fn approved(&self) -> Vec<&str> {
        self.trust.keys().map(String::as_str).collect()
    }

    fn save(&self) -> Result<(), TrustError> {
        let raw = RawTrust {
            trust: self.trust.clone(),
        };
        let text = toml::to_string(&raw).map_err(|error| TrustError::Malformed {
            path: self.path.clone(),
            message: error.to_string(),
        })?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| TrustError::Unwritable {
                path: self.path.clone(),
                message: error.to_string(),
            })?;
        }
        let temporary = unique_temporary(&self.path);
        // `create_new` refuses a pre-existing path, so a link planted in the
        // configuration directory cannot redirect the write.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| TrustError::Unwritable {
                path: temporary.clone(),
                message: error.to_string(),
            })?;
        let written = file
            .write_all(text.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temporary);
            return Err(TrustError::Unwritable {
                path: temporary,
                message: error.to_string(),
            });
        }
        std::fs::rename(&temporary, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            TrustError::Unwritable {
                path: self.path.clone(),
                message: error.to_string(),
            }
        })
    }
}

/// A sibling name that cannot collide with another writer or a planted link.
fn unique_temporary(path: &Path) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |delta| delta.as_nanos());
    let name = path.file_name().map_or_else(
        || "extensions.toml".to_string(),
        |name| name.to_string_lossy().to_string(),
    );
    path.with_file_name(format!(".{name}.{}.{nanos}.tmp", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "harness-trust-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn an_approval_survives_a_reload() {
        let dir = scratch("roundtrip");
        let mut store = TrustStore::load(&dir).unwrap();
        assert!(!store.is_trusted("demo", "abc"));
        store.trust("demo", "abc").unwrap();
        let reloaded = TrustStore::load(&dir).unwrap();
        assert!(reloaded.is_trusted("demo", "abc"));
        assert!(!reloaded.is_trusted("demo", "def"));
        assert!(reloaded.changed_since_approval("demo", "def"));
        assert_eq!(reloaded.approved(), vec!["demo"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_file_means_no_approvals() {
        let dir = scratch("missing");
        let store = TrustStore::load(&dir).unwrap();
        assert!(!store.is_trusted("demo", "abc"));
        assert!(store.approved().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_malformed_file_is_an_error_not_an_empty_store() {
        let dir = scratch("malformed");
        std::fs::write(dir.join(TRUST_FILE), "trust = ").unwrap();
        assert!(TrustStore::load(&dir).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn forgetting_removes_only_one_approval() {
        let dir = scratch("forget");
        let mut store = TrustStore::load(&dir).unwrap();
        store.trust("a", "1").unwrap();
        store.trust("b", "2").unwrap();
        store.forget("a").unwrap();
        let reloaded = TrustStore::load(&dir).unwrap();
        assert!(!reloaded.is_trusted("a", "1"));
        assert!(reloaded.is_trusted("b", "2"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_save_leaves_no_temporary_file_behind() {
        let dir = scratch("temporary");
        let mut store = TrustStore::load(&dir).unwrap();
        store.trust("demo", "abc").unwrap();
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name != TRUST_FILE)
            .collect();
        assert!(
            leftovers.is_empty(),
            "a temporary file was left behind: {leftovers:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
