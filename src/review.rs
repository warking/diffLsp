mod align;
mod fold;
mod wrap;
use crate::git::Comparison;
use similar::{DiffTag, TextDiff};
use std::{
    ops::Range,
    sync::Arc,
    time::{Duration, Instant},
};
pub use wrap::ScreenRow;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Focus {
    Files,
    Old,
    New,
    Diff,
}

/// Display names of side 0 and side 1.
pub const SIDE_NAMES: [&str; 2] = ["Previous", "Current"];

impl Focus {
    pub fn source(side: usize) -> Self {
        if side == 0 { Self::Old } else { Self::New }
    }
}

#[derive(Default)]
pub struct Document {
    pub text: Arc<str>,
    pub present: bool,
    starts: Vec<usize>,
    folds: Vec<fold::Fold>,
    /// Text columns and rows in the most recently drawn pane.
    pub view: std::cell::Cell<(usize, usize)>,
    long_lines: std::cell::RefCell<std::collections::HashMap<usize, wrap::LongLine>>,
    pub row: usize,
    pub col: usize,
    /// Pane width and desired screen cell across consecutive vertical moves.
    preferred_cell: Option<(usize, usize)>,
}
impl Document {
    pub fn new(text: Option<Arc<str>>) -> Self {
        let present = text.is_some();
        let text = text.unwrap_or_default();
        let starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .take_while(|i| *i < text.len())
            .collect();
        Self {
            text,
            present,
            starts,
            folds: Vec::new(),
            view: std::cell::Cell::new((usize::MAX, 12)),
            long_lines: Default::default(),
            row: 0,
            col: 0,
            preferred_cell: None,
        }
    }
    pub fn len(&self) -> usize {
        self.starts.len()
    }
    pub fn line_start(&self, row: usize) -> usize {
        self.starts[row]
    }
    pub fn line(&self, row: usize) -> &str {
        let Some(&start) = self.starts.get(row) else {
            return "";
        };
        let end = self.starts.get(row + 1).copied().unwrap_or(self.text.len());
        self.text[start..end].trim_end_matches(['\n', '\r'])
    }
    /// The line break `line` leaves out, `None` at the end of the text.
    fn ending(&self, row: usize) -> Option<&str> {
        let end = self.starts.get(row + 1).copied().unwrap_or(self.text.len());
        let start = *self.starts.get(row)? + self.line(row).len();
        Some(&self.text[start..end]).filter(|ending| ending.ends_with('\n'))
    }
    pub fn cursor_line(&self) -> &str {
        self.line(self.row)
    }
    pub fn set(&mut self, row: usize, col: usize) {
        self.preferred_cell = None;
        self.row = row.min(self.len().saturating_sub(1));
        self.col = self.cluster(col, crate::text::cluster_start);
    }
    pub fn jump(&mut self, row: usize, utf16: usize) {
        let mut units = 0;
        let column = self
            .line(row)
            .chars()
            .take_while(|c| {
                units += c.len_utf16();
                units <= utf16
            })
            .count();
        self.set(row, column);
    }
    pub fn word(&mut self, forward: bool) {
        let is_word = crate::text::is_ident;
        let mut row = self.row;
        while row < self.len() {
            if let Some(lines) = self.hidden(row) {
                if forward {
                    row = lines.end;
                } else if let Some(before) = lines.start.checked_sub(1) {
                    row = before;
                } else {
                    break;
                }
                continue;
            }
            let mut prev = false;
            let mut found = None;
            for (idx, c) in self.line(row).chars().enumerate() {
                if !prev
                    && is_word(c)
                    && (row != self.row
                        || if forward {
                            idx > self.col
                        } else {
                            idx < self.col
                        })
                {
                    found = Some(idx);
                    if forward {
                        break;
                    }
                }
                prev = is_word(c);
            }
            if let Some(col) = found {
                self.set(row, col);
                break;
            }
            if !forward && row == 0 {
                break;
            }
            row = row.saturating_add_signed(if forward { 1 } else { -1 });
        }
    }
}

#[derive(Default, Clone, Copy)]
pub struct Row {
    pub lines: [Option<usize>; 2],
    pub hunk: Option<usize>,
    pub change: bool,
    pair: Option<usize>,
}

/// Removed and added patch rows share one lazily computed intra-line diff.
struct LinePair {
    lines: [usize; 2],
    spans: std::cell::OnceCell<[Vec<Range<usize>>; 2]>,
}

#[derive(Default)]
pub struct Review {
    pub syntax: [crate::highlight::Syntax; 2],
    pub brackets: [crate::brackets::Brackets; 2],
    pub docs: [Document; 2],
    pub patch: Document,
    pub rows: Vec<Row>,
    pub hunks: Vec<usize>,
    /// Paired or one-sided runs in source order. An empty range is a gap between lines.
    pub changes: Vec<[Range<usize>; 2]>,
    pairs: Vec<LinePair>,
    // Sparse per-side anchors allow navigation through unchanged regions outside hunks.
    anchors: [Vec<(usize, usize)>; 2],
    // The first line of each side after each hunk, after a leading [0, 0]:
    // unchanged lines outside hunks keep their offset from the latest one.
    gaps: Vec<[usize; 2]>,
    pub mark: Option<usize>,
}

/// Convert token offsets to source bytes, relative to the start of each line.
fn edits(
    diff: &TextDiff<'_, '_, '_, str>,
    mut offsets: [usize; 2],
) -> impl Iterator<Item = [Range<usize>; 2]> {
    diff.ops().iter().filter_map(move |op| {
        let start = offsets;
        offsets[0] += diff.old_slices()[op.old_range()]
            .iter()
            .map(|s| s.len())
            .sum::<usize>();
        offsets[1] += diff.new_slices()[op.new_range()]
            .iter()
            .map(|s| s.len())
            .sum::<usize>();
        (op.tag() != DiffTag::Equal).then_some([start[0]..offsets[0], start[1]..offsets[1]])
    })
}

fn changed_spans(old: &str, new: &str) -> [Vec<Range<usize>>; 2] {
    let mut spans = [Vec::new(), Vec::new()];
    let mut push = |ranges: [Range<usize>; 2]| {
        for (side, range) in spans.iter_mut().zip(ranges) {
            if !range.is_empty() {
                side.push(range);
            }
        }
    };
    // Anchor on unchanged words, then refine replacements under one shared deadline.
    let deadline = Instant::now() + Duration::from_millis(10);
    let mut config = TextDiff::configure();
    config.deadline(deadline);
    let words = config.diff_unicode_words(old, new);
    for [a, b] in edits(&words, [0, 0]) {
        if !a.is_empty() && !b.is_empty() && Instant::now() < deadline {
            let diff = config.diff_graphemes(&old[a.clone()], &new[b.clone()]);
            // Ignore incidental matches like the 'o' in one -> two. Pure insertions
            // and deletions always preserve the entire shorter text.
            let shorter = diff.old_slices().len().min(diff.new_slices().len());
            let shared: usize = diff
                .ops()
                .iter()
                .filter(|op| op.tag() == DiffTag::Equal)
                .map(|op| op.old_range().len())
                .sum();
            if shared * 2 >= shorter {
                edits(&diff, [a.start, b.start]).for_each(&mut push);
                continue;
            }
        }
        push([a, b]);
    }
    spans
}

/// The zero-based first rows and the line counts of both sides of a hunk
/// header `@@ -start,count +start,count @@` (a missing count is one).
pub(crate) fn header(line: &str) -> Option<[[usize; 2]; 2]> {
    let mut parts = line.strip_prefix("@@ -")?.split_whitespace();
    let range = |s: &str| -> Option<[usize; 2]> {
        let (start, count) = s.split_once(',').unwrap_or((s, "1"));
        let count = count.parse().ok()?;
        // A zero-length range names the line *before* the gap.
        let start = start.parse::<usize>().ok()?;
        Some([start.saturating_sub(usize::from(count != 0)), count])
    };
    let [old, new] = [
        range(parts.next()?)?,
        range(parts.next()?.strip_prefix('+')?)?,
    ];
    Some([[old[0], new[0]], [old[1], new[1]]])
}

impl Review {
    /// Starts syntax colouring and scans bracket pairs; both need the file names.
    pub fn highlight(&mut self, old: &str, new: &str) {
        self.syntax = std::array::from_fn(|s| {
            crate::highlight::Syntax::start([old, new][s], self.docs[s].text.clone())
        });
        self.brackets = std::array::from_fn(|s| {
            crate::brackets::Brackets::scan([old, new][s], &self.docs[s].text)
        });
    }
    /// Whether `c` would produce this review, so its colours can be kept.
    pub fn matches(&self, c: &Comparison) -> bool {
        c.patch == self.patch.text
            && [&c.old, &c.new]
                .into_iter()
                .zip(&self.docs)
                .all(|(text, doc)| text.as_ref() == doc.present.then_some(&doc.text))
    }
    pub fn poll_colors(&mut self) -> bool {
        self.syntax[0].poll() | self.syntax[1].poll()
    }
    pub fn source_row(&self, focus: Focus, n: usize) -> Option<(usize, usize)> {
        if focus != Focus::Diff {
            return Some((self.side(focus), n));
        }
        let [old, new] = self.rows[n].lines;
        new.map(|row| (1, row)).or_else(|| old.map(|row| (0, row)))
    }
    pub fn new(c: Comparison) -> Self {
        let mut r = Self {
            docs: [Document::new(c.old), Document::new(c.new)],
            patch: Document::new(Some(c.patch)),
            ..Self::default()
        };
        let mut next = [0; 2];
        // Lines of the current hunk still to come on each side.
        let mut left = [0; 2];
        let mut hunk = None;
        let mut first_change = false;
        let mut edit = None;
        let mut matcher = align::Matcher::default();
        for i in 0..r.patch.len() {
            let line = r.patch.line(i);
            let before = next;
            if let Some([at, count]) = header(line) {
                r.gaps.push(next);
                // A typechange is a deletion and a creation, each in a section
                // of its own: rows never run backwards.
                next = [at[0].max(next[0]), at[1].max(next[1])];
                left = count;
                hunk = Some(r.hunks.len());
                r.hunks.push(i);
                first_change = true;
            } else if line.starts_with("diff --git ") {
                hunk = None;
            }
            let mut row = Row {
                hunk,
                ..Row::default()
            };
            // The counts end the body: the next section's `---` and `+++`
            // headers are no changes.
            let body = match line.as_bytes().first() {
                Some(b' ') => left[0] > 0 && left[1] > 0,
                Some(b'-') => left[0] > 0,
                Some(b'+') => left[1] > 0,
                _ => false,
            };
            if hunk.is_some() && body {
                row.change = !line.starts_with(' ');
                if row.change && edit.is_none() {
                    edit = Some((i, next));
                    if first_change {
                        *r.hunks.last_mut().unwrap() = i;
                        first_change = false;
                    }
                }
                for (s, n) in next.iter_mut().enumerate() {
                    if !line.starts_with(['+', '-'][s]) {
                        row.lines[s] = Some(*n);
                        r.anchors[s].push((*n, i));
                        *n += 1;
                        left[s] -= 1;
                    }
                }
            }
            // Missing-newline annotations can sit between the two halves of an edit.
            if !row.change
                && !line.starts_with('\\')
                && let Some((patch, start)) = edit.take()
            {
                r.align(&mut matcher, patch, start, before);
            }
            r.rows.push(row);
        }
        if let Some((patch, start)) = edit {
            r.align(&mut matcher, patch, start, next);
        }
        r.gaps.push(next);
        r.goto_patch(r.hunks.first().copied().unwrap_or(0), 0);
        r
    }
    fn align(
        &mut self,
        matcher: &mut align::Matcher,
        patch: usize,
        start: [usize; 2],
        end: [usize; 2],
    ) {
        let lines = [start[0]..end[0], start[1]..end[1]];
        let mut added = patch + lines[0].len();
        if self.patch.line(added).starts_with('\\') {
            added += 1;
        }
        // Git lists all removals before additions. Only attach pair indices to
        // those existing patch rows, so partial staging still sees Git's order.
        for run in matcher.runs(&self.docs, lines) {
            for (old, new) in run[0].clone().zip(run[1].clone()) {
                let pair = Some(self.pairs.len());
                self.rows[patch + (old - start[0])].pair = pair;
                self.rows[added + (new - start[1])].pair = pair;
                self.pairs.push(LinePair {
                    lines: [old, new],
                    spans: Default::default(),
                });
            }
            self.changes.push(run);
        }
    }
    pub fn changed_spans(&self, side: usize, patch: usize) -> &[std::ops::Range<usize>] {
        let Some(index) = self.rows[patch].pair else {
            return &[];
        };
        let pair = &self.pairs[index];
        let [old, new] = pair.lines;
        &pair
            .spans
            .get_or_init(|| changed_spans(self.docs[0].line(old), self.docs[1].line(new)))[side]
    }
    /// The line ending of patch row `patch` as a symbol, when the line it
    /// replaces ends differently: the text alone would look unchanged.
    pub fn ending_mark(&self, patch: usize) -> Option<char> {
        let row = &self.rows[patch];
        let lines = self.pairs[row.pair?].lines;
        let [old, new] = [0, 1].map(|s| self.docs[s].ending(lines[s]));
        let (old, new) = (old?, new?);
        let ending = if row.lines[0].is_some() { old } else { new };
        (old != new).then(|| if ending.contains('\r') { '␍' } else { '␊' })
    }
    fn aligned_line(&self, row: &Row, side: usize) -> Option<usize> {
        row.lines[side].or_else(|| row.pair.map(|i| self.pairs[i].lines[side]))
    }
    pub fn preferred(&self) -> Focus {
        if self.docs[1].present {
            Focus::New
        } else {
            Focus::Old
        }
    }
    pub fn side(&self, focus: Focus) -> usize {
        match focus {
            Focus::Old => 0,
            Focus::New => 1,
            Focus::Diff
                if self
                    .rows
                    .get(self.patch.row)
                    .is_some_and(|r| r.lines[0].is_some() && r.lines[1].is_none()) =>
            {
                0
            }
            _ => usize::from(self.docs[1].present),
        }
    }
    /// A nearby line keeps the other pane in view, but isn't a matching cursor.
    pub fn show_source_cursor(&self, side: usize, focus: Focus) -> bool {
        let patch = match focus {
            Focus::Old | Focus::New => {
                let active = self.side(focus);
                if active == side {
                    return true;
                }
                // Outside the patch the sources scroll together through unchanged text.
                let Some(p) = self.patch_at(active, self.docs[active].row) else {
                    return true;
                };
                p
            }
            Focus::Files | Focus::Diff => self.patch.row,
        };
        self.rows
            .get(patch)
            .is_none_or(|row| self.aligned_line(row, side) == Some(self.docs[side].row))
    }
    /// Hold the peer at the gap before, between or after paired lines.
    fn peer_gap(&self, side: usize, line: usize) -> usize {
        let i = self.changes.partition_point(|c| c[side].end <= line);
        self.changes[i][1 - side].end
    }
    /// Moves the patch cursor to `row`, `col` and both sources to the matching lines.
    pub fn goto_patch(&mut self, row: usize, col: usize) {
        self.patch.set(row, col);
        self.sync_patch();
    }
    /// Align the sources without resetting the diff cursor's preferred cell.
    pub fn sync_patch(&mut self) {
        let i = self.patch.row;
        for s in 0..2 {
            if let Some(n) = self.rows.get(i).and_then(|row| self.aligned_line(row, s)) {
                self.docs[s].set(n, self.patch.col.saturating_sub(1));
            } else if let Some(row) = self.rows.get(i).filter(|row| row.change) {
                let gap = self.peer_gap(1 - s, row.lines[1 - s].unwrap());
                self.docs[s].set(gap, 0);
            } else if let Some((n, _)) = nearest(&self.anchors[s], |&(_, p)| p < i) {
                self.docs[s].set(n, 0);
            }
        }
        self.reveal_cursors();
    }
    pub fn patch_at(&self, s: usize, row: usize) -> Option<usize> {
        let anchors = &self.anchors[s];
        anchors
            .binary_search_by_key(&row, |a| a.0)
            .ok()
            .map(|i| anchors[i].1)
    }
    /// The other side's copy of line `row` of side `s`; `None` for a changed line.
    pub fn counterpart(&self, s: usize, row: usize) -> Option<usize> {
        let other = match self.patch_at(s, row) {
            Some(p) => self.rows[p].lines[1 - s].filter(|_| !self.rows[p].change)?,
            None => {
                let gap = self.gaps[self.gaps.partition_point(|g| g[s] <= row).checked_sub(1)?];
                gap[1 - s] + (row - gap[s])
            }
        };
        (other < self.docs[1 - s].len()).then_some(other)
    }
    pub fn sync(&mut self, s: usize) {
        self.align_sources(s);
        self.reveal_cursors();
    }
    fn align_sources(&mut self, s: usize) {
        let (row, col) = (self.docs[s].row, self.docs[s].col);
        let Some((n, p)) = nearest(&self.anchors[s], |&(n, _)| n < row) else {
            // Identical files have no patch anchors, but still scroll together.
            if let Some(other) = self.counterpart(s, row) {
                self.docs[1 - s].set(other, col);
            }
            return;
        };
        // The patch adds a one-character marker before the source text.
        self.patch.set(p, if n == row { col + 1 } else { 0 });
        if n == row {
            if let Some(m) = self.aligned_line(&self.rows[p], 1 - s) {
                self.docs[1 - s].set(m, col);
            } else {
                let gap = self.peer_gap(s, row);
                self.docs[1 - s].set(gap, 0);
            }
            return;
        }
        if let Some(other) = self.counterpart(s, row) {
            self.docs[1 - s].set(other, col);
        }
    }
    /// Moves to the nearest hunk start after (or before) the patch cursor.
    /// Returns false, without moving, when there is none in that direction.
    pub fn hunk(&mut self, forward: bool) -> bool {
        let row = self.patch.row;
        let target = if forward {
            self.hunks.get(self.hunks.partition_point(|&h| h <= row))
        } else {
            self.hunks
                .partition_point(|&h| h < row)
                .checked_sub(1)
                .map(|i| &self.hunks[i])
        };
        let Some(&start) = target else {
            return false;
        };
        self.goto_patch(start, 0);
        true
    }
    pub fn selected(&self) -> Option<std::ops::RangeInclusive<usize>> {
        self.mark
            .map(|a| a.min(self.patch.row)..=a.max(self.patch.row))
    }
}

/// The first anchor not matching `before` (anchors are sorted on both rows), else the last.
fn nearest(
    anchors: &[(usize, usize)],
    before: impl Fn(&(usize, usize)) -> bool,
) -> Option<(usize, usize)> {
    anchors
        .get(anchors.partition_point(before))
        .or_else(|| anchors.last())
        .copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn changed_line_endings_are_marked_on_both_sides() {
        let marks = |old: &str, new: &str, patch: &str| -> Vec<_> {
            let review = Review::new(crate::git::Comparison {
                old: Some(old.into()),
                new: Some(new.into()),
                patch: patch.into(),
            });
            (0..review.rows.len())
                .map(|n| review.ending_mark(n))
                .collect()
        };
        assert_eq!(
            marks(
                "a\r\nb\r\n",
                "a\nb\r\n",
                "@@ -1,2 +1,2 @@\n-a\r\n+a\n b\r\n"
            ),
            [None, Some('␍'), Some('␊'), None]
        );
        // The same ending, or none at the end of the file, needs no mark.
        for (old, new, patch) in [
            ("a\r\n", "b\r\n", "@@ -1 +1 @@\n-a\r\n+b\r\n"),
            (
                "a\n",
                "a",
                "@@ -1 +1 @@\n-a\n+a\n\\ No newline at end of file\n",
            ),
        ] {
            assert!(marks(old, new, patch).iter().all(Option::is_none));
        }
    }
    #[test]
    fn counterparts_skip_changed_lines_and_follow_hunk_offsets() {
        // Old: a b c d e f g h i; new drops c, changes e to E and inserts X after h.
        let review = Review::new(crate::git::Comparison {
            old: Some("a\nb\nc\nd\ne\nf\ng\nh\ni\n".into()),
            new: Some("a\nb\nd\nE\nf\ng\nh\nX\ni\n".into()),
            patch: "@@ -2,4 +2,3 @@\n b\n-c\n d\n-e\n+E\n@@ -8,2 +7,3 @@\n h\n+X\n i\n".into(),
        });
        let old: Vec<_> = (0..9).map(|row| review.counterpart(0, row)).collect();
        let none = None;
        assert_eq!(
            old,
            [
                Some(0),
                Some(1),
                none,
                Some(2),
                none,
                Some(4),
                Some(5),
                Some(6),
                Some(8)
            ]
        );
        let new: Vec<_> = (0..9).map(|row| review.counterpart(1, row)).collect();
        assert_eq!(
            new,
            [
                Some(0),
                Some(1),
                Some(3),
                none,
                Some(5),
                Some(6),
                Some(7),
                none,
                Some(8)
            ]
        );
        assert_eq!(review.counterpart(1, 9), None);
    }

    #[test]
    fn word_diff_offsets_handle_punctuation_and_unicode() {
        let old = "café.call(foo, 1);";
        let new = "café.call(bar, 2);";
        let [removed, added] = changed_spans(old, new);
        assert_eq!(
            removed.into_iter().map(|r| &old[r]).collect::<Vec<_>>(),
            ["foo", "1"]
        );
        assert_eq!(
            added.into_iter().map(|r| &new[r]).collect::<Vec<_>>(),
            ["bar", "2"]
        );
    }
    #[test]
    fn insertions_inside_identifiers_only_mark_the_inserted_text() {
        let old = "café.userName(id)";
        let new = "café.userDisplayName(id2)";
        let [removed, added] = changed_spans(old, new);
        assert!(removed.is_empty());
        assert_eq!(
            added.iter().map(|r| &new[r.clone()]).collect::<Vec<_>>(),
            ["Display", "2"]
        );
        assert_eq!(changed_spans(new, old), [added, removed]);
    }

    #[test]
    fn substitutions_keep_combining_marks_with_their_base() {
        let old = "cafe\u{301}42";
        let new = "cafe\u{300}43";
        let [removed, added] = changed_spans(old, new);
        assert_eq!(removed, [3..6, 7..8]);
        assert_eq!(added, removed);
    }

    #[test]
    fn utf16_after_non_bmp() {
        let mut doc = Document::new(Some("\t𐐀name\r\n".into()));
        doc.jump(0, 3);
        assert_eq!((doc.col, doc.utf16(), doc.cursor_line()), (2, 3, "\t𐐀name"));
    }
    #[test]
    fn inline_diff_skips_git_eof_metadata() {
        let patch = "@@ -1 +1 @@\n-call(one)\n\\ No newline at end of file\n\
                     +call(two)\n\\ No newline at end of file\n";
        let review = Review::new(Comparison {
            old: Some("call(one)".into()),
            new: Some("call(two)".into()),
            patch: patch.into(),
        });
        assert_eq!(review.changes, [[0..1, 0..1]]);
        assert_eq!(review.source_row(Focus::Diff, 2), None);
        assert_eq!(review.source_row(Focus::Diff, 3), Some((1, 0)));
        for (s, patch) in [(0, 1), (1, 3)] {
            let words = review.changed_spans(s, patch);
            assert_eq!(words, std::slice::from_ref(&(5..8)));
        }
    }
    #[test]
    fn unpaired_changes_only_highlight_the_side_that_contains_them() {
        let mut r = Review::new(Comparison {
            old: Some("a\nremoved\nb\nc\n".into()),
            new: Some("a\nb\nadded\nc\n".into()),
            patch: "@@ -1,4 +1,4 @@\n a\n-removed\n b\n+added\n c\n".into(),
        });
        assert_eq!(r.changes, [[1..2, 1..1], [3..3, 2..3]]);
        for (side, patch) in [(0, 2), (1, 4)] {
            r.goto_patch(patch, 0);
            for focus in [Focus::Files, Focus::Diff, Focus::source(side)] {
                assert!(r.show_source_cursor(side, focus));
                assert!(!r.show_source_cursor(1 - side, focus));
            }
            r.docs[side].set(3, 0);
            r.sync(side);
            assert!(r.show_source_cursor(1 - side, Focus::source(side)));
            r.docs[side].set(side + 1, 0);
            r.sync(side);
            assert!(!r.show_source_cursor(1 - side, Focus::source(side)));
        }
    }

    #[test]
    fn leading_and_middle_insertions_keep_highlights_and_cursors_on_their_peers() {
        let mut r = Review::new(Comparison {
            old: Some("head\n  café(1);\n  timeout(2);\ntail\n".into()),
            new: Some("head\ntrace();\n\tcafé(3);\naudit();\n  timeout(4);\ntail\n".into()),
            patch: "@@ -1,4 +1,6 @@\n head\n-  café(1);\n-  timeout(2);\n+trace();\n+\tcafé(3);\n+audit();\n+  timeout(4);\n tail\n".into(),
        });
        assert_eq!(
            r.changes,
            [[1..1, 1..2], [1..2, 2..3], [2..2, 3..4], [2..3, 4..5]]
        );
        for (old, new) in [(1, 2), (2, 4)] {
            r.docs[0].set(old, 0);
            r.sync(0);
            assert_eq!(r.docs[1].row, new);
            assert!(r.show_source_cursor(1, Focus::Old));
            assert_eq!(r.counterpart(0, old), None);
            r.goto_patch(r.patch_at(1, new).unwrap(), 0);
            assert_eq!(r.docs[0].row, old);
            let extra = r.patch_at(1, new - 1).unwrap();
            r.goto_patch(extra, 0);
            assert!(!r.show_source_cursor(0, Focus::Diff));
            assert_eq!(r.docs[0].row, old);
            assert!(r.changed_spans(1, extra).is_empty());
        }
        for (side, patch, expected) in [(0, 3, "2"), (1, 7, "4")] {
            let line = r.docs[side].line(r.rows[patch].lines[side].unwrap());
            let spans = r.changed_spans(side, patch);
            assert_eq!(spans.len(), 1);
            assert_eq!(&line[spans[0].clone()], expected);
        }
    }

    #[test]
    fn shared_call_names_outweigh_replaced_string_arguments() {
        let mut r = Review::new(Comparison {
            old: Some("set_host(\"localhost\");\nset_port(8080);\n".into()),
            new: Some("load_config();\nset_host(\"production\");\naudit();\nset_port(8443);\n".into()),
            patch: "@@ -1,2 +1,4 @@\n-set_host(\"localhost\");\n-set_port(8080);\n+load_config();\n+set_host(\"production\");\n+audit();\n+set_port(8443);\n".into(),
        });
        assert_eq!(r.docs[1].cursor_line(), "set_host(\"production\");");
        r.goto_patch(3, 0);
        assert!(!r.show_source_cursor(0, Focus::Diff));
        r.goto_patch(4, 0);
        assert!(r.show_source_cursor(0, Focus::Diff));
        assert_eq!(r.docs[0].cursor_line(), "set_host(\"localhost\");");
    }

    #[test]
    fn equal_length_edits_can_shift_across_a_missing_newline_annotation() {
        let mut r = Review::new(Comparison {
            old: Some("obsolete();\nfetch_user(id);".into()),
            new: Some("fetch_active_user(id);\nlog();".into()),
            patch: "@@ -1,2 +1,2 @@\n-obsolete();\n-fetch_user(id);\n\\ No newline at end of file\n+fetch_active_user(id);\n+log();\n\\ No newline at end of file\n".into(),
        });
        r.goto_patch(4, 0);
        assert_eq!(r.docs[0].cursor_line(), "fetch_user(id);");
        assert_eq!(r.changed_spans(1, 4), std::slice::from_ref(&(6..13)));
        assert!(r.changed_spans(0, 1).is_empty());
        assert!(r.changed_spans(1, 5).is_empty());
        assert_eq!(r.source_row(Focus::Diff, 3), None);
    }

    #[test]
    fn equally_similar_candidates_prefer_the_first_and_large_edits_stay_positional() {
        let long = "x".repeat(70_000);
        let mut r = Review::new(Comparison {
            old: Some("run(1)\nkeep\nrun(2)\nkeep\nrun(3)\n".into()),
            new: Some(format!("run(4)\nrun(5)\nkeep\n{long}\nrun(6)\nkeep\ntrace()\nrun(7)\n").into()),
            patch: format!("@@ -1,5 +1,8 @@\n-run(1)\n+run(4)\n+run(5)\n keep\n-run(2)\n+{long}\n+run(6)\n keep\n-run(3)\n+trace()\n+run(7)\n").into(),
        });
        for (old, new) in [(0, 0), (2, 3), (4, 7)] {
            r.docs[0].set(old, 0);
            r.sync(0);
            assert_eq!(r.docs[1].row, new);
        }
    }

    #[test]
    fn excess_removed_lines_hold_the_peer_after_the_replacement() {
        let mut r = Review::new(Comparison {
            old: Some("a\nb\nc\nd\ntail\n".into()),
            new: Some("x\ny\ntail\n".into()),
            patch: "@@ -1,5 +1,3 @@\n-a\n-b\n-c\n-d\n+x\n+y\n tail\n".into(),
        });
        for line in [2, 3] {
            r.docs[0].set(line, 0);
            r.sync(0);
            assert_eq!(r.docs[1].cursor_line(), "tail");
            assert!(!r.show_source_cursor(1, Focus::Old));
            r.goto_patch(1, 0);
            r.goto_patch(line + 1, 0);
            assert_eq!(r.docs[1].cursor_line(), "tail");
        }
    }

    #[test]
    fn context_free_edits_anchor_after_the_preceding_line() {
        let mut r = Review::new(Comparison {
            old: Some("a\nb\nc\nd\n".into()),
            new: Some("a\nx\nb\nd\n".into()),
            patch: "@@ -1,0 +2 @@\n+x\n@@ -3 +3,0 @@\n-c\n".into(),
        });
        assert_eq!(r.changes, [[1..1, 1..2], [2..3, 3..3]]);
        assert_eq!(r.docs[0].cursor_line(), "b");
        assert!(r.hunk(true));
        assert_eq!(r.docs[1].cursor_line(), "d");
    }

    #[test]
    fn paired_replacements_align_in_both_directions() {
        let mut r = Review::new(Comparison {
            old: Some("a\nb\nc\n".into()),
            new: Some("x\ny\nc\n".into()),
            patch: "@@ -1,3 +1,3 @@\n-a\n-b\n+x\n+y\n c\n".into(),
        });
        r.goto_patch(4, 0);
        assert_eq!(r.docs[0].cursor_line(), "b");
        assert!(r.show_source_cursor(0, Focus::New));
        assert!(r.show_source_cursor(1, Focus::Old));
        r.docs[0].set(0, 0);
        r.sync(0);
        assert_eq!(r.docs[1].cursor_line(), "x");
    }
    #[test]
    fn hunk_navigation_stops_at_first_and_last() {
        let old = (1..=12).fold(String::new(), |mut s, n| {
            std::fmt::Write::write_fmt(&mut s, format_args!("l{n}\n")).unwrap();
            s
        });
        let new = old.replace("l1\n", "L1\n").replace("l11\n", "L11\n");
        let mut r = Review::new(Comparison {
            old: Some(old.into()),
            new: Some(new.into()),
            patch: "@@ -1,2 +1,2 @@\n-l1\n+L1\n l2\n@@ -10,3 +10,3 @@\n l10\n-l11\n+L11\n l12\n"
                .into(),
        });
        // Hunks start at their first change: patch rows 1 and 6.
        assert_eq!(r.patch.row, 1);
        assert!(!r.hunk(false));
        assert_eq!(r.patch.row, 1);
        assert!(r.hunk(true));
        assert_eq!(r.patch.row, 6);
        assert!(!r.hunk(true));
        assert_eq!(r.patch.row, 6);
        // From trailing context, back to the start of the current hunk first.
        r.goto_patch(8, 0);
        assert!(r.hunk(false));
        assert_eq!(r.patch.row, 6);
        assert!(r.hunk(false));
        assert_eq!(r.patch.row, 1);
        // From the hunk header above the first change, forward reaches that change.
        r.goto_patch(0, 0);
        assert!(r.hunk(true));
        assert_eq!(r.patch.row, 1);
    }

    #[test]
    fn typechange_sections_keep_their_headers_out_of_the_changes() {
        // `git diff` splits a link replaced by a file into two sections.
        let patch = "diff --git a/link b/link\ndeleted file mode 120000\n\
                     index 4d1ae35..0000000\n--- a/link\n+++ /dev/null\n@@ -1 +0,0 @@\n\
                     -f\n\\ No newline at end of file\ndiff --git a/link b/link\n\
                     new file mode 100644\nindex 0000000..f525151\n--- /dev/null\n\
                     +++ b/link\n@@ -0,0 +1,2 @@\n+regular\n+file\n";
        let r = Review::new(Comparison {
            old: Some("f".into()),
            new: Some("regular\nfile\n".into()),
            patch: patch.into(),
        });
        let changes: Vec<_> = (0..r.rows.len())
            .filter(|&n| r.rows[n].change)
            .map(|n| (n, r.rows[n].lines))
            .collect();
        assert_eq!(
            changes,
            [
                (6, [Some(0), None]),
                (14, [None, Some(0)]),
                (15, [None, Some(1)])
            ]
        );
        assert!(r.pairs.is_empty());
        assert_eq!(r.rows[8].hunk, None);
        assert_eq!(r.anchors, [vec![(0, 6)], vec![(0, 14), (1, 15)]]);
        assert!(
            r.gaps
                .windows(2)
                .all(|g| g[0][0] <= g[1][0] && g[0][1] <= g[1][1])
        );
    }

    #[test]
    fn goto_patch_keeps_the_column() {
        let mut r = Review::new(Comparison {
            old: Some("alpha\nbeta\n".into()),
            new: Some("alpha\ngamma\n".into()),
            patch: "@@ -1,2 +1,2 @@\n alpha\n-beta\n+gamma\n".into(),
        });
        r.goto_patch(3, 4);
        assert_eq!((r.patch.row, r.patch.col), (3, 4));
        assert_eq!(r.docs[1].cursor_line(), "gamma");
        assert_eq!(r.docs[0].cursor_line(), "beta");
    }

    #[test]
    fn insertion_keeps_unchanged_tail_aligned() {
        let mut review = Review::new(Comparison {
            old: Some("a\nb\nc\nd\n".into()),
            new: Some("a\nx\nb\nc\nd\n".into()),
            patch: "@@ -1,2 +1,3 @@\n a\n+x\n b\n".into(),
        });
        assert_eq!(review.docs[1].row, 1);
        review.docs[1].set(4, 0);
        review.sync(1);
        assert_eq!(review.docs[0].row, 3);
        assert_eq!(review.patch_at(0, 1), Some(3));
    }
}
