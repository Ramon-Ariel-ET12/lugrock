//! The reusable interaction component.
//!
//! Every question the runtime can ask is rendered here, once: a model or
//! provider picker, a multi-select, a permission decision, a text prompt and a
//! composite form all arrive as a [`PendingInteraction`] and go through the same
//! state machine. A feature that needs input adds a `Command` or an extension
//! call that *requests* an interaction; it does not add a dialog.
//!
//! The split this module keeps:
//!
//! * [`Queue`] owns what is pending — core order, one open at a time, the rest
//!   waiting behind it;
//! * [`OpenInteraction`] owns the keyboard state (cursor, scroll, selections,
//!   field values, focus) and turns key presses into an [`InteractionAnswer`];
//! * [`OpenInteraction::render`] turns that state into terminal lines and a
//!   cursor position. It is the only function that knows ratatui exists.
//!
//! Validation is not reimplemented here: `InteractionRequest::validate_answer`
//! from `harness-api` decides whether an answer is valid, both before this
//! component submits and again in the runtime, so a frontend bug cannot bypass
//! the rules. The popup refuses exactly what the core would refuse.

use std::collections::{BTreeMap, BTreeSet};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use harness_api::{
    ConfirmSpec, FormField, FormFieldKind, InteractionAnswer, InteractionBody, InteractionId,
    InteractionOption, InteractionRequest, InteractionSeverity, NotesSpec, OptionId,
    PendingInteraction, SelectFilter, SelectSection, SelectSpec,
};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

use crate::app::Input;
use crate::icons::{Icon, IconPack};
use crate::keys::Action;
use crate::layout::columns;
use crate::palette::{self, ColorPalette};

/// Option rows the picker shows before the list scrolls.
pub const VISIBLE_OPTIONS: usize = 10;
/// Left margin of every picker row, so the block reads as part of the prompt
/// area rather than as a separate window.
const MARGIN: u16 = 1;
/// Rows the picker spends before the body: the rule and the header.
const CHROME_ROWS: usize = 2;

/// One rendered line of an option list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    /// A heading, by index into the spec's sections.
    Section(usize),
    /// Blank space between two headings.
    Gap,
    /// An option, by index into the spec's options.
    Option(usize),
}

/// Which part of the popup owns the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// The option list, the confirmation choices, or nothing to edit.
    List,
    /// The free-text value of a text request.
    Text,
    /// The notes field beside a selection.
    Notes,
    /// One field of a form, by index.
    Field(usize),
}

/// What the interface should do after a key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyOutcome {
    /// The key changed the state; redraw.
    Redraw,
    /// The user answered; the answer already passed validation.
    Submit(InteractionAnswer),
    /// The user dismissed the request.
    Cancel,
}

/// Editing state of one form field.
#[derive(Debug, Clone)]
struct FieldState {
    text: Input,
    /// Index of the chosen option of a select field.
    choice: usize,
}

/// The interaction currently presented.
#[derive(Debug)]
pub struct OpenInteraction {
    pending: PendingInteraction,
    /// Highlighted option of the list (selection) or of a confirmation.
    cursor: usize,
    /// First visible option row.
    scroll: usize,
    /// Chosen option ids (multi selection, or the preselected one).
    chosen: BTreeSet<OptionId>,
    /// The value of a text request.
    text: Input,
    /// Notes entered beside a selection.
    notes: Input,
    fields: Vec<FieldState>,
    focus: Focus,
    /// Index of the active filter (tab), when the spec has filters.
    filter: usize,
    /// Search query over the option list, when the spec is searchable.
    query: String,
    /// Why the last submission was refused.
    error: Option<String>,
}

impl OpenInteraction {
    /// Builds the state of a request, honouring its defaults.
    #[must_use]
    pub fn new(pending: PendingInteraction) -> Self {
        let mut open = Self {
            cursor: 0,
            scroll: 0,
            chosen: BTreeSet::new(),
            text: Input::default(),
            notes: Input::default(),
            fields: Vec::new(),
            focus: Focus::List,
            filter: 0,
            query: String::new(),
            error: None,
            pending,
        };
        match &open.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => {
                open.chosen.extend(spec.defaults());
                open.cursor = default_cursor(&spec.options);
                // Open on the default, centred: a list long enough to scroll
                // starts around the highlighted row instead of at the top of
                // the catalog (and the row is in view, never below the fold).
                open.scroll = open
                    .cursor
                    .saturating_sub(VISIBLE_OPTIONS / 2)
                    .min(spec.options.len().saturating_sub(VISIBLE_OPTIONS));
            }
            InteractionBody::Confirm(_) => open.cursor = 0,
            InteractionBody::Text(spec) => {
                if let Some(default) = &spec.default {
                    open.text.set(default);
                }
                open.focus = Focus::Text;
            }
            InteractionBody::Form(spec) => {
                open.fields = spec
                    .fields
                    .iter()
                    .map(|field| match &field.kind {
                        FormFieldKind::Text { default, .. } => FieldState {
                            text: default.as_deref().map_or_else(Input::default, |value| {
                                let mut input = Input::default();
                                input.set(value);
                                input
                            }),
                            choice: 0,
                        },
                        FormFieldKind::Select { options, default } => FieldState {
                            text: Input::default(),
                            choice: default
                                .as_ref()
                                .and_then(|id| options.iter().position(|option| &option.id == id))
                                .unwrap_or_else(|| first_enabled(options)),
                        },
                    })
                    .collect();
                if !open.fields.is_empty() {
                    open.focus = Focus::Field(0);
                }
            }
        }
        if !open.filters().is_empty() && !open.is_visible(open.cursor) {
            open.select_first_visible();
        }
        open
    }

    /// The request being presented.
    #[must_use]
    pub fn request(&self) -> &InteractionRequest {
        &self.pending.request
    }

    /// The request id a response must carry.
    #[must_use]
    pub fn id(&self) -> &InteractionId {
        &self.pending.id
    }

    /// True when the user may dismiss this request.
    #[must_use]
    pub fn allow_cancel(&self) -> bool {
        self.pending.request.allow_cancel
    }

    /// Why the last submission was refused, if it was.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Records why an answer was refused, so the popup can show it.
    ///
    /// Used when the runtime rejects a submission the frontend accepted: the
    /// message belongs on the request, not on the transcript behind it.
    pub fn refuse(&mut self, reason: impl Into<String>) {
        self.error = Some(reason.into());
    }

    /// The part of the popup the keyboard is in.
    #[must_use]
    pub fn focus(&self) -> Focus {
        self.focus
    }

    /// The highlighted option index.
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// The filters (tabs) the request offers.
    #[must_use]
    pub fn filters(&self) -> &[SelectFilter] {
        match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => &spec.filters,
            _ => &[],
        }
    }

    /// Index of the active filter.
    #[must_use]
    pub fn filter(&self) -> usize {
        self.filter
    }

    /// Label of the active filter, when there is one.
    #[must_use]
    pub fn filter_label(&self) -> Option<&str> {
        self.filters()
            .get(self.filter)
            .map(|filter| filter.label.as_str())
    }

    /// The search query, empty when the user has not typed one.
    #[must_use]
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Whether the request offers a search line.
    #[must_use]
    pub fn is_searchable(&self) -> bool {
        match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => spec.searchable,
            _ => false,
        }
    }

    /// Option indices the active filter and query leave visible, in order.
    #[must_use]
    pub fn visible_indices(&self) -> Vec<usize> {
        let options = match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => &spec.options,
            _ => return Vec::new(),
        };
        (0..options.len())
            .filter(|index| self.is_visible(*index))
            .collect()
    }

    /// The first visible option row.
    #[must_use]
    pub fn scroll(&self) -> usize {
        self.scroll
    }

    /// The chosen option ids.
    #[must_use]
    pub fn chosen(&self) -> &BTreeSet<OptionId> {
        &self.chosen
    }

    /// The notes entered so far.
    #[must_use]
    pub fn notes(&self) -> String {
        self.notes.text()
    }

    /// The text entered so far, for a text request.
    #[must_use]
    pub fn text(&self) -> String {
        self.text.text()
    }

    /// The value of one form field, as the answer would carry it.
    #[must_use]
    pub fn field_value(&self, index: usize) -> Option<String> {
        let field = self.form_field(index)?;
        let state = self.fields.get(index)?;
        match &field.kind {
            FormFieldKind::Text { .. } => Some(state.text.text()),
            FormFieldKind::Select { options, .. } => options
                .get(state.choice)
                .filter(|option| option.is_enabled())
                .map(|option| option.id.to_string()),
        }
    }

    /// Applies one key press.
    pub fn handle_key(&mut self, key: KeyEvent) -> KeyOutcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            // Ctrl chords belong to the interface (quit, abort), not the popup.
            return KeyOutcome::Redraw;
        }
        // Tabs and the search line belong to the list: they are handled before
        // the generic keys, so Left/Right do not become cursor movement and a
        // printable character does not become an edit.
        if self.list_focused() {
            if !self.filters().is_empty() && !self.has_side_fields() {
                match key.code {
                    KeyCode::Left | KeyCode::BackTab => {
                        self.switch_filter(-1);
                        return KeyOutcome::Redraw;
                    }
                    KeyCode::Right | KeyCode::Tab => {
                        self.switch_filter(1);
                        return KeyOutcome::Redraw;
                    }
                    _ => {}
                }
            }
            if self.is_searchable() {
                match key.code {
                    KeyCode::Char(character)
                        if !character.is_control()
                            && !key.modifiers.contains(KeyModifiers::ALT) =>
                    {
                        self.query.push(character);
                        self.select_first_visible();
                        return KeyOutcome::Redraw;
                    }
                    KeyCode::Backspace if !self.query.is_empty() => {
                        self.query.pop();
                        self.select_first_visible();
                        return KeyOutcome::Redraw;
                    }
                    // The first Esc clears the query; a second one dismisses.
                    KeyCode::Esc if !self.query.is_empty() => {
                        self.query.clear();
                        self.select_first_visible();
                        return KeyOutcome::Redraw;
                    }
                    _ => {}
                }
            }
        }
        match key.code {
            KeyCode::Esc => return self.cancel(),
            KeyCode::Enter => return self.submit(),
            KeyCode::Tab => {
                self.advance_focus(true);
                return KeyOutcome::Redraw;
            }
            KeyCode::BackTab => {
                self.advance_focus(false);
                return KeyOutcome::Redraw;
            }
            KeyCode::Up => return self.navigate(-1),
            KeyCode::Down => return self.navigate(1),
            KeyCode::PageUp => return self.navigate(-VISIBLE_OPTIONS.cast_signed()),
            KeyCode::PageDown => return self.navigate(VISIBLE_OPTIONS.cast_signed()),
            KeyCode::Char(' ') if self.list_focused() && self.is_multi_select() => {
                self.toggle_highlighted();
                return KeyOutcome::Redraw;
            }
            KeyCode::Char('y' | 'Y') if self.list_focused() && self.is_confirm() => {
                return KeyOutcome::Submit(InteractionAnswer::confirmed(true));
            }
            KeyCode::Char('n' | 'N') if self.list_focused() && self.is_confirm() => {
                return KeyOutcome::Submit(InteractionAnswer::confirmed(false));
            }
            _ => {}
        }
        self.apply_input(&crate::keys::action_for(key, false));
        KeyOutcome::Redraw
    }

    /// Builds the answer for the current state.
    fn build_answer(&self) -> Result<InteractionAnswer, String> {
        match &self.pending.request.body {
            InteractionBody::SelectOne(spec) => {
                let option = spec
                    .options
                    .get(self.cursor)
                    // An answer must be a row the user can actually see: a
                    // filter or a search that hides the highlight must not let
                    // it be submitted behind their back.
                    .filter(|_| self.is_visible(self.cursor))
                    .filter(|option| option.is_enabled())
                    .ok_or_else(|| "choose an option first".to_string())?;
                Ok(InteractionAnswer::Selected {
                    option: option.id.clone(),
                    notes: self.notes_value(spec.notes.as_ref()),
                })
            }
            InteractionBody::SelectMany(spec) => Ok(InteractionAnswer::SelectedMany {
                options: spec
                    .options
                    .iter()
                    .filter(|option| self.chosen.contains(&option.id))
                    .map(|option| option.id.clone())
                    .collect(),
                notes: self.notes_value(spec.notes.as_ref()),
            }),
            InteractionBody::Confirm(spec) => Ok(InteractionAnswer::confirmed(confirm_choice(
                spec,
                self.cursor,
            ))),
            InteractionBody::Text(_) => Ok(InteractionAnswer::text(self.text.text())),
            InteractionBody::Form(spec) => {
                let mut values = BTreeMap::new();
                for (index, field) in spec.fields.iter().enumerate() {
                    let value = self.field_value(index).unwrap_or_default();
                    values.insert(field.id.to_string(), value);
                }
                Ok(InteractionAnswer::form(values))
            }
        }
    }

    fn notes_value(&self, spec: Option<&NotesSpec>) -> Option<String> {
        let text = self.notes.text();
        if spec.is_some() && !text.trim().is_empty() {
            Some(text)
        } else {
            None
        }
    }

    fn submit(&mut self) -> KeyOutcome {
        let answer = match self.build_answer() {
            Ok(answer) => answer,
            Err(message) => {
                self.error = Some(message);
                return KeyOutcome::Redraw;
            }
        };
        // One validation function, shared with the runtime: the popup refuses
        // exactly what the core would refuse.
        match self.pending.request.validate_answer(&answer) {
            Ok(()) => {
                self.error = None;
                KeyOutcome::Submit(answer)
            }
            Err(error) => {
                self.error = Some(error.to_string());
                KeyOutcome::Redraw
            }
        }
    }

    fn cancel(&mut self) -> KeyOutcome {
        if self.pending.request.allow_cancel {
            KeyOutcome::Cancel
        } else {
            self.error = Some("this request cannot be cancelled".to_string());
            KeyOutcome::Redraw
        }
    }

    fn list_focused(&self) -> bool {
        self.focus == Focus::List
    }

    fn is_visible(&self, index: usize) -> bool {
        let options = match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => &spec.options,
            _ => return false,
        };
        let Some(option) = options.get(index) else {
            return false;
        };
        if let Some(filter) = self.filters().get(self.filter)
            && !filter.allows(&option.id)
        {
            return false;
        }
        if self.query.is_empty() {
            return true;
        }
        let query = self.query.to_lowercase();
        option.label.to_lowercase().contains(&query)
            || option
                .description
                .as_ref()
                .is_some_and(|description| description.to_lowercase().contains(&query))
            || option.id.as_str().to_lowercase().contains(&query)
            // A provider (or any heading) is a way to find its options: typing
            // `command-code` narrows the list to that section.
            || self.section_heading(option).is_some_and(|section| {
                section.label.to_lowercase().contains(&query)
                    || section
                        .description
                        .as_ref()
                        .is_some_and(|description| description.to_lowercase().contains(&query))
            })
    }

    fn section_heading(&self, option: &InteractionOption) -> Option<&SelectSection> {
        match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => {
                spec.section_of(option)
            }
            _ => None,
        }
    }

    /// Moves the highlight to the first visible, enabled option.
    fn select_first_visible(&mut self) {
        let visible = self.visible_indices();
        let options = self.request_options();
        if let Some(index) = visible.iter().copied().find(|index| {
            options
                .get(*index)
                .is_some_and(InteractionOption::is_enabled)
        }) {
            self.cursor = index;
        } else {
            self.cursor = visible.first().copied().unwrap_or(0);
        }
        self.scroll = 0;
    }

    /// True when a notes field or a form competes with the tabs for `Tab`.
    fn has_side_fields(&self) -> bool {
        match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => {
                spec.notes.is_some()
            }
            InteractionBody::Form(spec) => !spec.fields.is_empty(),
            _ => true,
        }
    }

    /// Switches the active tab, wrapping at the ends.
    fn switch_filter(&mut self, delta: isize) {
        let count = self.filters().len();
        if count == 0 {
            return;
        }
        self.filter = wrap_index(self.filter, delta.signum(), count);
        // Prefer an option the new tab shows, so the highlight never sits on a
        // row that is not rendered.
        self.select_first_visible();
    }

    fn is_multi_select(&self) -> bool {
        matches!(self.pending.request.body, InteractionBody::SelectMany(_))
    }

    fn is_confirm(&self) -> bool {
        matches!(self.pending.request.body, InteractionBody::Confirm(_))
    }

    fn toggle_highlighted(&mut self) {
        let Some(option) = self
            .pending
            .request
            .option_at(self.cursor)
            .filter(|option| option.is_enabled())
        else {
            return;
        };
        let id = option.id.clone();
        if !self.chosen.remove(&id) {
            self.chosen.insert(id);
        }
    }

    fn navigate(&mut self, delta: isize) -> KeyOutcome {
        match self.focus {
            Focus::List => {
                let count = self.list_len();
                if count == 0 {
                    return KeyOutcome::Redraw;
                }
                if self.is_confirm() {
                    self.cursor = wrap_index(self.cursor, delta.signum(), count);
                    return KeyOutcome::Redraw;
                }
                let visible = self.visible_indices();
                if visible.is_empty() {
                    return KeyOutcome::Redraw;
                }
                let options = self.request_options();
                self.cursor = step_visible(&options, &visible, self.cursor, delta);
                self.keep_visible();
            }
            Focus::Field(index) => {
                let len = match self.form_field(index).map(|field| &field.kind) {
                    Some(FormFieldKind::Select { options, .. }) => options.len(),
                    _ => 0,
                };
                if len > 0
                    && let Some(state) = self.fields.get_mut(index)
                {
                    state.choice = wrap_index(state.choice, delta.signum(), len);
                }
            }
            Focus::Text | Focus::Notes => {}
        }
        KeyOutcome::Redraw
    }

    /// Applies a focused text field's editing action.
    ///
    /// The key→intent table is `keys::action_for`, the same one the prompt line
    /// uses: a field must not have its own copy of which key deletes backwards.
    /// Everything the table returns that is not an edit is ignored here.
    fn apply_input(&mut self, action: &Action) {
        let limit = self.focused_limit();
        let Some(input) = self.focused_input() else {
            return;
        };
        match action {
            Action::Insert(character) => {
                if limit.is_some_and(|limit| input.text().chars().count() >= limit) {
                    self.error = Some(format!("at most {} characters", limit.unwrap_or(0)));
                    return;
                }
                input.insert(*character);
            }
            Action::Backspace | Action::DeleteWordBack => input.backspace(),
            Action::Delete | Action::DeleteWordForward => input.delete(),
            Action::Left => input.left(),
            Action::Right => input.right(),
            Action::Home => input.home(),
            Action::End => input.end(),
            _ => return,
        }
        self.error = None;
    }

    fn focused_input(&mut self) -> Option<&mut Input> {
        match self.focus {
            Focus::Text => Some(&mut self.text),
            Focus::Notes => Some(&mut self.notes),
            Focus::Field(index) => match self.form_field(index)?.kind {
                FormFieldKind::Text { .. } => {
                    self.fields.get_mut(index).map(|state| &mut state.text)
                }
                FormFieldKind::Select { .. } => None,
            },
            Focus::List => None,
        }
    }

    fn focused_limit(&self) -> Option<usize> {
        match (&self.focus, &self.pending.request.body) {
            (Focus::Text, InteractionBody::Text(spec)) => spec.max_chars,
            (
                Focus::Notes,
                InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec),
            ) => spec.notes.as_ref().and_then(|notes| notes.max_chars),
            (Focus::Field(index), InteractionBody::Form(spec)) => {
                match spec.fields.get(*index).map(|field| &field.kind) {
                    Some(FormFieldKind::Text { max_chars, .. }) => *max_chars,
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn form_field(&self, index: usize) -> Option<&FormField> {
        match &self.pending.request.body {
            InteractionBody::Form(spec) => spec.fields.get(index),
            _ => None,
        }
    }

    fn list_len(&self) -> usize {
        match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => {
                spec.options.len()
            }
            InteractionBody::Confirm(_) => 2,
            _ => 0,
        }
    }

    fn request_options(&self) -> Vec<InteractionOption> {
        self.pending.request.options().to_vec()
    }

    /// The rows the list is made of: section headings, gaps between them, and
    /// the options that survive the active tab and the search query.
    fn rows(&self) -> Vec<Row> {
        let (InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec)) =
            &self.pending.request.body
        else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        let mut current: Option<&str> = None;
        for index in self.visible_indices() {
            if !spec.sections.is_empty() {
                let id = spec.options[index].section.as_deref();
                if id != current {
                    if !rows.is_empty() {
                        rows.push(Row::Gap);
                    }
                    if let Some(position) = spec
                        .sections
                        .iter()
                        .position(|section| Some(section.id.as_str()) == id)
                    {
                        rows.push(Row::Section(position));
                    }
                    current = id;
                }
            }
            rows.push(Row::Option(index));
        }
        rows
    }

    fn keep_visible(&mut self) {
        let rows = self.rows();
        let position = rows
            .iter()
            .position(|row| matches!(row, Row::Option(index) if *index == self.cursor))
            .unwrap_or(0);
        if position < self.scroll {
            self.scroll = position;
        } else if position >= self.scroll + VISIBLE_OPTIONS {
            self.scroll = position + 1 - VISIBLE_OPTIONS;
        }
        self.scroll = self.scroll.min(rows.len().saturating_sub(VISIBLE_OPTIONS));
    }

    /// Cycle the focusable parts: the list, the notes field, form fields.
    fn advance_focus(&mut self, forward: bool) {
        let parts = self.focus_order();
        if parts.len() < 2 {
            return;
        }
        let current = parts
            .iter()
            .position(|part| *part == self.focus)
            .unwrap_or(0);
        let next = if forward {
            (current + 1) % parts.len()
        } else {
            (current + parts.len() - 1) % parts.len()
        };
        self.focus = parts[next];
    }

    fn focus_order(&self) -> Vec<Focus> {
        match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => {
                if spec.notes.is_some() {
                    vec![Focus::List, Focus::Notes]
                } else {
                    vec![Focus::List]
                }
            }
            InteractionBody::Form(spec) => (0..spec.fields.len()).map(Focus::Field).collect(),
            InteractionBody::Text(_) => vec![Focus::Text],
            InteractionBody::Confirm(_) => vec![Focus::List],
        }
    }

    /// Renders the picker into `area`.
    ///
    /// The block is as wide as the area and anchored to its bottom, directly
    /// above the prompt line, so a request appears where the input is instead of
    /// floating over the conversation. Its rows are: a rule, the header (title),
    /// the body, and a footer carrying the key hints.
    #[must_use]
    pub fn render(&self, area: Rect, palette: &ColorPalette, icons: IconPack) -> RenderedPopup {
        let request = &self.pending.request;
        let width = area.width.max(1);
        let inner = usize::from(width.saturating_sub(2 * MARGIN)).max(1);

        let text = Style::default().fg(palette.color(palette::role::TEXT));
        let muted = Style::default().fg(palette.color(palette::role::MUTED));
        let secondary = Style::default().fg(palette.color(palette::role::SECONDARY));
        let error_style = Style::default().fg(palette.color(palette::role::ERROR));
        let label_style = Style::default().fg(palette.color(palette::role::SECONDARY));
        let focused_label = Style::default()
            .fg(palette.color(palette::role::ACCENT))
            .add_modifier(Modifier::BOLD);
        let dim = Style::default()
            .fg(palette.color(palette::role::MUTED))
            .add_modifier(Modifier::DIM);

        let mut content: Vec<Line<'static>> = Vec::new();
        let mut cursor: Option<(usize, usize)> = None;

        if let Some(description) = &request.description {
            for chunk in wrap_text(description, inner) {
                content.push(Line::from(Span::styled(chunk, muted)));
            }
            content.push(Line::from(""));
        }

        match &request.body {
            InteractionBody::Confirm(spec) => {
                for detail in &spec.details {
                    for chunk in wrap_text(detail, inner.saturating_sub(2)) {
                        content.push(Line::from(vec![
                            Span::raw("  "),
                            Span::styled(chunk, text.add_modifier(Modifier::BOLD)),
                        ]));
                    }
                }
                content.push(Line::from(""));
                for (index, (accepted, label)) in confirm_rows(spec).iter().enumerate() {
                    let highlighted = index == self.cursor && self.list_focused();
                    let marker = if highlighted { "❯ " } else { "  " };
                    content.push(Line::from(vec![
                        Span::styled(
                            marker,
                            Style::default().fg(palette.color(palette::role::PRIMARY)),
                        ),
                        Span::styled(
                            label.clone(),
                            if highlighted {
                                text.add_modifier(Modifier::BOLD)
                            } else {
                                text
                            },
                        ),
                        Span::styled(if *accepted { "   (yes)" } else { "   (no)" }, muted),
                    ]));
                }
            }
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => {
                let multi = matches!(request.body, InteractionBody::SelectMany(_));
                if !spec.filters.is_empty() {
                    let mut spans = vec![Span::styled("< ", muted)];
                    for (index, filter) in spec.filters.iter().enumerate() {
                        if index > 0 {
                            spans.push(Span::styled(" | ", muted));
                        }
                        spans.push(if index == self.filter {
                            Span::styled(
                                filter.label.clone(),
                                Style::default()
                                    .fg(palette.color(palette::role::PRIMARY))
                                    .add_modifier(Modifier::BOLD),
                            )
                        } else {
                            Span::styled(filter.label.clone(), text)
                        });
                    }
                    spans.push(Span::styled(" >", muted));
                    content.push(Line::from(spans));
                    content.push(Line::from(""));
                }
                if spec.searchable {
                    content.push(Line::from(vec![
                        Span::styled("search: ", label_style),
                        if self.query.is_empty() {
                            Span::styled("type to filter", dim)
                        } else {
                            Span::styled(self.query.clone(), text)
                        },
                    ]));
                    content.push(Line::from(""));
                }
                let visible = self.visible_indices();
                let label_column = option_label_column(&spec.options, visible.len(), inner);
                // Every visible option is laid out once; the window below picks
                // which rows of the list (headings, gaps, options) are shown.
                let mut option_lines: Vec<Option<Line<'static>>> =
                    (0..spec.options.len()).map(|_| None).collect();
                for index in visible.iter().copied() {
                    let option = &spec.options[index];
                    let highlighted = index == self.cursor && self.list_focused();
                    let marker = if highlighted {
                        Span::styled(
                            "❯ ",
                            Style::default().fg(palette.color(palette::role::PRIMARY)),
                        )
                    } else {
                        Span::raw("  ")
                    };
                    let check = if multi {
                        Span::styled(
                            if self.chosen.contains(&option.id) {
                                "[x] "
                            } else {
                                "[ ] "
                            },
                            if self.chosen.contains(&option.id) {
                                Style::default().fg(palette.color(palette::role::SUCCESS))
                            } else {
                                muted
                            },
                        )
                    } else {
                        Span::raw("")
                    };
                    let body_style = if !option.is_enabled() {
                        dim
                    } else if highlighted {
                        Style::default()
                            .fg(palette.color(palette::role::PRIMARY))
                            .add_modifier(Modifier::BOLD)
                    } else {
                        text
                    };
                    let mut spans = vec![
                        marker,
                        check,
                        Span::styled(pad_label(&option.label, label_column), body_style),
                    ];
                    if let Some(note) = option_hint(option) {
                        let used = 2 + if multi { 4 } else { 0 } + label_column;
                        let room = inner.saturating_sub(used + 1);
                        if room > 2 {
                            spans.push(Span::raw(" "));
                            spans.push(Span::styled(
                                truncate(&note, room),
                                if option.is_enabled() { muted } else { dim },
                            ));
                        }
                    }
                    option_lines[index] = Some(Line::from(spans));
                }
                let heading = Style::default()
                    .fg(palette.color(palette::role::SECONDARY))
                    .add_modifier(Modifier::BOLD);
                let rows = self.rows();
                let end = (self.scroll + VISIBLE_OPTIONS).min(rows.len());
                for row in rows
                    .iter()
                    .skip(self.scroll)
                    .take(end.saturating_sub(self.scroll))
                {
                    match row {
                        Row::Gap => content.push(Line::from("")),
                        Row::Section(index) => {
                            let section = &spec.sections[*index];
                            content.push(Line::from(Span::styled(section.label.clone(), heading)));
                            for chunk in section
                                .description
                                .as_deref()
                                .map(|description| wrap_text(description, inner))
                                .unwrap_or_default()
                            {
                                content.push(Line::from(Span::styled(chunk, dim)));
                            }
                        }
                        Row::Option(index) => {
                            if let Some(line) = option_lines[*index].take() {
                                content.push(line);
                            }
                        }
                    }
                }
                if visible.is_empty() {
                    content.push(Line::from(Span::styled(
                        if self.query.is_empty() {
                            "nothing to show".to_string()
                        } else {
                            format!("nothing matches `{}`", self.query)
                        },
                        dim,
                    )));
                }
                if multi {
                    content.push(Line::from(Span::styled(
                        format!("{} selected{}", self.chosen.len(), bounds_hint(Some(spec))),
                        secondary,
                    )));
                }
                if let Some(notes) = &spec.notes {
                    content.push(Line::from(""));
                    let focused = self.focus == Focus::Notes;
                    let (line, column) = text_field_row(
                        &notes.label,
                        &self.notes,
                        notes.placeholder.as_deref(),
                        notes.required,
                        focused,
                        notes.description.as_deref(),
                        inner,
                        label_style,
                        focused_label,
                        text,
                        dim,
                        false,
                    );
                    let row = content.len();
                    content.push(line);
                    if focused {
                        cursor = Some((column, row));
                    }
                }
            }
            InteractionBody::Text(spec) => {
                let (line, column) = text_field_row(
                    &spec.label,
                    &self.text,
                    spec.placeholder.as_deref(),
                    spec.required,
                    true,
                    spec.description.as_deref(),
                    inner,
                    label_style,
                    focused_label,
                    text,
                    dim,
                    spec.secret,
                );
                content.push(line);
                cursor = Some((column, content.len() - 1));
                if let Some(limit) = spec.max_chars {
                    content.push(Line::from(Span::styled(
                        format!("{} / {limit}", self.text.text().chars().count()),
                        muted,
                    )));
                }
            }
            InteractionBody::Form(spec) => {
                for (index, field) in spec.fields.iter().enumerate() {
                    let focused = self.focus == Focus::Field(index);
                    match &field.kind {
                        FormFieldKind::Text { placeholder, .. } => {
                            let state = self.fields.get(index);
                            let input =
                                state.map_or_else(Input::default, |state| state.text.clone());
                            let (line, column) = text_field_row(
                                &field.label,
                                &input,
                                placeholder.as_deref(),
                                field.required,
                                focused,
                                field.description.as_deref(),
                                inner,
                                label_style,
                                focused_label,
                                text,
                                dim,
                                false,
                            );
                            let row = content.len();
                            content.push(line);
                            if focused {
                                cursor = Some((column, row));
                            }
                        }
                        FormFieldKind::Select { options, .. } => {
                            let chosen = self
                                .fields
                                .get(index)
                                .and_then(|state| options.get(state.choice))
                                .map_or_else(|| "—".to_string(), |option| option.label.clone());
                            let marker = if focused { "❯ " } else { "  " };
                            content.push(Line::from(vec![
                                Span::styled(
                                    marker,
                                    Style::default().fg(palette.color(palette::role::PRIMARY)),
                                ),
                                Span::styled(
                                    format!("{}: ", field.label),
                                    if focused { focused_label } else { label_style },
                                ),
                                Span::styled(
                                    if focused {
                                        format!("‹ {chosen} ›")
                                    } else {
                                        chosen.clone()
                                    },
                                    if focused {
                                        text.add_modifier(Modifier::BOLD)
                                    } else {
                                        text
                                    },
                                ),
                            ]));
                            if focused {
                                content.push(Line::from(vec![
                                    Span::raw("   "),
                                    Span::styled(
                                        format!("↑↓ change · {} option(s)", options.len()),
                                        muted,
                                    ),
                                ]));
                            }
                        }
                    }
                }
            }
        }

        if let Some(error) = &self.error {
            content.push(Line::from(Span::styled(
                truncate(&format!("! {error}"), inner),
                error_style,
            )));
        }

        // The rule and the header are always drawn; the key hints take a row of
        // their own when there is room, and the body gets whatever is left.
        let available = usize::from(area.height).max(1);
        let hint_rows = usize::from(available > CHROME_ROWS);
        let hint_gap = usize::from(available > CHROME_ROWS + 1);
        let body_max = available.saturating_sub(CHROME_ROWS + hint_rows + hint_gap);
        let body = content.iter().take(body_max).cloned().collect::<Vec<_>>();
        let gap = usize::from(!body.is_empty()) * hint_gap;
        let height = u16::try_from(CHROME_ROWS + body.len() + gap + hint_rows)
            .unwrap_or(u16::MAX)
            .min(area.height.max(1));
        let x = area.x;
        let y = area.y + area.height.saturating_sub(height);
        let rect = Rect::new(x, y, width, height);
        let wall = Style::default().fg(palette.color(palette::role::BORDER));
        let title_style = match request.severity {
            InteractionSeverity::Info => Style::default()
                .fg(palette.color(palette::role::PRIMARY))
                .add_modifier(Modifier::BOLD),
            InteractionSeverity::Warning => Style::default()
                .fg(palette.color(palette::role::WARN))
                .add_modifier(Modifier::BOLD),
            InteractionSeverity::Danger => Style::default()
                .fg(palette.color(palette::role::CRITICAL))
                .add_modifier(Modifier::BOLD),
        };

        let mut lines = Vec::with_capacity(usize::from(height));
        lines.push(Line::from(Span::styled(
            "─".repeat(usize::from(width)),
            wall,
        )));
        lines.push(row(
            &Line::from(vec![
                Span::styled(format!("{} ", icons.of(Icon::Command)), title_style),
                Span::styled(request.title.clone(), title_style),
            ]),
            width,
        ));
        for line in &body {
            lines.push(row(line, width));
        }
        if gap == 1 {
            lines.push(row(&Line::from(""), width));
        }
        if hint_rows == 1 {
            lines.push(row(
                &Line::from(Span::styled(self.hint_line(), muted)),
                width,
            ));
        }

        let cursor = cursor.and_then(|(column, row_index)| {
            (row_index < body.len()).then(|| {
                (
                    x + MARGIN
                        + u16::try_from(column.min(inner.saturating_sub(1))).unwrap_or(u16::MAX),
                    y + u16::try_from(CHROME_ROWS + row_index).unwrap_or(u16::MAX),
                )
            })
        });

        RenderedPopup {
            area: rect,
            lines,
            cursor,
        }
    }

    fn hint_line(&self) -> String {
        let cancel = if self.pending.request.allow_cancel {
            " · esc cancel"
        } else {
            " · must be answered"
        };
        let notes = match &self.pending.request.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => {
                spec.notes.is_some()
            }
            _ => false,
        };
        match &self.pending.request.body {
            InteractionBody::SelectOne(_) => {
                let mut hint = String::from("↑↓ select · ⏎ confirm");
                if notes {
                    hint.push_str(" · ⇥ notes");
                }
                hint.push_str(cancel);
                hint
            }
            InteractionBody::SelectMany(_) => {
                let mut hint = String::from("↑↓ select · space toggle · ⏎ confirm");
                if notes {
                    hint.push_str(" · ⇥ notes");
                }
                hint.push_str(cancel);
                hint
            }
            InteractionBody::Confirm(_) => format!("↑↓ select · ⏎ confirm · y yes · n no{cancel}"),
            InteractionBody::Text(_) => format!("⏎ submit{cancel}"),
            InteractionBody::Form(spec) => {
                let select = spec
                    .fields
                    .iter()
                    .any(|field| matches!(field.kind, FormFieldKind::Select { .. }));
                if select {
                    format!("⇥ field · ↑↓ change · ⏎ submit{cancel}")
                } else {
                    format!("⇥ field · ⏎ submit{cancel}")
                }
            }
        }
    }
}

/// The popup the interface clears and draws.
#[derive(Debug, Clone)]
pub struct RenderedPopup {
    /// Area to clear and paint, already clamped to the screen.
    pub area: Rect,
    /// Rows of the popup, top to bottom, exactly `area.height` long.
    pub lines: Vec<Line<'static>>,
    /// Terminal position of the text cursor, when a field is being edited.
    pub cursor: Option<(u16, u16)>,
}

/// The interaction queue: one open at a time, the rest waiting in core order.
///
/// A *local* interaction is one a frontend opens for itself (a picker it owns)
/// instead of one the runtime routed to it. It uses the same component and the
/// same keys, but its answer is collected with [`Queue::take_local_answer`]
/// rather than submitted to the runtime, so the two paths cannot resolve each
/// other's requests.
#[derive(Debug, Default)]
pub struct Queue {
    pending: Vec<PendingInteraction>,
    open: Option<OpenInteraction>,
    /// The open interaction was opened by the frontend, not by the runtime.
    local: bool,
    /// Answer of a local interaction, for the feature that opened it.
    local_answer: Option<InteractionAnswer>,
}

impl Queue {
    /// An empty queue.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The open interaction.
    #[must_use]
    pub fn open(&self) -> Option<&OpenInteraction> {
        self.open.as_ref()
    }

    /// The open interaction, for key handling.
    pub fn open_mut(&mut self) -> Option<&mut OpenInteraction> {
        self.open.as_mut()
    }

    /// True when a request is presented.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// True when the open interaction was opened by the frontend itself.
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.local && self.open.is_some()
    }

    /// How many requests wait behind the open one.
    #[must_use]
    pub fn waiting(&self) -> usize {
        self.pending.len()
    }

    /// Ids of every request this interface knows about, open or waiting.
    #[must_use]
    pub fn ids(&self) -> Vec<InteractionId> {
        let mut ids = self
            .pending
            .iter()
            .map(|pending| pending.id.clone())
            .collect::<Vec<_>>();
        if let Some(open) = &self.open {
            ids.push(open.id().clone());
        }
        ids
    }

    /// Replaces the waiting list with the runtime's pending requests.
    ///
    /// Used once at startup: a request created before this frontend subscribed is
    /// still waiting in the runtime, and the interface must present it. Requests
    /// the interface already knows are kept as they are, so this is idempotent.
    pub fn sync(&mut self, pending: Vec<PendingInteraction>) {
        let known = self.ids();
        for request in pending {
            if !known.contains(&request.id) {
                self.pending.push(request);
            }
        }
        self.open_next();
    }

    /// Accepts a request announced by the runtime.
    pub fn requested(&mut self, pending: PendingInteraction) {
        if self.ids().contains(&pending.id) {
            return;
        }
        self.pending.push(pending);
        self.open_next();
    }

    /// Retires a request that was answered, cancelled or expired.
    pub fn resolved(&mut self, id: &InteractionId) {
        self.pending.retain(|pending| &pending.id != id);
        if self.open.as_ref().is_some_and(|open| open.id() == id) {
            self.open = None;
        }
        self.open_next();
    }

    /// Closes the open request after the interface answered it.
    ///
    /// The runtime's `resolved` event is the authority; this only makes the
    /// interface advance immediately instead of on the next event.
    pub fn close_open(&mut self) {
        self.open = None;
        self.local = false;
        self.open_next();
    }

    /// Opens a picker the frontend owns.
    ///
    /// Returns false when something is already presented: a local picker never
    /// covers a request the runtime is waiting on. The picker is answered through
    /// [`Self::take_local_answer`], not through the interaction host.
    pub fn open_local(&mut self, pending: PendingInteraction) -> bool {
        if self.open.is_some() {
            return false;
        }
        self.local_answer = None;
        self.open = Some(OpenInteraction::new(pending));
        self.local = true;
        true
    }

    /// Stores the answer of a local interaction and closes its popup.
    pub fn store_local_answer(&mut self, answer: InteractionAnswer) {
        self.local_answer = Some(answer);
        self.open = None;
        self.local = false;
        self.open_next();
    }

    /// Takes the answer of a local interaction, if one was submitted.
    pub fn take_local_answer(&mut self) -> Option<InteractionAnswer> {
        self.local_answer.take()
    }

    fn open_next(&mut self) {
        if self.open.is_some() || self.pending.is_empty() {
            return;
        }
        let next = self.pending.remove(0);
        self.open = Some(OpenInteraction::new(next));
        self.local = false;
    }
}

// ---------------------------------------------------------- layout helpers

fn default_cursor(options: &[InteractionOption]) -> usize {
    options
        .iter()
        .position(|option| option.default && option.is_enabled())
        .unwrap_or_else(|| first_enabled(options))
}

fn first_enabled(options: &[InteractionOption]) -> usize {
    options
        .iter()
        .position(InteractionOption::is_enabled)
        .unwrap_or(0)
}

/// Moves the highlight by `delta` over the visible rows, skipping disabled ones.
fn step_visible(
    options: &[InteractionOption],
    visible: &[usize],
    from: usize,
    delta: isize,
) -> usize {
    let Some(mut position) = visible.iter().position(|index| *index == from) else {
        return visible.first().copied().unwrap_or(0);
    };
    let step = delta.signum();
    let magnitude = delta.unsigned_abs().max(1);
    let last = visible.len().saturating_sub(1).cast_signed();
    for _ in 0..magnitude {
        let mut next = position.cast_signed();
        for _ in 0..visible.len() {
            next = (next + step).clamp(0, last);
            if next == position.cast_signed() {
                break;
            }
            if options
                .get(visible[usize::try_from(next).unwrap_or(0)])
                .is_some_and(InteractionOption::is_enabled)
            {
                break;
            }
        }
        position = usize::try_from(next).unwrap_or(position);
    }
    visible.get(position).copied().unwrap_or(from)
}

fn wrap_index(current: usize, delta: isize, len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    let len = len.cast_signed();
    let current = current.cast_signed().min(len - 1);
    usize::try_from((current + delta).rem_euclid(len)).unwrap_or(0)
}

/// The two confirmation rows and whether each is the positive outcome.
fn confirm_rows(spec: &ConfirmSpec) -> Vec<(bool, String)> {
    let accept = (true, spec.accept_label.clone());
    let reject = (false, spec.reject_label.clone());
    if spec.dangerous {
        vec![reject, accept]
    } else {
        vec![accept, reject]
    }
}

/// True when the highlighted confirmation row is the positive outcome.
fn confirm_choice(spec: &ConfirmSpec, cursor: usize) -> bool {
    confirm_rows(spec)
        .get(cursor)
        .is_some_and(|(accepted, _)| *accepted)
}

fn option_label_column(options: &[InteractionOption], visible: usize, inner: usize) -> usize {
    let longest = options
        .iter()
        .take(visible)
        .map(|option| columns(&option.label))
        .max()
        .unwrap_or(0);
    longest.min(inner.saturating_sub(14)).max(4)
}

fn option_hint(option: &InteractionOption) -> Option<String> {
    match (&option.description, &option.disabled) {
        (_, Some(reason)) => Some(format!("disabled: {reason}")),
        (Some(description), None) => Some(description.clone()),
        (None, None) => None,
    }
}

fn pad_label(label: &str, column: usize) -> String {
    let width = columns(label);
    if width < column {
        format!("{label}{}", " ".repeat(column - width))
    } else {
        label.to_string()
    }
}

fn bounds_hint(spec: Option<&SelectSpec>) -> String {
    match spec {
        Some(spec) => {
            let min = spec.min;
            match spec.max {
                Some(max) if max == min => format!(" (exactly {min})"),
                Some(max) => format!(" (min {min}, max {max})"),
                None => format!(" (min {min})"),
            }
        }
        None => String::new(),
    }
}

/// Wraps text to `width`, keeping empty paragraphs.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    crate::layout::wrap(text, width)
}

fn truncate(text: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for character in text.chars() {
        let width_of = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + width_of > width {
            break;
        }
        out.push(character);
        used += width_of;
    }
    out
}

/// One picker row: a left margin, the content, and padding to the block width.
///
/// Clipping here is what keeps a long hint or a long option label inside the
/// block on a narrow terminal: a row wider than the area would paint over the
/// prompt line or past the edge of the screen.
fn row(line: &Line<'static>, width: u16) -> Line<'static> {
    let margin = usize::from(MARGIN.min(width));
    let mut budget = usize::from(width).saturating_sub(margin);
    let mut spans = Vec::with_capacity(line.spans.len() + 2);
    if margin > 0 {
        spans.push(Span::raw(" ".repeat(margin)));
    }
    for span in &line.spans {
        if budget == 0 {
            break;
        }
        let width_of = columns(&span.content);
        if width_of <= budget {
            spans.push(span.clone());
            budget -= width_of;
            continue;
        }
        let clipped = truncate(&span.content, budget);
        if !clipped.is_empty() {
            spans.push(Span::styled(clipped, span.style));
        }
        budget = 0;
    }
    if budget > 0 {
        spans.push(Span::raw(" ".repeat(budget)));
    }
    Line::from(spans)
}

/// A labelled text field, and the column its cursor would sit at.
#[allow(clippy::too_many_arguments)]
fn text_field_row(
    label: &str,
    input: &Input,
    placeholder: Option<&str>,
    required: bool,
    focused: bool,
    description: Option<&str>,
    inner: usize,
    label_style: Style,
    focused_label: Style,
    value_style: Style,
    dim: Style,
    masked: bool,
) -> (Line<'static>, usize) {
    let marker = if focused { "❯ " } else { "  " };
    let optional = if required { "" } else { " (optional)" };
    let prefix = format!("{label}{optional}: ");
    let value_column = 2 + columns(&prefix);
    let room = inner.saturating_sub(value_column).max(1);
    let text = input.text();
    // Keep the caret visible in columns, not characters: a field holding CJK or
    // an emoji takes two cells per glyph, and the tail window has to account for
    // that or the caret lands past the popup's inner width.
    let (window, caret_in_window) = input.visible(room);
    // A secret field conceals the value: one bullet per display column keeps the
    // caret, the wrapping and the popup width exactly where the real text puts
    // them, so a wide glyph cannot leak the length either.
    let shown = if masked {
        "•".repeat(columns(&window))
    } else {
        window
    };
    let mut spans = vec![
        Span::styled(
            marker,
            Style::default().add_modifier(if focused {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
        ),
        Span::styled(
            prefix.clone(),
            if focused { focused_label } else { label_style },
        ),
    ];
    if text.is_empty() {
        if let Some(placeholder) = placeholder {
            spans.push(Span::styled(truncate(placeholder, room), dim));
        }
    } else {
        spans.push(Span::styled(truncate(&shown, room), value_style));
    }
    if focused && let Some(description) = description {
        let used = value_column + columns(&shown);
        let room = inner.saturating_sub(used + 2);
        if room > 4 {
            spans.push(Span::styled(
                format!("  {}", truncate(description, room)),
                dim,
            ));
        }
    }
    let cursor_column = value_column + caret_in_window;
    (Line::from(spans), cursor_column)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harness_api::{
        FormSpec, InteractionOrigin, InteractionRequest, OptionId, SelectSection, TextSpec,
    };

    /// Options with no preselection, so the list starts on the first row.
    fn no_defaults() -> Vec<InteractionOption> {
        vec![
            InteractionOption::new("free", "Flint").described("free, 262k context"),
            InteractionOption::new("paid", "Deep").disabled("no credits"),
            InteractionOption::new("other", "Other"),
        ]
    }

    fn options() -> Vec<InteractionOption> {
        vec![
            InteractionOption::new("free", "Flint").described("free, 262k context"),
            InteractionOption::new("paid", "Deep").disabled("no credits"),
            InteractionOption::new("other", "Other").default_selected(),
        ]
    }

    fn pending(request: InteractionRequest) -> PendingInteraction {
        PendingInteraction {
            id: InteractionId::new("int-1"),
            request,
            session: Some("s1".into()),
            created_at: 0,
        }
    }

    fn origin() -> InteractionOrigin {
        InteractionOrigin::new("test")
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn present(request: InteractionRequest) -> OpenInteraction {
        OpenInteraction::new(pending(request))
    }

    fn press(open: &mut OpenInteraction, code: KeyCode) -> KeyOutcome {
        open.handle_key(key(code))
    }

    fn type_str(open: &mut OpenInteraction, text: &str) {
        for character in text.chars() {
            open.handle_key(key(KeyCode::Char(character)));
        }
    }

    #[test]
    fn a_single_choice_starts_on_the_default_and_submits_it() {
        let mut open = present(InteractionRequest::select_one(
            origin(),
            "pick",
            SelectSpec::one(options()),
        ));
        assert_eq!(open.cursor(), 2, "the preselected option is highlighted");
        assert_eq!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(InteractionAnswer::selected("other"))
        );
    }

    #[test]
    fn navigation_skips_disabled_options() {
        let mut open = present(InteractionRequest::select_one(
            origin(),
            "pick",
            SelectSpec::one(vec![
                InteractionOption::new("a", "A").default_selected(),
                InteractionOption::new("b", "B").disabled("locked"),
                InteractionOption::new("c", "C"),
            ]),
        ));
        press(&mut open, KeyCode::Down);
        assert_eq!(open.cursor(), 2, "B is skipped, C is next");
        press(&mut open, KeyCode::Down);
        assert_eq!(open.cursor(), 2, "the list does not wrap past the end");
        press(&mut open, KeyCode::Up);
        assert_eq!(open.cursor(), 0);
    }

    fn filtered() -> SelectSpec {
        SelectSpec::one(vec![
            InteractionOption::new("a1", "workspace one").described("/tmp/a"),
            InteractionOption::new("a2", "workspace two").described("/tmp/a2"),
            InteractionOption::new("b1", "elsewhere").described("/tmp/b"),
        ])
        .with_filters(vec![
            SelectFilter::new("all", "All").with([
                OptionId::new("a1"),
                OptionId::new("a2"),
                OptionId::new("b1"),
            ]),
            SelectFilter::new("ws", "Workspace").with([OptionId::new("a1")]),
        ])
        .searchable()
    }

    #[test]
    fn tabs_switch_with_left_right_and_tab_and_filter_the_rows() {
        let mut open = present(InteractionRequest::select_one(
            origin(),
            "pick a session",
            filtered(),
        ));
        assert_eq!(open.filter(), 0);
        assert_eq!(open.filter_label(), Some("All"));
        assert_eq!(open.visible_indices(), vec![0, 1, 2]);
        press(&mut open, KeyCode::Right);
        assert_eq!(open.filter(), 1, "right moves to the next tab");
        assert_eq!(open.filter_label(), Some("Workspace"));
        assert_eq!(
            open.visible_indices(),
            vec![0],
            "only the workspace tab's row is shown"
        );
        assert_eq!(open.cursor(), 0, "the highlight lands on a visible row");
        press(&mut open, KeyCode::Right);
        assert_eq!(open.filter(), 0, "tabs wrap");
        press(&mut open, KeyCode::Tab);
        assert_eq!(open.filter(), 1);
        press(&mut open, KeyCode::Left);
        assert_eq!(open.filter(), 0);
    }

    #[test]
    fn tab_reaches_the_notes_field_instead_of_switching_when_one_exists() {
        let spec = filtered().with_notes(NotesSpec::new());
        let mut open = present(InteractionRequest::select_one(origin(), "pick", spec));
        press(&mut open, KeyCode::Tab);
        assert_eq!(open.focus(), Focus::Notes, "Tab still reaches the notes");
        assert_eq!(open.filter(), 0, "and does not switch the tab");
    }

    #[test]
    fn typing_searches_and_the_first_esc_clears_the_query() {
        let mut open = present(InteractionRequest::select_one(origin(), "pick", filtered()));
        type_str(&mut open, "two");
        assert_eq!(open.query(), "two");
        assert_eq!(open.visible_indices(), vec![1], "only the matching row");
        assert_eq!(open.cursor(), 1, "the highlight follows the match");
        assert_eq!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(InteractionAnswer::selected("a2"))
        );
    }

    #[test]
    fn search_matches_the_description_and_the_id_case_insensitively() {
        let mut open = present(InteractionRequest::select_one(origin(), "pick", filtered()));
        type_str(&mut open, "TMP/B");
        assert_eq!(open.visible_indices(), vec![2], "the description matches");
        press(&mut open, KeyCode::Esc);
        assert_eq!(open.query(), "", "the first esc clears the query");
        type_str(&mut open, "A1");
        assert_eq!(open.query(), "A1");
        assert_eq!(open.visible_indices(), vec![0], "the id matches");
        assert_eq!(
            press(&mut open, KeyCode::Esc),
            KeyOutcome::Redraw,
            "the query is cleared first"
        );
        assert_eq!(open.query(), "");
        assert_eq!(
            press(&mut open, KeyCode::Esc),
            KeyOutcome::Cancel,
            "then esc dismisses the picker"
        );
    }

    #[test]
    fn a_query_without_matches_leaves_no_rows_and_cannot_submit() {
        let mut open = present(InteractionRequest::select_one(origin(), "pick", filtered()));
        type_str(&mut open, "zzz");
        assert!(open.visible_indices().is_empty());
        press(&mut open, KeyCode::Enter);
        assert!(
            open.error().is_some(),
            "submitting with no visible row is refused"
        );
    }

    #[test]
    fn switching_to_a_tab_whose_option_is_the_current_one_keeps_the_answer() {
        let mut open = present(InteractionRequest::select_one(origin(), "pick", filtered()));
        press(&mut open, KeyCode::Right);
        assert_eq!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(InteractionAnswer::selected("a1"))
        );
    }

    #[test]
    fn render_draws_the_tabs_the_search_line_and_only_the_visible_rows() {
        let palette = ColorPalette::default_dark();
        let mut open = present(InteractionRequest::select_one(
            origin(),
            "pick a session",
            filtered(),
        ));
        press(&mut open, KeyCode::Right);
        let popup = open.render(Rect::new(0, 0, 80, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(
                "
",
            );
        assert!(text.contains("All"), "{text}");
        assert!(text.contains("Workspace"), "{text}");
        assert!(text.contains("search:"), "{text}");
        assert!(text.contains("workspace one"), "{text}");
        assert!(
            !text.contains("elsewhere"),
            "rows outside the tab are hidden:\n{text}"
        );
        for line in &popup.lines {
            assert_eq!(
                columns(&line.to_string()),
                usize::from(popup.area.width),
                "every popup row is exactly the popup width: {line:?}"
            );
        }
    }

    #[test]
    fn render_says_when_the_search_matches_nothing() {
        let palette = ColorPalette::default_dark();
        let mut open = present(InteractionRequest::select_one(origin(), "pick", filtered()));
        type_str(&mut open, "zzz");
        let popup = open.render(Rect::new(0, 0, 80, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("nothing matches `zzz`"), "{text}");
    }

    #[test]
    fn a_multi_selection_toggles_with_space_and_submits_the_set() {
        let mut open = present(InteractionRequest::select_many(
            origin(),
            "pick tools",
            SelectSpec::many(no_defaults()).allows_none(),
        ));
        press(&mut open, KeyCode::Char(' '));
        assert_eq!(open.chosen().len(), 1, "space checks the highlighted row");
        press(&mut open, KeyCode::Down);
        assert_eq!(open.cursor(), 2, "the disabled row is skipped");
        press(&mut open, KeyCode::Char(' '));
        assert_eq!(open.chosen().len(), 2);
        press(&mut open, KeyCode::Char(' '));
        assert_eq!(open.chosen().len(), 1, "space again unchecks it");
        press(&mut open, KeyCode::Char(' '));
        match press(&mut open, KeyCode::Enter) {
            KeyOutcome::Submit(InteractionAnswer::SelectedMany { options, .. }) => {
                assert!(options.contains(&OptionId::new("other")));
                assert!(options.contains(&OptionId::new("free")));
            }
            other => panic!("expected a multi-selection, got {other:?}"),
        }
    }

    #[test]
    fn a_multi_selection_enforces_its_minimum_before_submitting() {
        let mut open = present(InteractionRequest::select_many(
            origin(),
            "pick two",
            SelectSpec::many(no_defaults()).bounds(2, Some(2)),
        ));
        press(&mut open, KeyCode::Char(' '));
        assert!(matches!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Redraw
        ));
        assert!(
            open.error()
                .is_some_and(|error| error.contains("at least 2"))
        );
        press(&mut open, KeyCode::Down);
        assert_eq!(open.cursor(), 2, "the disabled row is skipped");
        press(&mut open, KeyCode::Char(' '));
        assert!(matches!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(_)
        ));
    }

    #[test]
    fn notes_are_typed_into_a_field_reached_with_tab() {
        let request = InteractionRequest::select_one(
            origin(),
            "approve",
            SelectSpec::one(options()).with_notes(NotesSpec::new().required()),
        );
        let mut open = present(request);
        press(&mut open, KeyCode::Enter);
        assert!(
            open.error().is_some_and(|error| error.contains("required")),
            "required notes block a bare selection"
        );
        press(&mut open, KeyCode::Tab);
        assert_eq!(open.focus(), Focus::Notes);
        type_str(&mut open, "because");
        press(&mut open, KeyCode::Backspace);
        assert_eq!(open.notes(), "becaus");
        press(&mut open, KeyCode::Home);
        press(&mut open, KeyCode::Delete);
        assert_eq!(open.notes(), "ecaus");
        match press(&mut open, KeyCode::Enter) {
            KeyOutcome::Submit(InteractionAnswer::Selected { notes, .. }) => {
                assert_eq!(notes.as_deref(), Some("ecaus"));
            }
            other => panic!("expected a selection with notes, got {other:?}"),
        }
    }

    #[test]
    fn typing_while_the_list_is_focused_does_not_edit_the_notes() {
        let request = InteractionRequest::select_one(
            origin(),
            "pick",
            SelectSpec::one(options()).with_notes(NotesSpec::new()),
        );
        let mut open = present(request);
        type_str(&mut open, "abc");
        assert_eq!(open.notes(), "", "the list is focused, not the notes field");
    }

    #[test]
    fn a_text_request_edits_one_value_and_requires_it() {
        let mut open = present(InteractionRequest::text(
            origin(),
            "describe",
            TextSpec::new("message").optional(),
        ));
        assert_eq!(open.focus(), Focus::Text);
        assert!(matches!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(InteractionAnswer::Text { .. })
        ));
        type_str(&mut open, "hi");
        assert_eq!(open.text(), "hi");
        press(&mut open, KeyCode::Home);
        press(&mut open, KeyCode::Backspace);
        assert_eq!(open.text(), "hi", "backspace at the start is a no-op");
        press(&mut open, KeyCode::Delete);
        assert_eq!(open.text(), "i");
        press(&mut open, KeyCode::End);
        press(&mut open, KeyCode::Backspace);
        assert_eq!(open.text(), "");
    }

    #[test]
    fn an_empty_required_text_is_refused() {
        let mut open = present(InteractionRequest::text(
            origin(),
            "describe",
            TextSpec::new("message"),
        ));
        assert!(matches!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Redraw
        ));
        assert!(open.error().is_some());
    }

    #[test]
    fn the_character_limit_is_enforced_while_typing() {
        let mut open = present(InteractionRequest::text(
            origin(),
            "short",
            TextSpec::new("value").with_max_chars(3),
        ));
        type_str(&mut open, "abcd");
        assert_eq!(open.text(), "abc");
        assert!(
            open.error()
                .is_some_and(|error| error.contains("at most 3"))
        );
    }

    #[test]
    fn a_confirmation_answers_both_ways() {
        let spec = ConfirmSpec::new("run it", "do not run").detail("rm -rf build/");
        let mut open = present(InteractionRequest::confirm(origin(), "run?", spec.clone()));
        assert_eq!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(InteractionAnswer::confirmed(true))
        );
        let mut open = present(InteractionRequest::confirm(origin(), "run?", spec));
        assert_eq!(
            press(&mut open, KeyCode::Char('n')),
            KeyOutcome::Submit(InteractionAnswer::confirmed(false))
        );
    }

    #[test]
    fn a_dangerous_confirmation_puts_the_safe_choice_first() {
        let spec = ConfirmSpec::new("allow", "reject").dangerous();
        let mut open = present(InteractionRequest::confirm(origin(), "perm", spec));
        assert_eq!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(InteractionAnswer::confirmed(false)),
            "enter takes the safe row"
        );
    }

    #[test]
    fn a_form_moves_between_fields_and_submits_their_values() {
        let request = InteractionRequest::form(
            origin(),
            "configure",
            FormSpec::new(vec![
                harness_api::FormField::text("branch", "Branch").with_default("main"),
                harness_api::FormField::select(
                    "mode",
                    "Mode",
                    vec![
                        InteractionOption::new("fast", "Fast"),
                        InteractionOption::new("safe", "Safe"),
                    ],
                ),
            ]),
        );
        let mut open = present(request);
        assert_eq!(open.focus(), Focus::Field(0));
        press(&mut open, KeyCode::End);
        type_str(&mut open, "-2");
        press(&mut open, KeyCode::Tab);
        assert_eq!(open.focus(), Focus::Field(1));
        press(&mut open, KeyCode::Down);
        let answer = match press(&mut open, KeyCode::Enter) {
            KeyOutcome::Submit(InteractionAnswer::Form { values }) => values,
            other => panic!("expected a form, got {other:?}"),
        };
        assert_eq!(answer.get("branch").map(String::as_str), Some("main-2"));
        assert_eq!(answer.get("mode").map(String::as_str), Some("safe"));
    }

    #[test]
    fn a_missing_required_form_field_is_refused() {
        let request = InteractionRequest::form(
            origin(),
            "configure",
            FormSpec::new(vec![harness_api::FormField::text("branch", "Branch")]),
        );
        let mut open = present(request);
        assert!(matches!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Redraw
        ));
        assert!(open.error().is_some_and(|error| error.contains("required")));
        type_str(&mut open, "main");
        assert!(matches!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(_)
        ));
    }

    #[test]
    fn escape_cancels_only_when_the_request_allows_it() {
        let mut open = present(InteractionRequest::select_one(
            origin(),
            "pick",
            SelectSpec::one(options()),
        ));
        assert_eq!(press(&mut open, KeyCode::Esc), KeyOutcome::Cancel);

        let mut open = present(
            InteractionRequest::select_one(origin(), "pick", SelectSpec::one(options()))
                .without_cancel(),
        );
        assert_eq!(press(&mut open, KeyCode::Esc), KeyOutcome::Redraw);
        assert!(
            open.error()
                .is_some_and(|error| error.contains("cannot be cancelled"))
        );
    }

    #[test]
    fn ctrl_chords_are_left_to_the_interface() {
        let mut open = present(InteractionRequest::text(
            origin(),
            "value",
            TextSpec::new("value"),
        ));
        let outcome = open.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert_eq!(outcome, KeyOutcome::Redraw);
        assert!(open.text().is_empty());
    }

    /// Two providers, so a sectioned list has more than one heading.
    fn sectioned() -> SelectSpec {
        SelectSpec::one(vec![
            InteractionOption::new("a1", "Alpha One")
                .described("first of alpha")
                .in_section("alpha"),
            InteractionOption::new("a2", "Alpha Two").in_section("alpha"),
            InteractionOption::new("b1", "Beta One").in_section("beta"),
            InteractionOption::new("b2", "Beta Two")
                .disabled("retired")
                .in_section("beta"),
        ])
        .with_sections([
            SelectSection::new("alpha", "Provider Alpha"),
            SelectSection::new("beta", "Provider Beta").described("the second provider"),
        ])
        .searchable()
    }

    #[test]
    fn render_groups_the_options_under_their_section_headings() {
        let palette = ColorPalette::default_dark();
        let open = present(InteractionRequest::select_one(
            origin(),
            "pick a model",
            sectioned(),
        ));
        let popup = open.render(Rect::new(0, 0, 60, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let alpha = text.find("Provider Alpha").expect("the first heading");
        let first = text.find("Alpha One").expect("the first option");
        let beta = text.find("Provider Beta").expect("the second heading");
        let second = text.find("Beta One").expect("the beta option");
        assert!(alpha < first && first < beta && beta < second, "{text}");
        assert!(
            text.contains("the second provider"),
            "a heading carries its description:\n{text}"
        );
        assert!(
            !text.contains("retired") || text.contains("disabled: retired"),
            "a disabled option keeps its reason:\n{text}"
        );
        assert_eq!(
            open.rows().len(),
            7,
            "2 headings, 2 gaps, 3 enabled options"
        );
    }

    #[test]
    fn the_search_matches_a_heading_and_narrows_to_that_section() {
        let palette = ColorPalette::default_dark();
        let mut open = present(InteractionRequest::select_one(
            origin(),
            "pick a model",
            sectioned(),
        ));
        type_str(&mut open, "something");
        assert!(
            open.visible_indices().is_empty(),
            "nothing matches that query"
        );
        open.query.clear();
        type_str(&mut open, "beta");
        assert_eq!(
            open.visible_indices(),
            vec![2, 3],
            "the heading is a way to find its options"
        );
        let popup = open.render(Rect::new(0, 0, 60, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Provider Beta"), "{text}");
        assert!(
            !text.contains("Provider Alpha") && !text.contains("Alpha One"),
            "the other section is hidden with its options:\n{text}"
        );
        // Clearing the query restores both sections.
        for _ in 0..4 {
            press(&mut open, KeyCode::Backspace);
        }
        assert_eq!(open.visible_indices().len(), 4);
    }

    #[test]
    fn a_sectioned_list_scrolls_by_rendered_rows() {
        let mut open = present(InteractionRequest::select_one(
            origin(),
            "pick",
            SelectSpec::one(
                (0..20)
                    .map(|index| {
                        InteractionOption::new(format!("o{index}"), format!("Option {index}"))
                            .in_section(if index < 10 { "one" } else { "two" })
                    })
                    .collect::<Vec<_>>(),
            )
            .with_sections([
                SelectSection::new("one", "First ten"),
                SelectSection::new("two", "Second ten"),
            ]),
        ));
        // Rows: heading, 10 options, gap, heading, 10 options = 23.
        assert_eq!(open.rows().len(), 23);
        for _ in 0..12 {
            press(&mut open, KeyCode::Down);
        }
        assert_eq!(open.cursor(), 12);
        // Row 15 is the highlight: heading, ten options, gap, heading, then the
        // third option of the second section. The window follows it, so the
        // scroll offset counts rendered rows, not options.
        assert_eq!(open.scroll(), 6, "scroll counts rendered rows, not options");
        let palette = ColorPalette::default_dark();
        let popup = open.render(Rect::new(0, 0, 60, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("❯ Option 12"), "{text}");
        assert!(text.contains("Second ten"), "{text}");
    }

    #[test]
    fn the_default_row_is_in_view_when_the_list_opens() {
        let palette = ColorPalette::default_dark();
        let options = (0..40)
            .map(|index| {
                let mut option =
                    InteractionOption::new(format!("o{index}"), format!("Row {index}"));
                if index == 33 {
                    option = option.default_selected();
                }
                option
            })
            .collect::<Vec<_>>();
        let open = present(InteractionRequest::select_one(
            origin(),
            "pick",
            SelectSpec::one(options),
        ));
        assert_eq!(open.cursor(), 33);
        let popup = open.render(Rect::new(0, 0, 60, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("❯ Row 33"),
            "the default is highlighted on open:\n{text}"
        );
    }

    #[test]
    fn a_long_list_scrolls_to_keep_the_highlight_visible() {
        let options = (0..30)
            .map(|index| InteractionOption::new(format!("o{index}"), format!("Option {index}")))
            .collect::<Vec<_>>();
        let mut open = present(InteractionRequest::select_one(
            origin(),
            "pick",
            SelectSpec::one(options),
        ));
        for _ in 0..12 {
            press(&mut open, KeyCode::Down);
        }
        assert_eq!(open.cursor(), 12);
        assert_eq!(open.scroll(), 3, "the window follows the highlight");
        press(&mut open, KeyCode::PageUp);
        assert_eq!(open.cursor(), 2, "a page is ten rows");
        assert_eq!(open.scroll(), 2, "the highlight is the first visible row");
    }

    #[test]
    fn a_late_request_waits_behind_the_open_one() {
        let mut queue = Queue::new();
        queue.requested(pending(InteractionRequest::text(
            origin(),
            "first",
            TextSpec::new("value"),
        )));
        queue.requested(PendingInteraction {
            id: InteractionId::new("int-2"),
            request: InteractionRequest::text(origin(), "second", TextSpec::new("value")),
            session: None,
            created_at: 0,
        });
        assert_eq!(
            queue.open().map(|open| open.id().to_string()),
            Some("int-1".into())
        );
        assert_eq!(queue.waiting(), 1);
        queue.resolved(&InteractionId::new("int-1"));
        assert_eq!(
            queue.open().map(|open| open.id().to_string()),
            Some("int-2".into()),
            "the second request is presented after the first"
        );
    }

    #[test]
    fn a_request_announced_twice_is_only_presented_once() {
        let mut queue = Queue::new();
        let request = pending(InteractionRequest::text(
            origin(),
            "once",
            TextSpec::new("value"),
        ));
        queue.requested(request.clone());
        queue.requested(request);
        assert_eq!(queue.waiting(), 0);
        queue.close_open();
        assert!(queue.open().is_none());
    }

    #[test]
    fn render_marks_the_highlight_the_chosen_options_and_the_descriptions() {
        let palette = ColorPalette::default_dark();
        let open = present(InteractionRequest::select_many(
            origin(),
            "pick tools",
            SelectSpec::many(vec![
                InteractionOption::new("read", "Read").described("read files"),
                InteractionOption::new("write", "Write").disabled("read-only mode"),
                InteractionOption::new("bash", "Bash").default_selected(),
            ]),
        ));
        let popup = open.render(Rect::new(0, 0, 80, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("pick tools"), "{text}");
        assert!(
            text.contains("[x] Bash"),
            "the default is a checked row:\n{text}"
        );
        assert!(text.contains("[ ] Read"), "{text}");
        assert!(
            text.contains("read files"),
            "descriptions are shown:\n{text}"
        );
        assert!(text.contains("disabled: read-only mode"), "{text}");
        assert!(text.contains("1 selected"), "{text}");
        assert!(text.contains("esc cancel"), "{text}");
        for line in &popup.lines {
            assert_eq!(
                columns(&line.to_string()),
                usize::from(popup.area.width),
                "every popup row is exactly the popup width: {line:?}"
            );
        }
    }

    #[test]
    fn render_shows_the_focused_text_field_and_its_cursor() {
        let palette = ColorPalette::default_dark();
        let mut open = present(InteractionRequest::text(
            origin(),
            "describe the change",
            TextSpec::new("message").with_placeholder("one line"),
        ));
        let popup = open.render(Rect::new(0, 0, 80, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("describe the change"), "{text}");
        assert!(text.contains("message"), "{text}");
        assert!(
            text.contains("one line"),
            "the placeholder is shown:\n{text}"
        );
        assert!(popup.cursor.is_some(), "the text field owns the cursor");

        type_str(&mut open, "hello");
        let popup = open.render(Rect::new(0, 0, 80, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("hello"), "{text}");
        assert!(
            !text.contains("one line"),
            "the placeholder is gone:\n{text}"
        );
    }

    #[test]
    fn render_reports_a_refused_submission_inside_the_popup() {
        let palette = ColorPalette::default_dark();
        let mut open = present(InteractionRequest::text(
            origin(),
            "value",
            TextSpec::new("value"),
        ));
        press(&mut open, KeyCode::Enter);
        let popup = open.render(Rect::new(0, 0, 80, 30), &palette, IconPack::Ascii);
        let text = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("! "), "the error is shown:\n{text}");
        assert!(text.contains("required"), "{text}");
    }

    #[test]
    fn render_is_a_full_width_block_anchored_above_the_prompt() {
        let palette = ColorPalette::default_dark();
        let open = present(
            InteractionRequest::select_one(origin(), "Select a model", SelectSpec::one(options()))
                .with_description("resolved through the registry"),
        );
        let popup = open.render(Rect::new(0, 0, 64, 24), &palette, IconPack::Ascii);
        assert_eq!(popup.area.width, 64, "the block spans the whole area");
        assert_eq!(
            popup.area.y + popup.area.height,
            24,
            "the block sits on the bottom edge, right above the prompt line"
        );
        let rows = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert!(
            rows[0].chars().all(|c| c == '─') && rows[0].chars().count() == 64,
            "a rule opens the block"
        );
        assert!(rows[1].contains("Select a model"), "then the header");
        assert!(
            rows[rows.len() - 1].contains("↑↓ select · ⏎ confirm"),
            "and the key hints close it: {:?}",
            rows[rows.len() - 1]
        );
        assert!(
            !rows.iter().any(|row| row.contains('│')),
            "no side walls: this is a block in the prompt area, not a window"
        );
    }

    #[test]
    fn render_hides_the_body_before_the_header_and_the_hints() {
        let palette = ColorPalette::default_dark();
        let open = present(InteractionRequest::select_one(
            origin(),
            "Select a model",
            SelectSpec::one(options()),
        ));
        // Six rows: two of chrome, two body rows, a gap and the hints.
        let popup = open.render(Rect::new(0, 0, 40, 6), &palette, IconPack::Ascii);
        assert_eq!(popup.area.height, 6);
        assert_eq!(
            popup.area.y + popup.area.height,
            6,
            "still anchored to the bottom"
        );
        let rows = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert!(rows[1].contains("Select a model"), "{rows:?}");
        assert!(rows[2].contains("Flint"), "the body starts: {rows:?}");
        assert!(
            rows[5].contains("↑↓ select"),
            "the hints keep their row: {rows:?}"
        );
        // Four rows: the body is dropped before the header or the hints are.
        let popup = open.render(Rect::new(0, 0, 40, 4), &palette, IconPack::Ascii);
        assert_eq!(popup.area.height, 3);
        let rows = popup
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        assert!(rows[1].contains("Select a model"), "{rows:?}");
        assert!(rows[2].contains("↑↓ select"), "{rows:?}");
        assert!(
            !rows.iter().any(|row| row.contains("Flint")),
            "no room for the body: {rows:?}"
        );
    }

    #[test]
    fn render_fits_the_screen() {
        let palette = ColorPalette::default_dark();
        let open = present(InteractionRequest::select_one(
            origin(),
            "pick",
            SelectSpec::one(options()),
        ));
        let popup = open.render(Rect::new(2, 3, 30, 8), &palette, IconPack::Ascii);
        assert!(popup.area.width <= 30);
        assert!(popup.area.height <= 8);
        assert_eq!(popup.lines.len(), usize::from(popup.area.height));
    }
    #[test]
    fn a_local_picker_keeps_its_answer_out_of_the_runtime_path() {
        let mut queue = Queue::new();
        let picked = present(InteractionRequest::select_one(
            origin(),
            "switch session",
            SelectSpec::one(no_defaults()),
        ));
        assert!(queue.open_local(picked.pending.clone()));
        assert!(queue.is_local());
        assert!(
            !queue.open_local(pending(InteractionRequest::text(
                origin(),
                "second",
                TextSpec::new("value")
            ))),
            "a local picker never covers a request that is already open"
        );

        let Some(open) = queue.open_mut() else {
            panic!("the picker is open");
        };
        press(open, KeyCode::Down);
        match press(open, KeyCode::Enter) {
            KeyOutcome::Submit(answer) => queue.store_local_answer(answer),
            other => panic!("expected an answer, got {other:?}"),
        }
        assert!(!queue.is_open());
        assert!(!queue.is_local());
        assert_eq!(
            queue.take_local_answer(),
            Some(InteractionAnswer::selected("other")),
            "the answer is collected by the feature, not submitted to the runtime"
        );
        assert_eq!(queue.take_local_answer(), None, "it is taken once");
    }

    #[test]
    fn a_dismissed_local_picker_stores_nothing() {
        let mut queue = Queue::new();
        assert!(queue.open_local(pending(InteractionRequest::text(
            origin(),
            "local",
            TextSpec::new("value")
        ))));
        queue.close_open();
        assert_eq!(queue.take_local_answer(), None);
    }
    #[test]
    fn a_narrow_popup_clips_long_rows_inside_its_frame() {
        let palette = ColorPalette::default_dark();
        let open = present(InteractionRequest::select_many(
            origin(),
            "pick tools",
            SelectSpec::many(no_defaults()).with_notes(NotesSpec::new()),
        ));
        for width in [28u16, 34, 60] {
            let popup = open.render(Rect::new(0, 0, width, 20), &palette, IconPack::Ascii);
            for line in &popup.lines {
                assert_eq!(
                    columns(&line.to_string()),
                    usize::from(popup.area.width),
                    "at {width} columns every row is the popup width: {line:?}"
                );
            }
        }
    }

    #[test]
    fn a_secret_field_conceals_what_was_typed() {
        let mut open = present(InteractionRequest::text(
            origin(),
            "API key",
            TextSpec::new("API key").secret(),
        ));
        type_str(&mut open, "sk-live-secret");
        let palette = ColorPalette::default_dark();
        let popup = open.render(Rect::new(0, 0, 80, 20), &palette, IconPack::Ascii);
        let screen = popup
            .lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.to_string())
            .collect::<String>();
        assert!(
            !screen.contains("sk-live"),
            "the key is on screen: {screen}"
        );
        assert!(screen.contains('•'), "the field is masked: {screen}");
    }

    #[test]
    fn a_secret_field_still_answers_with_the_real_text() {
        let mut open = present(InteractionRequest::text(
            origin(),
            "API key",
            TextSpec::new("API key").secret(),
        ));
        type_str(&mut open, "abc");
        assert_eq!(
            press(&mut open, KeyCode::Enter),
            KeyOutcome::Submit(InteractionAnswer::text("abc"))
        );
    }

    #[test]
    fn an_ordinary_field_is_not_masked() {
        let mut open = present(InteractionRequest::text(
            origin(),
            "value",
            TextSpec::new("value"),
        ));
        type_str(&mut open, "visible");
        let palette = ColorPalette::default_dark();
        let popup = open.render(Rect::new(0, 0, 80, 20), &palette, IconPack::Ascii);
        let screen = popup
            .lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.to_string())
            .collect::<String>();
        assert!(screen.contains("visible"), "{screen}");
        assert!(!screen.contains('•'), "{screen}");
    }
}
