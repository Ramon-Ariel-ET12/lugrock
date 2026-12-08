//! The session's private temporary workspace.
//!
//! The runtime owns the session's scratch directory (creation, permissions,
//! ownership, cleanup) and hands its path to policies through
//! [`crate::api::ExecutionContext`]. A policy never inspects another session's
//! directories.
//!
//! Layout under the system temporary directory:
//!
//! ```text
//! /tmp/own-harness-<uid>/                mode 0700, our base
//! ├── <session-id>/                      mode 0700, the session scratch dir
//! ├── <session-id>.lock/                 ownership marker (pid inside)
//! └── <session-id>~<pid>-<nonce>/        a concurrent peer with the same id
//! ```
//!
//! * Opening the same id while the owner is alive gives the second process its
//!   own `~<pid>-<nonce>` directory: two live sessions never share files.
//! * Re-opening after the owner is gone reclaims `<session-id>` **with its
//!   files**, which is what a resumed session expects; only a dead owner's lock
//!   is taken over.
//! * Every directory is created mode 0700, a symlink in its place is refused,
//!   and the canonicalized path must stay inside the base.
//! * Dropping a workspace removes only what it owns, never a live peer's
//!   directory.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Directory created under the system temporary directory.
pub const BASE_DIR: &str = "own-harness";

/// Suffix of the ownership marker directory.
const LOCK_SUFFIX: &str = ".lock";

/// Separator between a session name and a concurrent peer's suffix.
const PEER_MARK: &str = "~";

/// Longest accepted session id.
const MAX_SESSION_ID: usize = 64;

/// Why a session workspace could not be opened.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The session id cannot be used as a directory name.
    #[error(
        "session id `{0}` is not usable: use 1-{MAX_SESSION_ID} characters from A-Z a-z 0-9 . _ -"
    )]
    InvalidSessionId(String),
    /// A filesystem operation failed.
    #[error("session temporary directory {path}: {source}")]
    Io {
        /// The path involved.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
    /// The path exists but is not a plain directory.
    #[error(
        "session temporary directory {0} exists but is not a plain directory \
         (a symlink is refused)"
    )]
    NotADirectory(PathBuf),
    /// The created directory is not inside the base directory.
    #[error("session temporary directory {0} escapes the temporary base directory")]
    Escapes(PathBuf),
}

impl SessionError {
    fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

/// A session's private temporary workspace.
///
/// Layout under the system temporary directory:
///
/// ```text
/// /tmp/own-harness-<uid>/                mode 0700, our base
/// ├── <session-id>/                      mode 0700, the session scratch dir
/// ├── <session-id>.lock/                 ownership marker (pid inside)
/// └── <session-id>~<pid>-<nonce>/        a concurrent peer with the same id
/// ```
///
/// * Opening the same id while the owner is alive gives the second process its
///   own `~<pid>-<nonce>` directory: two live sessions never share files.
/// * Re-opening after the owner is gone reclaims `<session-id>` **with its
///   files**, which is what a resumed session expects; only a dead owner's lock
///   is taken over.
/// * Every directory is created mode 0700, a symlink in its place is refused,
///   and the canonicalized path must stay inside the base.
/// * Dropping a workspace removes only what it owns, never a live peer's
///   directory.
#[derive(Debug)]
pub struct SessionWorkspace {
    session_id: String,
    base: PathBuf,
    root: PathBuf,
    lock: Option<PathBuf>,
}

impl SessionWorkspace {
    /// Opens (or creates) the workspace of `session_id` under `temp_root`.
    ///
    /// `temp_root` is normally [`std::env::temp_dir`]; a test passes a
    /// disposable directory. The base directory is
    /// `<temp_root>/own-harness-<uid>`.
    pub fn open(temp_root: impl AsRef<Path>, session_id: &str) -> Result<Self, SessionError> {
        let session_id = validate_session_id(session_id)?;
        let base = temp_root
            .as_ref()
            .join(format!("{BASE_DIR}-{}", user_tag()));
        ensure_private_dir(&base)?;

        let canonical_base =
            fs::canonicalize(&base).map_err(|error| SessionError::io(&base, error))?;
        let lock = base.join(format!("{session_id}{LOCK_SUFFIX}"));
        let canonical_root = base.join(&session_id);

        let owned = claim_lock(&lock);

        let root = if owned {
            ensure_private_dir(&canonical_root)?;
            remove_stale_peers(&base, &session_id);
            canonical_root
        } else {
            let peer = base.join(format!(
                "{session_id}{PEER_MARK}{}-{}",
                std::process::id(),
                nonce()
            ));
            ensure_private_dir(&peer)?;
            fs::write(peer.join(".pid"), std::process::id().to_string())
                .map_err(|error| SessionError::io(&peer, error))?;
            peer
        };

        let canonical = fs::canonicalize(&root).map_err(|error| SessionError::io(&root, error))?;
        if !canonical.starts_with(&canonical_base) {
            if owned {
                release_lock(&lock);
                let _ = fs::remove_dir_all(&root);
            }
            return Err(SessionError::Escapes(canonical));
        }

        Ok(Self {
            session_id,
            base,
            root: canonical,
            lock: owned.then_some(lock),
        })
    }

    /// The session id this workspace belongs to.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The base directory holding every session workspace of this user.
    #[must_use]
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// The session's private scratch directory (mode 0700).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.root
    }

    /// True when this process owns the session-named directory (as opposed to a
    /// concurrent peer's suffixed directory).
    #[must_use]
    pub fn owns_session(&self) -> bool {
        self.lock.is_some()
    }
}

impl Drop for SessionWorkspace {
    fn drop(&mut self) {
        // Remove the directory before the lock: while the lock exists nobody else
        // can claim the session, so we never delete a directory a new owner has
        // just started writing into.
        let _ = fs::remove_dir_all(&self.root);
        if let Some(lock) = self.lock.take() {
            release_lock(&lock);
        }
    }
}

/// Rejects anything that is not a single safe path segment.
pub(crate) fn validate_session_id(session_id: &str) -> Result<String, SessionError> {
    let trimmed = session_id.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= MAX_SESSION_ID
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        && trimmed != "."
        && trimmed != "..";
    if valid {
        Ok(trimmed.to_string())
    } else {
        Err(SessionError::InvalidSessionId(session_id.to_string()))
    }
}

/// A stable, filesystem-safe tag for the current user.
fn user_tag() -> String {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        if let Ok(metadata) = fs::metadata("/proc/self") {
            return metadata.uid().to_string();
        }
    }
    let user = std::env::var("USER").unwrap_or_default();
    validate_session_id(&user).unwrap_or_else(|_| "user".to_string())
}

/// Creates a directory if it is missing, refusing a symlink or a file in its
/// place and enforcing mode 0700.
fn ensure_private_dir(path: &Path) -> Result<(), SessionError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.is_dir() {
                return Err(SessionError::NotADirectory(path.to_path_buf()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if metadata.permissions().mode() & 0o777 != 0o700 {
                    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                        .map_err(|error| SessionError::io(path, error))?;
                }
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // Two harnesses in one process can race to create the base directory;
            // losing that race is not an error, but the winner must be a directory.
            match fs::create_dir(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let metadata = fs::symlink_metadata(path)
                        .map_err(|error| SessionError::io(path, error))?;
                    if !metadata.is_dir() {
                        return Err(SessionError::NotADirectory(path.to_path_buf()));
                    }
                }
                Err(error) => return Err(SessionError::io(path, error)),
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                    .map_err(|error| SessionError::io(path, error))?;
            }
            Ok(())
        }
        Err(error) => Err(SessionError::io(path, error)),
    }
}

/// Tries to take the session lock, taking over one whose owner is gone.
///
/// The lock is a directory created with `create_dir`: atomic on POSIX, no
/// dependencies, and it survives a crash rather than vanishing with a file
/// handle.
fn claim_lock(lock: &Path) -> bool {
    if fs::create_dir(lock).is_ok() {
        let _ = fs::write(lock.join("pid"), std::process::id().to_string());
        return true;
    }
    if let Some(pid) = owner_pid(lock) {
        if process_is_alive(pid) {
            return false;
        }
    } else if is_fresh(lock) {
        // The owner is creating the lock right now: `create_dir` succeeds a few
        // microseconds before the `pid` file is written, and treating that window
        // as "stale" would let two harnesses own the same session directory
        // (their drops then delete each other's files).
        return false;
    }
    // The owner is gone: move the stale marker aside (atomic, so two processes
    // racing here cannot both win) and try once more.
    let aside = lock.with_extension(format!("stale-{}", nonce()));
    if fs::rename(lock, &aside).is_err() {
        return false;
    }
    let _ = fs::remove_dir_all(&aside);
    if fs::create_dir(lock).is_ok() {
        let _ = fs::write(lock.join("pid"), std::process::id().to_string());
        return true;
    }
    false
}

fn release_lock(lock: &Path) {
    let _ = fs::remove_dir_all(lock);
}

/// True when a process with this pid exists.
///
/// Linux answers from `/proc`; elsewhere the answer is conservatively "alive",
/// so a lock is never taken over on a system where liveness cannot be checked.
#[cfg(target_os = "linux")]
fn process_is_alive(pid: u32) -> bool {
    Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(not(target_os = "linux"))]
fn process_is_alive(_pid: u32) -> bool {
    true
}

/// Removes peer directories left behind by crashed processes.
fn remove_stale_peers(base: &Path, session_id: &str) {
    let prefix = format!("{session_id}{PEER_MARK}");
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(&prefix) {
            continue;
        }
        let dir = entry.path();
        match owner_pid_of(&dir, ".pid") {
            Some(pid) if process_is_alive(pid) => continue,
            None if is_fresh(&dir) => continue,
            _ => {}
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Reads the owner pid of a lock or peer directory.
///
/// A directory exists before its `pid` file does, so a missing file is retried
/// briefly instead of being read as "the owner is gone".
fn owner_pid(dir: &Path) -> Option<u32> {
    owner_pid_of(dir, "pid")
}

fn owner_pid_of(dir: &Path, name: &str) -> Option<u32> {
    for attempt in 0..8 {
        if let Ok(text) = fs::read_to_string(dir.join(name))
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            return Some(pid);
        }
        if attempt < 7 {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    None
}

/// True when `dir` was created moments ago, i.e. its owner may still be
/// writing the `pid` file.
fn is_fresh(dir: &Path) -> bool {
    fs::metadata(dir)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age < std::time::Duration::from_secs(2))
}

/// A short unique suffix without a `uuid` round trip through a string.
fn nonce() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| u64::try_from(elapsed.as_nanos())
                .unwrap_or(u64::MAX))
            ^ u64::from(std::process::id())
            ^ COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("harness-ws-test-{}", nonce()));
            fs::create_dir_all(&path).expect("temp root");
            Self(path)
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt as _;
        fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    #[test]
    fn sessions_get_private_independent_directories() {
        let root = TempRoot::new();
        let first = SessionWorkspace::open(&root.0, "alpha").expect("first");
        let second = SessionWorkspace::open(&root.0, "beta").expect("second");
        assert_ne!(first.path(), second.path());
        assert!(first.path().is_dir());
        assert!(second.path().is_dir());
        assert!(first.owns_session());
        assert!(second.owns_session());
        #[cfg(unix)]
        {
            assert_eq!(mode(first.path()), 0o700);
            assert_eq!(mode(second.path()), 0o700);
            assert_eq!(mode(first.base()), 0o700);
        }
        fs::write(first.path().join("only-in-alpha"), "x").expect("write");
        assert!(!second.path().join("only-in-alpha").exists());
    }

    #[test]
    fn concurrent_sessions_with_the_same_id_never_share_a_directory() {
        let root = TempRoot::new();
        let owner = SessionWorkspace::open(&root.0, "shared").expect("owner");
        let peer = SessionWorkspace::open(&root.0, "shared").expect("peer");
        assert!(owner.owns_session());
        assert!(!peer.owns_session(), "the second opener is a peer");
        assert_ne!(owner.path(), peer.path());
        fs::write(owner.path().join("owner-file"), "a").expect("write");
        assert!(!peer.path().join("owner-file").exists());

        // Dropping the owner removes only its own directory, never a live peer.
        let peer_path = peer.path().to_path_buf();
        drop(owner);
        assert!(peer_path.is_dir(), "the live peer directory survives");
        drop(peer);
        assert!(!peer_path.exists(), "the peer removes its own directory");
    }

    #[test]
    fn a_lock_whose_owner_is_still_writing_its_pid_is_not_stolen() {
        let root = TempRoot::new();
        // The window between `create_dir` and writing the `pid` file: the lock
        // exists and looks ownerless. Taking it over would give two harnesses
        // the same session directory, and their drops would delete each other's
        // files.
        let base = root.0.join(format!("{BASE_DIR}-{}", user_tag()));
        fs::create_dir_all(base.join("in-flight.lock")).expect("lock");

        let workspace = SessionWorkspace::open(&root.0, "in-flight").expect("workspace");
        assert!(
            !workspace.owns_session(),
            "a fresh lock without its pid is treated as owned"
        );
        assert!(
            workspace
                .path()
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("in-flight~")),
            "the second harness takes a peer directory instead: {}",
            workspace.path().display()
        );
    }

    #[test]
    fn a_session_is_reused_after_its_owner_is_gone_but_not_while_it_is_alive() {
        let root = TempRoot::new();
        let workspace = SessionWorkspace::open(&root.0, "resume-me").expect("workspace");
        fs::write(workspace.path().join("kept"), "state").expect("write");
        let path = workspace.path().to_path_buf();
        // Simulate a crash: the directory and its lock stay behind with a pid
        // that no longer exists.
        let lock = root
            .0
            .join(format!("{BASE_DIR}-{}", user_tag()))
            .join("resume-me.lock");
        fs::write(lock.join("pid"), "999999").expect("stale pid");
        std::mem::forget(workspace);

        let resumed = SessionWorkspace::open(&root.0, "resume-me").expect("resume");
        assert!(resumed.owns_session(), "a stale lock is taken over");
        assert_eq!(
            resumed.path(),
            path,
            "the resumed session keeps its directory"
        );
        assert_eq!(
            fs::read_to_string(path.join("kept")).expect("read"),
            "state",
            "files from the previous run are still there"
        );
    }

    #[test]
    fn a_symlinked_session_directory_is_refused() {
        let root = TempRoot::new();
        let base = root.0.join(format!("{BASE_DIR}-{}", user_tag()));
        fs::create_dir_all(base.join("evil.lock")).expect("lock dir");
        // A dead owner, so the lock is genuinely stale and the takeover reaches
        // the session directory itself.
        fs::write(base.join("evil.lock").join("pid"), "999999").expect("stale pid");
        let elsewhere = root.0.join("elsewhere");
        fs::create_dir_all(&elsewhere).expect("target");
        std::os::unix::fs::symlink(&elsewhere, base.join("evil")).expect("symlink");
        let error = SessionWorkspace::open(&root.0, "evil").expect_err("must refuse");
        assert!(matches!(error, SessionError::NotADirectory(_)), "{error}");
    }

    #[test]
    fn session_ids_must_be_one_safe_path_segment() {
        let root = TempRoot::new();
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "../escape",
            "with space",
            &"x".repeat(65),
        ] {
            assert!(
                matches!(
                    SessionWorkspace::open(&root.0, bad),
                    Err(SessionError::InvalidSessionId(_))
                ),
                "`{bad}` must be refused"
            );
        }
        assert!(SessionWorkspace::open(&root.0, "ok-1._x").is_ok());
    }

    #[test]
    fn a_peer_left_by_a_dead_process_is_removed_when_the_lock_is_reclaimed() {
        let root = TempRoot::new();
        let base = root.0.join(format!("{BASE_DIR}-{}", user_tag()));
        fs::create_dir_all(base.join("cleanup~999999-dead")).expect("peer dir");
        fs::write(base.join("cleanup~999999-dead/.pid"), "999999").expect("pid");
        let workspace = SessionWorkspace::open(&root.0, "cleanup").expect("workspace");
        assert!(
            !base.join("cleanup~999999-dead").exists(),
            "a dead peer's directory is cleaned on reclaim"
        );
        drop(workspace);
    }

    #[test]
    fn a_peer_directory_of_a_live_process_is_kept() {
        let root = TempRoot::new();
        let base = root.0.join(format!("{BASE_DIR}-{}", user_tag()));
        let live = format!("live~{}-x", std::process::id());
        fs::create_dir_all(base.join(&live)).expect("peer dir");
        fs::write(
            base.join(&live).join(".pid"),
            std::process::id().to_string(),
        )
        .expect("pid");
        let workspace = SessionWorkspace::open(&root.0, "live").expect("workspace");
        assert!(base.join(&live).is_dir(), "a live peer is never removed");
        drop(workspace);
    }
}
