//! Frontend state: the last snapshot, the input line, and scroll position.

use std::collections::BTreeMap;
use std::time::Instant;

use harness_api::{AgentSnapshot, AgentStatus, RunId};

use crate::keys::Action;

/// Editable single-line input.
#[derive(Debug, Clone, Default)]
pub struct Input {
    buffer: Vec<char>,
    cursor: usize,
}

impl Input {
    /// Inserts a character at the cursor.
    pub fn insert(&mut self, character: char) {
        self.buffer.insert(self.cursor, character);
        self.cursor += 1;
    }

    /// Deletes the character before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.buffer.remove(self.cursor);
        }
    }

    /// Deletes the character after the cursor.
    pub fn delete(&mut self) {
        if self.cursor < self.buffer.len() {
            self.buffer.remove(self.cursor);
        }
    }

    /// Moves the cursor one character left.
    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    /// Moves the cursor one character right.
    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.buffer.len());
    }

    /// Moves the cursor to the start.
    pub fn home(&mut self) {
        self.cursor = 0;
    }

    /// Moves the cursor to the end.
    pub fn end(&mut self) {
        self.cursor = self.buffer.len();
    }

    /// The current text.
    #[must_use]
    pub fn text(&self) -> String {
        self.buffer.iter().collect()
    }

    /// True when the input holds only whitespace.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.text().trim().is_empty()
    }

    /// The cursor position in characters.
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Takes the text out and clears both buffer and cursor.
    pub fn take(&mut self) -> String {
        let text = self.text();
        self.buffer.clear();
        self.cursor = 0;
        text
    }
}

/// What the event loop should do after applying an action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Nothing to do.
    None,
    /// Submit this text.
    Submit(String),
    /// Abort the active run.
    Abort,
    /// Stop the frontend.
    Quit,
}

/// Everything the interface renders, plus interaction state.
#[derive(Debug)]
pub struct AppState {
    /// Latest snapshot of the runtime.
    pub snapshot: AgentSnapshot,
    /// Input line.
    pub input: Input,
    /// Scroll offset in conversation lines; `usize::MAX` means "follow the tail".
    pub scroll: usize,
    /// Transient error from a rejected command.
    pub error: Option<String>,
    /// Informational lines produced by slash commands, newest last.
    pub notices: Vec<String>,
    /// Provider display names by provider id.
    pub providers: BTreeMap<String, String>,
    /// When the active run started, for the elapsed counter.
    pub run_started: Option<Instant>,
    /// Run id the elapsed counter belongs to.
    pub run_id: Option<RunId>,
    /// Animation tick, advanced by the event loop.
    pub tick: usize,
    /// True when the frontend should stop.
    pub quit: bool,
}

impl AppState {
    /// Creates the state from the first snapshot.
    #[must_use]
    pub fn new(snapshot: AgentSnapshot) -> Self {
        let run_id = snapshot.run_id.clone();
        Self {
            snapshot,
            input: Input::default(),
            scroll: usize::MAX,
            error: None,
            notices: Vec::new(),
            providers: BTreeMap::new(),
            run_started: run_id.as_ref().map(|_| Instant::now()),
            run_id,
            tick: 0,
            quit: false,
        }
    }

    /// Replaces the snapshot and tracks run boundaries for the elapsed counter.
    pub fn refresh(&mut self, snapshot: AgentSnapshot) {
        if snapshot.run_id != self.run_id {
            self.run_id.clone_from(&snapshot.run_id);
            self.run_started = snapshot.run_id.as_ref().map(|_| Instant::now());
            if snapshot.run_id.is_some() {
                self.scroll = usize::MAX;
            }
        }
        self.snapshot = snapshot;
    }

    /// Elapsed seconds of the active run.
    #[must_use]
    pub fn elapsed_secs(&self) -> Option<f64> {
        self.run_started
            .map(|started| started.elapsed().as_secs_f64())
    }

    /// True while a run is active.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.snapshot.run_id.is_some()
    }

    /// Provider display name, falling back to the id.
    #[must_use]
    pub fn provider_name(&self, provider_id: &str) -> String {
        self.providers
            .get(provider_id)
            .cloned()
            .unwrap_or_else(|| provider_id.to_string())
    }

    /// Records a rejected command.
    pub fn record_error(&mut self, error: impl Into<String>) {
        self.error = Some(error.into());
        self.scroll = usize::MAX;
    }

    /// Records an informational line from a slash command.
    pub fn record_notice(&mut self, notice: impl Into<String>) {
        self.error = None;
        self.notices.push(notice.into());
        // Keep the transcript readable: only the recent notices are shown.
        if self.notices.len() > 8 {
            self.notices.remove(0);
        }
        self.scroll = usize::MAX;
    }

    /// Applies an editing or navigation action.
    pub fn apply(&mut self, action: &Action) -> Outcome {
        match action {
            Action::Insert(character) => {
                self.input.insert(*character);
                Outcome::None
            }
            Action::Backspace => {
                self.input.backspace();
                Outcome::None
            }
            Action::Delete => {
                self.input.delete();
                Outcome::None
            }
            Action::Left => {
                self.input.left();
                Outcome::None
            }
            Action::Right => {
                self.input.right();
                Outcome::None
            }
            Action::Home => {
                self.input.home();
                Outcome::None
            }
            Action::End => {
                self.input.end();
                Outcome::None
            }
            Action::Submit => {
                if self.input.is_blank() {
                    return Outcome::None;
                }
                self.error = None;
                Outcome::Submit(self.input.take())
            }
            Action::Abort => Outcome::Abort,
            Action::Quit => {
                self.quit = true;
                Outcome::Quit
            }
            Action::ScrollUp => {
                self.scroll_up(1);
                Outcome::None
            }
            Action::ScrollDown => {
                self.scroll_down(1);
                Outcome::None
            }
            Action::PageUp => {
                self.scroll_up(10);
                Outcome::None
            }
            Action::PageDown => {
                self.scroll_down(10);
                Outcome::None
            }
            Action::ScrollToBottom => {
                self.scroll = usize::MAX;
                Outcome::None
            }
            Action::None => Outcome::None,
        }
    }

    fn scroll_up(&mut self, amount: usize) {
        let current = if self.scroll == usize::MAX {
            0
        } else {
            self.scroll
        };
        self.scroll = current.saturating_sub(amount);
    }

    fn scroll_down(&mut self, amount: usize) {
        if self.scroll == usize::MAX {
            return;
        }
        self.scroll = self.scroll.saturating_add(amount);
    }

    /// Status text of the runtime.
    #[must_use]
    pub fn status_text(&self) -> String {
        let status = self.snapshot.status;
        let base = status.as_str().to_string();
        if status == AgentStatus::Idle {
            return base;
        }
        match self.elapsed_secs() {
            Some(elapsed) => format!("{base}  {elapsed:.1}s"),
            None => base,
        }
    }

    /// A failed extension, if any, with its error text.
    #[must_use]
    pub fn extension_failure(&self) -> Option<(String, String)> {
        self.snapshot
            .extensions
            .iter()
            .find(|state| state.stage == harness_api::ExtensionStage::Failed)
            .map(|state| (state.name.clone(), state.error.clone().unwrap_or_default()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> AppState {
        AppState::new(AgentSnapshot::empty())
    }

    #[test]
    fn input_editing_respects_the_cursor() {
        let mut input = Input::default();
        for character in "helo".chars() {
            input.insert(character);
        }
        assert_eq!(input.text(), "helo");
        input.left();
        input.insert('l');
        assert_eq!(input.text(), "hello");
        input.home();
        input.delete();
        assert_eq!(input.text(), "ello");
        input.backspace();
        assert_eq!(input.text(), "ello", "backspace at the start is a no-op");
        input.end();
        input.backspace();
        assert_eq!(input.text(), "ell");
        assert_eq!(input.cursor(), 3);
    }

    #[test]
    fn submit_takes_the_text_and_ignores_blank_input() {
        let mut app = state();
        app.input.insert(' ');
        assert_eq!(app.apply(&Action::Submit), Outcome::None);
        app.input.take();

        for character in "hi".chars() {
            app.input.insert(character);
        }
        assert_eq!(
            app.apply(&Action::Submit),
            Outcome::Submit("hi".to_string())
        );
        assert!(app.input.text().is_empty());
    }

    #[test]
    fn abort_and_quit_are_separate_outcomes() {
        let mut app = state();
        assert_eq!(app.apply(&Action::Abort), Outcome::Abort);
        assert!(!app.quit);
        assert_eq!(app.apply(&Action::Quit), Outcome::Quit);
        assert!(app.quit);
    }

    #[test]
    fn scrolling_clamps_and_bottom_resets() {
        let mut app = state();
        app.apply(&Action::ScrollToBottom);
        assert_eq!(app.scroll, usize::MAX);
        app.apply(&Action::ScrollUp);
        assert_eq!(
            app.scroll, 0,
            "scrolling up from the tail starts at the top"
        );
        app.apply(&Action::ScrollDown);
        assert_eq!(app.scroll, 1);
        app.apply(&Action::ScrollToBottom);
        assert_eq!(app.scroll, usize::MAX);
    }

    #[test]
    fn notices_are_capped_and_clear_the_error() {
        let mut app = state();
        app.record_error("broken");
        app.record_notice("reloaded");
        assert!(app.error.is_none());
        for index in 0..20 {
            app.record_notice(format!("notice {index}"));
        }
        assert_eq!(app.notices.len(), 8);
        assert_eq!(app.notices.last().map(String::as_str), Some("notice 19"));
    }

    #[test]
    fn provider_name_falls_back_to_the_id() {
        let mut app = state();
        app.providers
            .insert("command-code".into(), "Command Code".into());
        assert_eq!(app.provider_name("command-code"), "Command Code");
        assert_eq!(app.provider_name("other"), "other");
    }

    #[test]
    fn elapsed_is_tracked_per_run() {
        let mut app = state();
        assert!(app.elapsed_secs().is_none());

        let mut snapshot = AgentSnapshot::empty();
        snapshot.run_id = Some(RunId::new("run-1"));
        snapshot.status = AgentStatus::Streaming;
        app.refresh(snapshot);
        assert!(app.elapsed_secs().is_some());
        assert!(app.status_text().starts_with("Streaming"));

        app.refresh(AgentSnapshot::empty());
        assert!(app.elapsed_secs().is_none());
        assert_eq!(app.status_text(), "Idle");
    }

    #[test]
    fn extension_failures_are_reported() {
        let mut snapshot = AgentSnapshot::empty();
        snapshot.extensions = vec![harness_api::ExtensionState {
            id: "broken".into(),
            name: "Broken".into(),
            version: "0.1.0".into(),
            stage: harness_api::ExtensionStage::Failed,
            error: Some("no api key".into()),
        }];
        let app = AppState::new(snapshot);
        let (name, error) = app.extension_failure().expect("failure visible");
        assert_eq!(name, "Broken");
        assert_eq!(error, "no api key");
    }
}
