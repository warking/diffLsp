//! Soft wrapping shared by the renderer and vertical cursor movement.
use super::Document;
use crate::text::{graphemes, width};
use std::collections::VecDeque;

#[derive(Clone, Copy, Default)]
pub struct Offset {
    pub byte: usize,
    pub chars: usize,
    pub units: usize,
    pub cells: usize,
}

#[derive(Clone, Copy)]
pub struct ScreenRow {
    pub line: usize,
    /// Number of source lines represented by a fold marker, zero on real text.
    pub hidden: usize,
    pub start: Offset,
    pub end: Offset,
}

impl ScreenRow {
    /// Match the painter's zero-width caret, including after a tab at the edge.
    pub fn x(self, line: &str, col: usize, columns: usize) -> usize {
        let mut chars = self.start.chars;
        let (mut x, mut last) = (0, 0);
        for (_, g) in graphemes(&line[self.start.byte..self.end.byte]) {
            let w = width(g);
            if w > 0 {
                last = x;
            }
            chars += g.chars().count();
            if chars > col {
                break;
            }
            x += w;
            if crate::text::is_control(g) && x < columns {
                last = x;
            }
        }
        last
    }

    fn column(self, line: &str, x: usize) -> usize {
        self.start.chars + crate::text::column_at_cell(&line[self.start.byte..self.end.byte], x)
    }
}

// For long lines only, remember every 64th wrap boundary. The document is
// immutable, so only a change of pane width invalidates these checkpoints.
const LONG: usize = 4096;
const STRIDE: usize = 64;

pub(super) struct LongLine {
    plain: bool,
    columns: usize,
    checkpoints: Vec<Offset>,
}

impl LongLine {
    fn new(text: &str) -> Self {
        Self {
            plain: text.is_ascii() && !text.contains('\t'),
            columns: 0,
            checkpoints: Vec::new(),
        }
    }

    fn before(&self, col: usize, above: usize) -> (usize, Offset) {
        let i = self
            .checkpoints
            .partition_point(|p| p.chars <= col)
            .saturating_sub(above.div_ceil(STRIDE));
        let offset = if i == 0 {
            Offset::default()
        } else {
            self.checkpoints[i - 1]
        };
        (i * STRIDE, offset)
    }
}

impl Document {
    // Restart cursor and UTF-16 conversions at a known cluster boundary.
    fn before_col(&self, col: usize) -> Offset {
        let line = self.cursor_line();
        if col == 0 || line.len() < LONG {
            return Offset::default();
        }
        let mut lines = self.long_lines.borrow_mut();
        let index = lines.entry(self.row).or_insert_with(|| LongLine::new(line));
        if index.plain {
            let byte = col.min(line.len() - 1);
            return Offset {
                byte,
                chars: byte,
                units: byte,
                cells: byte,
            };
        }
        index.before(col, 0).1
    }

    pub(super) fn cluster(&self, col: usize, select: fn(&str, usize) -> usize) -> usize {
        // Include the preceding cluster for leftward movement.
        let start = self.before_col(col.saturating_sub(1));
        start.chars + select(&self.cursor_line()[start.byte..], col - start.chars)
    }

    pub fn move_horizontal(&mut self, forward: bool) {
        self.preferred_cell = None;
        self.col = self.cluster(
            self.col,
            if forward {
                crate::text::next_cluster
            } else {
                crate::text::prev_cluster
            },
        );
    }

    pub fn utf16(&self) -> usize {
        self.utf16_at(self.col)
    }

    pub fn utf16_at(&self, col: usize) -> usize {
        let line = self.cursor_line();
        let start = self.before_col(col);
        start.units
            + line[start.byte..]
                .chars()
                .take(col - start.chars)
                .map(char::len_utf16)
                .sum::<usize>()
    }

    // Even an empty line takes one row. Keep zero-width clusters with their
    // base at the right edge and move a wide cluster or tab down whole.
    fn split(
        &self,
        line: usize,
        columns: usize,
        col: usize,
        above: usize,
        hidden: usize,
    ) -> impl Iterator<Item = ScreenRow> + '_ {
        let text = if hidden == 0 { self.line(line) } else { "" };
        let columns = columns.max(1);
        let (mut number, mut end) = (0, Offset::default());
        let mut plain = false;
        if text.len() >= LONG {
            let mut lines = self.long_lines.borrow_mut();
            let index = lines.entry(line).or_insert_with(|| LongLine::new(text));
            plain = index.plain;
            if plain {
                let row = col.min(text.len() - 1) / columns;
                let byte = row.saturating_sub(above) * columns;
                end = Offset {
                    byte,
                    chars: byte,
                    units: byte,
                    cells: byte,
                };
            } else {
                if index.columns != columns {
                    index.columns = columns;
                    index.checkpoints.clear();
                }
                (number, end) = index.before(col, above);
            }
        }
        let mut clusters = graphemes(&text[end.byte..]).peekable();
        let mut done = false;
        std::iter::from_fn(move || {
            if done {
                return None;
            }
            let start = end;
            if plain {
                let byte = end.byte.saturating_add(columns).min(text.len());
                end = Offset {
                    byte,
                    chars: byte,
                    units: byte,
                    cells: byte,
                };
            } else {
                while let Some(&(_, g)) = clusters.peek() {
                    let w = width(g);
                    let used = end.cells - start.cells;
                    if used > 0 && w > 0 && used + w > columns {
                        break;
                    }
                    clusters.next();
                    end.byte += g.len();
                    end.cells += w;
                    for c in g.chars() {
                        end.chars += 1;
                        end.units += c.len_utf16();
                    }
                }
                number += 1;
                if text.len() >= LONG && number % STRIDE == 0 && end.byte < text.len() {
                    let mut lines = self.long_lines.borrow_mut();
                    let checkpoints = &mut lines.get_mut(&line).unwrap().checkpoints;
                    if checkpoints.len() == number / STRIDE - 1 {
                        checkpoints.push(end);
                    }
                }
            }
            done = end.byte == text.len();
            Some(ScreenRow {
                line,
                hidden,
                start,
                end,
            })
        })
    }
    /// A popup only needs to know whether the content will fill its bounds.
    pub fn wrapped_height(&self, columns: usize, limit: usize) -> usize {
        if self.len() >= limit {
            return limit;
        }
        (0..self.len())
            .flat_map(|n| self.split(n, columns, 0, 0, 0))
            .take(limit)
            .count()
    }

    /// Keep at most a screen of rows around the caret. `above` is the desired
    /// number above it, adjusted to fill spare space at either end of the file.
    pub fn screen_rows(
        &self,
        columns: usize,
        height: usize,
        above: usize,
    ) -> (Vec<ScreenRow>, usize) {
        if height == 0 || self.len() == 0 {
            return (Vec::new(), 0);
        }
        let above = above.min(height - 1);
        let mut rows = VecDeque::with_capacity(height);
        let line = self.cursor_line();
        let mut current = self.split(self.row, columns, self.col, height - 1, 0);
        for row in current.by_ref() {
            if rows.len() == height {
                rows.pop_front();
            }
            rows.push_back(row);
            if row.end.chars > self.col || row.end.byte == line.len() {
                break;
            }
        }
        let mut cursor = rows.len() - 1;
        let next = self
            .neighbors(true)
            .flat_map(|(n, hidden)| self.split(n, columns, 0, 0, hidden));
        for row in current.chain(next).take(height - 1) {
            if rows.len() == height {
                if cursor <= above {
                    break;
                }
                rows.pop_front();
                cursor -= 1;
            }
            rows.push_back(row);
        }
        // Only walk earlier lines if they can contribute visible rows. Keep
        // just the tail of a long previous line, even for minified files.
        let mut tail = VecDeque::new();
        for (n, hidden) in self.neighbors(false) {
            let needed = above.saturating_sub(cursor).max(height - rows.len());
            if needed == 0 {
                break;
            }
            for row in self.split(n, columns, usize::MAX, needed - 1, hidden) {
                if tail.len() == needed {
                    tail.pop_front();
                }
                tail.push_back(row);
            }
            cursor += tail.len();
            rows.truncate(height - tail.len());
            while let Some(row) = tail.pop_back() {
                rows.push_front(row);
            }
        }
        (rows.into(), cursor)
    }

    pub(crate) fn move_rows(&mut self, step: isize) {
        let (columns, _) = self.view.get();
        if self.len() == 0 {
            return;
        }
        // First/last line need only the current fragment and the destination.
        let distance = match step {
            isize::MIN | isize::MAX => 0,
            _ => step.unsigned_abs(),
        };
        // Look one row past a potential marker. It occupies screen space but
        // cannot be a cursor destination or a target for source actions.
        let reach = distance + usize::from(distance > 0 && !self.folds.is_empty());
        let above = if step < 0 { reach } else { 0 };
        let (rows, cursor) = self.screen_rows(columns, reach + 1, above);
        let target = match step {
            isize::MIN => self.split(0, columns, 0, 0, 0).next().unwrap(),
            isize::MAX => self
                .split(self.len() - 1, columns, usize::MAX, 0, 0)
                .last()
                .unwrap(),
            _ => {
                let mut i = cursor.saturating_add_signed(step).min(rows.len() - 1);
                if rows[i].hidden > 0 {
                    i = if i == 0 {
                        1
                    } else if i + 1 == rows.len() {
                        i - 1
                    } else {
                        i.saturating_add_signed(step.signum())
                    };
                }
                rows[i]
            }
        };
        let x = match self.preferred_cell {
            Some((width, x)) if width == columns => x,
            _ => rows[cursor].x(self.cursor_line(), self.col, columns),
        };
        self.preferred_cell = Some((columns, x));
        self.row = target.line;
        self.col = target.column(self.cursor_line(), x);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Action, navigation::move_cursor};

    #[test]
    fn long_lines_keep_their_tail_and_utf16_position_after_reflow() {
        for unit in ["abcd", "a𠀀\tb"] {
            let line = unit.repeat(2048);
            let mut doc = Document::new(Some(format!("{line}\nend").into()));
            for columns in [12, 12, 17, 12] {
                doc.set(0, usize::MAX);
                let (rows, cursor) = doc.screen_rows(columns, 5, 2);
                let last = rows[cursor];
                assert_eq!(last.end.byte, line.len());
                assert_eq!(doc.utf16(), line.encode_utf16().count() - 1);
                doc.set(1, 0);
                let (rows, cursor) = doc.screen_rows(columns, 5, 2);
                assert_eq!(cursor, 4);
                assert_eq!(rows[cursor - 1].start.byte, last.start.byte);
                doc.set(0, 4096);
                let (rows, cursor) = doc.screen_rows(columns, 5, 2);
                assert_eq!(cursor, 2);
                assert!(rows[cursor].start.chars <= doc.col && rows[cursor].end.chars > doc.col);
                assert_eq!(doc.utf16(), unit.encode_utf16().count() * 1024);
            }
        }
    }

    #[test]
    fn wrapped_motion_syncs_both_sources_and_the_patch_prefix() {
        let line = "0123456789".repeat(40);
        let mut review = crate::review::Review::new(crate::git::Comparison {
            old: Some(format!("a{line}").into()),
            new: Some(format!("b{line}").into()),
            patch: format!("@@ -1 +1 @@\n-a{line}\n+b{line}\n").into(),
        });
        review.docs[1].view.set((40, 10));
        review.patch.view.set((80, 5));
        move_cursor(&mut review.docs[1], Action::HalfPageDown);
        review.sync(1);
        assert_eq!((review.docs[0].col, review.patch.col), (200, 201));
        move_cursor(&mut review.patch, Action::Down);
        review.sync_patch();
        assert_eq!((review.docs[0].col, review.docs[1].col), (280, 280));
    }

    #[test]
    fn first_and_last_rows_retain_the_preferred_cell_across_short_lines() {
        let mut doc = Document::new(Some(
            "\t界abcd\n0123456789abcdef\nx\nabcdefgh12345678".into(),
        ));
        doc.view.set((8, 4));
        doc.set(1, 14);
        for (action, position) in [
            (Action::Down, (2, 0)),
            (Action::FirstLine, (0, 2)),
            (Action::LastLine, (3, 14)),
            (Action::FirstLine, (0, 2)),
        ] {
            move_cursor(&mut doc, action);
            assert_eq!((doc.row, doc.col), position, "{action:?}");
        }
    }

    #[test]
    fn vertical_motion_follows_visual_rows_and_reflows_on_resize() {
        let mut doc = Document::new(Some("abc界d\n\n0123456789abcdef\nend".into()));
        doc.view.set((4, 4));
        for (action, position) in [
            (Action::Down, (0, 3)),
            (Action::Down, (1, 0)),
            (Action::PageDown, (2, 12)),
            (Action::HalfPageUp, (2, 4)),
            (Action::PageUp, (0, 0)),
            (Action::PageDown, (2, 4)),
            (Action::PageDown, (3, 0)),
            (Action::Up, (2, 12)),
        ] {
            move_cursor(&mut doc, action);
            assert_eq!((doc.row, doc.col), position, "{action:?}");
        }
        doc.view.set((8, 4));
        move_cursor(&mut doc, Action::Up);
        assert_eq!((doc.row, doc.col), (2, 4));
        move_cursor(&mut doc, Action::LineEnd);
        assert_eq!((doc.row, doc.col), (2, 15));
    }
}
