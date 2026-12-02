//! Session metadata a frontend displays.
//!
//! This is the pure data half of session storage: what a session selector needs
//! to draw a row, and nothing that reads or writes a file. The filesystem half
//! lives in the runtime ([`crate::SessionStore`]), so a frontend crate depends on
//! this contract only.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::message::Message;
use crate::model::ModelId;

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
    let mut title: String = line.chars().take(MAX_TITLE_CHARS).collect();
    if line.chars().count() > MAX_TITLE_CHARS {
        title.push('…');
    }
    title
}
