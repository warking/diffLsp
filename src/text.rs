//! Text measurement shared by rendering, bracket guides and cursor motion.
//! Every place that turns chars into terminal cells must agree on these rules.
//! Text is measured by extended grapheme clusters, as ratatui's buffer diff
//! measures cell symbols: a base char with its combining marks or variation
//! selector (`❤️` is two cells, though `❤` alone is one) shares one symbol.

use std::borrow::Cow;
use unicode_segmentation::{GraphemeIndices, UnicodeSegmentation};
use unicode_width::UnicodeWidthStr;

/// Cells a tab occupies everywhere: rendering, guides and wrapping.
pub const TAB: &str = "    ";
const TAB_WIDTH: usize = TAB.len();
/// Visible placeholder for raw control characters in non-code UI strings.
pub const REPLACEMENT: char = '\u{FFFD}';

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

/// Whether a cluster is a control char (or CR LF) or a direction control,
/// which the terminal never gets to see.
pub fn is_control(grapheme: &str) -> bool {
    grapheme.starts_with(is_unsafe)
}

/// Direction controls reorder the text around them: a line could read
/// differently from what the compiler sees ("Trojan Source").
pub fn is_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Chars that must not reach the terminal as they are.
pub fn is_unsafe(c: char) -> bool {
    c.is_control() || is_bidi(c)
}

/// Whether a cluster hides a zero-width char a reader would miss. Joiners
/// inside emoji and non-Latin scripts are part of the writing.
pub fn hides(grapheme: &str) -> bool {
    let plain = grapheme.starts_with(|c: char| c.is_ascii());
    grapheme.chars().any(|c| match c {
        '\u{200c}' | '\u{200d}' => plain || grapheme.chars().count() == 1,
        // Tags spell region flags after a black flag and hide text elsewhere.
        '\u{e0000}'..='\u{e007f}' => !grapheme.starts_with('🏴'),
        '\u{ad}' | '\u{34f}' | '\u{180e}' | '\u{200b}' | '\u{2060}'..='\u{2064}' | '\u{feff}' => {
            true
        }
        _ => false,
    })
}

/// Replaces every control character (including tabs and newlines) with a
/// visible placeholder so raw paths, notices and titles can't corrupt the screen.
pub fn sanitize(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_unsafe) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        out.push(if is_unsafe(c) { REPLACEMENT } else { c });
    }
    Cow::Owned(out)
}

/// Expands tabs to `TAB` and replaces other control characters with a visible
/// placeholder for quoted code lines.
pub fn sanitize_code(text: &str) -> Cow<'_, str> {
    if !text.chars().any(is_unsafe) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c == '\t' {
            out.push_str(TAB);
        } else if is_unsafe(c) {
            out.push(REPLACEMENT);
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// Char index of the start of the grapheme cluster containing `col` (or the
/// last cluster's start when `col` is past the end; `0` for an empty line).
pub fn cluster_start(line: &str, col: usize) -> usize {
    let mut start = 0;
    let mut seen = 0;
    for grapheme in line.graphemes(true) {
        let len = grapheme.chars().count();
        if col < seen + len {
            return seen;
        }
        start = seen;
        seen += len;
    }
    start
}

/// Char index of the start of the grapheme cluster before `col`.
pub fn prev_cluster(line: &str, col: usize) -> usize {
    let at = cluster_start(line, col);
    let mut prev = 0;
    let mut seen = 0;
    for grapheme in line.graphemes(true) {
        if seen >= at {
            break;
        }
        prev = seen;
        seen += grapheme.chars().count();
    }
    prev
}

/// Char index of the start of the grapheme cluster after `col` (staying on the
/// last cluster when already there).
pub fn next_cluster(line: &str, col: usize) -> usize {
    let mut seen = 0;
    let mut last = 0;
    for grapheme in line.graphemes(true) {
        let len = grapheme.chars().count();
        if seen > col {
            return seen;
        }
        last = seen;
        seen += len;
    }
    last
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

/// Char column of the cluster covering `cell`, clamped to the final cluster.
pub fn column_at_cell(line: &str, cell: usize) -> usize {
    let (mut cells, mut chars, mut last) = (0, 0, 0);
    for (_, cluster) in graphemes(line) {
        last = chars;
        cells += width(cluster);
        if cells > cell {
            break;
        }
        chars += cluster.chars().count();
    }
    last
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
                } else if is_control(grapheme) {
                    row.push(REPLACEMENT);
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

    #[test]
    fn cluster_stepping_skips_combining_marks_and_emoji_joiners() {
        let line = "a❤️e\u{0301}👨‍👩‍👧b";
        let stops = [0, 1, 3, 5, 10];
        let mut col = 0;
        let mut forward = vec![col];
        for _ in 0..4 {
            col = next_cluster(line, col);
            forward.push(col);
        }
        assert_eq!(forward, stops);
        // Past the end snaps to the start of the last cluster.
        assert_eq!(cluster_start("a❤️", usize::MAX), 1);
        assert_eq!(prev_cluster(line, 10), 5);
        assert_eq!(prev_cluster(line, 5), 3);
        assert_eq!(prev_cluster(line, 3), 1);
        assert_eq!(prev_cluster(line, 1), 0);
        assert_eq!(prev_cluster(line, 0), 0);
    }

    #[test]
    fn sanitize_and_wrap_replace_raw_control_characters() {
        assert_eq!(
            sanitize("a\tb\x1b[31m\x0c"),
            "a\u{FFFD}b\u{FFFD}[31m\u{FFFD}"
        );
        assert_eq!(
            sanitize_code("\ta\x1b\x0c"),
            format!("{TAB}a\u{FFFD}\u{FFFD}")
        );
        assert_eq!(
            wrap("a\x1b\x0cb\tc", 20, usize::MAX),
            [format!("a\u{FFFD}\u{FFFD}b{TAB}c")]
        );
    }

    #[test]
    fn direction_controls_are_replaced_and_hidden_chars_found() {
        assert_eq!(sanitize("a\u{202e}b"), "a\u{FFFD}b");
        assert_eq!(sanitize_code("a\u{2066}b"), "a\u{FFFD}b");
        assert_eq!(wrap("a\u{202e}b", 9, usize::MAX), ["a\u{FFFD}b"]);
        assert_eq!(str_width("a\u{202e}b"), 3);
        for hidden in [
            "\u{200b}",
            "\u{2060}",
            "a\u{200d}",
            "a\u{200c}",
            "\u{feff}",
            "\u{e0041}",
            "a\u{e0041}",
            "é\u{e0041}",
            "😀\u{e0041}",
        ] {
            assert!(hides(hidden), "{hidden:?}");
        }
        // Emoji, accents and scripts that need joiners are ordinary text.
        let flag = "🏴\u{e0067}\u{e0062}\u{e0065}\u{e006e}\u{e0067}\u{e007f}";
        assert!(!hides(flag));
        for text in [
            "👨\u{200d}👩\u{200d}👧",
            "❤\u{fe0f}",
            "e\u{301}",
            "می\u{200c}خواهم",
        ] {
            assert!(!graphemes(text).any(|(_, g)| hides(g)), "{text:?}");
        }
    }
}
