//! Back/forward navigation across files, revisions and comparisons.
use super::tabs::{Jump, Target};
use super::*;
use std::path::Path;

const HISTORY_MAX: usize = 100;

/// A cursor in one revision of a comparison. The path is the one on `side`,
/// so a renamed file resolves to the same tab on either side.
#[derive(Clone, PartialEq)]
pub(super) struct Location {
    mode: Mode,
    /// The comparison's header view and branch history, restored with it.
    view: Option<Action>,
    branch: Option<ReviewBranch>,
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
    /// The tab last left for a list preview: where a navigation from the
    /// preview starts.
    left: Option<Location>,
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
            view: self.view,
            branch: self.review_branch.clone(),
            path: side
                .map_or(&file.path[..], |s| file.side_path(s))
                .to_owned(),
            side,
            focus,
            row: doc.row,
            column: doc.utf16(),
        })
    }

    /// Remembers the active tab's cursor as the origin of navigations from a preview.
    pub(super) fn leave_tab(&mut self) {
        // Loading an already-open tab under the list cursor is still a preview.
        if self.history.left.is_none() {
            self.history.left = self.position();
        }
    }

    /// During list browsing the active tab may only be a preview.
    fn origin(&self) -> Option<Location> {
        self.history.left.clone().or_else(|| self.position())
    }

    /// A left tab closed in `mode` may be gone: never start from it.
    pub(super) fn forget_left(&mut self, mode: &Mode) {
        if self.history.left.as_ref().is_some_and(|l| &l.mode == mode) {
            self.history.left = None;
        }
    }

    /// Records reaching another tab from the list as leaving the tab left for it.
    pub(super) fn commit_left(&mut self) {
        let Some(left) = self.history.left.take() else {
            return;
        };
        if self
            .position()
            .is_some_and(|here| here.mode != left.mode || here.path != left.path)
        {
            push(&mut self.history.back, left);
            self.history.forward.clear();
        }
    }

    /// Runs a navigation and records where it started, if it moved the cursor.
    pub(super) fn recorded<T>(&mut self, go: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let origin = self.origin();
        let result = go(self)?;
        self.history.left = None;
        if let Some(origin) = origin
            && self.position().as_ref() != Some(&origin)
        {
            push(&mut self.history.back, origin);
            self.history.forward.clear();
        }
        Ok(result)
    }

    pub(super) fn traverse(&mut self, forward: bool) -> Result<()> {
        let start = self.origin();
        let h = &self.history;
        let stack = if forward { &h.forward } else { &h.back };
        let to = stack.last().context("No more navigation history")?.clone();
        let jump = Jump {
            focus: to.focus,
            row: to.row,
            column: to.column,
            exact: false,
        };
        let switches = to.mode != self.mode;
        let mut result =
            self.open_target(to.mode.clone(), Target::Path(&to.path, to.side), Some(jump));
        // The remembered side may be gone (a file deleted from disk): the
        // other side of the same path can still show it.
        if result.is_err()
            && let Some(side) = to.side
        {
            let other = Target::Path(&to.path, Some(1 - side));
            result = self.open_target(to.mode.clone(), other, Some(jump));
        }
        // A comparison reopened without its tabs lost its header and branch.
        if result.is_ok() && switches && matches!(to.mode, Mode::Between(..)) {
            if self.view.is_none() {
                self.view = to.view;
            }
            if self.review_branch.is_none() {
                self.review_branch = to.branch.clone();
            }
        }
        let h = &mut self.history;
        let (from, other) = if forward {
            (&mut h.forward, &mut h.back)
        } else {
            (&mut h.back, &mut h.forward)
        };
        // A location whose file is gone must not block the ones before it.
        from.pop();
        result.context("Skipped an unavailable location")?;
        h.left = None;
        if let Some(start) = start {
            push(other, start);
        }
        Ok(())
    }

    pub(super) fn open_peek(&mut self, peek: &Peek) -> Result<()> {
        let item = &peek.items[peek.index];
        let (row, column) = if peek.expanded.is_some() {
            (peek.source.row, peek.source.utf16())
        } else {
            (item.line, item.column)
        };
        self.open_location(peek.side, &peek.root, &item.path, row, column)
    }

    /// How to open a file a server reported: by its repository path or, when
    /// it isn't part of the comparison, by its absolute one, read-only.
    pub(super) fn document_path<'a>(
        &mut self,
        side: usize,
        root: &Path,
        source: &'a Path,
    ) -> Result<&'a str> {
        let path = source
            .strip_prefix(root)
            .unwrap_or(source)
            .to_str()
            .context("Non-UTF-8 source path")?;
        // Ignored files in the workspace (node_modules, .venv).
        let file = File::resolve(&self.files, path, Some(side))?;
        if file.status == '='
            && source.is_file()
            && self.comparison(&self.mode.clone(), &file).is_err()
        {
            // Either side may have changed since the last listing. Only the
            // worktree can contain ignored files. Snapshot paths are temporary.
            self.sync_files()?;
            if side == 1
                && matches!(self.mode, Mode::Working | Mode::Base(_))
                && File::resolve(&self.files, path, Some(side))?.status == '='
            {
                return source.to_str().context("Non-UTF-8 source path");
            }
        }
        Ok(path)
    }

    pub(super) fn open_location(
        &mut self,
        side: usize,
        root: &Path,
        source: &Path,
        row: usize,
        column: usize,
    ) -> Result<()> {
        let path = self.document_path(side, root, source)?;
        let jump = Jump {
            focus: Focus::source(side),
            row,
            column,
            exact: true,
        };
        let target = Target::Path(path, Some(side));
        self.recorded(|app| app.open_target(app.mode.clone(), target, Some(jump)))
    }
}
