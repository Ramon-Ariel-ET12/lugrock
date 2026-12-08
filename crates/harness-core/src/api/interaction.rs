//! Frontend-agnostic interaction contract: structured user input the runtime
//! requests and any frontend renders with its own toolkit.
//!
//! The runtime never renders a dialog and a frontend never decides what an
//! answer means. A requester (a command, a tool, a hook, an extension) describes
//! *what* it needs as an [`InteractionRequest`]; the core assigns an id, keeps
//! the request pending, and hands it to the frontends that declared the kind;
//! the frontend returns an [`InteractionAnswer`]; the core validates it against
//! the request before the requester sees it.
//!
//! The types here carry no terminal, no widget and no transport: a Ratatui
//! interface, a web page and a desktop window all implement the same
//! [`InteractionHost`] surface. The one rule every frontend inherits is that a
//! missing answer is never an approval — a cancelled, timed-out or unreachable
//! request resolves as [`InteractionOutcome::Cancelled`] (or an error asking for
//! a request that no frontend can present), never as a positive answer.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::Timestamp;
use crate::api::error::HarnessError;

/// Stable identifier of one interaction request, assigned by the runtime.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InteractionId(String);

impl InteractionId {
    /// Wraps an id. Assigned by the runtime; requesters never choose one.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Borrows the id as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for InteractionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for InteractionId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// Stable identifier of one option inside a selection.
///
/// Answers carry these, never display labels: a label can be translated or
/// reworded without breaking a decision that was already made.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OptionId(String);

impl OptionId {
    /// Creates an option id (`"allow-once"`).
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Borrows the id as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OptionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for OptionId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for OptionId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

/// What kind of input a request needs, and the capability a frontend declares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum InteractionKind {
    /// Exactly one option.
    SelectOne,
    /// Zero or more options, bounded by the request.
    SelectMany,
    /// A yes/no decision with two labelled outcomes.
    Confirm,
    /// One free-text value.
    Text,
    /// Several labelled fields in one request.
    Form,
}

impl InteractionKind {
    /// The name used in events, logs and capability declarations.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SelectOne => "select_one",
            Self::SelectMany => "select_many",
            Self::Confirm => "confirm",
            Self::Text => "text",
            Self::Form => "form",
        }
    }

    /// Every kind this version of the contract defines.
    #[must_use]
    pub fn all() -> &'static [Self] {
        &[
            Self::SelectOne,
            Self::SelectMany,
            Self::Confirm,
            Self::Text,
            Self::Form,
        ]
    }
}

impl fmt::Display for InteractionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How prominently a frontend should present a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionSeverity {
    /// Ordinary input.
    #[default]
    Info,
    /// Worth reading twice (a destructive or expensive action).
    Warning,
    /// Security-relevant: a frontend may refuse to auto-dismiss it.
    Danger,
}

/// Who asked for the interaction.
///
/// Attribution is kept separate from the request text so a frontend can show
/// which component and which agent or task is waiting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionOrigin {
    /// The requesting component (`"policy"`, `"model-picker"`, `"/model"`).
    pub component: String,
    /// The task or subagent the request belongs to, when it is not the session
    /// itself.
    pub task: Option<String>,
}

impl InteractionOrigin {
    /// An origin for a named component.
    #[must_use]
    pub fn new(component: impl Into<String>) -> Self {
        Self {
            component: component.into(),
            task: None,
        }
    }

    /// Attaches the task or subagent this request belongs to.
    #[must_use]
    pub fn task(mut self, task: impl Into<String>) -> Self {
        self.task = Some(task.into());
        self
    }
}

/// One selectable option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionOption {
    /// Stable identifier the answer carries.
    pub id: OptionId,
    /// Text the user reads.
    pub label: String,
    /// One line of explanation under the label.
    pub description: Option<String>,
    /// Why the option cannot be chosen; `None` means it is available.
    pub disabled: Option<String>,
    /// Preselected when the interaction opens.
    pub default: bool,
    /// Section this option is grouped under, when the list is sectioned.
    ///
    /// Must name a section of the request's `SelectSpec`; a frontend renders a
    /// header per section, in the spec's order, and keeps this order inside it.
    #[serde(default)]
    pub section: Option<String>,
}

impl InteractionOption {
    /// An enabled option.
    #[must_use]
    pub fn new(id: impl Into<OptionId>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            disabled: None,
            default: false,
            section: None,
        }
    }

    /// Adds a description line.
    #[must_use]
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Marks the option unavailable, with the reason shown to the user.
    #[must_use]
    pub fn disabled(mut self, reason: impl Into<String>) -> Self {
        self.disabled = Some(reason.into());
        self
    }

    /// Preselects the option.
    #[must_use]
    pub fn default_selected(mut self) -> Self {
        self.default = true;
        self
    }

    /// Groups the option under a section of the request.
    #[must_use]
    pub fn in_section(mut self, section: impl Into<String>) -> Self {
        self.section = Some(section.into());
        self
    }

    /// True when the option can be chosen.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.disabled.is_none()
    }
}

/// An optional free-text field beside a selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotesSpec {
    /// Field label (`"Additional notes"`).
    pub label: String,
    /// One line of explanation.
    pub description: Option<String>,
    /// Example text shown while the field is empty.
    pub placeholder: Option<String>,
    /// Refuse an empty value when true.
    pub required: bool,
    /// Refuse a longer value when set.
    pub max_chars: Option<usize>,
}

impl NotesSpec {
    /// An optional notes field with the default label.
    #[must_use]
    pub fn new() -> Self {
        Self {
            label: "Additional notes".to_string(),
            description: None,
            placeholder: None,
            required: false,
            max_chars: None,
        }
    }

    /// A notes field that must be filled in.
    #[must_use]
    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }

    /// Overrides the label.
    #[must_use]
    pub fn labelled(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

    /// Sets the placeholder.
    #[must_use]
    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    /// Bounds the length.
    #[must_use]
    pub fn with_max_chars(mut self, max_chars: usize) -> Self {
        self.max_chars = Some(max_chars);
        self
    }
}

impl Default for NotesSpec {
    fn default() -> Self {
        Self::new()
    }
}

/// One heading in a sectioned option list.
///
/// Sections group options under a heading (a provider, a directory, a kind) so a
/// long list stays readable. They are presentation only: an answer never names
/// one, and an option answers on its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectSection {
    /// Stable identifier options name in [`InteractionOption::section`].
    pub id: String,
    /// Text the user reads as the heading.
    pub label: String,
    /// One line of explanation under the heading.
    #[serde(default)]
    pub description: Option<String>,
}

impl SelectSection {
    /// A section with a heading and no description.
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
        }
    }

    /// Adds a line under the heading.
    #[must_use]
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

/// Options, selection bounds and an optional notes field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectSpec {
    /// Available options, in presentation order.
    pub options: Vec<InteractionOption>,
    /// Fewest selections that form a valid answer.
    pub min: usize,
    /// Most selections allowed, when unbounded is not desired.
    pub max: Option<usize>,
    /// Free text accepted next to the selection.
    pub notes: Option<NotesSpec>,
    /// Tabs the list can be narrowed to, in presentation order.
    ///
    /// A filter names the options it shows by id; the frontend renders one tab
    /// per filter and switches with the left/right keys. Empty (the default)
    /// means no tabs: every option is always shown.
    #[serde(default)]
    pub filters: Vec<SelectFilter>,
    /// True when the frontend offers a search line over the options.
    ///
    /// Search matches the label, the description and the option id, without
    /// regard to case. A frontend that cannot search ignores it.
    #[serde(default)]
    pub searchable: bool,
    /// Headings the options are grouped under, in presentation order.
    ///
    /// Empty (the default) means a flat list; options then carry no section. A
    /// section with no visible option is not rendered.
    #[serde(default)]
    pub sections: Vec<SelectSection>,
}

/// One tab of a list: a label and the options it contains.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectFilter {
    /// Stable identifier the frontend reports (a filter is never an answer).
    pub id: String,
    /// Text the user reads on the tab.
    pub label: String,
    /// Options shown under this filter, in the spec's order.
    ///
    /// Empty means every option. An id that names no option is ignored, so a
    /// filter can be built before its options are.
    #[serde(default)]
    pub options: Vec<OptionId>,
}

impl SelectFilter {
    /// A filter that starts empty (every option until ids are added).
    #[must_use]
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            options: Vec::new(),
        }
    }

    /// Adds the options this tab shows.
    #[must_use]
    pub fn with(mut self, options: impl IntoIterator<Item = OptionId>) -> Self {
        self.options.extend(options);
        self
    }

    /// Whether an option is shown under this filter.
    #[must_use]
    pub fn allows(&self, id: &OptionId) -> bool {
        self.options.is_empty() || self.options.contains(id)
    }
}

impl SelectSpec {
    /// A single-choice selection.
    #[must_use]
    pub fn one(options: Vec<InteractionOption>) -> Self {
        Self {
            options,
            min: 1,
            max: Some(1),
            notes: None,
            filters: Vec::new(),
            searchable: false,
            sections: Vec::new(),
        }
    }

    /// A multiple-choice selection; at least one option by default.
    #[must_use]
    pub fn many(options: Vec<InteractionOption>) -> Self {
        Self {
            options,
            min: 1,
            max: None,
            notes: None,
            filters: Vec::new(),
            searchable: false,
            sections: Vec::new(),
        }
    }

    /// Sets the selection bounds (clamped to at least one for `many`).
    #[must_use]
    pub fn bounds(mut self, min: usize, max: Option<usize>) -> Self {
        self.min = min;
        self.max = max;
        self
    }

    /// Allows an empty selection.
    #[must_use]
    pub fn allows_none(mut self) -> Self {
        self.min = 0;
        self
    }

    /// Adds an optional notes field.
    #[must_use]
    pub fn with_notes(mut self, notes: NotesSpec) -> Self {
        self.notes = Some(notes);
        self
    }

    /// Adds tabs to the list.
    #[must_use]
    pub fn with_filters(mut self, filters: impl IntoIterator<Item = SelectFilter>) -> Self {
        self.filters = filters.into_iter().collect();
        self
    }

    /// Offers a search line over the options.
    #[must_use]
    pub fn searchable(mut self) -> Self {
        self.searchable = true;
        self
    }

    /// Groups the list under headings, in this order.
    #[must_use]
    pub fn with_sections(mut self, sections: impl IntoIterator<Item = SelectSection>) -> Self {
        self.sections = sections.into_iter().collect();
        self
    }

    /// The section an option belongs to, when the spec is sectioned.
    #[must_use]
    pub fn section_of(&self, option: &InteractionOption) -> Option<&SelectSection> {
        let id = option.section.as_deref()?;
        self.sections.iter().find(|section| section.id == id)
    }

    /// Ids of the options selected by default.
    #[must_use]
    pub fn defaults(&self) -> Vec<OptionId> {
        self.options
            .iter()
            .filter(|option| option.default && option.is_enabled())
            .map(|option| option.id.clone())
            .collect()
    }

    fn option(&self, id: &OptionId) -> Option<&InteractionOption> {
        self.options.iter().find(|option| &option.id == id)
    }
}

/// A yes/no decision with explicit outcomes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmSpec {
    /// Label of the positive outcome.
    pub accept_label: String,
    /// Label of the negative outcome.
    pub reject_label: String,
    /// True when the positive outcome is destructive or privileged; a frontend
    /// renders it as the risky choice instead of the default.
    pub dangerous: bool,
    /// Context rows shown above the decision (the command, the path, the
    /// reason). Frontends render them as written.
    #[serde(default)]
    pub details: Vec<String>,
}

impl ConfirmSpec {
    /// A confirmation whose positive outcome is "yes".
    #[must_use]
    pub fn new(accept_label: impl Into<String>, reject_label: impl Into<String>) -> Self {
        Self {
            accept_label: accept_label.into(),
            reject_label: reject_label.into(),
            dangerous: false,
            details: Vec::new(),
        }
    }

    /// Marks the positive outcome as risky.
    #[must_use]
    pub fn dangerous(mut self) -> Self {
        self.dangerous = true;
        self
    }

    /// Adds one context row.
    #[must_use]
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.details.push(detail.into());
        self
    }
}

/// One free-text value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSpec {
    /// Field label.
    pub label: String,
    /// One line of explanation.
    pub description: Option<String>,
    /// Example text shown while the field is empty.
    pub placeholder: Option<String>,
    /// Initial value, placed in the field and editable.
    pub default: Option<String>,
    /// Refuse an empty value when true.
    pub required: bool,
    /// Refuse a longer value when set.
    pub max_chars: Option<usize>,
    /// Conceal the value on screen (a token, a password).
    ///
    /// The answer is still the real text; only the rendering changes, so a
    /// frontend that cannot conceal must refuse rather than echo a secret.
    #[serde(default)]
    pub secret: bool,
}

impl TextSpec {
    /// A required single-line field.
    #[must_use]
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            description: None,
            placeholder: None,
            default: None,
            required: true,
            max_chars: None,
            secret: false,
        }
    }

    /// Conceals the value on screen.
    #[must_use]
    pub fn secret(mut self) -> Self {
        self.secret = true;
        self
    }

    /// Allows an empty value.
    #[must_use]
    pub fn optional(mut self) -> Self {
        self.required = false;
        self
    }

    /// Sets the initial value.
    #[must_use]
    pub fn with_default(mut self, value: impl Into<String>) -> Self {
        self.default = Some(value.into());
        self
    }

    /// Sets the placeholder.
    #[must_use]
    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    /// Sets the description.
    #[must_use]
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Bounds the length.
    #[must_use]
    pub fn with_max_chars(mut self, max_chars: usize) -> Self {
        self.max_chars = Some(max_chars);
        self
    }
}

/// Identifier of one field in a form.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FieldId(String);

impl FieldId {
    /// Creates a field id (`"branch"`).
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Borrows the id as a string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FieldId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<&str> for FieldId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

/// What one form field collects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FormFieldKind {
    /// Free text.
    Text {
        /// Example text shown while the field is empty.
        placeholder: Option<String>,
        /// Initial value.
        default: Option<String>,
        /// Refuse a longer value when set.
        max_chars: Option<usize>,
    },
    /// One of the given options.
    Select {
        /// Available options.
        options: Vec<InteractionOption>,
        /// Preselected option.
        default: Option<OptionId>,
    },
}

/// One labelled field of a composite form.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormField {
    /// Stable identifier the answer map is keyed by.
    pub id: FieldId,
    /// Text the user reads.
    pub label: String,
    /// One line of explanation.
    pub description: Option<String>,
    /// Refuse an empty value when true.
    pub required: bool,
    /// What the field collects.
    pub kind: FormFieldKind,
}

impl FormField {
    /// A required text field.
    #[must_use]
    pub fn text(id: impl Into<FieldId>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            required: true,
            kind: FormFieldKind::Text {
                placeholder: None,
                default: None,
                max_chars: None,
            },
        }
    }

    /// A single-choice field.
    #[must_use]
    pub fn select(
        id: impl Into<FieldId>,
        label: impl Into<String>,
        options: Vec<InteractionOption>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            description: None,
            required: true,
            kind: FormFieldKind::Select {
                options,
                default: None,
            },
        }
    }

    /// Allows the field to stay empty.
    #[must_use]
    pub fn optional(mut self) -> Self {
        self.required = false;
        self
    }

    /// Sets the description.
    #[must_use]
    pub fn described(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the placeholder of a text field.
    #[must_use]
    pub fn with_placeholder(mut self, placeholder: impl Into<String>) -> Self {
        if let FormFieldKind::Text {
            placeholder: slot, ..
        } = &mut self.kind
        {
            *slot = Some(placeholder.into());
        }
        self
    }

    /// Sets the initial value of a text field.
    #[must_use]
    pub fn with_default(mut self, value: impl Into<String>) -> Self {
        if let FormFieldKind::Text { default, .. } = &mut self.kind {
            *default = Some(value.into());
        }
        self
    }

    /// Preselects an option of a select field.
    #[must_use]
    pub fn with_default_option(mut self, option: impl Into<OptionId>) -> Self {
        if let FormFieldKind::Select { default, .. } = &mut self.kind {
            *default = Some(option.into());
        }
        self
    }

    /// Bounds the length of a text field.
    #[must_use]
    pub fn with_max_chars(mut self, max_chars: usize) -> Self {
        if let FormFieldKind::Text {
            max_chars: slot, ..
        } = &mut self.kind
        {
            *slot = Some(max_chars);
        }
        self
    }
}

/// Several fields answered in one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FormSpec {
    /// Fields, in presentation order.
    pub fields: Vec<FormField>,
}

impl FormSpec {
    /// A form of the given fields.
    #[must_use]
    pub fn new(fields: Vec<FormField>) -> Self {
        Self { fields }
    }

    /// The field with this id.
    #[must_use]
    pub fn field(&self, id: &FieldId) -> Option<&FormField> {
        self.fields.iter().find(|field| &field.id == id)
    }
}

/// What the requester wants to know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InteractionBody {
    /// Exactly one option.
    SelectOne(SelectSpec),
    /// Several options within the request's bounds.
    SelectMany(SelectSpec),
    /// A yes/no decision.
    Confirm(ConfirmSpec),
    /// One free-text value.
    Text(TextSpec),
    /// A composite form.
    Form(FormSpec),
}

impl InteractionBody {
    /// The kind a frontend must declare to present this body.
    #[must_use]
    pub fn kind(&self) -> InteractionKind {
        match self {
            Self::SelectOne(_) => InteractionKind::SelectOne,
            Self::SelectMany(_) => InteractionKind::SelectMany,
            Self::Confirm(_) => InteractionKind::Confirm,
            Self::Text(_) => InteractionKind::Text,
            Self::Form(_) => InteractionKind::Form,
        }
    }
}

/// What the runtime asks the user, independent of any interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionRequest {
    /// Component and task the request comes from.
    pub origin: InteractionOrigin,
    /// One-line question shown as the heading.
    pub title: String,
    /// Longer explanation under the heading.
    pub description: Option<String>,
    /// The input this request needs.
    pub body: InteractionBody,
    /// How prominently to present it.
    pub severity: InteractionSeverity,
    /// Whether the user may dismiss the request. A request that must be
    /// answered sets this to `false`; the runtime refuses a cancellation then.
    pub allow_cancel: bool,
    /// Resolve as cancelled after this many milliseconds.
    pub timeout_ms: Option<u64>,
}

impl InteractionRequest {
    /// A request with the given body, cancellable, with no timeout.
    #[must_use]
    pub fn new(origin: InteractionOrigin, title: impl Into<String>, body: InteractionBody) -> Self {
        Self {
            origin,
            title: title.into(),
            description: None,
            body,
            severity: InteractionSeverity::Info,
            allow_cancel: true,
            timeout_ms: None,
        }
    }

    /// A single-choice request.
    #[must_use]
    pub fn select_one(
        origin: InteractionOrigin,
        title: impl Into<String>,
        spec: SelectSpec,
    ) -> Self {
        Self::new(origin, title, InteractionBody::SelectOne(spec))
    }

    /// A multiple-choice request.
    #[must_use]
    pub fn select_many(
        origin: InteractionOrigin,
        title: impl Into<String>,
        spec: SelectSpec,
    ) -> Self {
        Self::new(origin, title, InteractionBody::SelectMany(spec))
    }

    /// A confirmation request.
    #[must_use]
    pub fn confirm(origin: InteractionOrigin, title: impl Into<String>, spec: ConfirmSpec) -> Self {
        Self::new(origin, title, InteractionBody::Confirm(spec))
    }

    /// A text request.
    #[must_use]
    pub fn text(origin: InteractionOrigin, title: impl Into<String>, spec: TextSpec) -> Self {
        Self::new(origin, title, InteractionBody::Text(spec))
    }

    /// A form request.
    #[must_use]
    pub fn form(origin: InteractionOrigin, title: impl Into<String>, spec: FormSpec) -> Self {
        Self::new(origin, title, InteractionBody::Form(spec))
    }

    /// Sets the description.
    #[must_use]
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the severity.
    #[must_use]
    pub fn with_severity(mut self, severity: InteractionSeverity) -> Self {
        self.severity = severity;
        self
    }

    /// Makes the request mandatory: the user cannot dismiss it.
    #[must_use]
    pub fn without_cancel(mut self) -> Self {
        self.allow_cancel = false;
        self
    }

    /// Resolves as cancelled after the given number of milliseconds.
    #[must_use]
    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    /// The kind a frontend must declare to present this request.
    #[must_use]
    pub fn kind(&self) -> InteractionKind {
        self.body.kind()
    }

    /// Checks the request is answerable on its own terms.
    ///
    /// Called by the runtime before a request is accepted, so a malformed request
    /// fails at its source instead of reaching a frontend that cannot render it.
    pub fn validate(&self) -> Result<(), InteractionError> {
        if self.title.trim().is_empty() {
            return Err(InteractionError::invalid_request(
                "a request needs a non-empty title",
            ));
        }
        if self.origin.component.trim().is_empty() {
            return Err(InteractionError::invalid_request(
                "a request needs a non-empty origin component",
            ));
        }
        if self.timeout_ms == Some(0) {
            return Err(InteractionError::invalid_request(
                "a timeout of zero can never be answered",
            ));
        }
        match &self.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => {
                validate_select(&self.body, spec)?;
            }
            InteractionBody::Confirm(spec) => {
                if spec.accept_label.trim().is_empty() || spec.reject_label.trim().is_empty() {
                    return Err(InteractionError::invalid_request(
                        "a confirmation needs a label for each outcome",
                    ));
                }
            }
            InteractionBody::Text(spec) => validate_text(spec)?,
            InteractionBody::Form(spec) => {
                if spec.fields.is_empty() {
                    return Err(InteractionError::invalid_request(
                        "a form needs at least one field",
                    ));
                }
                let mut seen = BTreeSet::new();
                for field in &spec.fields {
                    if field.id.as_str().trim().is_empty() {
                        return Err(InteractionError::invalid_request(
                            "a form field needs a non-empty id",
                        ));
                    }
                    if !seen.insert(field.id.clone()) {
                        return Err(InteractionError::invalid_request(format!(
                            "duplicate form field id `{}`",
                            field.id
                        )));
                    }
                    if field.label.trim().is_empty() {
                        return Err(InteractionError::invalid_request(format!(
                            "form field `{}` needs a label",
                            field.id
                        )));
                    }
                    match &field.kind {
                        FormFieldKind::Select { options, default } => {
                            validate_options(options)?;
                            if let Some(default) = default {
                                match options.iter().find(|option| &option.id == default) {
                                    Some(option) if option.is_enabled() => {}
                                    Some(_) => {
                                        return Err(InteractionError::invalid_request(format!(
                                            "form field `{}` preselects a disabled option",
                                            field.id
                                        )));
                                    }
                                    None => {
                                        return Err(InteractionError::invalid_request(format!(
                                            "form field `{}` preselects an unknown option",
                                            field.id
                                        )));
                                    }
                                }
                            }
                            if field.required && !options.iter().any(InteractionOption::is_enabled)
                            {
                                return Err(InteractionError::invalid_request(format!(
                                    "required form field `{}` has no enabled option",
                                    field.id
                                )));
                            }
                        }
                        FormFieldKind::Text {
                            default, max_chars, ..
                        } => {
                            if let Some(max_chars) = max_chars
                                && *max_chars == 0
                            {
                                return Err(InteractionError::invalid_request(format!(
                                    "form field `{}` allows no characters",
                                    field.id
                                )));
                            }
                            if let (Some(default), Some(max_chars)) = (default, max_chars)
                                && default.chars().count() > *max_chars
                            {
                                return Err(InteractionError::invalid_request(format!(
                                    "form field `{}` default is longer than its limit",
                                    field.id
                                )));
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Checks an answer against this request.
    ///
    /// The runtime calls this before a requester sees an answer, and a frontend
    /// may call it to explain a problem before submitting. It is the only place
    /// that decides whether an answer is valid, so every frontend rejects the
    /// same answers.
    pub fn validate_answer(&self, answer: &InteractionAnswer) -> Result<(), InteractionError> {
        if let InteractionAnswer::Cancelled { reason } = answer {
            if !self.allow_cancel {
                return Err(InteractionError::invalid_answer(
                    "this interaction cannot be cancelled",
                ));
            }
            check_text_bounds(reason.as_deref(), None, "cancellation reason")?;
            return Ok(());
        }
        match (&self.body, answer) {
            (InteractionBody::SelectOne(spec), InteractionAnswer::Selected { option, notes }) => {
                match spec.option(option) {
                    Some(found) if found.is_enabled() => {}
                    Some(_) => {
                        return Err(InteractionError::invalid_answer(format!(
                            "option `{option}` is disabled"
                        )));
                    }
                    None => {
                        return Err(InteractionError::invalid_answer(format!(
                            "unknown option `{option}`"
                        )));
                    }
                }
                validate_notes(spec, notes.as_deref())
            }
            (
                InteractionBody::SelectMany(spec),
                InteractionAnswer::SelectedMany { options, notes },
            ) => {
                let mut seen = BTreeSet::new();
                for option in options {
                    if !seen.insert(option) {
                        return Err(InteractionError::invalid_answer(format!(
                            "option `{option}` was selected twice"
                        )));
                    }
                    match spec.option(option) {
                        Some(found) if found.is_enabled() => {}
                        Some(_) => {
                            return Err(InteractionError::invalid_answer(format!(
                                "option `{option}` is disabled"
                            )));
                        }
                        None => {
                            return Err(InteractionError::invalid_answer(format!(
                                "unknown option `{option}`"
                            )));
                        }
                    }
                }
                if options.len() < spec.min {
                    return Err(InteractionError::invalid_answer(format!(
                        "select at least {}",
                        spec.min
                    )));
                }
                if let Some(max) = spec.max
                    && options.len() > max
                {
                    return Err(InteractionError::invalid_answer(format!(
                        "select at most {max}"
                    )));
                }
                validate_notes(spec, notes.as_deref())
            }
            (InteractionBody::Confirm(_), InteractionAnswer::Confirmed { .. }) => Ok(()),
            (InteractionBody::Text(spec), InteractionAnswer::Text { value }) => {
                let trimmed = value.trim();
                if spec.required && trimmed.is_empty() {
                    return Err(InteractionError::invalid_answer(format!(
                        "`{}` is required",
                        spec.label
                    )));
                }
                if let Some(max_chars) = spec.max_chars
                    && value.chars().count() > max_chars
                {
                    return Err(InteractionError::invalid_answer(format!(
                        "`{}` is longer than {max_chars} characters",
                        spec.label
                    )));
                }
                Ok(())
            }
            (InteractionBody::Form(spec), InteractionAnswer::Form { values }) => {
                for key in values.keys() {
                    if spec
                        .fields
                        .iter()
                        .all(|field| field.id.as_str() != key.as_str())
                    {
                        return Err(InteractionError::invalid_answer(format!(
                            "unknown form field `{key}`"
                        )));
                    }
                }
                for field in &spec.fields {
                    let value = values
                        .get(field.id.as_str())
                        .map(|value| value.trim())
                        .unwrap_or_default();
                    if field.required && value.is_empty() {
                        return Err(InteractionError::invalid_answer(format!(
                            "`{}` is required",
                            field.label
                        )));
                    }
                    match &field.kind {
                        FormFieldKind::Text { max_chars, .. } => {
                            if let Some(max_chars) = max_chars
                                && value.chars().count() > *max_chars
                            {
                                return Err(InteractionError::invalid_answer(format!(
                                    "`{}` is longer than {max_chars} characters",
                                    field.label
                                )));
                            }
                        }
                        FormFieldKind::Select { options, .. } => {
                            if value.is_empty() {
                                continue;
                            }
                            match options.iter().find(|option| option.id.as_str() == value) {
                                Some(option) if option.is_enabled() => {}
                                Some(_) => {
                                    return Err(InteractionError::invalid_answer(format!(
                                        "`{}` chose a disabled option `{value}`",
                                        field.label
                                    )));
                                }
                                None => {
                                    return Err(InteractionError::invalid_answer(format!(
                                        "`{}` chose an unknown option `{value}`",
                                        field.label
                                    )));
                                }
                            }
                        }
                    }
                }
                Ok(())
            }
            (body, answer) => Err(InteractionError::invalid_answer(format!(
                "a `{}` interaction cannot be answered with a `{}` answer",
                body.kind(),
                answer.kind()
            ))),
        }
    }

    /// The options of a selection request, empty for other kinds.
    #[must_use]
    pub fn options(&self) -> &[InteractionOption] {
        match &self.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => &spec.options,
            InteractionBody::Confirm(_) | InteractionBody::Text(_) | InteractionBody::Form(_) => {
                &[]
            }
        }
    }

    /// The option at `index`, when the body is a selection.
    #[must_use]
    pub fn option_at(&self, index: usize) -> Option<&InteractionOption> {
        self.options().get(index)
    }

    /// The selection spec, when the body selects one or many options.
    #[must_use]
    pub fn select_spec(&self) -> Option<&SelectSpec> {
        match &self.body {
            InteractionBody::SelectOne(spec) | InteractionBody::SelectMany(spec) => Some(spec),
            _ => None,
        }
    }

    /// The notes field, when the selection allows free text beside it.
    #[must_use]
    pub fn notes_spec(&self) -> Option<&NotesSpec> {
        self.select_spec().and_then(|spec| spec.notes.as_ref())
    }
}

fn validate_select(body: &InteractionBody, spec: &SelectSpec) -> Result<(), InteractionError> {
    validate_options(&spec.options)?;
    validate_sections(spec)?;
    let enabled = spec
        .options
        .iter()
        .filter(|option| option.is_enabled())
        .count();
    if let InteractionBody::SelectOne(_) = body {
        if spec.defaults().len() > 1 {
            return Err(InteractionError::invalid_request(
                "a single-choice request preselects more than one option",
            ));
        }
        return Ok(());
    }
    if spec.min > enabled {
        return Err(InteractionError::invalid_request(format!(
            "at least {} selections are required but only {enabled} option(s) are enabled",
            spec.min
        )));
    }
    if let Some(max) = spec.max {
        if max < spec.min {
            return Err(InteractionError::invalid_request(
                "the maximum is smaller than the minimum",
            ));
        }
        if spec.defaults().len() > max {
            return Err(InteractionError::invalid_request(
                "more options are preselected than the maximum allows",
            ));
        }
    }
    Ok(())
}

fn validate_sections(spec: &SelectSpec) -> Result<(), InteractionError> {
    if spec.sections.is_empty() {
        if let Some(option) = spec.options.iter().find(|option| option.section.is_some()) {
            return Err(InteractionError::invalid_request(format!(
                "option `{}` names section `{}`, but the request declares no sections",
                option.id,
                option.section.as_deref().unwrap_or_default()
            )));
        }
        return Ok(());
    }
    let mut seen = BTreeSet::new();
    for section in &spec.sections {
        if section.id.trim().is_empty() {
            return Err(InteractionError::invalid_request(
                "a section needs a non-empty id",
            ));
        }
        if section.label.trim().is_empty() {
            return Err(InteractionError::invalid_request(format!(
                "section `{}` needs a label",
                section.id
            )));
        }
        if !seen.insert(section.id.as_str()) {
            return Err(InteractionError::invalid_request(format!(
                "duplicate section id `{}`",
                section.id
            )));
        }
    }
    for option in &spec.options {
        let Some(section) = option.section.as_deref() else {
            return Err(InteractionError::invalid_request(format!(
                "option `{}` names no section, but the request declares sections",
                option.id
            )));
        };
        if !seen.contains(section) {
            return Err(InteractionError::invalid_request(format!(
                "option `{}` names unknown section `{section}`",
                option.id
            )));
        }
    }
    Ok(())
}

fn validate_options(options: &[InteractionOption]) -> Result<(), InteractionError> {
    if options.is_empty() {
        return Err(InteractionError::invalid_request(
            "a selection needs at least one option",
        ));
    }
    let mut seen = BTreeSet::new();
    for option in options {
        if option.id.as_str().trim().is_empty() {
            return Err(InteractionError::invalid_request(
                "an option needs a non-empty id",
            ));
        }
        if option.label.trim().is_empty() {
            return Err(InteractionError::invalid_request(format!(
                "option `{}` needs a label",
                option.id
            )));
        }
        if !seen.insert(&option.id) {
            return Err(InteractionError::invalid_request(format!(
                "duplicate option id `{}`",
                option.id
            )));
        }
    }
    if !options.iter().any(InteractionOption::is_enabled) {
        return Err(InteractionError::invalid_request(
            "every option is disabled, so the request cannot be answered",
        ));
    }
    Ok(())
}

fn validate_text(spec: &TextSpec) -> Result<(), InteractionError> {
    if spec.label.trim().is_empty() {
        return Err(InteractionError::invalid_request(
            "a text request needs a field label",
        ));
    }
    if let Some(max_chars) = spec.max_chars {
        if max_chars == 0 {
            return Err(InteractionError::invalid_request(
                "a text request that allows no characters can never be answered",
            ));
        }
        if let Some(default) = &spec.default
            && default.chars().count() > max_chars
        {
            return Err(InteractionError::invalid_request(
                "the default value is longer than the field allows",
            ));
        }
    }
    Ok(())
}

fn validate_notes(spec: &SelectSpec, notes: Option<&str>) -> Result<(), InteractionError> {
    let Some(spec) = &spec.notes else {
        return match notes {
            Some(text) if !text.trim().is_empty() => Err(InteractionError::invalid_answer(
                "this interaction does not accept notes",
            )),
            _ => Ok(()),
        };
    };
    let text = notes.unwrap_or_default();
    if spec.required && text.trim().is_empty() {
        return Err(InteractionError::invalid_answer(format!(
            "`{}` is required",
            spec.label
        )));
    }
    check_text_bounds(notes, spec.max_chars, &spec.label)
}

fn check_text_bounds(
    text: Option<&str>,
    max_chars: Option<usize>,
    label: &str,
) -> Result<(), InteractionError> {
    let Some(text) = text else {
        return Ok(());
    };
    if let Some(max_chars) = max_chars
        && text.chars().count() > max_chars
    {
        return Err(InteractionError::invalid_answer(format!(
            "`{label}` is longer than {max_chars} characters"
        )));
    }
    Ok(())
}

/// What the user answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InteractionAnswer {
    /// One selected option, with optional notes.
    Selected {
        /// The chosen option.
        option: OptionId,
        /// Free text entered beside the selection.
        notes: Option<String>,
    },
    /// Several selected options, with optional notes.
    SelectedMany {
        /// The chosen options.
        options: Vec<OptionId>,
        /// Free text entered beside the selection.
        notes: Option<String>,
    },
    /// A confirmation outcome.
    Confirmed {
        /// True for the positive outcome.
        accepted: bool,
    },
    /// A free-text value.
    Text {
        /// What the user typed.
        value: String,
    },
    /// Values of a composite form, keyed by field id.
    Form {
        /// One entry per answered field.
        values: BTreeMap<String, String>,
    },
    /// The user dismissed the request.
    Cancelled {
        /// Optional explanation.
        reason: Option<String>,
    },
}

impl InteractionAnswer {
    /// One selection.
    #[must_use]
    pub fn selected(option: impl Into<OptionId>) -> Self {
        Self::Selected {
            option: option.into(),
            notes: None,
        }
    }

    /// One selection plus notes.
    #[must_use]
    pub fn selected_with_notes(option: impl Into<OptionId>, notes: impl Into<String>) -> Self {
        Self::Selected {
            option: option.into(),
            notes: Some(notes.into()),
        }
    }

    /// Several selections.
    #[must_use]
    pub fn selected_many(options: Vec<OptionId>) -> Self {
        Self::SelectedMany {
            options,
            notes: None,
        }
    }

    /// Several selections plus notes.
    #[must_use]
    pub fn selected_many_with_notes(options: Vec<OptionId>, notes: impl Into<String>) -> Self {
        Self::SelectedMany {
            options,
            notes: Some(notes.into()),
        }
    }

    /// A confirmation outcome.
    #[must_use]
    pub fn confirmed(accepted: bool) -> Self {
        Self::Confirmed { accepted }
    }

    /// A free-text value.
    #[must_use]
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text {
            value: value.into(),
        }
    }

    /// Form values.
    #[must_use]
    pub fn form(values: BTreeMap<String, String>) -> Self {
        Self::Form { values }
    }

    /// Dismissal, with an optional reason.
    #[must_use]
    pub fn cancelled(reason: impl Into<String>) -> Self {
        Self::Cancelled {
            reason: Some(reason.into()),
        }
    }

    /// The answer kind, for messages and tests.
    #[must_use]
    pub fn kind(&self) -> InteractionKind {
        match self {
            // Cancellation is not a kind of input; it is reported as its own
            // variant so a requester cannot mistake it for a select request. It
            // borrows the single-choice label because nothing routes on it.
            Self::Selected { .. } | Self::Cancelled { .. } => InteractionKind::SelectOne,
            Self::SelectedMany { .. } => InteractionKind::SelectMany,
            Self::Confirmed { .. } => InteractionKind::Confirm,
            Self::Text { .. } => InteractionKind::Text,
            Self::Form { .. } => InteractionKind::Form,
        }
    }
}

/// A request the runtime accepted, with its id and session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInteraction {
    /// Assigned by the runtime; the id a response must carry.
    pub id: InteractionId,
    /// What the requester asked for.
    pub request: InteractionRequest,
    /// Session the request belongs to, when the runtime has one.
    pub session: Option<String>,
    /// When the runtime accepted the request.
    pub created_at: Timestamp,
}

/// A frontend's answer to one pending request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionResponse {
    /// The request being answered.
    pub id: InteractionId,
    /// The answer.
    pub answer: InteractionAnswer,
}

impl InteractionResponse {
    /// Wraps an answer for one request.
    #[must_use]
    pub fn new(id: impl Into<InteractionId>, answer: InteractionAnswer) -> Self {
        Self {
            id: id.into(),
            answer,
        }
    }
}

/// Why a pending request stopped waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CancellationReason {
    /// The user dismissed the request.
    User,
    /// The request's own timeout elapsed.
    TimedOut,
    /// The run or session was aborted.
    Aborted,
    /// The extensions were reloaded and the request no longer applies.
    Superseded,
    /// The harness is shutting down.
    ShuttingDown,
    /// The frontend closed without answering.
    Closed,
}

impl CancellationReason {
    /// The name used in logs and tests.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::TimedOut => "timed_out",
            Self::Aborted => "aborted",
            Self::Superseded => "superseded",
            Self::ShuttingDown => "shutting_down",
            Self::Closed => "closed",
        }
    }

    /// True when the cancellation means "the user could not be asked".
    ///
    /// A permission check must treat every reason as a refusal; this helper only
    /// separates the cases where no frontend could present the question.
    #[must_use]
    pub fn is_unavailable(self) -> bool {
        matches!(self, Self::Closed | Self::ShuttingDown | Self::Superseded)
    }
}

impl fmt::Display for CancellationReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The result the requester receives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InteractionOutcome {
    /// The user answered and the answer passed validation.
    Responded {
        /// The validated answer.
        answer: InteractionAnswer,
    },
    /// The request stopped waiting. Never an approval.
    Cancelled {
        /// Why it stopped.
        reason: CancellationReason,
        /// Detail from the requester or frontend, when there is one.
        detail: Option<String>,
    },
}

impl InteractionOutcome {
    /// Wraps a validated answer.
    #[must_use]
    pub fn responded(answer: InteractionAnswer) -> Self {
        Self::Responded { answer }
    }

    /// Wraps a cancellation.
    #[must_use]
    pub fn cancelled(reason: CancellationReason) -> Self {
        Self::Cancelled {
            reason,
            detail: None,
        }
    }

    /// Wraps a cancellation with a detail line.
    #[must_use]
    pub fn cancelled_with(reason: CancellationReason, detail: impl Into<String>) -> Self {
        Self::Cancelled {
            reason,
            detail: Some(detail.into()),
        }
    }

    /// The answer, when the user answered.
    #[must_use]
    pub fn answer(&self) -> Option<&InteractionAnswer> {
        match self {
            Self::Responded { answer } => Some(answer),
            Self::Cancelled { .. } => None,
        }
    }

    /// True when the user answered.
    #[must_use]
    pub fn is_answered(&self) -> bool {
        matches!(self, Self::Responded { .. })
    }

    /// The cancellation reason, when the request was cancelled.
    #[must_use]
    pub fn cancellation(&self) -> Option<CancellationReason> {
        match self {
            Self::Cancelled { reason, .. } => Some(*reason),
            Self::Responded { .. } => None,
        }
    }

    /// The selected option of a single-choice answer.
    #[must_use]
    pub fn selected(&self) -> Option<&OptionId> {
        match self.answer()? {
            InteractionAnswer::Selected { option, .. } => Some(option),
            _ => None,
        }
    }

    /// The confirmation outcome.
    #[must_use]
    pub fn accepted(&self) -> Option<bool> {
        match self.answer()? {
            InteractionAnswer::Confirmed { accepted } => Some(*accepted),
            _ => None,
        }
    }

    /// The text of a text answer.
    #[must_use]
    pub fn text(&self) -> Option<&str> {
        match self.answer()? {
            InteractionAnswer::Text { value } => Some(value.as_str()),
            _ => None,
        }
    }
}

/// Interaction lifecycle events, delivered through the harness event bus.
#[derive(Debug, Clone)]
pub struct InteractionEvent {
    /// What happened.
    pub kind: InteractionEventKind,
    /// The request concerned.
    pub pending: PendingInteraction,
    /// Present on `Resolved`: how it ended.
    pub outcome: Option<InteractionOutcome>,
}

/// Kinds of interaction event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionEventKind {
    /// A request is pending; a frontend that can present it should.
    Requested,
    /// A pending request was answered, cancelled or expired.
    Resolved,
}

/// How a request failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
#[non_exhaustive]
pub enum InteractionError {
    /// The request cannot be answered as written.
    #[error("invalid interaction request: {reason}")]
    InvalidRequest {
        /// What is wrong with it.
        reason: String,
    },
    /// No frontend is attached, so nothing can present the request.
    #[error("no frontend is attached to present a `{kind}` interaction")]
    NoFrontend {
        /// The kind that could not be presented.
        kind: InteractionKind,
    },
    /// Frontends are attached but none declared this kind.
    #[error("no attached frontend supports a `{kind}` interaction (attached: {frontends})")]
    Unsupported {
        /// The kind that could not be presented.
        kind: InteractionKind,
        /// Ids of the frontends that are attached.
        frontends: String,
    },
    /// No pending request carries that id in this session.
    #[error("unknown interaction request: {id}")]
    Unknown {
        /// The id that was answered.
        id: InteractionId,
    },
    /// The request was already answered or cancelled.
    #[error("interaction request {id} was already resolved")]
    AlreadyResolved {
        /// The id that was answered twice.
        id: InteractionId,
    },
    /// The answer does not satisfy the request.
    #[error("invalid interaction answer: {reason}")]
    InvalidAnswer {
        /// What is wrong with it.
        reason: String,
    },
}

impl InteractionError {
    /// Convenience constructor for a malformed request.
    pub fn invalid_request(reason: impl Into<String>) -> Self {
        Self::InvalidRequest {
            reason: reason.into(),
        }
    }

    /// Convenience constructor for an answer that does not fit.
    pub fn invalid_answer(reason: impl Into<String>) -> Self {
        Self::InvalidAnswer {
            reason: reason.into(),
        }
    }
}

/// The surface a component uses to ask, and a frontend uses to answer.
///
/// `FrontendApi` extends this trait, so a frontend has both halves; a tool, a
/// hook, a command or an extension receives an `Arc<dyn InteractionHost>` and can
/// only ask. Every method has a default that fails explicitly, so an
/// implementation that never asks still compiles and a missing answer is never
/// silently an approval.
#[async_trait]
pub trait InteractionHost: Send + Sync {
    /// Asks the user and waits for a validated answer.
    ///
    /// Returns an error when no attached frontend can present the kind, and
    /// [`InteractionOutcome::Cancelled`] when the request stopped waiting
    /// (dismissed, timed out, aborted, session ended).
    ///
    /// `cancel` is the caller's own cancellation — the run, the command or the
    /// tool that is waiting — so an abort retires the request instead of leaving
    /// it pending after nobody is listening any more.
    async fn request_interaction(
        &self,
        request: InteractionRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<InteractionOutcome, HarnessError> {
        let _ = cancel;
        Err(HarnessError::Interaction(InteractionError::NoFrontend {
            kind: request.kind(),
        }))
    }

    /// Answers a pending request.
    ///
    /// The runtime validates the answer against the request; an answer for an
    /// unknown, cancelled or already answered id is rejected, so a stale
    /// frontend can never resolve a newer request.
    async fn respond_interaction(&self, response: InteractionResponse) -> Result<(), HarnessError> {
        Err(HarnessError::Interaction(InteractionError::Unknown {
            id: response.id,
        }))
    }

    /// Stops waiting for a pending request. Always allowed: cancellation can
    /// never be mistaken for approval.
    async fn cancel_interaction(
        &self,
        id: &InteractionId,
        reason: CancellationReason,
        detail: Option<String>,
    ) -> Result<(), HarnessError> {
        let _ = (reason, detail);
        Err(HarnessError::Interaction(InteractionError::Unknown {
            id: id.clone(),
        }))
    }

    /// Requests that are still waiting, in creation order.
    ///
    /// A frontend that attaches after a request was created (or was restarted)
    /// uses this to pick the pending work up.
    fn pending_interactions(&self) -> Vec<PendingInteraction> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> Vec<InteractionOption> {
        vec![
            InteractionOption::new("free", "Flint").described("free tier"),
            InteractionOption::new("paid", "Deep").disabled("no credits"),
            InteractionOption::new("other", "Other").default_selected(),
        ]
    }

    fn one() -> InteractionRequest {
        InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick a model",
            SelectSpec::one(options()),
        )
    }

    #[test]
    fn a_single_choice_accepts_exactly_one_enabled_option() {
        let request = one();
        request.validate().expect("valid request");
        assert_eq!(
            request.validate_answer(&InteractionAnswer::selected("free")),
            Ok(())
        );
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::selected("paid")),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::selected("ghost")),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        let wrong_shape = request.validate_answer(&InteractionAnswer::selected_many(vec![
            "free".into(),
            "other".into(),
        ]));
        assert!(
            matches!(wrong_shape, Err(InteractionError::InvalidAnswer { .. })),
            "a select_one cannot be answered with a list: {wrong_shape:?}"
        );
    }

    #[test]
    fn notes_are_refused_when_the_request_has_no_notes_field() {
        let request = one();
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::selected_with_notes("free", "hi")),
            Err(InteractionError::InvalidAnswer { .. })
        ));
    }

    #[test]
    fn multi_selection_honours_bounds_and_rejects_duplicates() {
        let request = InteractionRequest::select_many(
            InteractionOrigin::new("test"),
            "pick tools",
            SelectSpec::many(options()).bounds(2, Some(2)),
        );
        request.validate().expect("valid");
        let below_minimum =
            request.validate_answer(&InteractionAnswer::selected_many(vec!["free".into()]));
        assert!(
            matches!(below_minimum, Err(InteractionError::InvalidAnswer { .. })),
            "below the minimum: {below_minimum:?}"
        );
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::selected_many(vec![
                "free".into(),
                "other".into()
            ])),
            Ok(())
        ));
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::selected_many(vec![
                "free".into(),
                "free".into()
            ])),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        let wrong_shape = request.validate_answer(&InteractionAnswer::selected("free"));
        assert!(
            matches!(wrong_shape, Err(InteractionError::InvalidAnswer { .. })),
            "a select_many cannot be answered with one value: {wrong_shape:?}"
        );
    }

    #[test]
    fn required_notes_are_enforced_and_optional_notes_are_kept() {
        let required = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "approve",
            SelectSpec::one(options()).with_notes(NotesSpec::new().required()),
        );
        assert!(matches!(
            required.validate_answer(&InteractionAnswer::selected("free")),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        assert!(matches!(
            required.validate_answer(&InteractionAnswer::selected_with_notes("free", "   ")),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        assert_eq!(
            required.validate_answer(&InteractionAnswer::selected_with_notes("free", "why")),
            Ok(())
        );

        let optional = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "choose",
            SelectSpec::one(options()).with_notes(NotesSpec::new()),
        );
        assert_eq!(
            optional.validate_answer(&InteractionAnswer::selected("free")),
            Ok(())
        );
    }

    #[test]
    fn a_disabled_option_cannot_be_answered() {
        let request = one();
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::selected("paid")),
            Err(InteractionError::InvalidAnswer { .. })
        ));
    }

    #[test]
    fn a_malformed_request_is_rejected_before_it_is_offered() {
        let empty = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::one(Vec::new()),
        );
        assert!(matches!(
            empty.validate(),
            Err(InteractionError::InvalidRequest { .. })
        ));

        let blank = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "  ",
            SelectSpec::one(options()),
        );
        assert!(matches!(
            blank.validate(),
            Err(InteractionError::InvalidRequest { .. })
        ));

        let duplicate = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::one(vec![
                InteractionOption::new("a", "A"),
                InteractionOption::new("a", "A again"),
            ]),
        );
        assert!(matches!(
            duplicate.validate(),
            Err(InteractionError::InvalidRequest { .. })
        ));

        let all_disabled = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::one(vec![InteractionOption::new("a", "A").disabled("no")]),
        );
        assert!(matches!(
            all_disabled.validate(),
            Err(InteractionError::InvalidRequest { .. })
        ));

        let impossible = InteractionRequest::select_many(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::many(vec![InteractionOption::new("a", "A")]).bounds(2, None),
        );
        assert!(matches!(
            impossible.validate(),
            Err(InteractionError::InvalidRequest { .. })
        ));
    }

    #[test]
    fn sections_group_the_options_and_are_checked() {
        let spec = SelectSpec::one(vec![
            InteractionOption::new("a", "A").in_section("alpha"),
            InteractionOption::new("b", "B").in_section("beta"),
        ])
        .with_sections([
            SelectSection::new("alpha", "Alpha"),
            SelectSection::new("beta", "Beta").described("the other one"),
        ]);
        let request = InteractionRequest::select_one(InteractionOrigin::new("test"), "pick", spec);
        request.validate().expect("a sectioned list is valid");
        let spec = request.select_spec().expect("a selection");
        let alpha = spec
            .section_of(&spec.options[0])
            .expect("the first section");
        assert_eq!(alpha.label, "Alpha");
        assert_eq!(
            spec.section_of(&spec.options[1])
                .and_then(|section| section.description.as_deref()),
            Some("the other one")
        );

        // An option that names no section, a section nothing names, a duplicate
        // and a blank label are all refused before a frontend sees the request.
        let unnamed = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::one(vec![InteractionOption::new("a", "A")])
                .with_sections([SelectSection::new("alpha", "Alpha")]),
        );
        assert!(unnamed.validate().is_err());

        let unknown = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::one(vec![InteractionOption::new("a", "A").in_section("nope")])
                .with_sections([SelectSection::new("alpha", "Alpha")]),
        );
        assert!(unknown.validate().is_err());

        let declared_only_section = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::one(vec![InteractionOption::new("a", "A").in_section("alpha")]),
        );
        assert!(
            declared_only_section.validate().is_err(),
            "a section without a declaration is refused"
        );

        let duplicate = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::one(vec![InteractionOption::new("a", "A").in_section("alpha")])
                .with_sections([
                    SelectSection::new("alpha", "Alpha"),
                    SelectSection::new("alpha", "Alpha again"),
                ]),
        );
        assert!(duplicate.validate().is_err());

        let blank = InteractionRequest::select_one(
            InteractionOrigin::new("test"),
            "pick",
            SelectSpec::one(vec![InteractionOption::new("a", "A").in_section("alpha")])
                .with_sections([SelectSection::new("alpha", "  ")]),
        );
        assert!(blank.validate().is_err());
    }

    #[test]
    fn a_text_request_checks_required_and_length() {
        let request = InteractionRequest::text(
            InteractionOrigin::new("test"),
            "describe the change",
            TextSpec::new("message")
                .with_placeholder("one line")
                .with_max_chars(5),
        );
        request.validate().expect("valid");
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::text("   ")),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::text("too long")),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        assert_eq!(
            request.validate_answer(&InteractionAnswer::text("ok")),
            Ok(())
        );
    }

    #[test]
    fn a_form_checks_every_field_and_refuses_unknown_keys() {
        let request = InteractionRequest::form(
            InteractionOrigin::new("test"),
            "configure",
            FormSpec::new(vec![
                FormField::text("branch", "Branch"),
                FormField::text("note", "Note").optional(),
            ]),
        );
        request.validate().expect("valid");
        let values = BTreeMap::from([("branch".to_string(), "main".to_string())]);
        assert_eq!(
            request.validate_answer(&InteractionAnswer::form(values.clone())),
            Ok(())
        );
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::form(BTreeMap::new())),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        let mut extra = values;
        extra.insert("ghost".into(), "x".into());
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::form(extra)),
            Err(InteractionError::InvalidAnswer { .. })
        ));
    }

    #[test]
    fn a_form_select_field_answers_with_an_option_id() {
        let request = InteractionRequest::form(
            InteractionOrigin::new("test"),
            "configure",
            FormSpec::new(vec![FormField::select(
                "mode",
                "Mode",
                vec![
                    InteractionOption::new("fast", "Fast"),
                    InteractionOption::new("safe", "Safe"),
                ],
            )]),
        );
        request.validate().expect("valid");
        assert_eq!(
            request.validate_answer(&InteractionAnswer::form(BTreeMap::from([(
                "mode".to_string(),
                "safe".to_string()
            )]))),
            Ok(())
        );
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::form(BTreeMap::from([(
                "mode".to_string(),
                "ghost".to_string()
            )]))),
            Err(InteractionError::InvalidAnswer { .. })
        ));
    }

    #[test]
    fn confirmation_reports_both_outcomes() {
        let request = InteractionRequest::confirm(
            InteractionOrigin::new("test"),
            "run it?",
            ConfirmSpec::new("run", "cancel").detail("rm -rf build/"),
        );
        request.validate().expect("valid");
        assert_eq!(
            request.validate_answer(&InteractionAnswer::confirmed(false)),
            Ok(())
        );
        assert_eq!(
            InteractionOutcome::responded(InteractionAnswer::confirmed(true)).accepted(),
            Some(true)
        );
    }

    #[test]
    fn a_mandatory_request_refuses_a_cancellation_answer() {
        let request = one().without_cancel();
        assert!(matches!(
            request.validate_answer(&InteractionAnswer::Cancelled { reason: None }),
            Err(InteractionError::InvalidAnswer { .. })
        ));
        assert!(!request.allow_cancel);
    }

    #[test]
    fn outcomes_distinguish_answers_from_cancellations() {
        let answered = InteractionOutcome::responded(InteractionAnswer::selected("free"));
        assert!(answered.is_answered());
        assert_eq!(answered.selected().map(OptionId::as_str), Some("free"));
        let cancelled = InteractionOutcome::cancelled(CancellationReason::TimedOut);
        assert!(!cancelled.is_answered());
        assert_eq!(cancelled.cancellation(), Some(CancellationReason::TimedOut));
        assert!(CancellationReason::Closed.is_unavailable());
        assert!(!CancellationReason::User.is_unavailable());
    }
}
