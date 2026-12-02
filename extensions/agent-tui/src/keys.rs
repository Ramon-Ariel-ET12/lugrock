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
