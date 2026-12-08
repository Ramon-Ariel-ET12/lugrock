//! Session metadata a frontend displays.
//!
//! This is the pure data half of session storage: what a session selector needs
//! to draw a row, and nothing that reads or writes a file. The filesystem half
//! lives in the runtime ([`crate::sessions::SessionStore`]), so a frontend crate depends on
//! this contract only.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::api::message::Message;
use crate::api::model::ModelId;

/// Format version of a session's metadata record.
pub const SESSION_META_VERSION: u32 = 1;

/// Longest title kept in metadata, in characters.
pub const MAX_TITLE_CHARS: usize = 80;

/// The small record a session list reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// Format version.
    pub version: u32,
    /// Session id, which is also its directory name.
    pub id: String,
    /// Name the agent or the user gave the session, when one was given.
    ///
    /// Empty for a session nobody named: a frontend shows [`SessionMeta::title`]
    /// then, and an id is a directory name, not a name.
    #[serde(default)]
    pub name: String,
    /// First user message, single line, at most [`MAX_TITLE_CHARS`] characters.
    pub title: String,
    /// Workspace the session belongs to.
    pub workspace: PathBuf,
    /// Creation time, milliseconds since the epoch.
    pub created_at: i64,
    /// Last activity, milliseconds since the epoch.
    pub updated_at: i64,
    /// Active model, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelId>,
    /// Messages in the transcript, including the system message.
    pub messages: usize,
    /// The process holding the session, when one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<ActiveSession>,
}

impl SessionMeta {
    /// The recorded owner, when one is claimed.
    ///
    /// Whether that process is still alive is a runtime question (it probes the
    /// system), so the runtime answers it, not this contract.
    #[must_use]
    pub fn active_session(&self) -> Option<ActiveSession> {
        self.active
    }
}

/// The process that currently holds a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveSession {
    /// Process id.
    pub pid: u32,
    /// When it took the session, milliseconds since the epoch.
    pub started_at: i64,
}

/// One row of the session list, as a frontend sees it.
///
/// The contract cannot decide whether a session is held by a live process — that
/// probes the system — so the runtime resolves it and hands the answer over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    /// Persisted metadata of the session.
    pub meta: SessionMeta,
    /// True when a process currently holds the session (this one included).
    #[serde(default)]
    pub in_use: bool,
}

impl SessionSummary {
    /// Wraps metadata with the runtime's liveness answer.
    #[must_use]
    pub fn new(meta: SessionMeta, in_use: bool) -> Self {
        Self { meta, in_use }
    }

    /// The session id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.meta.id
    }

    /// What to call the session: its name, else its title, else its id.
    ///
    /// The order matters. A name is a decision (the agent's or the user's); a
    /// title is the first thing said in it, and an id is where it is stored.
    #[must_use]
    pub fn label(&self) -> &str {
        let name = self.meta.name.trim();
        if !name.is_empty() {
            return name;
        }
        let title = self.meta.title.trim();
        if !title.is_empty() {
            return title;
        }
        &self.meta.id
    }
}

/// The first user message of a transcript, as a one-line title.
#[must_use]
pub fn title_of(messages: &[Message]) -> String {
    let text = messages.iter().find_map(|message| match message {
        Message::User(user) => user.content.iter().find_map(|content| content.as_text()),
        _ => None,
    });
    let Some(text) = text else {
        return "empty session".to_string();
    };
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    if line.is_empty() {
        return "empty session".to_string();
    }
    clamp_title(line)
}

/// One line, at most [`MAX_TITLE_CHARS`] characters, `…` when cut.
///
/// Shared by the derived title and by a name the agent or the user sets, so a
/// row is never wider than the column that holds it.
#[must_use]
pub fn clamp_title(line: &str) -> String {
    let mut title: String = line.chars().take(MAX_TITLE_CHARS).collect();
    if line.chars().count() > MAX_TITLE_CHARS {
        title.push('…');
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: &str, name: &str, title: &str) -> SessionMeta {
        SessionMeta {
            version: SESSION_META_VERSION,
            id: id.into(),
            name: name.into(),
            title: title.into(),
            workspace: PathBuf::from("/tmp"),
            created_at: 0,
            updated_at: 0,
            model: None,
            messages: 1,
            active: None,
        }
    }

    #[test]
    fn a_session_is_called_by_its_name_then_its_title_then_its_id() {
        let named = SessionSummary::new(meta("session-1a", "resume picker", "what is this"), false);
        assert_eq!(named.label(), "resume picker");
        let titled = SessionSummary::new(meta("session-1a", "  ", "what is this"), false);
        assert_eq!(titled.label(), "what is this");
        let bare = SessionSummary::new(meta("session-1a", "", "  "), false);
        assert_eq!(bare.label(), "session-1a", "the id is the last resort");
    }

    #[test]
    fn a_name_is_clamped_but_a_short_one_is_kept_whole() {
        assert_eq!(
            clamp_title("  name  "),
            "  name  ",
            "clamping is not trimming"
        );
        let long = clamp_title(&"word ".repeat(40));
        assert!(long.ends_with('…'), "{long}");
        assert!(long.chars().count() <= MAX_TITLE_CHARS + 1);
    }

    #[test]
    fn an_older_metadata_file_without_a_name_still_loads() {
        let json = r#"{"version":1,"id":"s","title":"t","workspace":"/tmp",
                       "created_at":0,"updated_at":0,"messages":1}"#;
        let meta: SessionMeta = serde_json::from_str(json).expect("parses");
        assert!(
            meta.name.is_empty(),
            "a missing name is no name, not a failure"
        );
    }
}
