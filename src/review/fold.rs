//! Source folds share an index across revisions. The patch and all stored
//! positions stay in their original coordinates, including inside a fold.
use super::{Document, Range, Review};

pub(super) struct Fold {
    lines: Range<usize>,
    closed: bool,
}

impl Document {
    fn fold_at(&self, line: usize) -> Option<usize> {
        let i = self.folds.partition_point(|f| f.lines.end <= line);
        self.folds
            .get(i)
            .filter(|f| f.lines.start <= line)
            .map(|_| i)
    }

    pub(super) fn hidden(&self, line: usize) -> Option<&Range<usize>> {
        let fold = &self.folds[self.fold_at(line)?];
        fold.closed.then_some(&fold.lines)
    }

    /// Successive logical lines on one side of the cursor, visiting a closed
    /// region only once regardless of its length or wrapping.
    pub(super) fn neighbors(&self, forward: bool) -> impl Iterator<Item = (usize, usize)> + '_ {
        let mut next = self.row + usize::from(forward);
        std::iter::from_fn(move || {
            let line = if forward { next } else { next.checked_sub(1)? };
            if line >= self.len() {
                return None;
            }
            if let Some(lines) = self.hidden(line) {
                next = if forward { lines.end } else { lines.start };
                Some((lines.start, lines.len()))
            } else {
                next = line + usize::from(forward);
                Some((line, 0))
            }
        })
    }
}

impl Review {
    pub fn clear_folds(&mut self) {
        for doc in &mut self.docs {
            doc.folds.clear();
        }
    }

    pub fn set_folding(&mut self, enabled: bool, context: usize) {
        if !enabled {
            self.clear_folds();
            return;
        }
        if self.changes.is_empty() || !self.docs[0].folds.is_empty() {
            return;
        }
        let mut after = [0, 0];
        let lengths = self.docs.each_ref().map(Document::len);
        for i in 0..=self.changes.len() {
            let change = self.changes.get(i);
            let before = change.map_or(lengths, |c| [c[0].start, c[1].start]);
            let trim_start = if i == 0 { 0 } else { context };
            let trim_end = if change.is_none() { 0 } else { context };
            let ranges = [0, 1].map(|s| after[s] + trim_start..before[s].saturating_sub(trim_end));
            // A marker should save at least two rows. Only fold one-to-one
            // context, never a one-sided change or a whole unchanged file.
            if ranges[0].len() >= 3 && ranges[0].len() == ranges[1].len() {
                let closed = self
                    .docs
                    .iter()
                    .zip(&ranges)
                    .all(|(d, r)| !r.contains(&d.row));
                for (doc, lines) in self.docs.iter_mut().zip(ranges) {
                    doc.folds.push(Fold { lines, closed });
                }
            }
            if let Some(c) = change {
                after = [c[0].end, c[1].end];
            }
        }
    }

    fn close_fold(&mut self, index: usize, closed: bool) {
        for doc in &mut self.docs {
            doc.folds[index].closed = closed;
        }
    }

    /// Direct jumps (including restored tabs and diff context) must reveal the
    /// actual destination on both sides before the next cursor movement.
    pub fn reveal_cursors(&mut self) {
        for side in 0..2 {
            let doc = &self.docs[side];
            if let Some(i) = doc.fold_at(doc.row)
                && doc.folds[i].closed
            {
                self.close_fold(i, false);
            }
        }
    }

    /// Toggle the nearest region, preferring the one below on ties. Closing
    /// around the cursor places it on the nearest remaining context line.
    pub fn toggle_fold(&mut self, side: usize) -> Option<(bool, usize)> {
        let doc = &self.docs[side];
        let row = doc.row;
        let next = doc.folds.partition_point(|f| f.lines.end <= row);
        let index = match (next.checked_sub(1), doc.folds.get(next)) {
            (None, None) => return None,
            (Some(prev), None) => prev,
            (Some(prev), Some(f))
                if row + 1 - doc.folds[prev].lines.end < f.lines.start.saturating_sub(row) =>
            {
                prev
            }
            _ => next,
        };
        let fold = &doc.folds[index];
        let close = !fold.closed;
        let lines = &fold.lines;
        let count = lines.len();
        if close && lines.contains(&row) {
            let target = if lines.start > 0
                && (lines.end == doc.len() || row - lines.start < lines.end - row)
            {
                lines.start - 1
            } else {
                lines.end
            };
            self.docs[side].set(target, 0);
            self.sync(side);
        }
        self.close_fold(index, close);
        Some((close, count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::Comparison;

    fn folded() -> Review {
        let old = (1..=40).map(|i| format!("l{i}\n")).collect::<String>();
        let new = old
            .replace("l10\n", "added\nl10\n")
            .replace("l30\n", "edited\n");
        let mut r = Review::new(Comparison {
            old: Some(old.into()),
            new: Some(new.into()),
            patch:
                "@@ -9,2 +9,3 @@\n l9\n+added\n l10\n@@ -29,3 +30,3 @@\n l29\n-l30\n+edited\n l31\n"
                    .into(),
        });
        r.set_folding(true, 2);
        r
    }

    fn markers(doc: &Document) -> Vec<Range<usize>> {
        doc.screen_rows(40, 50, 25)
            .0
            .into_iter()
            .filter(|r| r.hidden > 0)
            .map(|r| r.line..r.line + r.hidden)
            .collect()
    }

    #[test]
    fn context_and_expansion_follow_source_offsets_on_both_sides() {
        let mut r = folded();
        assert_eq!(markers(&r.docs[0]), [0..7, 11..27, 32..40]);
        assert_eq!(markers(&r.docs[1]), [0..7, 12..28, 33..41]);
        r.docs[1].set(11, 0);
        r.sync(1);
        assert_eq!(r.toggle_fold(1), Some((false, 16)));
        assert_eq!(markers(&r.docs[0]), [0..7, 32..40]);
        r.docs[0].set(15, 0);
        r.sync(0);
        assert_eq!(r.toggle_fold(0), Some((true, 16)));
        assert_eq!(r.docs[0].cursor_line(), "l11");
        assert_eq!(r.docs[1].cursor_line(), "l11");
        assert_eq!(markers(&r.docs[1]), [0..7, 12..28, 33..41]);
        r.set_folding(false, 2);
        assert!(markers(&r.docs[0]).is_empty() && markers(&r.docs[1]).is_empty());
    }

    #[test]
    fn motion_skips_markers_and_jumps_reveal_the_first_and_last_lines() {
        let mut r = folded();
        r.docs[1].view.set((2, 4));
        r.docs[1].set(11, 2);
        r.docs[1].move_rows(1);
        assert_eq!((r.docs[1].row, r.docs[1].col), (28, 0));
        r.docs[1].move_rows(-1);
        assert_eq!((r.docs[1].row, r.docs[1].col), (11, 2));
        r.docs[1].word(true);
        assert_eq!(r.docs[1].cursor_line(), "l28");
        r.docs[1].word(false);
        assert_eq!(r.docs[1].cursor_line(), "l11");
        r.docs[1].move_rows(-100);
        assert_eq!(r.docs[1].row, 7);
        r.docs[1].move_rows(isize::MIN);
        r.sync(1);
        assert_eq!(r.docs[0].row, 0);
        assert_eq!(markers(&r.docs[0]), [11..27, 32..40]);
        r.docs[0].move_rows(isize::MAX);
        r.sync(0);
        assert_eq!(r.docs[1].cursor_line(), "l40");
        assert_eq!(markers(&r.docs[1]), [12..28]);
    }

    #[test]
    fn no_fold_for_identical_files_or_short_gaps() {
        let same = "unchanged\n".repeat(30);
        let mut r = Review::new(Comparison {
            old: Some(same.clone().into()),
            new: Some(same.into()),
            patch: "".into(),
        });
        r.set_folding(true, 1);
        assert!(markers(&r.docs[0]).is_empty());
        let mut r = folded();
        r.set_folding(false, 2);
        r.set_folding(true, 9);
        assert!(markers(&r.docs[1]).is_empty());
    }
}
