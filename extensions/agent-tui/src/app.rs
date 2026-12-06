//! Frontend state: the last snapshot, the input line, and scroll position.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use harness_api::{AgentSnapshot, AgentStatus, RunId};

use crate::completion;
use crate::design::{self, Design};
use crate::icons::IconPack;
use crate::interaction;
use crate::keys::Action;
use crate::palette::ColorPalette;

/// How close two presses must be to count as "twice in a row".
pub const DOUBLE_PRESS: std::time::Duration = std::time::Duration::from_millis(600);

/// Which key a [`AppState::last_press`] records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    /// `Esc`: interrupt, then sessions.
    Escape,
    /// `Ctrl+C`: clear, then quit.
    Interrupt,
}

use unicode_width::UnicodeWidthChar as _;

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

    /// Terminal columns occupied by the buffer up to the cursor.
    ///
    /// A terminal cell is not a character: a CJK ideograph or an emoji is two
    /// columns wide and a combining mark is none. Every cursor calculation has to
    /// use this rather than the character index, or the caret sits to the left of
    /// what the user typed and a boxed prompt overflows its frame.
    #[must_use]
    pub fn cursor_column(&self) -> usize {
        self.buffer[..self.cursor]
            .iter()
            .map(|character| character.width().unwrap_or(0))
            .sum()
    }

    /// Total columns the buffer occupies.
    #[must_use]
    pub fn text_columns(&self) -> usize {
        self.buffer
            .iter()
            .map(|character| character.width().unwrap_or(0))
            .sum()
    }

    /// The part of the buffer that fits in `columns`, scrolled so the caret is
    /// visible, plus the caret's column within that window.
    ///
    /// The window follows the caret: typing past the right edge scrolls the text
    /// instead of pushing the caret out of the box. A wide character that would
    /// straddle the right edge is dropped rather than split.
    #[must_use]
    pub fn visible(&self, columns: usize) -> (String, usize) {
        if columns == 0 {
            return (String::new(), 0);
        }
        let caret = self.cursor_column();
        // Scroll just enough that the caret is at or before the last column.
        let mut skip_columns = 0usize;
        let mut start = 0usize;
        while caret.saturating_sub(skip_columns) >= columns && start < self.buffer.len() {
            skip_columns += self.buffer[start].width().unwrap_or(0).max(1);
            start += 1;
        }
        let mut used = 0usize;
        let mut end = start;
        while end < self.buffer.len() {
            let width = self.buffer[end].width().unwrap_or(0);
            if used + width > columns {
                break;
            }
            used += width;
            end += 1;
        }
        let window: String = self.buffer[start..end].iter().collect();
        let caret_column = caret
            .saturating_sub(skip_columns)
            .min(columns.saturating_sub(1));
        (window, caret_column)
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

/// How many notice lines stay in the transcript.
///
/// Notices share the transcript with the conversation, so the cap keeps a
/// listing intact rather than cutting it in half: `/help` is a row per command
/// plus its detail lines, and `/skills` lists every installed package. Anything
/// longer summarizes instead of dumping.
pub const MAX_NOTICES: usize = 24;

/// How long a notice stays on screen before it expires.
///
/// A notice is an acknowledgment, not conversation: without an expiry the
/// transcript accumulates one line per command and the conversation underneath
/// them never gets the space back. Ten seconds is long enough to read a row or
/// two and short enough that the next prompt is not pushed around by a `/reload`
/// from five minutes ago.
pub const DEFAULT_NOTICE_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// Lines one mouse-wheel notch moves, matching what terminals usually scroll.
pub const WHEEL_LINES: usize = 3;

/// A picker the interface opened for itself rather than one the runtime asked
/// for, so its answer is routed to the feature that owns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalPicker {
    /// The session selector opened with Ctrl+S.
    Sessions,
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
    /// Open the session picker (the frontend's own, not the runtime's).
    OpenSessions,
    /// Put this text on the terminal's clipboard.
    CopyInput(String),
}

/// The loop's handle to the runtime, for the work it moves off the render loop.
///
/// A command that blocks on an interaction must not run under `handle_key`, so
/// the loop keeps its own `Arc` here to hand one to the spawned task. It is
/// plumbing, not state the interface renders.
#[derive(Clone)]
pub struct ApiHandle(pub Arc<dyn harness_api::FrontendApi>);

impl std::fmt::Debug for ApiHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiHandle")
    }
}

impl From<Arc<dyn harness_api::FrontendApi>> for ApiHandle {
    fn from(api: Arc<dyn harness_api::FrontendApi>) -> Self {
        Self(api)
    }
}

/// What a command that ran on its own task reports back to the loop.
///
/// A command may block on a user interaction, so it never runs on the loop that
/// renders that interaction: the loop hands it to a task and applies the report
/// when it arrives. The fields are exactly what a frontend does with a
/// [`harness_api::CommandOutcome`], so both paths share one applier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandReport {
    /// Lines to append to the transcript.
    pub notices: Vec<String>,
    /// A failure to show instead of the notices.
    pub error: Option<String>,
    /// A prompt to submit as if the user had typed it.
    pub prompt: Option<String>,
    /// Ask the interface to close.
    pub quit: bool,
}

impl From<harness_api::CommandOutcome> for CommandReport {
    fn from(outcome: harness_api::CommandOutcome) -> Self {
        Self {
            notices: outcome.notices,
            error: outcome.error,
            prompt: outcome.prompt,
            quit: outcome.quit,
        }
    }
}

/// Key for the transcript render cache.
///
/// The transcript is rebuilt from scratch on every draw, and a draw happens on
/// every harness event (once per streamed delta) and on every tick. The lines only
/// change when one of these inputs changes, so they are what invalidates the
/// cache: the shared message vector (compared by pointer — the runtime publishes a
/// new one when the transcript changes), the streaming message's length, the
/// notices, the width, the design and the palette.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TranscriptKey {
    /// Pointer to the shared transcript, or `None` when it is empty.
    pub messages: Option<usize>,
    /// Number of messages, so a new `Arc` with identical content still refreshes.
    pub message_count: usize,
    /// Columns the streaming message has accumulated.
    ///
    /// The delta count is not enough: a text delta appends to the block that is
    /// already open, so the *number* of blocks stays the same until thinking
    /// hands over to text or to a tool call. Keying on the block count froze the
    /// transcript at the first delta.
    pub streaming: Option<usize>,
    /// Width the lines were wrapped at.
    pub width: usize,
    /// Active design name.
    pub design: String,
    /// Palette identifier (`ColorPalette::id`).
    pub palette: String,
    /// Glyph pack (`"nerd"` or `"ascii"`).
    pub icons: &'static str,
    /// Notice revision, bumped on every change.
    ///
    /// A count is not enough: the list is capped, so once it is full every new
    /// notice replaces the oldest and the length never changes again.
    pub notices: u64,
    /// Instruction files shown in the landing panel.
    pub instructions: usize,
    /// True when the agent is idle with no transcript (the landing screen).
    pub landing: bool,
}

/// The cached transcript lines and the key they were built for.
#[derive(Debug, Default)]
pub struct TranscriptCache {
    key: Option<TranscriptKey>,
    lines: Vec<ratatui::text::Line<'static>>,
    /// How many times the lines were rebuilt, for tests and diagnostics.
    pub rebuilds: usize,
}

impl TranscriptCache {
    /// The cached lines.
    #[must_use]
    pub fn to_vec(&self) -> Vec<ratatui::text::Line<'static>> {
        self.lines.clone()
    }

    /// True when the cache holds lines for `key`.
    #[must_use]
    pub fn matches(&self, key: &TranscriptKey) -> bool {
        self.key.as_ref() == Some(key)
    }

    /// Drops the cached lines, so the next draw rebuilds them.
    pub fn invalidate(&mut self) {
        self.key = None;
    }

    /// Stores freshly built lines under `key`.
    fn replace(&mut self, key: TranscriptKey, lines: Vec<ratatui::text::Line<'static>>) {
        self.lines = lines;
        self.key = Some(key);
        self.rebuilds += 1;
    }
}

/// Everything the interface renders, plus interaction state.
#[derive(Debug)]
pub struct AppState {
    /// Latest snapshot of the runtime.
    pub snapshot: AgentSnapshot,
    /// Input line.
    pub input: Input,
    /// Scroll offset in conversation lines; `usize::MAX` means "follow the tail".
    /// Lines scrolled back from the newest output; `0` follows the tail.
    ///
    /// Distance from the bottom, not from the top: new output keeps the view
    /// still when the user scrolled back, and following stays the default.
    pub scroll_back: usize,
    /// Transient error from a rejected command.
    pub error: Option<String>,
    /// Informational lines produced by slash commands, newest last.
    pub notices: Vec<String>,
    /// Bumped whenever `notices` changes, so the transcript cache notices a
    /// replacement as well as a growth.
    notice_revision: u64,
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
    /// Commands the runtime offers, for `/help` and completion.
    pub commands: Vec<harness_api::CommandDescriptor>,
    /// Why no provider serves a model, when one is registered but unusable.
    ///
    /// The landing panel and the status row say this instead of "no provider":
    /// a registered provider that is waiting for `/login` is a different state
    /// from a build with no provider at all.
    pub provider_note: Option<String>,
    /// Provider display names by provider id.
    pub providers: BTreeMap<String, String>,
    /// Interaction requests waiting for an answer, and the one presented.
    pub interactions: interaction::Queue,
    /// Prompt history: what was typed in this session, oldest first.
    ///
    /// Seeded from the transcript on startup, so a resumed session can recall
    /// what it sent before, and appended on every submit.
    pub history: Vec<String>,
    /// Position while walking the history; `None` means the line is the draft.
    history_index: Option<usize>,
    /// What was being typed before the walk started, restored by going forward.
    history_draft: String,
    /// Messages already folded into the history.
    history_seen: usize,
    /// The mode in effect, when an extension offers modes (Guardrails does).
    ///
    /// Kept beside the snapshot because it is read through the mode contract, not
    /// derived from agent state: the surface that renders it and the key that
    /// cycles it both stay extension-agnostic.
    pub mode: Option<harness_api::ModeInfo>,
    /// Channel a spawned command reports on. `None` runs commands inline, which
    /// is what a unit test that drives keys directly wants.
    pub command_sink: Option<tokio::sync::mpsc::UnboundedSender<CommandReport>>,
    /// The loop's runtime handle, for commands it moves off the render loop.
    pub api: Option<ApiHandle>,
    /// When the active run started, for the elapsed counter.
    pub run_started: Option<Instant>,
    /// Run id the elapsed counter belongs to.
    pub run_id: Option<RunId>,
    /// Animation tick, advanced by the event loop.
    pub tick: usize,
    /// True when the frontend should stop.
    pub quit: bool,
    /// The local picker currently open, when the interface opened one.
    pub local_picker: Option<LocalPicker>,
    /// When the last `Esc` or `Ctrl+C` was pressed, and which.
    ///
    /// The documented behaviour is "pressed twice in a row": one press interrupts
    /// or clears, two within `DOUBLE_PRESS` open the session picker or quit. The
    /// window is what makes it a chord rather than a habit.
    last_press: Option<(Press, Instant)>,
    /// Cached transcript lines, rebuilt only when [`TranscriptKey`] changes.
    pub transcript: TranscriptCache,
    /// The session the runtime reports, as last seen.
    ///
    /// Kept so a switch (`/clear`, `/resume`, Ctrl+S) is noticed once, when it
    /// happens, instead of being inferred from a transcript that shrank.
    pub session: Option<String>,
    /// The name the runtime reports for that session, when it has one.
    ///
    /// A name, not an id: the edge shows this or nothing. Read from the runtime
    /// on every sync, so `/rename` and the model's own `session_name` call both
    /// reach it without the interface knowing which one happened.
    pub session_name: Option<String>,
    /// How long a notice stays on screen.
    ///
    /// A notice reports a past event (`/reload` finished, a session was
    /// started). It is not conversation, so it must not accumulate: after this
    /// long it is gone, and the transcript is what is left.
    pub notice_ttl: std::time::Duration,
    /// When each notice was recorded, so it can expire on its own.
    notice_ages: Vec<Instant>,
    /// When the current error was recorded, so it can expire too.
    error_since: Option<Instant>,
    /// Width of the last drawn frame, for captions that must fit the window.
    pub width: usize,
}

impl AppState {
    /// Rebuilds the transcript lines when one of their inputs changed.
    ///
    /// Called from `ui::draw` before the interface borrows the state: the lines
    /// are the expensive part of a frame, and nothing about them changes between
    /// a streamed delta that adds no text and a tick that only advances a counter.
    pub fn refresh_transcript(&mut self, width: usize) {
        let key = self.transcript_key(width);
        if self.transcript.matches(&key) {
            return;
        }
        let lines = crate::ui::transcript_lines(self, width);
        self.transcript.replace(key, lines);
    }

    /// The inputs the transcript lines depend on.
    #[must_use]
    pub fn transcript_key(&self, width: usize) -> TranscriptKey {
        let snapshot = &self.snapshot;
        TranscriptKey {
            messages: Some(std::sync::Arc::as_ptr(&snapshot.messages) as usize),
            message_count: snapshot.messages.len(),
            streaming: snapshot.streaming_message.as_ref().map(|message| {
                message.text_content().len()
                    + message.thinking_content().len()
                    + message.tool_calls().len()
            }),
            width,
            design: self.design.name().to_string(),
            palette: self.palette.id.clone(),
            icons: self.icons.id(),
            notices: self.notice_revision,
            instructions: self.instructions.len(),
            landing: crate::ui::landing(self),
        }
    }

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
        let mut state = Self {
            icons: IconPack::from_env(),
            palette: ColorPalette::from_env(),
            design: design::from_env(),
            instructions: Vec::new(),
            commands: Vec::new(),
            snapshot,
            input: Input::default(),
            scroll_back: 0,
            error: None,
            notices: Vec::new(),
            notice_revision: 0,
            root,
            completion: None,
            provider_note: None,
            providers: BTreeMap::new(),
            interactions: interaction::Queue::new(),
            history: Vec::new(),
            history_index: None,
            history_draft: String::new(),
            history_seen: 0,
            mode: None,
            command_sink: None,
            api: None,
            run_started: run_id.as_ref().map(|_| Instant::now()),
            run_id,
            tick: 0,
            quit: false,
            local_picker: None,
            transcript: TranscriptCache::default(),
            last_press: None,
            session: None,
            session_name: None,
            notice_ttl: DEFAULT_NOTICE_TTL,
            notice_ages: Vec::new(),
            error_since: None,
            width: 80,
        };
        // A resumed session starts with the prompts it already sent.
        state.seed_history(&state.snapshot.clone());
        state
    }

    /// Folds user messages the interface has not seen yet into the history.
    ///
    /// Attachments are stripped back to what was typed, so recalling an entry
    /// does not paste a `<attached …>` block into the prompt line.
    pub fn seed_history(&mut self, snapshot: &AgentSnapshot) {
        let messages = snapshot.messages.clone();
        if messages.len() <= self.history_seen {
            self.history_seen = messages.len();
            return;
        }
        for message in messages.iter().skip(self.history_seen) {
            let harness_api::Message::User(user) = message else {
                continue;
            };
            let composed = user
                .content
                .iter()
                .filter_map(|content| content.as_text())
                .collect::<Vec<_>>()
                .join("");
            let (typed, _attachments) = crate::attach::split(&composed);
            self.record_prompt(&typed);
        }
        self.history_seen = messages.len();
    }

    /// Remembers a submitted line, skipping blanks and repeats.
    pub fn record_prompt(&mut self, line: &str) {
        let line = line.trim();
        self.history_index = None;
        self.history_draft.clear();
        if line.is_empty() || self.history.last().is_some_and(|last| last == line) {
            return;
        }
        self.history.push(line.to_string());
    }

    /// Recalls the previous entry, keeping the draft to come back to.
    fn history_previous(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let index = match self.history_index {
            None => {
                self.history_draft = self.input.text();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(index) => index - 1,
        };
        self.history_index = Some(index);
        self.input.set(&self.history[index]);
        self.completion = None;
    }

    /// Walks forward again, restoring the draft past the newest entry.
    fn history_next(&mut self) {
        let Some(index) = self.history_index else {
            return;
        };
        if index + 1 < self.history.len() {
            self.history_index = Some(index + 1);
            self.input.set(&self.history[index + 1]);
        } else {
            self.history_index = None;
            let draft = std::mem::take(&mut self.history_draft);
            self.input.set(&draft);
        }
        self.completion = None;
    }

    /// Follows the session the runtime reports.
    ///
    /// Everything the transcript owned goes with the session: the prompt history
    /// belongs to the session that sent it, and a notice about the previous
    /// session is not about this one. Rendering follows on the next snapshot.
    pub fn adopt_session(&mut self, session: Option<String>) {
        if self.session == session {
            return;
        }
        self.session = session;
        self.history.clear();
        self.history_index = None;
        self.history_draft.clear();
        self.history_seen = 0;
        self.notices.clear();
        self.notice_ages.clear();
        self.notice_revision = self.notice_revision.wrapping_add(1);
        self.error = None;
        self.error_since = None;
        self.scroll_back = 0;
        self.completion = None;
    }

    /// Replaces the snapshot and tracks run boundaries for the elapsed counter.
    pub fn refresh(&mut self, snapshot: AgentSnapshot) {
        if snapshot.run_id != self.run_id {
            self.run_id.clone_from(&snapshot.run_id);
            self.run_started = snapshot.run_id.as_ref().map(|_| Instant::now());
            if snapshot.run_id.is_some() {
                self.scroll_back = 0;
            }
        }
        self.snapshot = snapshot;
        self.seed_history(&self.snapshot.clone());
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
    /// How to name the provider side when no model is selected.
    pub fn provider_summary(&self) -> String {
        let names = self
            .providers
            .values()
            .cloned()
            .collect::<Vec<_>>()
            .join(" · ");
        match &self.provider_note {
            Some(note) if !names.is_empty() => format!("{names} ({note})"),
            Some(note) => note.clone(),
            None if names.is_empty() => "no provider".to_string(),
            None => names,
        }
    }

    pub fn provider_name(&self, provider_id: &str) -> String {
        self.providers
            .get(provider_id)
            .cloned()
            .unwrap_or_else(|| provider_id.to_string())
    }

    /// Records a rejected command.
    pub fn record_error(&mut self, error: impl Into<String>) {
        self.error = Some(error.into());
        // A failure is not an acknowledgment and does not expire with the
        // notices: it stays until the next command replaces it.
        self.error_since = Some(Instant::now());
        self.scroll_back = 0;
    }

    /// Records an informational line from a slash command.
    pub fn record_notice(&mut self, notice: impl Into<String>) {
        self.error = None;
        self.notices.push(notice.into());
        self.notice_ages.push(Instant::now());
        self.notice_revision = self.notice_revision.wrapping_add(1);
        // Keep the transcript readable without cutting a listing in half:
        // `/skills` alone can produce a dozen lines.
        if self.notices.len() > MAX_NOTICES {
            self.notices.remove(0);
            self.notice_ages.remove(0);
        }
        self.scroll_back = 0;
    }

    /// Drops the notices that have outlived [`AppState::notice_ttl`].
    ///
    /// Called on every tick, so a notice disappears on its own instead of
    /// waiting for the next command to push it. The run's elapsed counter is the
    /// clock: a frontend with no run also has no ticks of its own, which is
    /// exactly when nothing is being acknowledged.
    pub fn expire_notices(&mut self) {
        if self.notices.is_empty() {
            return;
        }
        let ttl = self.notice_ttl;
        let before = self.notices.len();
        let mut kept = Vec::with_capacity(before);
        let mut kept_ages = Vec::with_capacity(before);
        for (notice, age) in self.notices.drain(..).zip(self.notice_ages.drain(..)) {
            // Wall clock, not the run's elapsed counter: naming a session happens
            // during a run, and the counter does not move with the answer.
            if age.elapsed() < ttl {
                kept.push(notice);
                kept_ages.push(age);
            }
        }
        self.notices = kept;
        self.notice_ages = kept_ages;
        if self.notices.len() != before {
            self.notice_revision = self.notice_revision.wrapping_add(1);
        }
    }

    /// Drops the recorded error once it has been on screen for the notice window.
    pub fn expire_error(&mut self) {
        let Some(since) = self.error_since else {
            return;
        };
        if since.elapsed() >= self.notice_ttl {
            self.error = None;
            self.error_since = None;
        }
    }

    /// Records several informational lines, keeping the newest ones.
    pub fn record_notices(&mut self, lines: Vec<String>) {
        for line in lines {
            self.record_notice(line);
        }
    }

    /// True when this press completes a double press of `press`.
    fn repeated(&mut self, press: Press) -> bool {
        let now = Instant::now();
        let repeated = self
            .last_press
            .is_some_and(|(last, at)| last == press && now.duration_since(at) <= DOUBLE_PRESS);
        self.last_press = if repeated {
            // Consumed: a third press starts a new pair.
            None
        } else {
            Some((press, now))
        };
        repeated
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
                let line = self.input.take();
                self.record_prompt(&line);
                Outcome::Submit(line)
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
                self.scroll_back = 0;
                Outcome::None
            }
            Action::HistoryPrevious => {
                self.history_previous();
                Outcome::None
            }
            Action::HistoryNext => {
                self.history_next();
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
            // `Ctrl+C` clears the line, and quits when pressed twice in a row.
            Action::ClearOrQuit => {
                if self.repeated(Press::Interrupt) {
                    self.quit = true;
                    Outcome::Quit
                } else if self.is_running() {
                    Outcome::Abort
                } else if !self.input.text().is_empty() {
                    self.input = Input::default();
                    self.completion = None;
                    self.record_notice("input cleared — press Ctrl+C again to quit");
                    Outcome::None
                } else {
                    self.quit = true;
                    Outcome::Quit
                }
            }
            // `Esc` interrupts a run, and opens the session picker when pressed
            // twice in a row while idle. The picker itself is the frontend's, so
            // the decision only reports the intent.
            Action::Escape => {
                if self.is_running() {
                    Outcome::Abort
                } else if self.completion.is_some() {
                    // Closing a menu is not a first press of the chord: otherwise
                    // one Esc to dismiss the list and a second to open the picker
                    // would be the pair, and the user never asked for sessions.
                    self.completion = None;
                    self.last_press = None;
                    Outcome::None
                } else if self.repeated(Press::Escape) {
                    Outcome::OpenSessions
                } else {
                    self.record_notice("press Esc again to open the session picker");
                    Outcome::None
                }
            }
            Action::DeleteWordBack => {
                let chars = self.input.buffer_chars();
                let cursor = self.input.cursor();
                let mut start = cursor;
                while start > 0 && chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                if start < cursor {
                    self.input.replace_range(start, cursor, "");
                    self.completion = None;
                }
                Outcome::None
            }
            Action::DeleteWordForward => {
                let chars = self.input.buffer_chars();
                let cursor = self.input.cursor();
                let mut end = cursor;
                while end < chars.len() && chars[end].is_whitespace() {
                    end += 1;
                }
                while end < chars.len() && !chars[end].is_whitespace() {
                    end += 1;
                }
                if end > cursor {
                    self.input.replace_range(cursor, end, "");
                    self.completion = None;
                }
                Outcome::None
            }
            // The line is copied by the frontend, which owns the terminal: the
            // state reports the request and the loop writes the escape sequence.
            Action::CopyInput => {
                if self.input.text().is_empty() {
                    self.record_error("nothing to copy");
                    Outcome::None
                } else {
                    Outcome::CopyInput(self.input.text())
                }
            }
            Action::OpenSessions | Action::None => Outcome::None,
        }
    }

    /// Scrolls back towards older output. The viewport clamps it at the top,
    /// so an over-scroll is harmless.
    pub fn scroll_up(&mut self, amount: usize) {
        self.scroll_back = self.scroll_back.saturating_add(amount);
    }

    /// Scrolls towards the newest output; reaching `0` resumes following.
    pub fn scroll_down(&mut self, amount: usize) {
        self.scroll_back = self.scroll_back.saturating_sub(amount);
    }

    /// True when the view follows new output.
    #[must_use]
    pub fn following(&self) -> bool {
        self.scroll_back == 0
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
            Some(elapsed) => format!("{base} · {elapsed:.1}s"),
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

    /// Replaces the command list shown by `/help` and the completion menu.
    pub fn refresh_commands(&mut self, commands: Vec<harness_api::CommandDescriptor>) {
        self.commands = commands;
        // The interface's own commands are descriptors too, so completion and
        // `/help` treat them like any other. A runtime command with the same
        // name wins: the frontend never shadows a registered capability.
        for local in crate::command::local_commands() {
            let shadowed = self
                .commands
                .iter()
                .any(|command| command.name == local.name || command.aliases.contains(&local.name));
            if !shadowed {
                self.commands.push(local);
            }
        }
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
                completion::command_candidates(&typed, &self.commands, &self.snapshot.skills),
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
    /// Arguments of a registered command, from its argument hint and its skills.
    ///
    /// `/skills search` offers the words the descriptor advertises; `/skills
    /// info|update|remove` offer the names of what is installed.
    fn skill_completion(&self) -> Option<Vec<completion::Candidate>> {
        let text = self.input.text();
        if self.input.cursor() != text.chars().count() {
            return None;
        }
        let rest = text.strip_prefix('/')?;
        let (name, arguments) = rest.split_once(char::is_whitespace)?;
        let descriptor = self
            .commands
            .iter()
            .find(|command| command.answers_to(name))?;
        let mut parts = arguments.split_whitespace();
        let first = parts.next();
        let second = parts.next();
        if first.is_none() {
            // Still typing the first word: offer the advertised alternatives.
            let candidates =
                completion::argument_candidates("", descriptor.argument_hint.as_deref());
            return (!candidates.is_empty()).then_some(candidates);
        }
        if second.is_none() && !arguments.ends_with(' ') {
            let candidates = completion::argument_candidates(
                first.unwrap_or(""),
                descriptor.argument_hint.as_deref(),
            );
            if !candidates.is_empty() {
                return Some(candidates);
            }
        }
        // A skill name after a subcommand that expects one.
        let prefix = second.unwrap_or("").to_lowercase();
        let mut values = self
            .snapshot
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .filter(|skill| skill.to_lowercase().starts_with(&prefix))
            .map(|skill| {
                completion::Candidate::command(
                    format!("/{name} {} {skill}", first.unwrap_or("")),
                    "installed skill",
                )
            })
            .collect::<Vec<_>>();
        values.sort_by(|a, b| a.value.cmp(&b.value));
        (!values.is_empty()).then_some(values)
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

    fn user(text: &str) -> harness_api::Message {
        harness_api::Message::User(harness_api::UserMessage {
            content: vec![harness_api::Content::text(text)],
            timestamp: 0,
        })
    }

    #[test]
    fn a_session_switch_takes_what_the_old_session_owned_with_it() {
        let mut app = state();
        app.record_prompt("a prompt of the old session");
        app.record_notice("an old notice");
        app.scroll_back = 4;
        app.completion = None;
        app.session = Some("old-session".into());

        // The same session: nothing is thrown away on a plain refresh.
        app.adopt_session(Some("old-session".into()));
        assert_eq!(app.history.len(), 1, "a refresh is not a session switch");

        app.adopt_session(Some("session-1a2b".into()));
        assert_eq!(app.session.as_deref(), Some("session-1a2b"));
        assert!(
            app.history.is_empty(),
            "the history belongs to the session that sent it"
        );
        assert!(app.notices.is_empty(), "and so do the notices");
        assert_eq!(app.scroll_back, 0, "the new transcript starts at the top");
    }

    #[test]
    fn the_prompt_history_walks_back_and_restores_the_draft() {
        let mut state = state();
        state.record_prompt("first");
        state.record_prompt("second");
        state.record_prompt("second");
        assert_eq!(
            state.history,
            vec!["first", "second"],
            "repeats are dropped"
        );

        state.input.set("a draft");
        state.apply(&Action::HistoryPrevious);
        assert_eq!(state.input.text(), "second");
        state.apply(&Action::HistoryPrevious);
        assert_eq!(state.input.text(), "first");
        state.apply(&Action::HistoryPrevious);
        assert_eq!(state.input.text(), "first", "it stops at the oldest");
        state.apply(&Action::HistoryNext);
        assert_eq!(state.input.text(), "second");
        state.apply(&Action::HistoryNext);
        assert_eq!(
            state.input.text(),
            "a draft",
            "going past the newest restores what was being typed"
        );
        state.apply(&Action::HistoryNext);
        assert_eq!(state.input.text(), "a draft", "and stays there");
    }

    #[test]
    fn an_empty_history_leaves_the_line_alone() {
        let mut state = state();
        state.input.set("typing");
        state.apply(&Action::HistoryPrevious);
        assert_eq!(state.input.text(), "typing");
        state.apply(&Action::HistoryNext);
        assert_eq!(state.input.text(), "typing");
    }

    #[test]
    fn a_resumed_transcript_seeds_the_history_without_attachments() {
        let mut snapshot = AgentSnapshot::empty();
        snapshot.messages = std::sync::Arc::new(vec![
            user("first question"),
            user(
                "<attached path=\"src/main.rs\" kind=\"file\" summary=\"1 file\">\nlet x = 1;\n</attached>\nread this\n",
            ),
        ]);
        let mut state = AppState::with_root(snapshot, std::path::PathBuf::from("."));
        assert_eq!(
            state.history,
            vec!["first question", "read this"],
            "the resumed session's prompts are recalled, without the attachment body"
        );
        state.apply(&Action::HistoryPrevious);
        assert_eq!(state.input.text(), "read this");

        // The same transcript folding again does not duplicate anything.
        let snapshot = state.snapshot.clone();
        state.seed_history(&snapshot);
        assert_eq!(state.history.len(), 2);
    }

    #[test]
    fn submitting_a_prompt_records_it() {
        let mut state = state();
        state.input.set("run the tests");
        match state.apply(&Action::Submit) {
            Outcome::Submit(text) => assert_eq!(text, "run the tests"),
            other => panic!("expected a submission, got {other:?}"),
        }
        assert_eq!(state.history, vec!["run the tests"]);
        state.input.set("   ");
        state.apply(&Action::Submit);
        assert_eq!(state.history.len(), 1, "a blank line is not history");
    }

    /// A terminal cell is not a character. The caret and the box have to count
    /// columns, or CJK and emoji put the caret to the left of the caret's text and
    /// overflow the prompt frame.
    fn idle_app() -> AppState {
        let mut app = AppState::new(AgentSnapshot::empty());
        app.tick = 0;
        app
    }

    /// `Esc` twice opens the session picker; once, it only says so.
    #[test]
    fn escape_twice_asks_for_the_session_picker() {
        let mut app = idle_app();
        assert_eq!(app.apply(&Action::Escape), Outcome::None, "one press");
        assert!(
            app.notices
                .iter()
                .any(|notice| notice.contains("Esc again")),
            "the interface says what the second press does: {:?}",
            app.notices
        );
        assert_eq!(
            app.apply(&Action::Escape),
            Outcome::OpenSessions,
            "the second press within the window opens the picker"
        );
        // A third press starts a new pair.
        assert_eq!(app.apply(&Action::Escape), Outcome::None);
    }

    /// `Ctrl+C` clears the line, then quits when pressed twice in a row.
    #[test]
    fn ctrl_c_clears_then_quits_on_a_second_press() {
        let mut app = idle_app();
        app.input.set("half a prompt");
        assert_eq!(app.apply(&Action::ClearOrQuit), Outcome::None);
        assert!(app.input.text().is_empty(), "the line is cleared");
        assert_eq!(
            app.apply(&Action::ClearOrQuit),
            Outcome::Quit,
            "the second press with an empty line quits"
        );
    }

    /// The two presses are a chord, not a habit: after the window it starts over.
    #[test]
    fn a_slow_second_press_does_not_count() {
        let mut app = idle_app();
        assert_eq!(app.apply(&Action::Escape), Outcome::None);
        // Backdate the recorded press past the window.
        app.last_press = Instant::now()
            .checked_sub(DOUBLE_PRESS * 2)
            .map(|at| (Press::Escape, at));
        assert_eq!(
            app.apply(&Action::Escape),
            Outcome::None,
            "a press after the window is a first press again"
        );
    }

    /// Closing an open menu with Esc must not arm the chord: the next Esc is a
    /// first press, not the second half of "open sessions".
    #[test]
    fn escape_closing_a_menu_does_not_arm_the_picker() {
        let mut app = idle_app();
        app.commands = vec![harness_api::CommandDescriptor::new("help", "help")];
        app.input.set("/he");
        app.refresh_completion();
        assert!(app.completion.is_some(), "a menu is open");
        assert_eq!(app.apply(&Action::Escape), Outcome::None);
        assert!(app.completion.is_none(), "the menu closed");
        assert_eq!(
            app.apply(&Action::Escape),
            Outcome::None,
            "the next Esc is a first press, not the pair"
        );
    }

    /// A second press of a *different* key is not a double press.
    #[test]
    fn a_different_key_does_not_pair() {
        let mut app = idle_app();
        app.input.set("x");
        assert_eq!(app.apply(&Action::ClearOrQuit), Outcome::None, "clears");
        assert_eq!(
            app.apply(&Action::Escape),
            Outcome::None,
            "Esc after Ctrl+C is a first Esc"
        );
    }

    #[test]
    fn alt_c_copies_the_line_and_says_so_when_empty() {
        let mut app = idle_app();
        assert_eq!(app.apply(&Action::CopyInput), Outcome::None);
        assert!(
            app.error
                .as_deref()
                .is_some_and(|error| error.contains("nothing")),
            "an empty line is reported, not silently ignored: {:?}",
            app.error
        );
        app.input.set("copy me");
        assert_eq!(
            app.apply(&Action::CopyInput),
            Outcome::CopyInput("copy me".to_string())
        );
    }

    #[test]
    fn the_caret_is_positioned_in_columns_not_characters() {
        let mut input = Input::default();
        input.set("ab");
        assert_eq!(input.cursor_column(), 2);
        assert_eq!(input.text_columns(), 2);

        input.set("日本");
        assert_eq!(input.cursor(), 2, "two characters");
        assert_eq!(input.cursor_column(), 4, "four columns");
        assert_eq!(input.text_columns(), 4);

        input.set("é");
        assert_eq!(input.cursor_column(), 1, "a combining mark adds no column");

        // An emoji from the extended plane is two columns wide.
        input.set("🙂");
        assert_eq!(input.cursor_column(), 2);
    }

    #[test]
    fn the_visible_window_scrolls_with_the_caret() {
        let mut input = Input::default();
        input.set("abcdef");
        // Everything fits.
        assert_eq!(input.visible(10), ("abcdef".to_string(), 6));
        // The window keeps the caret inside and shows the tail.
        let (window, caret) = input.visible(4);
        assert!(caret < 4, "the caret stays inside the window: {caret}");
        assert!(window.ends_with('f'), "the tail is shown: {window}");

        // Wide glyphs are never split across the edge.
        input.set("日本語");
        let (window, caret) = input.visible(5);
        assert!(
            unicode_width::UnicodeWidthStr::width(window.as_str()) <= 5,
            "the window fits in five columns: {window:?}"
        );
        assert!(caret <= 4);

        // A zero-width window is empty rather than a panic.
        assert_eq!(input.visible(0), (String::new(), 0));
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
        assert_eq!(app.scroll_back, 0, "the tail is the default view");
        app.apply(&Action::ScrollUp);
        assert_eq!(
            app.scroll_back, 1,
            "the first step back is one line, not the whole transcript"
        );
        app.apply(&Action::ScrollDown);
        assert_eq!(app.scroll_back, 0);
        assert!(app.following());
        app.apply(&Action::ScrollUp);
        app.apply(&Action::ScrollToBottom);
        assert_eq!(app.scroll_back, 0);
    }

    #[test]
    fn notices_are_capped_and_clear_the_error() {
        let mut app = state();
        app.record_error("broken");
        app.record_notice("reloaded");
        assert!(app.error.is_none());
        for index in 0..40 {
            app.record_notice(format!("notice {index}"));
        }
        assert_eq!(app.notices.len(), MAX_NOTICES);
        assert_eq!(app.notices.last().map(String::as_str), Some("notice 39"));
    }

    #[test]
    fn a_notice_expires_on_its_own_and_a_failure_keeps_its_own_clock() {
        let mut app = state();
        // A zero window makes the expiry deterministic without sleeping: the
        // clock is the interface's, and nothing about it is wall-clock dependent
        // beyond "it moves".
        app.notice_ttl = std::time::Duration::ZERO;
        app.record_notice("started `session-c1e02`");
        app.record_error("broken");
        assert_eq!(app.notices.len(), 1);
        assert!(app.error.is_some());

        app.expire_notices();
        assert!(
            app.notices.is_empty(),
            "an acknowledgment is not conversation: it goes away"
        );
        // The error shares the window, so it goes with it.
        app.expire_error();
        assert!(app.error.is_none());
    }

    #[test]
    fn a_notice_inside_its_window_stays() {
        let mut app = state();
        app.notice_ttl = std::time::Duration::from_secs(60);
        app.record_notice("started `session-c1e02`");
        app.expire_notices();
        assert_eq!(app.notices, vec!["started `session-c1e02`"]);
    }

    #[test]
    fn a_notice_ages_out_one_line_at_a_time() {
        let mut app = state();
        app.notice_ttl = std::time::Duration::from_millis(30);
        app.record_notice("old");
        std::thread::sleep(std::time::Duration::from_millis(40));
        app.record_notice("new");
        app.expire_notices();
        assert_eq!(app.notices, vec!["new"], "the older line went, not both");
    }

    #[test]
    fn a_session_switch_drops_the_notice_ages_with_the_notices() {
        let mut app = state();
        app.record_notice("old session's line");
        app.adopt_session(Some("session-1a2b".into()));
        assert!(app.notices.is_empty());
        // A record after the switch is not compared against the old ages: the
        // vectors stay the same length, or the zip would misalign them.
        app.record_notice("new session's line");
        app.notice_ttl = std::time::Duration::ZERO;
        app.expire_notices();
        assert!(app.notices.is_empty());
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
