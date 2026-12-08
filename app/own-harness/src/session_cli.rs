//! Sessions from the command line: `--list-sessions` and `--resume <id>`.
//!
//! The store and the rules live in the runtime (`harness_core::session`), and the
//! interface has the same two operations as `/resume` and `Ctrl+S`. This module is
//! only the terminal-shaped view of them: a list you can read in a shell, and one
//! resolution step that refuses what the picker would disable (a session another
//! live process holds, a session whose directory is gone).
//!
//! Resuming here means *starting there*: the process moves to the session's own
//! workspace before anything else reads the working directory (instructions,
//! Guardrails search paths, the policy context all come from it), so a resumed
//! session can never be redirected to the directory the command was typed in.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use harness_core::sessions::store::{self as session, SessionStore};
use harness_sdk::SessionMeta;

/// A session the command line resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// Id to hand to the runtime.
    pub id: String,
    /// Canonical workspace, already verified to exist.
    pub workspace: PathBuf,
}

/// The store the command line names: `--session-dir`, or `<config dir>/sessions`.
#[must_use]
pub fn store(dir: Option<&Path>, config_dir: &Path) -> SessionStore {
    let root = dir.map_or_else(|| config_dir.join("sessions"), Path::to_path_buf);
    SessionStore::new(root)
}

/// Every stored session, newest activity first, as a block of text.
pub fn listing(store: &SessionStore) -> Result<String, String> {
    let sessions = store.list()?;
    if sessions.is_empty() {
        return Ok(format!(
            "no stored sessions in {}\nresume one with `--resume <id>`",
            store.root().display()
        ));
    }
    let now = harness_sdk::now_millis();
    let mut out = format!(
        "{} session(s) in {}\n",
        sessions.len(),
        store.root().display()
    );
    for meta in &sessions {
        let title = if meta.title.is_empty() {
            "(untitled)".to_string()
        } else {
            meta.title.clone()
        };
        let state = if session::held_by_another(meta, std::process::id()) {
            format!(" (in use by pid {})", meta.active.map_or(0, |a| a.pid))
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "  {:<24} {:>4} msgs  {:<10}  {}{}\n      {}",
            meta.id,
            meta.messages,
            age(now, meta.updated_at),
            meta.workspace.display(),
            state,
            title,
        );
    }
    Ok(out)
}

/// Resolves an id or a unique prefix to a session this process may open.
///
/// `pid` is the process that will claim the session, so a session this same
/// process already holds is not refused.
pub fn resolve(store: &SessionStore, query: &str, pid: u32) -> Result<Resolved, String> {
    let query = query.trim();
    if query.is_empty() {
        return Err("`--resume` needs a session id (run `--list-sessions`)".to_string());
    }
    let sessions = store.list()?;
    if sessions.is_empty() {
        return Err(format!("no stored sessions in {}", store.root().display()));
    }
    if let Some(exact) = sessions.iter().find(|meta| meta.id == query) {
        return open(exact, pid);
    }
    let matches: Vec<&SessionMeta> = sessions
        .iter()
        .filter(|meta| meta.id.starts_with(query))
        .collect();
    match matches.as_slice() {
        [] => Err(format!(
            "no session matches `{query}` ({} stored; run `--list-sessions`)",
            sessions.len()
        )),
        [only] => open(only, pid),
        many => {
            let names = many
                .iter()
                .take(5)
                .map(|meta| meta.id.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!("`{query}` is ambiguous: {names}"))
        }
    }
}

/// Checks one session can be opened: not held, and its directory still there.
fn open(meta: &SessionMeta, pid: u32) -> Result<Resolved, String> {
    if session::held_by_another(meta, pid) {
        return Err(format!(
            "session `{}` is in use by pid {}",
            meta.id,
            meta.active.map_or(0, |active| active.pid)
        ));
    }
    if meta.workspace.as_os_str().is_empty() {
        return Err(format!(
            "session `{}` has no workspace on record; it was left untouched",
            meta.id
        ));
    }
    let workspace = std::fs::canonicalize(&meta.workspace).map_err(|_| {
        format!(
            "the workspace of `{}` ({}) no longer exists; the session was left untouched",
            meta.id,
            meta.workspace.display()
        )
    })?;
    if !workspace.is_dir() {
        return Err(format!(
            "the workspace of `{}` ({}) is not a directory; the session was left untouched",
            meta.id,
            workspace.display()
        ));
    }
    Ok(Resolved {
        id: meta.id.clone(),
        workspace,
    })
}

/// A short age for a timestamp, in the same vocabulary as the picker.
fn age(now: i64, then: i64) -> String {
    let seconds = (now - then).max(0) / 1000;
    match seconds {
        0..=59 => "just now".to_string(),
        60..=3_599 => format!("{}m ago", seconds / 60),
        3_600..=86_399 => format!("{}h ago", seconds / 3_600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_sdk::ActiveSession;

    /// A throwaway store with one session per `(id, workspace)` pair, written in
    /// the given order so the activity order is explicit instead of clock-bound.
    fn store_with(label: &str, entries: &[(&str, &Path)]) -> (SessionStore, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "own-harness-session-cli-{}-{label}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = SessionStore::new(&root);
        let base = harness_sdk::now_millis();
        for (index, (id, workspace)) in entries.iter().enumerate() {
            let mut file = store.create(id, workspace.to_path_buf()).expect("create");
            file.messages = vec![harness_sdk::Message::user_text("first question")];
            // Later entries are more recent activity.
            file.updated_at = base + 1_000 * i64::try_from(index).unwrap_or(i64::MAX);
            store.save(&file).expect("save");
        }
        (store, root)
    }

    #[test]
    fn the_listing_is_newest_first_and_names_the_workspace() {
        let dir = std::env::temp_dir();
        let (store, root) = store_with("listing", &[("alpha", &dir), ("beta", &dir)]);
        let text = listing(&store).expect("listing");
        assert!(text.starts_with("2 session(s) in"), "{text}");
        let alpha = text.find("alpha").expect("alpha row");
        let beta = text.find("beta").expect("beta row");
        assert!(beta < alpha, "newest activity first:\n{text}");
        assert!(text.contains(&dir.display().to_string()), "{text}");
        assert!(text.contains("first question"), "the title is shown");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_empty_store_says_so() {
        let root = std::env::temp_dir().join(format!("own-harness-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = SessionStore::new(&root);
        let text = listing(&store).expect("listing");
        assert!(text.contains("no stored sessions"), "{text}");
    }

    #[test]
    fn an_exact_id_and_a_unique_prefix_both_resolve() {
        let dir = std::env::temp_dir();
        let (store, root) = store_with("prefix", &[("work-alpha", &dir), ("other", &dir)]);
        assert_eq!(
            resolve(&store, "work-alpha", std::process::id()).map(|r| r.id),
            Ok("work-alpha".to_string())
        );
        assert_eq!(
            resolve(&store, "work", std::process::id()).map(|r| r.id),
            Ok("work-alpha".to_string()),
            "a unique prefix is enough"
        );
        assert_eq!(
            resolve(&store, "work-alpha", std::process::id())
                .expect("resolved")
                .workspace,
            std::fs::canonicalize(dir).expect("canonical")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_ambiguous_prefix_lists_the_candidates() {
        let dir = std::env::temp_dir();
        let (store, root) = store_with("ambiguous", &[("work-alpha", &dir), ("work-beta", &dir)]);
        let error = resolve(&store, "work", std::process::id()).expect_err("ambiguous");
        assert!(error.contains("ambiguous"), "{error}");
        assert!(error.contains("work-alpha") && error.contains("work-beta"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_unknown_id_says_where_the_list_is() {
        let dir = std::env::temp_dir();
        let (store, root) = store_with("unknown", &[("alpha", &dir)]);
        let error = resolve(&store, "nope", std::process::id()).expect_err("unknown");
        assert!(error.contains("--list-sessions"), "{error}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_session_another_live_process_holds_is_refused() {
        let dir = std::env::temp_dir();
        let (store, root) = store_with("held", &[("held", &dir)]);
        // A live process that is not this one: the test's own parent shell is
        // alive, so pid 1 (init) is the one pid that is always there on Linux.
        store
            .set_active(
                "held",
                Some(ActiveSession {
                    pid: 1,
                    started_at: harness_sdk::now_millis(),
                }),
            )
            .expect("claim");
        let error = resolve(&store, "held", std::process::id()).expect_err("held");
        assert!(error.contains("in use by pid 1"), "{error}");
        let text = listing(&store).expect("listing");
        assert!(text.contains("in use by pid 1"), "{text}");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_missing_workspace_is_refused_and_left_untouched() {
        let gone = std::env::temp_dir().join(format!("own-harness-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&gone);
        std::fs::create_dir_all(&gone).expect("dir");
        let (store, root) = store_with("orphan", &[("orphan", &gone)]);
        std::fs::remove_dir_all(&gone).expect("remove");
        let before = store.meta("orphan").expect("meta").expect("row");
        let error = resolve(&store, "orphan", std::process::id()).expect_err("gone");
        assert!(error.contains("no longer exists"), "{error}");
        let after = store.meta("orphan").expect("meta").expect("row");
        assert_eq!(before, after, "the record is not rewritten");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_store_follows_the_flag_and_the_config_directory() {
        let config = PathBuf::from("/tmp/config");
        assert_eq!(
            store(Some(Path::new("/tmp/mine")), &config).root(),
            Path::new("/tmp/mine")
        );
        assert_eq!(
            store(None, &config).root(),
            Path::new("/tmp/config/sessions")
        );
    }
}
