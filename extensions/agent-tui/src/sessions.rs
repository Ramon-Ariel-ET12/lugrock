//! The session picker: a local `SelectOne` the interface opens for itself.
//!
//! The runtime owns sessions (it lists, loads, claims and moves the execution
//! context); this module only builds the rows the shared interaction component
//! presents and applies the answer. Nothing here reads a session file.
//!
//! Two tabs narrow the list and never change it: **All** is every persisted
//! session, **Workspace** is the ones whose recorded workspace is exactly the
//! directory this interface is running in. Matching is on the canonical absolute
//! path the session recorded, so two directories that merely share a name are
//! not the same workspace.

use std::fmt::Write as _;

use harness_api::{
    FrontendApi, InteractionAnswer, InteractionId, InteractionOption, InteractionOrigin,
    InteractionRequest, OptionId, PendingInteraction, SelectFilter, SelectSpec, SessionSummary,
};

use crate::app::{AppState, LocalPicker};

/// Id of the synthetic request, so it never collides with a runtime one.
pub const PICKER_ID: &str = "session-picker";

/// Rows the picker offers before it stops listing.
///
/// The list is metadata only, but a thousand entries would be a wall of text and
/// an unbounded dialog; the newest are the ones a user wants.
pub const MAX_ROWS: usize = 200;

/// Widest title kept in a row label, in characters.
const TITLE_CHARS: usize = 64;

/// Ids of the picker's rows that are empty-state placeholders.
const NONE_YET: &str = "none-yet";
const NO_WORKSPACE: &str = "no-workspace";

/// Builds the picker for the sessions the runtime reports.
#[must_use]
pub fn request(app: &AppState, api: &dyn FrontendApi) -> PendingInteraction {
    build(app, api.sessions(), api.session_id())
}

/// Builds the picker from a session list, without a runtime.
///
/// Split out so the rows can be tested against exact metadata.
#[must_use]
pub fn build(
    app: &AppState,
    mut sessions: Vec<SessionSummary>,
    current: Option<String>,
) -> PendingInteraction {
    // The runtime lists newest first; sorting here keeps that promise true for
    // any frontend that assembles the list itself.
    sessions.sort_by(|left, right| {
        right
            .meta
            .updated_at
            .cmp(&left.meta.updated_at)
            .then_with(|| left.id().cmp(right.id()))
    });
    let workspace = std::fs::canonicalize(&app.root).unwrap_or_else(|_| app.root.clone());

    let mut options: Vec<InteractionOption> = Vec::new();
    let mut all_ids: Vec<OptionId> = Vec::new();
    let mut workspace_ids: Vec<OptionId> = Vec::new();
    let mut resumable = None;

    for session in sessions.iter().take(MAX_ROWS) {
        let id = OptionId::new(session.id());
        let option = row(session, current.as_deref());
        if resumable.is_none() && option.is_enabled() {
            resumable = Some(id.clone());
        }
        all_ids.push(id.clone());
        if session.meta.workspace == workspace {
            workspace_ids.push(id.clone());
        }
        options.push(option);
    }

    if all_ids.is_empty() {
        let placeholder = OptionId::new(NONE_YET);
        all_ids.push(placeholder.clone());
        options.push(
            InteractionOption::new(placeholder, "No sessions yet")
                .described("a session is saved when its first answer finishes")
                .disabled("nothing to resume"),
        );
    }
    if workspace_ids.is_empty() {
        let placeholder = OptionId::new(NO_WORKSPACE);
        workspace_ids.push(placeholder.clone());
        options.push(
            InteractionOption::new(placeholder, "No sessions in this workspace")
                .described(format!(
                    "sessions are matched by their directory, exactly: {}",
                    workspace.display()
                ))
                .disabled("nothing to resume here"),
        );
    }

    // The newest resumable session is one Enter away; placeholders stay
    // disabled, so they never become the default.
    if let Some(default) = &resumable
        && let Some(option) = options.iter_mut().find(|option| &option.id == default)
    {
        option.default = true;
    }

    let spec = SelectSpec::one(options).searchable().with_filters([
        SelectFilter::new("all", "All").with(all_ids),
        SelectFilter::new("workspace", "Workspace").with(workspace_ids),
    ]);
    let mut request =
        InteractionRequest::select_one(InteractionOrigin::new(PICKER_ID), "Resume a session", spec);
    request.description = Some(format!(
        "left/right switches tabs · type to search titles, directories and ids · \
         enter resumes · esc closes ({} session(s))",
        sessions.len()
    ));
    PendingInteraction {
        id: InteractionId::new(PICKER_ID),
        request,
        session: current,
        created_at: harness_api::now_millis(),
    }
}

/// One row for a persisted session, disabled when it cannot be resumed.
fn row(session: &SessionSummary, current: Option<&str>) -> InteractionOption {
    // The label is what the session is called: its name, else the first line of
    // the conversation. The id is in the description, where a directory belongs.
    let label = truncate(session.label(), TITLE_CHARS);
    let mut description = format!(
        "{} · {}",
        session.meta.workspace.display(),
        relative_time(session.meta.updated_at)
    );
    if let Some(model) = &session.meta.model {
        let _ = write!(description, " · {}/{}", model.provider, model.model);
    }
    let _ = write!(description, " · {} message(s)", session.meta.messages);
    let option = InteractionOption::new(OptionId::new(session.id()), label).described(description);
    if current == Some(session.id()) {
        return option.disabled("the session this harness is running");
    }
    if session.in_use {
        let pid = session.meta.active.map_or(0, |active| active.pid);
        return option.disabled(format!("in use by process {pid}"));
    }
    if !session.meta.workspace.is_dir() {
        return option
            .disabled("its workspace no longer exists; resuming would have nowhere to run");
    }
    option
}

/// Applies the picker's answer: a session id resumes, anything else is ignored.
///
/// Returns true when the interface should close, which resuming never does.
pub async fn apply_answer(
    app: &mut AppState,
    api: &dyn FrontendApi,
    answer: &InteractionAnswer,
) -> bool {
    let InteractionAnswer::Selected { option, .. } = answer else {
        return false;
    };
    let id = option.as_str();
    if matches!(id, NONE_YET | NO_WORKSPACE) {
        return false;
    }
    resume(app, api, id).await;
    false
}

/// Resumes `id` in place and reports the new session to the user.
///
/// Shared by the picker's answer and `/resume <id>`, so a stated id and a
/// chosen row cannot behave differently. Returns whether it resumed.
pub async fn resume(app: &mut AppState, api: &dyn FrontendApi, id: &str) -> bool {
    match api.resume_session(id).await {
        Ok(summary) => {
            let title = summary.meta.title.trim().to_string();
            // The interface follows the session: `@path` references and the
            // displayed directory are the resumed session's, not the old one's.
            app.root.clone_from(&summary.meta.workspace);
            app.scroll_back = 0;
            app.adopt_session(api.session_id());
            app.refresh(api.snapshot());
            app.record_notice(format!(
                "resumed `{}` · {}",
                if title.is_empty() {
                    summary.id()
                } else {
                    title.as_str()
                },
                summary.meta.workspace.display()
            ));
            true
        }
        Err(error) => {
            app.record_error(error.to_string());
            false
        }
    }
}

/// Opens the picker unless something else is already presented.
///
/// Returns whether it opened; the caller records the reason when it did not.
pub fn open(app: &mut AppState, api: &dyn FrontendApi) -> bool {
    let pending = request(app, api);
    if !app.interactions.open_local(pending) {
        return false;
    }
    app.local_picker = Some(LocalPicker::Sessions);
    true
}

/// A compact age, so a row fits on one line.
fn relative_time(updated_at: i64) -> String {
    let elapsed = harness_api::now_millis().saturating_sub(updated_at).max(0);
    let minutes = elapsed / 60_000;
    if minutes < 1 {
        "just now".to_string()
    } else if minutes < 60 {
        format!("{minutes} min ago")
    } else if minutes < 24 * 60 {
        format!("{} h ago", minutes / 60)
    } else {
        format!("{} d ago", minutes / (24 * 60))
    }
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(limit.saturating_sub(1)).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use harness_api::{
        ActiveSession, AgentSnapshot, AgentStatus, ContextUsage, QueueSnapshot, SessionMeta,
        ThinkingLevel, UsageTotals,
    };

    use super::*;

    fn meta(id: &str, title: &str, workspace: &str, updated_at: i64) -> SessionMeta {
        SessionMeta {
            version: 1,
            id: id.into(),
            name: String::new(),
            title: title.into(),
            workspace: PathBuf::from(workspace),
            created_at: updated_at,
            updated_at,
            model: None,
            messages: 4,
            active: None,
        }
    }

    fn summary(meta: SessionMeta, in_use: bool) -> SessionSummary {
        SessionSummary::new(meta, in_use)
    }

    fn rows(request: &PendingInteraction) -> (&[InteractionOption], &[SelectFilter]) {
        let harness_api::InteractionBody::SelectOne(spec) = &request.request.body else {
            panic!("select one");
        };
        (&spec.options, &spec.filters)
    }

    fn state_at(root: &str) -> AppState {
        AppState::with_root(
            AgentSnapshot {
                run_id: None,
                turn_index: 0,
                system_prompt: std::sync::Arc::from(""),
                model: None,
                thinking_level: ThinkingLevel::Off,
                tools: Vec::new(),
                messages: std::sync::Arc::new(Vec::new()),
                streaming_message: None,
                pending_tool_calls: Vec::new(),
                status: AgentStatus::Idle,
                error_message: None,
                usage: UsageTotals::default(),
                context: ContextUsage {
                    tokens: None,
                    context_window: 0,
                    percent: None,
                },
                credits: None,
                queues: QueueSnapshot::default(),
                extensions: Vec::new(),
                skills: Vec::new(),
                compaction: None,
            },
            PathBuf::from(root),
        )
    }

    fn request_for(
        state: &AppState,
        sessions: &[SessionSummary],
        current: Option<&str>,
    ) -> PendingInteraction {
        build(state, sessions.to_vec(), current.map(str::to_string))
    }

    /// A real directory: a row is only resumable when its workspace exists.
    fn temp_dir(label: &str) -> String {
        let dir = std::env::temp_dir().join(format!(
            "tui-sessions-{label}-{}-{}",
            std::process::id(),
            harness_api::now_millis()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.display().to_string()
    }

    #[test]
    fn both_tabs_exist_and_the_workspace_tab_holds_only_this_directory() {
        let root = temp_dir("project");
        let other = temp_dir("other");
        let state = state_at(&root);
        let sessions = vec![
            summary(meta("a", "in this project", &root, 10), false),
            summary(meta("b", "elsewhere", &other, 20), false),
        ];
        let request = request_for(&state, &sessions, Some("a"));
        let (options, filters) = rows(&request);
        let workspace: Vec<&str> = filters[1].options.iter().map(OptionId::as_str).collect();
        assert_eq!(
            workspace,
            vec!["a"],
            "exact directory identity, not a prefix"
        );
        assert_eq!(filters[0].options.len(), 2, "All holds both");
        assert!(filters[0].options.iter().any(|id| id.as_str() == "b"));
        assert!(
            options
                .iter()
                .all(|option| option.id.as_str() != "none-yet")
        );
    }

    #[test]
    fn the_current_session_and_a_held_one_are_rows_but_cannot_be_resumed() {
        let root = temp_dir("held");
        let state = state_at(&root);
        let mut held = meta("b", "held", &root, 20);
        held.active = Some(ActiveSession {
            pid: 4242,
            started_at: 1,
        });
        let sessions = vec![
            summary(meta("a", "current", &root, 10), true),
            summary(held, true),
            summary(meta("c", "free", &root, 5), false),
        ];
        let request = request_for(&state, &sessions, Some("a"));
        let (options, _) = rows(&request);
        let current = options.iter().find(|o| o.id.as_str() == "a").unwrap();
        assert!(current.disabled.as_deref().unwrap().contains("running"));
        let held = options.iter().find(|o| o.id.as_str() == "b").unwrap();
        assert!(held.disabled.as_deref().unwrap().contains("4242"));
        let free = options.iter().find(|o| o.id.as_str() == "c").unwrap();
        assert!(free.is_enabled());
        assert!(free.default, "the newest resumable session is the default");
    }

    #[test]
    fn empty_states_are_explicit_per_tab() {
        let state = state_at(&temp_dir("empty"));
        let request = request_for(&state, &[], None);
        let (options, filters) = rows(&request);
        let all = filters[0]
            .options
            .iter()
            .map(OptionId::as_str)
            .collect::<Vec<_>>();
        let workspace = filters[1]
            .options
            .iter()
            .map(OptionId::as_str)
            .collect::<Vec<_>>();
        assert_eq!(all, vec!["none-yet"]);
        assert_eq!(workspace, vec!["no-workspace"]);
        assert_eq!(options.len(), 2);
        assert!(options.iter().all(|option| !option.is_enabled()));
    }

    #[test]
    fn the_selector_is_searchable_and_cancellable() {
        let root = temp_dir("searchable");
        let state = state_at(&root);
        let sessions = vec![summary(meta("a", "a title", &root, 10), false)];
        let request = request_for(&state, &sessions, None);
        let harness_api::InteractionBody::SelectOne(spec) = &request.request.body else {
            panic!("select one");
        };
        assert!(spec.searchable);
        assert_eq!(request.id.to_string(), PICKER_ID);
        assert!(request.request.allow_cancel, "esc closes the picker");
        assert!(
            request
                .request
                .description
                .as_deref()
                .is_some_and(|text| text.contains("left/right"))
        );
    }

    #[test]
    fn a_long_title_is_clamped_and_the_directory_is_shown() {
        let root = temp_dir("long");
        let state = state_at(&root);
        let long = "x".repeat(200);
        let sessions = vec![summary(meta("a", &long, &root, 0), false)];
        let request = request_for(&state, &sessions, None);
        let (options, _) = rows(&request);
        let label = &options[0].label;
        assert!(label.chars().count() <= TITLE_CHARS, "{label}");
        assert!(label.ends_with('…'), "{label}");
        let description = options[0].description.as_deref().unwrap();
        assert!(description.contains(&root), "{description}");
        assert!(description.contains("message(s)"), "{description}");
    }
}
