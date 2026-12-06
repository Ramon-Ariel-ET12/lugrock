//! Session files: the full transcript, its compaction checkpoint, and the small
//! metadata record a session list reads.
//!
//! Layout, one directory per session:
//!
//! ```text
//! <root>/<id>/session.json   full transcript + checkpoint
//! <root>/<id>/meta.json      title, workspace, timestamps, counts, active pid
//! ```
//!
//! A session list reads `meta.json` only: a transcript can be megabytes, and a
//! selector that parsed every one would read the whole history to draw a row.
//! `session.json` is written first and `meta.json` second, each atomically, so a
//! crash leaves at worst a transcript whose metadata is one save behind — never a
//! metadata row pointing at a half-written transcript.
//!
//! Compaction never deletes messages: it adds a checkpoint next to the transcript,
//! so a resumed session keeps both the compacted request projection and the
//! original history.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use harness_api::{
    ActiveSession, CompactionCheckpoint, Message, ModelId, SESSION_META_VERSION, SessionMeta,
    title_of,
};

/// Format version of `session.json`.
pub const SESSION_FILE_VERSION: u32 = 1;

/// Name of the transcript file inside a session directory.
pub const SESSION_FILE: &str = "session.json";

/// Name of the metadata file inside a session directory.
pub const META_FILE: &str = "meta.json";

/// Everything persisted for one session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionFile {
    /// Format version.
    pub version: u32,
    /// Session id.
    pub id: String,
    /// Name the agent or the user gave the session, when one was given.
    #[serde(default)]
    pub name: String,
    /// Short title: the first user message, single line, clamped.
    #[serde(default)]
    pub title: String,
    /// Workspace the session belongs to.
    #[serde(default)]
    pub workspace: PathBuf,
    /// Creation time, milliseconds since the epoch.
    #[serde(default)]
    pub created_at: i64,
    /// Last write time, milliseconds since the epoch.
    pub updated_at: i64,
    /// Active model when the file was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Requested reasoning level when the file was written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<harness_api::ThinkingLevel>,
    /// The complete transcript, system message first.
    pub messages: Vec<Message>,
    /// The compaction checkpoint currently in use, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction: Option<CompactionCheckpoint>,
}

impl SessionFile {
    /// Builds a file from live state.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        messages: Vec<Message>,
        compaction: Option<CompactionCheckpoint>,
        model: Option<ModelId>,
        thinking: Option<harness_api::ThinkingLevel>,
    ) -> Self {
        let title = title_of(&messages);
        Self {
            version: SESSION_FILE_VERSION,
            id: id.into(),
            name: String::new(),
            title,
            workspace: PathBuf::new(),
            created_at: 0,
            updated_at: harness_api::now_millis(),
            model,
            thinking,
            messages,
            compaction,
        }
    }

    /// The metadata projection of this file.
    #[must_use]
    pub fn meta(&self) -> SessionMeta {
        SessionMeta {
            version: SESSION_META_VERSION,
            id: self.id.clone(),
            name: self.name.clone(),
            title: if self.title.is_empty() {
                title_of(&self.messages)
            } else {
                self.title.clone()
            },
            workspace: self.workspace.clone(),
            created_at: self.created_at,
            updated_at: self.updated_at,
            model: self.model.clone(),
            messages: self.messages.len(),
            active: None,
        }
    }
}

/// A directory of sessions.
#[derive(Debug, Clone)]
pub struct SessionStore {
    root: PathBuf,
}

impl SessionStore {
    /// Creates a store rooted at `root`.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The directory sessions live in.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory of one session.
    ///
    /// The id is validated as a single path segment first: an id is never allowed
    /// to name `..`, an empty string, or anything with a separator.
    pub fn dir(&self, id: &str) -> PathBuf {
        match crate::policy::validate_session_id(id) {
            Ok(valid) => self.root.join(valid),
            Err(_) => self.root.join("invalid-id"),
        }
    }

    /// Reads one session transcript.
    pub fn load(&self, id: &str) -> Result<Option<SessionFile>, String> {
        Self::read_json::<SessionFile>(&self.session_path(id)?, "session")
    }

    /// Writes one session: transcript first, then its metadata.
    pub fn save(&self, file: &SessionFile) -> Result<(), String> {
        let dir = self.dir(&file.id);
        if dir.parent() != Some(self.root.as_path()) {
            return Err(format!("`{}` is not a usable session id", file.id));
        }
        create_private_dir(&self.root)?;
        create_private_dir(&dir)?;
        write_atomic(
            &dir.join(SESSION_FILE),
            &serde_json::to_vec(file).map_err(|error| error.to_string())?,
        )?;
        let mut meta = file.meta();
        // Preserve creation time and the active claim across saves.
        if let Ok(Some(existing)) = self.meta(&file.id) {
            meta.created_at = if meta.created_at == 0 {
                existing.created_at
            } else {
                meta.created_at
            };
            // A writer that does not carry a directory (the runtime derives it
            // from its execution context) must not erase the one on record.
            if meta.workspace.as_os_str().is_empty() {
                meta.workspace = existing.workspace;
            }
            // A save that carries no name is not a rename back to nothing: the
            // caller writing the transcript has no opinion about the name.
            if meta.name.is_empty() {
                meta.name = existing.name;
            }
            meta.active = existing.active;
        }
        if meta.created_at == 0 {
            meta.created_at = harness_api::now_millis();
        }
        write_atomic(
            &dir.join(META_FILE),
            &serde_json::to_vec(&meta).map_err(|error| error.to_string())?,
        )
    }

    /// Reads one session's metadata.
    pub fn meta(&self, id: &str) -> Result<Option<SessionMeta>, String> {
        Self::read_json::<SessionMeta>(&self.dir(id).join(META_FILE), "metadata")
    }

    /// Renames one session, transcript untouched.
    ///
    /// The name lives in `meta.json` only, so renaming a session costs one small
    /// write instead of rewriting a transcript that can be megabytes. A blank
    /// name clears it: the session then shows its title again.
    pub fn rename(&self, id: &str, name: &str) -> Result<SessionMeta, String> {
        let mut meta = self
            .meta(id)?
            .ok_or_else(|| format!("no session `{id}` in {}", self.root.display()))?;
        meta.name = harness_api::clamp_title(name.trim());
        meta.updated_at = harness_api::now_millis();
        write_atomic(
            &self.dir(id).join(META_FILE),
            &serde_json::to_vec(&meta).map_err(|error| error.to_string())?,
        )?;
        Ok(meta)
    }

    /// Every session, newest activity first.
    ///
    /// Only `meta.json` is read. A directory without one is not a session and is
    /// skipped; a metadata file that exists but cannot be parsed is an error,
    /// because hiding the row would look like the session vanished.
    pub fn list(&self) -> Result<Vec<SessionMeta>, String> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(format!("{}: {error}", self.root.display())),
        };
        let mut sessions = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| error.to_string())?;
            if !entry.path().is_dir() {
                continue;
            }
            let meta = entry.path().join(META_FILE);
            if !meta.exists() {
                continue;
            }
            if let Some(meta) = Self::read_json::<SessionMeta>(&meta, "metadata")? {
                sessions.push(meta);
            }
        }
        sessions.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(sessions)
    }

    /// Creates a session directory and returns its empty transcript.
    pub fn create(&self, id: &str, workspace: PathBuf) -> Result<SessionFile, String> {
        let _ = self.session_path(id)?;
        let dir = self.dir(id);
        create_private_dir(&self.root)?;
        create_private_dir(&dir)?;
        let now = harness_api::now_millis();
        let file = SessionFile {
            created_at: now,
            updated_at: now,
            workspace: canonical_or_given(workspace),
            // A fresh session has no user message yet: leave the title empty so
            // the first save derives it from the transcript instead of keeping
            // the placeholder forever.
            title: String::new(),
            ..SessionFile::new(id, Vec::new(), None, None, None)
        };
        self.save(&file)?;
        Ok(file)
    }

    /// Records or clears the process holding a session.
    pub fn set_active(&self, id: &str, active: Option<ActiveSession>) -> Result<(), String> {
        let mut meta = self
            .meta(id)?
            .ok_or_else(|| format!("no session `{id}` in {}", self.root.display()))?;
        meta.active = active;
        write_atomic(
            &self.dir(id).join(META_FILE),
            &serde_json::to_vec(&meta).map_err(|error| error.to_string())?,
        )
    }

    fn session_path(&self, id: &str) -> Result<PathBuf, String> {
        let valid = crate::policy::validate_session_id(id).map_err(|error| error.to_string())?;
        Ok(self.root.join(valid).join(SESSION_FILE))
    }

    fn read_json<T: for<'de> Deserialize<'de>>(
        path: &Path,
        what: &str,
    ) -> Result<Option<T>, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice::<T>(&bytes)
                .map(Some)
                .map_err(|error| {
                    format!("{} is not a readable {what} file: {error}", path.display())
                }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", path.display())),
        }
    }
}

fn canonical_or_given(path: PathBuf) -> PathBuf {
    std::fs::canonicalize(&path).unwrap_or(path)
}

/// Creates a directory only the user can enter (`0700` on Unix).
pub fn create_private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path).map_err(|error| format!("{}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(())
}

/// Writes a file atomically: temporary sibling, sync, rename.
///
/// A crash leaves either the previous file or the new one, never a truncated one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let temporary = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name().map_or_else(
            || "session".to_string(),
            |name| name.to_string_lossy().to_string(),
        ),
        std::process::id(),
        harness_api::now_millis()
    ));
    {
        let mut handle = std::fs::File::create(&temporary)
            .map_err(|error| format!("{}: {error}", temporary.display()))?;
        handle
            .write_all(bytes)
            .and_then(|()| handle.sync_all())
            .map_err(|error| {
                let _ = std::fs::remove_file(&temporary);
                format!("{}: {error}", temporary.display())
            })?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("{}: {error}", path.display())
    })
}

/// Whether a process other than `ours` currently holds the session.
#[must_use]
pub fn held_by_another(meta: &SessionMeta, ours: u32) -> bool {
    is_active(meta) && meta.active.is_some_and(|active| active.pid != ours)
}

/// Claims a session for this process, unless another live process holds it.
///
/// Returns whether this process holds it afterwards. A stale claim (a crashed
/// owner) is taken over, which is what resuming a session after a crash needs.
pub fn claim(store: &SessionStore, id: &str) -> Result<bool, String> {
    let Some(meta) = store.meta(id)? else {
        return Ok(false);
    };
    if held_by_another(&meta, std::process::id()) {
        return Ok(false);
    }
    store.set_active(
        id,
        Some(ActiveSession {
            pid: std::process::id(),
            started_at: harness_api::now_millis(),
        }),
    )?;
    Ok(true)
}

/// Clears the claim when this process is the holder, leaving another process's
/// claim alone.
pub fn release(store: &SessionStore, id: &str) -> Result<(), String> {
    let Some(meta) = store.meta(id)? else {
        return Ok(());
    };
    if meta
        .active
        .is_some_and(|active| active.pid == std::process::id())
    {
        store.set_active(id, None)?;
    }
    Ok(())
}

/// A session id no file in the store uses.
///
/// Short enough to read in the interface, unique enough for a store that a person
/// also names sessions in by hand.
#[must_use]
pub fn fresh_id(store: &SessionStore) -> String {
    for _ in 0..64 {
        let candidate = fresh_id_without_store();
        if !matches!(store.meta(&candidate), Ok(Some(_))) {
            return candidate;
        }
    }
    format!("session-{}", uuid::Uuid::new_v4())
}

/// A fresh session id, without asking a store.
#[must_use]
pub fn fresh_id_without_store() -> String {
    let unique = uuid::Uuid::new_v4().simple().to_string();
    format!("session-{}", &unique[..8])
}

/// Whether the process that claimed a session is still running.
///
/// A record whose pid is gone is a stale claim: a crashed session must not look
/// active to a selector forever.
#[must_use]
pub fn is_active(meta: &SessionMeta) -> bool {
    meta.active.is_some_and(|active| process_alive(active.pid))
}

fn process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        // `kill -0` without libc: `/proc/<pid>` exists exactly while the process
        // does on Linux; elsewhere a permission-free existence probe is enough.
        Path::new("/proc").join(pid.to_string()).exists() || {
            std::process::Command::new("kill")
                .args(["-0", &pid.to_string()])
                .status()
                .is_ok_and(|status| status.success())
        }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{MAX_TITLE_CHARS, UserMessage};

    fn user(text: &str) -> Message {
        Message::User(UserMessage::text(text, 0))
    }

    fn store(name: &str) -> SessionStore {
        let root = std::env::temp_dir().join(format!(
            "harness-session-test-{name}-{}-{}",
            std::process::id(),
            harness_api::now_millis()
        ));
        SessionStore::new(root)
    }

    fn checkpoint(summary: &str, covered: usize) -> CompactionCheckpoint {
        CompactionCheckpoint {
            generation: 1,
            summary: summary.into(),
            covered_messages: covered,
            created_at: 1,
            model: None,
            tokens_before: Some(10),
            tokens_after: Some(4),
            estimated: true,
            focus: None,
        }
    }

    #[test]
    fn a_missing_session_is_none_and_a_broken_one_is_an_error() {
        let store = store("broken");
        assert!(store.load("s1").expect("missing is fine").is_none());
        store.create("s1", PathBuf::from("/tmp")).expect("create");
        std::fs::write(store.dir("s1").join(SESSION_FILE), b"{ not json").expect("write");
        let error = store.load("s1").expect_err("broken is reported");
        assert!(error.contains("not a readable session file"), "{error}");
    }

    #[test]
    fn a_round_trip_keeps_the_transcript_and_the_checkpoint() {
        let store = store("roundtrip");
        let mut file = SessionFile::new(
            "s1",
            vec![user("fix the parser"), user("world")],
            Some(checkpoint("the summary", 1)),
            Some(ModelId::new("mock", "m")),
            Some(harness_api::ThinkingLevel::High),
        );
        file.workspace = PathBuf::from("/tmp/project");
        store.save(&file).expect("saves");
        let back = store.load("s1").expect("loads").expect("exists");
        assert_eq!(back.messages, file.messages);
        assert_eq!(back.compaction, file.compaction);
        assert_eq!(back.title, "fix the parser");
        assert_eq!(
            back.thinking,
            Some(harness_api::ThinkingLevel::High),
            "the reasoning level travels with the session"
        );
        let meta = store.meta("s1").expect("meta").expect("exists");
        assert_eq!(meta.title, "fix the parser");
        assert_eq!(meta.messages, 2);
        assert_eq!(meta.workspace, PathBuf::from("/tmp/project"));
    }

    #[test]
    fn a_name_is_renamed_without_rewriting_the_transcript() {
        let store = store("rename");
        let file = SessionFile::new("s1", vec![user("fix the parser")], None, None, None);
        store.save(&file).expect("save");
        let transcript = std::fs::read(store.dir("s1").join(SESSION_FILE)).expect("read");

        let meta = store.rename("s1", "  resume picker  ").expect("rename");
        assert_eq!(meta.name, "resume picker", "the name is trimmed");
        assert_eq!(meta.title, "fix the parser", "the title is untouched");
        assert_eq!(
            std::fs::read(store.dir("s1").join(SESSION_FILE)).expect("read"),
            transcript,
            "renaming a session never rewrites its transcript"
        );
        assert_eq!(
            store.meta("s1").expect("meta").expect("exists").name,
            "resume picker"
        );

        // A transcript save that carries no name keeps the one on record: the
        // writer of a turn has no opinion about what the session is called.
        store.save(&file).expect("save again");
        assert_eq!(
            store.meta("s1").expect("meta").expect("exists").name,
            "resume picker"
        );

        // A blank name clears it, so the session shows its title again.
        let meta = store.rename("s1", "  ").expect("clear");
        assert!(meta.name.is_empty());
        assert!(store.rename("missing", "x").is_err());
    }

    #[test]
    fn a_name_is_clamped_like_a_title() {
        let store = store("rename-clamp");
        store.create("s1", PathBuf::from("/tmp")).expect("create");
        let meta = store.rename("s1", &"word ".repeat(40)).expect("rename");
        assert!(meta.name.ends_with('…'), "{}", meta.name);
        assert!(meta.name.chars().count() <= MAX_TITLE_CHARS + 1);
    }

    #[test]
    fn the_list_reads_metadata_newest_first_and_skips_non_sessions() {
        let store = store("list");
        store
            .create("older", PathBuf::from("/tmp"))
            .expect("create");
        let mut older = store.load("older").expect("load").expect("exists");
        older.updated_at = 1_000;
        store.save(&older).expect("save");
        store
            .create("newer", PathBuf::from("/tmp"))
            .expect("create");
        std::fs::create_dir_all(store.root().join("not-a-session")).expect("dir");
        let list = store.list().expect("list");
        assert_eq!(list.len(), 2, "{list:?}");
        assert_eq!(list[0].id, "newer");
        assert_eq!(list[1].id, "older");
    }

    #[test]
    fn an_unreadable_metadata_file_is_an_error_not_a_hidden_row() {
        let store = store("badmeta");
        store.create("s1", PathBuf::from("/tmp")).expect("create");
        std::fs::write(store.dir("s1").join(META_FILE), b"nope").expect("write");
        let error = store.list().expect_err("reported");
        assert!(error.contains("not a readable metadata file"), "{error}");
    }

    #[test]
    fn ids_never_escape_the_root() {
        let store = store("ids");
        for id in ["", "..", "a/b", "../escape", &"x".repeat(65)] {
            assert!(store.load(id).is_err(), "`{id}` must not load");
            assert!(store.create(id, PathBuf::from("/tmp")).is_err(), "`{id}`");
        }
        assert!(store.load("good-id_1.0").expect("valid id").is_none());
    }

    #[test]
    fn the_title_is_the_first_user_line_clamped() {
        let title = title_of(&[user(&format!("\n\n  {}\nsecond", "word ".repeat(40)))]);
        assert!(title.starts_with("word word"));
        assert!(title.chars().count() <= MAX_TITLE_CHARS + 1, "{title}");
        assert!(title.ends_with('…'));
        assert_eq!(title_of(&[]), "empty session");
    }

    #[test]
    fn saving_twice_keeps_creation_time_and_leaves_no_temporary_behind() {
        let store = store("twice");
        let mut file = store.create("s", PathBuf::from("/tmp")).expect("create");
        file.created_at = 42;
        file.messages = vec![user("first")];
        store.save(&file).expect("first save");
        file.messages = vec![user("second")];
        store.save(&file).expect("second save");
        let meta = store.meta("s").expect("meta").expect("exists");
        assert_eq!(meta.created_at, 42, "creation time survives");
        let leftovers: Vec<_> = std::fs::read_dir(store.dir("s"))
            .expect("read")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().to_string())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn the_active_claim_round_trips_and_a_dead_pid_is_not_active() {
        let store = store("active");
        store.create("s", PathBuf::from("/tmp")).expect("create");
        store
            .set_active(
                "s",
                Some(ActiveSession {
                    pid: std::process::id(),
                    started_at: 7,
                }),
            )
            .expect("claim");
        let meta = store.meta("s").expect("meta").expect("exists");
        assert!(is_active(&meta), "our own pid is alive");
        store
            .set_active(
                "s",
                Some(ActiveSession {
                    pid: 4_000_000_000,
                    started_at: 7,
                }),
            )
            .expect("claim");
        let meta = store.meta("s").expect("meta").expect("exists");
        assert!(!is_active(&meta), "a dead pid is stale");
        store.set_active("s", None).expect("release");
        assert!(
            store
                .meta("s")
                .expect("meta")
                .expect("exists")
                .active
                .is_none()
        );
    }
}
