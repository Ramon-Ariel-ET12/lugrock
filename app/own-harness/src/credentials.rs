//! Where credentials live: one file, one entry per provider, owner-only.
//!
//! The store is the composition layer's job. `harness-api` says what a store is
//! and `harness-core` passes credentials around, but neither knows a path: a
//! different composition can put the same contract behind a keyring without
//! touching either crate.
//!
//! The file is `credentials.json` in the configuration directory — the same directory
//! `.env` and the sessions live in, so one backup, one permission rule and one
//! `HARNESS_CONFIG_DIR` for a test run. It is written atomically and mode `0600`,
//! and never printed: the guardrails sensitive floor already refuses to let a
//! tool read a `credentials`-shaped file, and the value never reaches a log line.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;
use harness_api::{Credential, CredentialStore, ProviderId};

/// File name inside the configuration directory.
///
/// `credentials.json` on purpose: the guardrails sensitive floor already refuses
/// to let a tool read a file with that name, so the model cannot `cat` the store
/// even when a rule would otherwise allow the path.
pub const AUTH_FILE: &str = "credentials.json";

/// A credential store backed by one JSON file.
///
/// Reads are cached: a provider asks for its credential once at startup and
/// again after a login, and the file is small enough that holding it in memory
/// costs nothing. Every write goes through the file, so a second process sees the
/// change.
///
/// `Debug` is manual: the entries are secrets, and a `?store` in a log line must
/// not print them.
pub struct FileCredentialStore {
    path: PathBuf,
    /// Serializes writes and keeps the parsed view consistent with the file.
    lock: Mutex<BTreeMap<String, StoredCredential>>,
}

/// One entry, as written to disk: the method, the secret and a display label.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredCredential {
    method: String,
    secret: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

impl std::fmt::Debug for FileCredentialStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The `entries` map is a list of secrets; only its size is printable.
        f.debug_struct("FileCredentialStore")
            .field("path", &self.path)
            .field("entries", &self.entries().len())
            .finish_non_exhaustive()
    }
}

impl FileCredentialStore {
    /// Opens the store at `<config dir>/credentials.json`, reading what is already there.
    ///
    /// A file that cannot be parsed is reported and treated as empty: a corrupt
    /// credential must not stop the application, and `/login` overwrites it.
    #[must_use]
    pub fn open(config_dir: &Path) -> Self {
        Self::at(config_dir.join(AUTH_FILE))
    }

    /// Opens a store at an explicit path.
    #[must_use]
    pub fn at(path: PathBuf) -> Self {
        let entries = read_entries(&path).unwrap_or_else(|error| {
            tracing::warn!(path = %path.display(), %error, "the credential file could not be read");
            BTreeMap::new()
        });
        Self {
            path,
            lock: Mutex::new(entries),
        }
    }

    /// The file this store writes, for a status line.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, StoredCredential>> {
        self.lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Writes every entry to disk atomically, mode `0600`.
    fn persist(&self, entries: &BTreeMap<String, StoredCredential>) -> Result<(), String> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("{}: {error}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // The directory holds credentials: only the owner may list it.
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let json = serde_json::to_vec_pretty(entries)
            .map_err(|error| format!("the credential file could not be encoded: {error}"))?;
        let temporary = parent.join(format!(
            ".{}.tmp-{}",
            self.path.file_name().map_or_else(
                || "auth".to_string(),
                |name| name.to_string_lossy().to_string()
            ),
            std::process::id()
        ));
        write_private(&temporary, &json)?;
        std::fs::rename(&temporary, &self.path).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            format!("{}: {error}", self.path.display())
        })
    }
}

#[async_trait]
impl CredentialStore for FileCredentialStore {
    async fn read(&self, provider: &ProviderId) -> Option<Credential> {
        let stored = self.entries().get(provider.as_str()).cloned()?;
        let mut credential = Credential::new(provider.clone(), stored.method, stored.secret);
        if let Some(label) = stored.label {
            credential = credential.labelled(label);
        }
        Some(credential)
    }

    async fn write(&self, credential: Credential) -> Result<(), String> {
        let mut entries = self.entries();
        let previous = entries.insert(
            credential.provider.as_str().to_string(),
            StoredCredential {
                method: credential.method,
                secret: credential.secret,
                label: credential.label,
            },
        );
        if let Err(error) = self.persist(&entries) {
            // A failed write must not leave the in-memory view claiming a
            // credential the next run will not find.
            match previous {
                Some(previous) => {
                    entries.insert(credential.provider.as_str().to_string(), previous);
                }
                None => {
                    entries.remove(credential.provider.as_str());
                }
            }
            return Err(error);
        }
        Ok(())
    }

    async fn delete(&self, provider: &ProviderId) -> Result<(), String> {
        let mut entries = self.entries();
        let Some(previous) = entries.remove(provider.as_str()) else {
            return Ok(());
        };
        if let Err(error) = self.persist(&entries) {
            entries.insert(provider.as_str().to_string(), previous);
            return Err(error);
        }
        Ok(())
    }
}

/// Reads the file, accepting an empty or missing one.
fn read_entries(path: &Path) -> Result<BTreeMap<String, StoredCredential>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(error.to_string()),
    };
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_str(&raw).map_err(|error| error.to_string())
}

/// Writes a file only its owner can read.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(label: &str) -> FileCredentialStore {
        let dir = std::env::temp_dir().join(format!(
            "own-harness-credentials-{}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        FileCredentialStore::open(&dir)
    }

    fn provider() -> ProviderId {
        ProviderId::new("command-code")
    }

    #[tokio::test]
    async fn a_written_credential_round_trips_through_the_file() {
        let store = store("round-trip");
        store
            .write(Credential::new(provider(), "api-key", "secret-value").labelled("pasted key"))
            .await
            .expect("write");
        let reopened = FileCredentialStore::at(store.path().to_path_buf());
        let credential = reopened.read(&provider()).await.expect("stored");
        assert_eq!(credential.secret, "secret-value");
        assert_eq!(credential.method, "api-key");
        assert_eq!(credential.label.as_deref(), Some("pasted key"));
    }

    #[tokio::test]
    async fn deleting_a_credential_leaves_the_file_readable_and_empty() {
        let store = store("delete");
        store
            .write(Credential::new(provider(), "api-key", "value"))
            .await
            .expect("write");
        store.delete(&provider()).await.expect("delete");
        assert!(store.read(&provider()).await.is_none());
        let reopened = FileCredentialStore::at(store.path().to_path_buf());
        assert!(reopened.read(&provider()).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_credential_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let store = store("permissions");
        store
            .write(Credential::new(provider(), "api-key", "value"))
            .await
            .expect("write");
        let mode = std::fs::metadata(store.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            mode, 0o600,
            "the credential file must not be world-readable"
        );
        let dir_mode = std::fs::metadata(store.path().parent().expect("parent"))
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "the directory must not be listable");
    }

    #[tokio::test]
    async fn a_corrupt_file_reads_as_empty_and_can_be_replaced() {
        let store = store("corrupt");
        std::fs::write(store.path(), b"{not json").expect("write junk");
        let reopened = FileCredentialStore::at(store.path().to_path_buf());
        assert!(reopened.read(&provider()).await.is_none());
        reopened
            .write(Credential::new(provider(), "api-key", "fresh"))
            .await
            .expect("write over the junk");
        assert_eq!(
            FileCredentialStore::at(store.path().to_path_buf())
                .read(&provider())
                .await
                .expect("stored")
                .secret,
            "fresh"
        );
    }

    #[test]
    fn the_debug_output_never_contains_a_secret() {
        let store = store("debug");
        let printed = format!("{store:?}");
        assert!(!printed.contains("secret-value"), "{printed}");
    }
}
