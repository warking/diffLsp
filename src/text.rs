//! Text measurement shared by rendering, bracket guides and cursor motion.
//! Every place that turns chars into terminal cells must agree on these rules.

use unicode_width::UnicodeWidthChar;

/// Cells a tab occupies everywhere: rendering, guides and wrapping.
pub const TAB: &str = "    ";
const TAB_WIDTH: usize = TAB.len();

/// Terminal cells for one char. Control chars other than tab count as one cell.
pub fn width(c: char) -> usize {
    if c == '\t' {
        TAB_WIDTH
    } else {
        c.width().unwrap_or(1)
    }
}

/// Cells taken by the first `chars` chars of `line`.
pub fn cells(line: &str, chars: usize) -> usize {
    line.chars().take(chars).map(width).sum()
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
            let w: usize = word.chars().map(self::width).sum();
            if used > 0 && used + 1 + w > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if used > 0 {
                row.push(' ');
                used += 1;
            }
            for c in word.chars() {
                let cw = self::width(c);
                if used + cw > width && used > 0 {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                }
                if rows.len() >= max_rows {
                    break 'text;
                }
                if c == '\t' {
                    row.push_str(TAB);
                } else {
                    row.push(c);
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
}
