//! Back/forward navigation across files, revisions and comparisons.
use super::tabs::Jump;
use super::*;

const HISTORY_MAX: usize = 100;

/// A cursor in one revision of a comparison. The path is the one on `side`,
/// so a renamed file resolves to the same tab on either side.
#[derive(Clone, PartialEq)]
pub(super) struct Location {
    mode: Mode,
    path: String,
    side: Option<usize>,
    focus: Focus,
    row: usize,
    column: usize,
}

#[derive(Default)]
pub(super) struct History {
    back: Vec<Location>,
    forward: Vec<Location>,
}

fn push(stack: &mut Vec<Location>, location: Location) {
    if stack.last() == Some(&location) {
        return;
    }
    if stack.len() == HISTORY_MAX {
        stack.remove(0);
    }
    stack.push(location);
}

impl App {
    /// The cursor of the active tab; previews are not locations.
    fn position(&self) -> Option<Location> {
        let i = self.active_tab()?;
        let file = self.current_file()?;
        let focus = match self.focus {
            Focus::Files => self.tabs()[i]
                .focus()
                .unwrap_or_else(|| self.review.preferred()),
            focus => focus,
        };
        let r = &self.review;
        let (doc, side) = match focus {
            Focus::Diff => (&r.patch, None),
            _ => (&r.docs[r.side(focus)], Some(r.side(focus))),
        };
        doc.present.then(|| Location {
            mode: self.mode.clone(),
            path: side
                .map_or(&file.path[..], |s| file.side_path(s))
                .to_owned(),
            side,
            focus,
            row: doc.row,
            column: doc.utf16(),
        })
    }

    /// Runs a navigation and records where it started, if it moved the cursor.
    pub(super) fn recorded<T>(&mut self, go: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let origin = self.position();
        let result = go(self)?;
        if let Some(origin) = origin
            && self.position().as_ref() != Some(&origin)
        {
            push(&mut self.history.back, origin);
            self.history.forward.clear();
        }
        Ok(result)
    }

    pub(super) fn traverse(&mut self, forward: bool) -> Result<()> {
        let start = self.position();
        let h = &self.history;
        let stack = if forward { &h.forward } else { &h.back };
        let to = stack.last().context("No more navigation history")?.clone();
        let jump = Jump {
            focus: to.focus,
            row: to.row,
            column: to.column,
            exact: false,
        };
        let result = self.open_target(to.mode, &to.path, to.side, Some(jump));
        let h = &mut self.history;
        let (from, other) = if forward {
            (&mut h.forward, &mut h.back)
        } else {
            (&mut h.back, &mut h.forward)
        };
        // A location whose file is gone must not block the ones before it.
        from.pop();
        result.context("Skipped an unavailable location")?;
        if let Some(start) = start {
            push(other, start);
        }
        Ok(())
    }

    pub(super) fn open_location(&mut self, peek: &Peek) -> Result<()> {
        let item = &peek.items[peek.index];
        let path = peek
            .relative(&item.path)
            .to_str()
            .context("Non-UTF-8 source path")?;
        let (row, column) = if peek.expanded.is_some() {
            (peek.source.row, peek.source.utf16())
        } else {
            (item.line, item.column)
        };
        let jump = Jump {
            focus: Focus::source(peek.side),
            row,
            column,
            exact: true,
        };
        self.recorded(|app| app.open_target(app.mode.clone(), path, Some(peek.side), Some(jump)))
    }
}
