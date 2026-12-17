//! Text measurement shared by rendering, bracket guides and cursor motion.
//! Every place that turns chars into terminal cells must agree on these rules.
//! Text is measured by extended grapheme clusters, as ratatui's buffer diff
//! measures cell symbols: a base char with its combining marks or variation
//! selector (`❤️` is two cells, though `❤` alone is one) shares one symbol.

use unicode_segmentation::{GraphemeIndices, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

/// Cells a tab occupies everywhere: rendering, guides and wrapping.
pub const TAB: &str = "    ";
const TAB_WIDTH: usize = TAB.len();

/// The grapheme clusters of `text` with their byte offsets.
pub fn graphemes(text: &str) -> GraphemeIndices<'_> {
    text.grapheme_indices(true)
}

/// Terminal cells for one grapheme cluster. Control chars other than tab
/// (each a cluster of its own, or CR LF) count as one cell.
pub fn width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        TAB_WIDTH
    } else if is_control(grapheme) {
        1
    } else {
        grapheme.width()
    }
}

/// Whether a cluster is a control char (or CR LF), which draws no symbol.
pub fn is_control(grapheme: &str) -> bool {
    grapheme.starts_with(char::is_control)
}

/// Cells taken by `text`.
pub fn str_width(text: &str) -> usize {
    text.graphemes(true).map(width).sum()
}

/// Cells before the cluster holding char `chars` of `line` (or all of them).
pub fn cells(line: &str, chars: usize) -> usize {
    let (mut cells, mut seen) = (0, 0);
    for grapheme in line.graphemes(true) {
        seen += grapheme.chars().count();
        if seen > chars {
            break;
        }
        cells += width(grapheme);
    }
    cells
}

/// Cells of leading spaces and tabs (the indentation guides are drawn in).
pub fn indent(chars: impl IntoIterator<Item = char>) -> usize {
    chars
        .into_iter()
        .map_while(|c| match c {
            ' ' => Some(1),
            '\t' => Some(TAB_WIDTH),
            _ => None,
        })
        .sum()
}

/// Identifier characters for word motion and lexing.
pub fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Word-wraps to `width` cells, breaking words wider than a row and expanding
/// tabs. Stops after `max_rows` rows, so callers showing a few rows of a long
/// text don't wrap all of it.
pub fn wrap(text: &str, width: usize, max_rows: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    'text: for paragraph in text.split('\n') {
        let mut row = String::new();
        let mut used = 0;
        for word in paragraph.split(' ') {
            let w = str_width(word);
            if used > 0 && used + 1 + w > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if used > 0 {
                row.push(' ');
                used += 1;
            }
            for grapheme in word.graphemes(true) {
                let cw = self::width(grapheme);
                if used + cw > width && used > 0 {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                }
                if rows.len() >= max_rows {
                    break 'text;
                }
                if grapheme == "\t" {
                    row.push_str(TAB);
                } else {
                    row.push_str(grapheme);
                }
                used += cw;
            }
        }
        rows.push(row);
        if rows.len() >= max_rows {
            break;
        }
    }
    rows.truncate(max_rows);
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_on_words_and_splits_long_words() {
        assert_eq!(wrap("ab cd ef", 5, usize::MAX), ["ab cd", "ef"]);
        assert_eq!(wrap("abcdefg", 3, usize::MAX), ["abc", "def", "g"]);
        assert_eq!(wrap("a\n\nb", 4, usize::MAX), ["a", "", "b"]);
        assert_eq!(wrap("中文字", 4, usize::MAX), ["中文", "字"]);
        assert_eq!(wrap("ab cd ef gh", 2, 2), ["ab", "cd"]);
    }

    #[test]
    fn indentation_counts_only_leading_spaces_and_tabs() {
        assert_eq!(indent("\t  x".chars()), TAB_WIDTH + 2);
        assert_eq!(indent("\u{3000}x".chars()), 0);
        assert_eq!(cells("\t中a", 2), TAB_WIDTH + 2);
    }

    #[test]
    fn clusters_measure_as_the_terminal_draws_them() {
        // VS16 makes the heart an emoji: two cells, though `❤` alone is one.
        assert_eq!(str_width("❤\u{fe0f}a"), 3);
        // Chars inside a cluster sit at its start.
        assert_eq!(cells("❤\u{fe0f}a", 1), 0);
        assert_eq!(cells("❤\u{fe0f}a", 2), 2);
        assert_eq!(cells("e\u{301}x", 2), 1);
        assert_eq!(wrap("ab❤\u{fe0f}", 3, usize::MAX), ["ab", "❤\u{fe0f}"]);
    }
}
