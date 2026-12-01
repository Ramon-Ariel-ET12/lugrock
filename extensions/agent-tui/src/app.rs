//! Frontend state: the last snapshot, the input line, and scroll position.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use harness_api::{AgentSnapshot, AgentStatus, RunId};

use crate::completion;
use crate::design::{self, Design};
use crate::icons::IconPack;
use crate::keys::Action;
use crate::palette::ColorPalette;

/// Editable single-line input.
#[derive(Debug, Clone, Default)]
pub struct Input {
    buffer: Vec<char>,
    cursor: usize,
}

impl Input {
    /// The buffer as characters, for token inspection.
    #[must_use]
    pub fn buffer_chars(&self) -> &[char] {
        &self.buffer
    }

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

    /// Replaces the whole input and puts the cursor at the end.
    pub fn set(&mut self, text: &str) {
        self.buffer = text.chars().collect();
        self.cursor = self.buffer.len();
    }

    /// Replaces the characters in `start..end` with `text`.
    pub fn replace_range(&mut self, start: usize, end: usize, text: &str) {
        let start = start.min(self.buffer.len());
        let end = end.min(self.buffer.len()).max(start);
        self.buffer.splice(start..end, text.chars());
        self.cursor = start + text.chars().count();
    }

    /// Takes the text out and clears both buffer and cursor.
    pub fn take(&mut self) -> String {
        let text = self.text();
        self.buffer.clear();
        self.cursor = 0;
        text
    }
}

/// What a completion list is completing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    /// An `@path` reference.
    Path,
    /// A slash command at the start of the line.
    Command,
    /// A skill name after `/skill:` or after a `/skills` subcommand.
    Skill,
}

/// Open completion list: `@path` entries or slash commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    /// What is being completed.
    pub kind: CompletionKind,
    /// Candidates, in offer order.
    pub candidates: Vec<completion::Candidate>,
    /// Index of the highlighted candidate.
    pub selected: usize,
}

impl Completion {
    /// The highlighted candidate's value.
    #[must_use]
    pub fn selected_value(&self) -> Option<&str> {
        self.candidates
            .get(self.selected)
            .map(|candidate| candidate.value.as_str())
    }
}

fn first_line_hint(text: &str) -> String {
    let line = text.lines().next().unwrap_or("").trim();
    if line.chars().count() > 70 {
        line.chars().take(67).collect::<String>() + "..."
    } else {
        line.to_string()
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
    /// Directory `@path` references are resolved against.
    pub root: PathBuf,
    /// Open `@path` completion, if any.
    pub completion: Option<Completion>,
    /// Glyph pack used for rendering.
    pub icons: IconPack,
    /// Semantic colors used for rendering.
    pub palette: ColorPalette,
    /// Presentation design the interface renders through.
    pub design: Arc<dyn Design>,
    /// Instruction files loaded into the prompt, shown in the landing panel.
    pub instructions: Vec<String>,
    /// Where `/skills <name>` installs, when the composition layer said so.
    pub skills_scope: Option<harness_api::InstallScope>,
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
    /// Creates the state from the first snapshot, rooted at the process working
    /// directory.
    #[must_use]
    pub fn new(snapshot: AgentSnapshot) -> Self {
        let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self::with_root(snapshot, root)
    }

    /// Creates the state with an explicit root for `@path` references.
    #[must_use]
    pub fn with_root(snapshot: AgentSnapshot, root: PathBuf) -> Self {
        let run_id = snapshot.run_id.clone();
        Self {
            icons: IconPack::from_env(),
            palette: ColorPalette::from_env(),
            design: design::from_env(),
            instructions: Vec::new(),
            skills_scope: None,
            snapshot,
            input: Input::default(),
            scroll: usize::MAX,
            error: None,
            notices: Vec::new(),
            root,
            completion: None,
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

    /// True when a message belongs in the live run's steering queue.
    ///
    /// A run that has finished but whose `agent_end` has not arrived yet still
    /// carries its id, and a steering message posted in that window would sit in
    /// a queue no run drains. Only a run that is demonstrably working accepts
    /// steering; anything else is offered to the runtime as a new prompt first.
    #[must_use]
    pub fn accepts_steering(&self) -> bool {
        matches!(
            self.snapshot.status,
            AgentStatus::Streaming | AgentStatus::ExecutingTools
        )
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
                // A command menu turns enter into "run the highlighted command";
                // a path menu does not, because the attachment already works
                // from the typed reference.
                if self
                    .completion
                    .as_ref()
                    .is_some_and(|open| open.kind == CompletionKind::Command)
                {
                    self.accept_completion();
                }
                // Submitting always ends completion: the list belongs to the line
                // being edited, and a stale popup would sit over the transcript.
                self.completion = None;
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
            Action::ClearInput => {
                self.input = Input::default();
                self.completion = None;
                Outcome::None
            }
            Action::Complete => {
                // Tab accepts the highlighted candidate, or opens the list.
                if !self.accept_completion() {
                    self.refresh_completion();
                }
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

    /// The `@path` token the cursor is inside, as `(start, text_after_at)`.
    ///
    /// Both are character indices into the input.
    #[must_use]
    pub fn reference_token(&self) -> Option<(usize, String)> {
        let chars = self.input.buffer_chars();
        let cursor = self.input.cursor().min(chars.len());
        let mut start = cursor;
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        if start >= chars.len() || chars[start] != '@' {
            return None;
        }
        let typed = chars[start + 1..cursor].iter().collect::<String>();
        Some((start, typed))
    }

    /// Recomputes the completion list for the token under the cursor.
    ///
    /// A line that starts with `/` and holds no space yet completes commands; an
    /// `@token` under the cursor completes paths.
    pub fn refresh_completion(&mut self) {
        if let Some(candidates) = self.skill_completion() {
            let selected = self
                .completion
                .as_ref()
                .map_or(0, |open| open.selected.min(candidates.len() - 1));
            self.completion = Some(Completion {
                kind: CompletionKind::Skill,
                candidates,
                selected,
            });
            return;
        }
        let (kind, candidates) = if let Some(typed) = self.command_token() {
            (
                CompletionKind::Command,
                completion::command_candidates(&typed),
            )
        } else if let Some((_, typed)) = self.reference_token() {
            (
                CompletionKind::Path,
                completion::candidates(&self.root, &typed),
            )
        } else {
            self.completion = None;
            return;
        };
        if candidates.is_empty() {
            self.completion = None;
            return;
        }
        let selected = self
            .completion
            .as_ref()
            .map_or(0, |open| open.selected.min(candidates.len() - 1));
        self.completion = Some(Completion {
            kind,
            candidates,
            selected,
        });
    }

    /// Skill-name candidates for `/skill:<prefix>` and `/skills <sub> <prefix>`.
    ///
    /// Only user-invocable skills are offered: activating the others is refused,
    /// so completing them would build a line that cannot run.
    fn skill_completion(&self) -> Option<Vec<completion::Candidate>> {
        let text = self.input.text();
        if self.input.cursor() != text.chars().count() {
            return None;
        }
        let names = |prefix: &str| -> Vec<completion::Candidate> {
            let needle = prefix.to_lowercase();
            let mut candidates = self
                .snapshot
                .skills
                .iter()
                .filter(|skill| skill.user_invocable)
                .filter(|skill| skill.name.as_str().to_lowercase().starts_with(&needle))
                .map(|skill| {
                    completion::Candidate::command(
                        format!("/skill:{}", skill.name),
                        first_line_hint(&skill.description),
                    )
                })
                .collect::<Vec<_>>();
            candidates.sort_by(|a, b| a.value.cmp(&b.value));
            candidates.truncate(completion::LIMIT);
            candidates
        };

        if let Some(rest) = text.strip_prefix("/skill:") {
            if rest.contains(char::is_whitespace) {
                return None;
            }
            let candidates = names(rest);
            return (!candidates.is_empty()).then_some(candidates);
        }
        let rest = text
            .strip_prefix("/skills ")
            .or_else(|| text.strip_prefix("/skill "))?;
        let mut parts = rest.split_whitespace();
        let first = parts.next()?;
        let second = parts.next();
        if second.is_none() && !rest.ends_with(' ') {
            // Still typing the subcommand.
            let needle = first.to_lowercase();
            let mut candidates = crate::command::SKILLS_SUBCOMMANDS
                .iter()
                .filter(|(name, _)| name.starts_with(&needle))
                .map(|(name, hint)| {
                    completion::Candidate::command(format!("/skills {name}"), *hint)
                })
                .collect::<Vec<_>>();
            candidates.sort_by(|a, b| a.value.cmp(&b.value));
            return (!candidates.is_empty()).then_some(candidates);
        }
        match first {
            "info" | "update" | "remove" | "rm" | "uninstall" | "show" | "upgrade" => {
                let prefix = second.unwrap_or("").to_lowercase();
                let mut values = self
                    .snapshot
                    .skills
                    .iter()
                    .map(|skill| skill.name.as_str())
                    .filter(|name| name.to_lowercase().starts_with(&prefix))
                    .map(|name| {
                        completion::Candidate::command(
                            format!("/skills {first} {name}"),
                            "installed skill",
                        )
                    })
                    .collect::<Vec<_>>();
                values.sort_by(|a, b| a.value.cmp(&b.value));
                (!values.is_empty()).then_some(values)
            }
            _ => None,
        }
    }

    /// What was typed after `/` when the line is still a bare command name.
    fn command_token(&self) -> Option<String> {
        let text = self.input.text();
        if !text.starts_with('/') || self.input.cursor() != text.chars().count() {
            return None;
        }
        let rest = text.trim_start_matches('/');
        if rest.contains(char::is_whitespace) {
            return None;
        }
        Some(rest.to_string())
    }

    /// True when a completion list is open.
    #[must_use]
    pub fn completion_open(&self) -> bool {
        self.completion.is_some()
    }

    /// Moves the highlight; returns false when no completion is open.
    pub fn move_completion(&mut self, forward: bool) -> bool {
        let Some(completion) = &mut self.completion else {
            return false;
        };
        let len = completion.candidates.len();
        if len == 0 {
            return false;
        }
        completion.selected = if forward {
            (completion.selected + 1) % len
        } else {
            (completion.selected + len - 1) % len
        };
        true
    }

    /// Inserts the highlighted candidate, replacing what was typed.
    ///
    /// Returns true when something was inserted. A directory keeps the list open
    /// for the next level; a file closes it and adds a space. A command replaces
    /// the whole line.
    pub fn accept_completion(&mut self) -> bool {
        let Some(kind) = self.completion.as_ref().map(|completion| completion.kind) else {
            return false;
        };
        let Some(value) = self
            .completion
            .as_ref()
            .and_then(|completion| completion.selected_value().map(str::to_string))
        else {
            return false;
        };
        if matches!(kind, CompletionKind::Command | CompletionKind::Skill) {
            self.input.set(&value);
            self.completion = None;
            return true;
        }
        let Some((start, _)) = self.reference_token() else {
            self.completion = None;
            return false;
        };
        let path = value;
        let end = self.input.cursor();
        let is_dir = path.ends_with('/');
        let replacement = if is_dir {
            format!("@{path}")
        } else {
            format!("@{path} ")
        };
        self.input.replace_range(start, end, &replacement);
        if is_dir {
            self.refresh_completion();
        } else {
            self.completion = None;
        }
        true
    }

    /// Closes the completion list.
    pub fn dismiss_completion(&mut self) {
        self.completion = None;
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
