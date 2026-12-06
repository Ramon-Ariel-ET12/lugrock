//! Text layout shared by the interface and the designs.
//!
//! Widths are terminal columns, not bytes and not characters: a CJK glyph or an
//! emoji occupies two cells, and a layout that counts characters would push the
//! right wall of a card one cell out. A line may end up narrower than the budget
//! (a two-cell glyph never fits a one-cell gap) but is never wider.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Display width of a string in terminal columns.
#[must_use]
pub fn columns(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Wraps text on word boundaries (and hard-breaks long words).
#[must_use]
pub fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut out = Vec::new();
    for raw_line in text.lines() {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in raw_line.split_whitespace() {
            let mut word = word;
            while UnicodeWidthStr::width(word) > width {
                if !current.is_empty() {
                    out.push(std::mem::take(&mut current));
                }
                let (head, tail) = split_at_columns(word, width);
                out.push(head.to_string());
                word = tail;
            }
            if current.is_empty() {
                current.push_str(word);
            } else if UnicodeWidthStr::width(current.as_str()) + 1 + UnicodeWidthStr::width(word)
                <= width
            {
                current.push(' ');
                current.push_str(word);
            } else {
                out.push(std::mem::take(&mut current));
                current.push_str(word);
            }
        }
        if !current.is_empty() {
            out.push(current);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Right-pads to `width` terminal columns (never truncates).
#[must_use]
pub fn pad_to(text: &str, width: usize) -> String {
    let mut padded = text.to_string();
    let len = UnicodeWidthStr::width(text);
    if len < width {
        padded.push_str(&" ".repeat(width - len));
    }
    padded
}

/// Glyphs that draw a frame, so every box in the interface shares one shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameGlyphs {
    /// Top-left corner.
    pub top_left: char,
    /// Top-right corner.
    pub top_right: char,
    /// Bottom-left corner.
    pub bottom_left: char,
    /// Bottom-right corner.
    pub bottom_right: char,
    /// Horizontal stroke.
    pub horizontal: char,
    /// Vertical wall.
    pub vertical: char,
}

impl FrameGlyphs {
    /// A rounded box: the default surface in the `cards` design.
    pub const ROUNDED: Self = Self {
        top_left: '╭',
        top_right: '╮',
        bottom_left: '╰',
        bottom_right: '╯',
        horizontal: '─',
        vertical: '│',
    };

    /// A square box: the `claude` design's frame and the session picker.
    pub const SQUARE: Self = Self {
        top_left: '┌',
        top_right: '┐',
        bottom_left: '└',
        bottom_right: '┘',
        horizontal: '─',
        vertical: '│',
    };
}

/// A horizontal rule exactly `width` columns wide.
#[must_use]
pub fn rule(width: usize, glyph: char) -> String {
    glyph.to_string().repeat(width)
}

/// The top, middle or bottom row of a box drawn to `width` columns.
///
/// The wall glyphs are two columns wide in total, so the interior is
/// `width - 2`. Below two columns the row is truncated to the width, which keeps
/// a degenerate terminal (or a design asking for a tiny card) from overflowing.
#[must_use]
pub fn box_row(width: usize, glyphs: FrameGlyphs, edge: BoxEdge) -> String {
    if width < 2 {
        return glyphs.horizontal.to_string().repeat(width);
    }
    let interior = width - 2;
    let mut row = String::with_capacity(width);
    match edge {
        BoxEdge::Top => {
            row.push(glyphs.top_left);
            row.push_str(&rule(interior, glyphs.horizontal));
            row.push(glyphs.top_right);
        }
        BoxEdge::Middle => {
            row.push(glyphs.vertical);
            row.push_str(&" ".repeat(interior));
            row.push(glyphs.vertical);
        }
        BoxEdge::Bottom => {
            row.push(glyphs.bottom_left);
            row.push_str(&rule(interior, glyphs.horizontal));
            row.push(glyphs.bottom_right);
        }
    }
    row
}

/// Which row of a box to draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxEdge {
    /// The top rule, with corners.
    Top,
    /// A body row: wall, content, wall.
    Middle,
    /// The bottom rule, with corners.
    Bottom,
}

/// Clamps a popup's size to the space it must fit in.
///
/// Two rules, both learned from the three popups the interface draws: a popup is
/// never wider or taller than its container, and it is never narrower than
/// [`POPUP_MIN_WIDTH`] unless the container itself is, because a 20-column list is
/// the narrowest that still shows a command and its hint. The list popups clamp
/// against the rows above the prompt as well, which is why `height` is a bound
/// rather than a target.
#[must_use]
pub fn popup_size(
    container: ratatui::layout::Size,
    wanted: ratatui::layout::Size,
    max_width: u16,
) -> ratatui::layout::Size {
    let width = wanted
        .width
        .clamp(POPUP_MIN_WIDTH.min(container.width), max_width)
        .min(container.width.max(1));
    let height = wanted.height.min(container.height.max(1));
    ratatui::layout::Size { width, height }
}

/// Narrowest a popup may be before it stops being useful.
pub const POPUP_MIN_WIDTH: u16 = 20;

/// Widest a popup may be, so a very wide terminal does not stretch a list of
/// commands across the screen.
pub const POPUP_MAX_WIDTH: u16 = 140;

/// Splits at a column budget, never inside a character and never wider than the
/// budget unless a single glyph is wider than it.
fn split_at_columns(text: &str, budget: usize) -> (&str, &str) {
    let mut used = 0;
    let mut boundary = text.len();
    for (index, character) in text.char_indices() {
        let width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + width > budget && used > 0 {
            boundary = index;
            break;
        }
        used += width;
    }
    text.split_at(boundary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_box_row_is_exactly_the_requested_width() {
        for width in 0..40 {
            for edge in [BoxEdge::Top, BoxEdge::Middle, BoxEdge::Bottom] {
                let row = box_row(width, FrameGlyphs::ROUNDED, edge);
                assert_eq!(
                    UnicodeWidthStr::width(row.as_str()),
                    width,
                    "{edge:?} at width {width}: {row:?}"
                );
            }
        }
        assert_eq!(
            box_row(6, FrameGlyphs::ROUNDED, BoxEdge::Top),
            "╭────╮",
            "the interior is width minus the two corners"
        );
        assert_eq!(box_row(4, FrameGlyphs::SQUARE, BoxEdge::Bottom), "└──┘");
    }

    #[test]
    fn a_popup_never_exceeds_its_container() {
        use ratatui::layout::Size;
        let container = Size {
            width: 40,
            height: 20,
        };
        let big = Size {
            width: 200,
            height: 100,
        };
        let clamped = popup_size(container, big, POPUP_MAX_WIDTH);
        assert_eq!(clamped.width, 40, "clamped to the container");
        assert_eq!(clamped.height, 20);

        // A narrow terminal keeps its own width rather than the minimum.
        let narrow = Size {
            width: 12,
            height: 4,
        };
        let clamped = popup_size(narrow, big, POPUP_MAX_WIDTH);
        assert_eq!(clamped.width, 12);
        assert_eq!(clamped.height, 4);

        // A degenerate terminal still yields something drawable.
        let tiny = Size {
            width: 1,
            height: 1,
        };
        let clamped = popup_size(tiny, big, POPUP_MAX_WIDTH);
        assert_eq!((clamped.width, clamped.height), (1, 1));

        // The widest bound applies on a very wide terminal.
        let wide = Size {
            width: 400,
            height: 40,
        };
        let clamped = popup_size(wide, big, POPUP_MAX_WIDTH);
        assert_eq!(clamped.width, POPUP_MAX_WIDTH);
    }

    #[test]
    fn wrapping_respects_the_width() {
        let wrapped = wrap("one two three four five", 9);
        assert!(wrapped.iter().all(|line| line.chars().count() <= 9));
        assert_eq!(wrapped, vec!["one two", "three", "four five"]);
    }

    #[test]
    fn wrapping_hard_breaks_long_words() {
        let wrapped = wrap("supercalifragilistic", 8);
        assert!(wrapped.iter().all(|line| line.chars().count() <= 8));
        assert_eq!(wrapped.concat(), "supercalifragilistic");
    }

    #[test]
    fn wrapping_handles_unicode() {
        let wrapped = wrap("héllo wörld ünïcode", 6);
        for line in &wrapped {
            assert!(line.chars().count() <= 6);
        }
        assert!(wrapped.join(" ").contains("wörld"));
    }

    #[test]
    fn empty_paragraphs_survive() {
        assert_eq!(wrap("a\n\nb", 20), vec!["a", "", "b"]);
    }

    #[test]
    fn padding_counts_terminal_columns() {
        let padded = pad_to("héllo", 7);
        assert_eq!(UnicodeWidthStr::width(padded.as_str()), 7);
        assert_eq!(pad_to("héllo", 3), "héllo", "never truncates");

        // Two CJK glyphs are four cells wide, so three spaces finish a width of 7.
        let padded = pad_to("日本", 7);
        assert_eq!(UnicodeWidthStr::width(padded.as_str()), 7);
        assert_eq!(padded.matches(' ').count(), 3);
    }

    #[test]
    fn wrapping_counts_wide_glyphs_as_two_cells() {
        let wrapped = wrap("日本語 テスト", 8);
        for line in &wrapped {
            assert!(
                UnicodeWidthStr::width(line.as_str()) <= 8,
                "line {line:?} is too wide"
            );
        }
        assert_eq!(wrapped.len(), 2, "two words, one per line");
    }

    #[test]
    fn an_emoji_never_breaks_the_budget() {
        let wrapped = wrap("ok 👋 there", 6);
        for line in &wrapped {
            assert!(UnicodeWidthStr::width(line.as_str()) <= 6);
        }
    }
}
