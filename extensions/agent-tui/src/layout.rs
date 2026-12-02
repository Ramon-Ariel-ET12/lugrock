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
