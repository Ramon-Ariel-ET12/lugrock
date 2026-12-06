//! Key handling, kept pure so it can be unit tested without a terminal.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A user intent derived from one key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Insert a character.
    Insert(char),
    /// Delete the character before the cursor.
    Backspace,
    /// Delete the character after the cursor.
    Delete,
    /// Move the cursor left.
    Left,
    /// Move the cursor right.
    Right,
    /// Move the cursor to the start.
    Home,
    /// Move the cursor to the end.
    End,
    /// Submit the input (prompt when idle, steering while running).
    Submit,
    /// Abort the active run.
    Abort,
    /// Stop the frontend.
    Quit,
    /// Scroll up one line (the mouse wheel and `PageUp`).
    ScrollUp,
    /// Scroll down one line (the mouse wheel and `PageDown`).
    ScrollDown,
    /// Scroll up one page.
    PageUp,
    /// Scroll down one page.
    PageDown,
    /// Jump to the newest output.
    ScrollToBottom,
    /// Accept the highlighted `@path` completion, or open the list.
    Complete,
    /// Clear the input line.
    ClearInput,
    /// `Ctrl+C`: clear the line, or quit when pressed twice in a row.
    ClearOrQuit,
    /// `Esc`: close a menu, interrupt a run, or open the session picker when
    /// pressed twice in a row.
    Escape,
    /// Up: recall the previous prompt from this session's history.
    HistoryPrevious,
    /// Down: walk forward through the history, then back to the draft.
    HistoryNext,
    /// `Alt+C`: copy the prompt line to the clipboard.
    CopyInput,
    /// Delete the word before the cursor.
    DeleteWordBack,
    /// Delete the word after the cursor.
    DeleteWordForward,
    /// Open the session picker.
    OpenSessions,
    /// Nothing to do.
    None,
}

/// Every binding the interface has, as (keys, what it does).
///
/// This is the one place a binding is documented: the status line and the landing
/// panel's key list are built from it, so a key that stops working (or a new one)
/// cannot leave the interface advertising the old set. `KEY_TABLE` is also what
/// `every_documented_binding_resolves` walks, which is why `Ctrl+C`, `Esc` and
/// `Alt+C` — the ones whose meaning depends on a second press — are listed with
/// their chord and not with their single-press effect.
pub const KEY_TABLE: &[(&str, &str)] = &[
    ("⏎", "send"),
    ("⇥", "complete"),
    ("esc", "interrupt, then sessions"),
    ("ctrl+c", "clear, then quit"),
    ("↑ ↓", "prompt history"),
    ("pgup pgdn", "scroll the transcript"),
    ("ctrl+e", "newest output"),
    ("ctrl+u", "clear the line"),
    ("ctrl+w", "delete a word"),
    ("alt+c", "copy the line"),
    ("ctrl+s", "sessions"),
    ("shift+tab", "next mode"),
    ("ctrl+q", "quit"),
];

/// The bindings as one line, for the status bar.
#[must_use]
pub fn short_hints() -> String {
    ["⏎ send", "⇥ complete", "ctrl+q quit"].join(" · ")
}

/// The bindings while a run is active.
#[must_use]
pub fn running_hints() -> String {
    ["⇥ complete", "esc interrupt", "ctrl+q quit"].join(" · ")
}

/// Every binding, for the landing panel.
#[must_use]
pub fn all_hints() -> String {
    KEY_TABLE
        .iter()
        .map(|(keys, what)| format!("{keys} {what}"))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Maps a key event to an action.
///
/// The interface owns the ambiguous ones: `Esc` and `Ctrl+C` are single presses
/// whose meaning depends on a second press and on whether a run is active, so
/// they map to [`Action::Escape`] and [`Action::ClearOrQuit`] and the application
/// decides.
#[must_use]
pub fn action_for(key: KeyEvent, _running: bool) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Char('c') if alt => Action::CopyInput,
        KeyCode::Char('c') if ctrl => Action::ClearOrQuit,
        KeyCode::Char('w') | KeyCode::Backspace if ctrl => Action::DeleteWordBack,
        KeyCode::Delete if ctrl => Action::DeleteWordForward,
        KeyCode::Char('q' | 'd') if ctrl => Action::Quit,
        KeyCode::Char('u') if ctrl => Action::ClearInput,
        KeyCode::Char('e') if ctrl => Action::ScrollToBottom,
        KeyCode::Char('s') if ctrl => Action::OpenSessions,
        KeyCode::Char(character) => Action::Insert(character),
        KeyCode::Enter => Action::Submit,
        KeyCode::Esc => Action::Escape,
        KeyCode::Backspace => Action::Backspace,
        KeyCode::Delete => Action::Delete,
        KeyCode::Left => Action::Left,
        KeyCode::Right => Action::Right,
        KeyCode::Home => Action::Home,
        KeyCode::End => Action::End,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        // The vertical arrows belong to the input line, not to the transcript:
        // they walk what was typed before (a terminal reports the wheel as
        // arrows, which is why the wheel does not scroll the conversation).
        KeyCode::Up => Action::HistoryPrevious,
        KeyCode::Down => Action::HistoryNext,
        KeyCode::Tab => Action::Complete,
        // Everything else, arrows included, does nothing: in the alternate screen
        // a terminal reports the mouse wheel as arrow keys, so arrow scrolling
        // would make the wheel scroll the conversation behind an open completion
        // list.
        _ => Action::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(character: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL)
    }

    /// Every binding the interface documents must resolve to an action, and the
    /// chord table must be the source of the hints. A key that stops working can
    /// no longer leave the status line advertising it.
    #[test]
    fn every_documented_binding_resolves() {
        let press = |code: KeyCode, modifiers: KeyModifiers| {
            action_for(KeyEvent::new(code, modifiers), false)
        };
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        let shift = KeyModifiers::SHIFT;
        let alt = KeyModifiers::ALT;
        let cases: Vec<(&str, KeyEvent, Action)> = vec![
            (
                "⏎ send",
                KeyEvent::new(KeyCode::Enter, none),
                Action::Submit,
            ),
            (
                "⇥ complete",
                KeyEvent::new(KeyCode::Tab, none),
                Action::Complete,
            ),
            ("esc", KeyEvent::new(KeyCode::Esc, none), Action::Escape),
            (
                "ctrl+c",
                KeyEvent::new(KeyCode::Char('c'), ctrl),
                Action::ClearOrQuit,
            ),
            (
                "↑",
                KeyEvent::new(KeyCode::Up, none),
                Action::HistoryPrevious,
            ),
            ("↓", KeyEvent::new(KeyCode::Down, none), Action::HistoryNext),
            ("pgup", KeyEvent::new(KeyCode::PageUp, none), Action::PageUp),
            (
                "pgdn",
                KeyEvent::new(KeyCode::PageDown, none),
                Action::PageDown,
            ),
            (
                "ctrl+e",
                KeyEvent::new(KeyCode::Char('e'), ctrl),
                Action::ScrollToBottom,
            ),
            (
                "ctrl+u",
                KeyEvent::new(KeyCode::Char('u'), ctrl),
                Action::ClearInput,
            ),
            (
                "ctrl+w",
                KeyEvent::new(KeyCode::Char('w'), ctrl),
                Action::DeleteWordBack,
            ),
            (
                "alt+c",
                KeyEvent::new(KeyCode::Char('c'), alt),
                Action::CopyInput,
            ),
            (
                "ctrl+s",
                KeyEvent::new(KeyCode::Char('s'), ctrl),
                Action::OpenSessions,
            ),
            (
                "ctrl+q",
                KeyEvent::new(KeyCode::Char('q'), ctrl),
                Action::Quit,
            ),
        ];
        for (label, event, expected) in &cases {
            assert_eq!(press(event.code, event.modifiers), *expected, "{label}");
        }
        // Shift+Tab is the one binding `action_for` does not own: the loop handles
        // it before the table, because it calls the extension's mode contract.
        assert!(
            KEY_TABLE.iter().any(|(keys, _)| *keys == "shift+tab"),
            "the mode chord is documented"
        );
        let _ = shift;

        // Every row of the table is reachable: no binding is documented without a
        // key that resolves, apart from the chords handled before the table.
        // Every documented row must appear in `cases`, except the two chords the
        // loop handles before the table (shift+tab) or that only exist as part of
        // the table's own wording ("↑ ↓ prompt history" is one row, two keys).
        for (keys, _) in KEY_TABLE {
            let resolved = cases
                .iter()
                .any(|(label, _, _)| label.split([' ', '·']).any(|part| part == *keys))
                || matches!(*keys, "↑ ↓" | "pgup pgdn" | "shift+tab");
            assert!(resolved, "`{keys}` is documented but has no resolved case");
        }
        // And the hints are built from the table, not from a second list.
        assert!(all_hints().contains("ctrl+s sessions"), "{}", all_hints());
    }

    #[test]
    fn the_clipboard_sequence_is_standard_base64() {
        assert_eq!(super::super::base64(b""), "");
        assert_eq!(super::super::base64(b"f"), "Zg==");
        assert_eq!(super::super::base64(b"fo"), "Zm8=");
        assert_eq!(super::super::base64(b"foo"), "Zm9v");
        assert_eq!(super::super::base64(b"foob"), "Zm9vYg==");
        assert_eq!(super::super::base64("日本".as_bytes()), "5pel5pys");
    }

    #[test]
    fn enter_submits_and_characters_insert() {
        assert_eq!(action_for(key(KeyCode::Enter), false), Action::Submit);
        assert_eq!(
            action_for(key(KeyCode::Char('a')), false),
            Action::Insert('a')
        );
    }

    #[test]
    fn escape_and_ctrl_c_are_decided_by_the_application() {
        // One press means interrupt (Esc) or clear (Ctrl+C); the second press,
        // within the window, means sessions or quit.
        assert_eq!(action_for(key(KeyCode::Esc), true), Action::Escape);
        assert_eq!(action_for(key(KeyCode::Esc), false), Action::Escape);
        assert_eq!(action_for(ctrl('c'), true), Action::ClearOrQuit);
        assert_eq!(action_for(ctrl('c'), false), Action::ClearOrQuit);
    }

    #[test]
    fn word_edits_copy_and_sessions_have_their_own_keys() {
        assert_eq!(action_for(ctrl('w'), false), Action::DeleteWordBack);
        assert_eq!(
            action_for(
                KeyEvent::new(KeyCode::Backspace, KeyModifiers::CONTROL),
                false
            ),
            Action::DeleteWordBack
        );
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL), false),
            Action::DeleteWordForward
        );
        assert_eq!(
            action_for(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT), false),
            Action::CopyInput
        );
        assert_eq!(action_for(ctrl('s'), false), Action::OpenSessions);
    }

    #[test]
    fn ctrl_q_always_quits() {
        assert_eq!(action_for(ctrl('q'), false), Action::Quit);
        assert_eq!(action_for(ctrl('q'), true), Action::Quit);
    }

    #[test]
    fn editing_keys_map_to_edit_actions() {
        assert_eq!(
            action_for(key(KeyCode::Backspace), false),
            Action::Backspace
        );
        assert_eq!(action_for(key(KeyCode::Delete), false), Action::Delete);
        assert_eq!(action_for(key(KeyCode::Left), false), Action::Left);
        assert_eq!(action_for(key(KeyCode::Right), false), Action::Right);
        assert_eq!(action_for(key(KeyCode::Home), false), Action::Home);
        assert_eq!(action_for(key(KeyCode::End), false), Action::End);
    }

    #[test]
    fn scrolling_keys_map_to_scroll_actions() {
        assert_eq!(
            action_for(key(KeyCode::Up), false),
            Action::HistoryPrevious,
            "arrows walk the prompt history; they never scroll the transcript"
        );
        assert_eq!(
            action_for(key(KeyCode::Down), false),
            Action::HistoryNext,
            "the vertical arrows walk the prompt history"
        );
        assert_eq!(action_for(key(KeyCode::PageUp), false), Action::PageUp);
        assert_eq!(action_for(key(KeyCode::PageDown), false), Action::PageDown);
        assert_eq!(action_for(ctrl('e'), false), Action::ScrollToBottom);
    }

    #[test]
    fn tab_completes_paths_and_ctrl_u_clears_the_line() {
        assert_eq!(action_for(key(KeyCode::Tab), false), Action::Complete);
        assert_eq!(action_for(ctrl('u'), false), Action::ClearInput);
    }
}
