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
    /// Nothing to do.
    None,
}

/// Maps a key event to an action.
///
/// `running` selects the meaning of `Enter`-adjacent shortcuts: `Esc` and
/// `Ctrl+C` abort a run, and `Ctrl+C` quits only when nothing is running, so a
/// single key can never both abort and exit.
#[must_use]
pub fn action_for(key: KeyEvent, running: bool) -> Action {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('c') if ctrl => {
            if running {
                Action::Abort
            } else {
                Action::Quit
            }
        }
        KeyCode::Char('q' | 'd') if ctrl => Action::Quit,
        KeyCode::Char('u') if ctrl => Action::ClearInput,
        KeyCode::Char('e') if ctrl => Action::ScrollToBottom,
        KeyCode::Char(character) => Action::Insert(character),
        KeyCode::Enter => Action::Submit,
        KeyCode::Esc => {
            if running {
                Action::Abort
            } else {
                Action::None
            }
        }
        KeyCode::Backspace => Action::Backspace,
        KeyCode::Delete => Action::Delete,
        KeyCode::Left => Action::Left,
        KeyCode::Right => Action::Right,
        KeyCode::Home => Action::Home,
        KeyCode::End => Action::End,
        KeyCode::PageUp => Action::PageUp,
        KeyCode::PageDown => Action::PageDown,
        KeyCode::Tab => Action::Complete,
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
    fn escape_and_ctrl_c_abort_only_while_running() {
        assert_eq!(action_for(key(KeyCode::Esc), true), Action::Abort);
        assert_eq!(action_for(ctrl('c'), true), Action::Abort);
        assert_eq!(action_for(key(KeyCode::Esc), false), Action::None);
        assert_eq!(
            action_for(ctrl('c'), false),
            Action::Quit,
            "ctrl+c exits when there is nothing to abort"
        );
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
            Action::None,
            "arrows leave the transcript alone; the wheel does not get to scroll it"
        );
        assert_eq!(action_for(key(KeyCode::Down), false), Action::None);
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
