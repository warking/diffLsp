//! Tabs own navigation state only; the shown tab owns the one live Review.
#[cfg(test)]
mod tests;
use super::*;

pub struct Tab {
    pub file: File,
    state: Option<ViewState>,
    used: u64,
}

impl Tab {
    /// The pane the tab was left in.
    pub(super) fn focus(&self) -> Option<Focus> {
        self.state.as_ref().map(|s| s.focus)
    }
}

struct ViewState {
    focus: Focus,
    cursors: [(usize, usize); 3],
    search: String,
    /// Fingerprint of the review the cursors were saved in.
    content: u64,
}

/// Changes when hunks can have moved: the patch carries every hunk's lines.
fn content(r: &Review) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    r.patch.text.hash(&mut hasher);
    r.docs.each_ref().map(|d| d.text.len()).hash(&mut hasher);
    hasher.finish()
}

#[derive(Default)]
pub(super) struct Group {
    pub(super) tabs: Vec<Tab>,
    pub(super) active: Option<usize>,
    clock: u64,
}

/// What to open: an entry of a comparison's list, or a path seen on a side.
pub(super) enum Target<'a> {
    /// Refound in the target comparison's current list, keeping its side.
    Entry(File),
    Path(&'a str, Option<usize>),
}

/// Where to put the cursor after opening a file.
#[derive(Clone, Copy)]
pub(super) struct Jump {
    pub focus: Focus,
    pub row: usize,
    /// UTF-16 column, as language servers report it.
    pub column: usize,
    /// Fail rather than move a location that no longer exists.
    pub exact: bool,
}

impl Jump {
    /// Fits the jump to `r`: an inexact jump to a removed side or line moves
    /// to the nearest remaining one instead of failing.
    fn fit(self, r: &Review) -> Result<Self> {
        let present = |focus| match focus {
            Focus::Diff => !r.rows.is_empty(),
            _ => r.docs[r.side(focus)].present,
        };
        let len = |focus| match focus {
            Focus::Diff => r.patch.len(),
            _ => r.docs[r.side(focus)].len(),
        };
        if present(self.focus) && self.row < len(self.focus) {
            return Ok(self);
        }
        ensure!(!self.exact, "Location unavailable on this revision");
        let focus = if present(self.focus) {
            self.focus
        } else {
            r.preferred()
        };
        ensure!(present(focus), "Source unavailable");
        Ok(Self {
            focus,
            row: self.row.min(len(focus).saturating_sub(1)),
            ..self
        })
    }
}

/// A deletion and a new file may share a path but have distinct previews and tabs.
pub(super) fn same_entry(a: &File, b: &File) -> bool {
    a.valid_path
        && b.valid_path
        && a.path == b.path
        && a.external_side() == b.external_side()
        && (a.status == 'D') == (b.status == 'D')
}

impl Group {
    pub(super) fn find(&self, file: &File) -> Option<usize> {
        self.tabs.iter().position(|t| same_entry(&t.file, file))
    }

    pub(super) fn recent(&self) -> Option<usize> {
        self.tabs
            .iter()
            .enumerate()
            .max_by_key(|(_, t)| t.used)
            .map(|(i, _)| i)
    }

    pub(super) fn activate(&mut self, file: &File) -> usize {
        let i = self.find(file).unwrap_or_else(|| {
            self.tabs.push(Tab {
                file: file.clone(),
                state: None,
                used: 0,
            });
            self.tabs.len() - 1
        });
        self.clock += 1;
        self.tabs[i].used = self.clock;
        self.active = Some(i);
        i
    }

    // Staging may leave a file unchanged or remove one side.
    pub(super) fn reconcile(&mut self, files: &[File]) {
        for tab in &mut self.tabs {
            if let Ok(file) = tab.file.refind(files) {
                tab.file = file;
            }
        }
        // A newly detected rename can unite two former paths. Keep the most recent view.
        let mut i = 0;
        while i < self.tabs.len() {
            let earlier = self.find(&self.tabs[i].file).unwrap();
            if earlier == i {
                i += 1;
            } else {
                let duplicate = self.tabs.remove(i);
                if duplicate.used > self.tabs[earlier].used {
                    self.tabs[earlier] = duplicate;
                }
            }
        }
        if self.active.is_some() {
            self.active = self.recent();
        }
    }

    /// Returns whether the shown tab was closed.
    fn close(&mut self, i: usize, action: Action) -> bool {
        let active = self.active;
        match action {
            Action::TabCloseOthers => {
                let keep = self.tabs.remove(i);
                self.tabs.clear();
                self.tabs.push(keep);
                self.active = active.map(|_| 0);
                active.is_some_and(|a| a != i)
            }
            Action::TabCloseGroup => {
                self.tabs.clear();
                self.active.take().is_some()
            }
            _ => {
                self.tabs.remove(i);
                self.active = active.and_then(|_| self.recent());
                active == Some(i)
            }
        }
    }
}

impl App {
    pub fn tabs(&self) -> &[Tab] {
        &self.group.tabs
    }
    pub fn active_tab(&self) -> Option<usize> {
        self.group.active
    }

    pub(super) fn save_tab(&mut self) {
        let Some(i) = self.group.active else { return };
        if !self.review.docs.iter().any(|d| d.present) {
            return;
        }
        let tab = &mut self.group.tabs[i];
        let focus = if self.focus == Focus::Files {
            tab.focus().unwrap_or_else(|| self.review.preferred())
        } else {
            self.focus
        };
        let r = &self.review;
        tab.state = Some(ViewState {
            focus,
            cursors: [&r.docs[0], &r.docs[1], &r.patch].map(|d| (d.row, d.col)),
            search: self.search.clone(),
            content: content(r),
        });
    }

    /// Focuses tab `i` (already shown) where it was left.
    pub(super) fn restore_tab(&mut self, i: usize) {
        let file = &self.group.tabs[i].file;
        if let Some(idx) = self.files.iter().position(|f| f == file) {
            self.index = idx;
        }
        if !self.review.docs.iter().any(|d| d.present) {
            self.focus = Focus::Files;
            return;
        }
        self.focus = self.review.preferred();
        let Some(state) = &self.group.tabs[i].state else {
            return;
        };
        self.search.clone_from(&state.search);
        let r = &mut self.review;
        for (doc, &(row, col)) in r.docs.iter_mut().zip(&state.cursors) {
            doc.set(row, col);
        }
        r.patch.set(state.cursors[2].0, state.cursors[2].1);
        r.reveal_cursors();
        if state.content != content(r) {
            // Hunks may have moved: realign the diff and the other side with the
            // source cursor of the focused (or preferred) side.
            let s = match state.focus {
                f @ (Focus::Old | Focus::New) => r.side(f),
                _ => r.side(r.preferred()),
            };
            if r.docs[s].present {
                r.sync(s);
            }
        }
        match state.focus {
            Focus::Diff if self.show_diff && !r.rows.is_empty() => self.focus = Focus::Diff,
            f @ (Focus::Old | Focus::New) if r.docs[r.side(f)].present => self.focus = f,
            _ => {}
        }
    }

    fn pin(&mut self, file: File, review: Option<(Review, session::Origin)>) {
        self.save_tab();
        let i = self.group.activate(&file);
        self.group.tabs[i].file = file.clone();
        if let Some((review, origin)) = review {
            self.display(Some(file), review, origin);
        }
        self.load_due = None;
        self.clear_marks();
        self.restore_tab(i);
    }

    /// Enter can return to a tab only while it has a source to focus and
    /// the list still highlights what it did when the user left the tab.
    pub fn return_tab(&self) -> Option<usize> {
        self.group.active.filter(|_| {
            self.review.docs.iter().any(|d| d.present)
                && (self.files.is_empty()
                    || self.files.get(self.index).map(|f| &f.path) == self.list_mark.as_ref())
        })
    }

    pub(super) fn enter_from_files(&mut self) -> Result<()> {
        match self.return_tab() {
            Some(i) => {
                self.restore_tab(i);
                Ok(())
            }
            _ if !self.files.is_empty() => self.open_file(self.index),
            _ => Ok(()),
        }
    }

    /// Opens list entry `i`, which stays selected even if it can't be shown.
    pub(super) fn open_file(&mut self, i: usize) -> Result<()> {
        self.index = i;
        self.load_due = None;
        let file = self.files[i].clone();
        let result =
            self.recorded(|app| app.open_target(app.mode.clone(), Target::Entry(file), None));
        self.after_failed_open(result, i)
    }

    /// Opens a repository path, resolved in the live comparison's current
    /// state: the path list may know a file the change list doesn't yet.
    pub(super) fn open_path(&mut self, path: &str) -> Result<()> {
        self.sync_files()?;
        let result =
            self.recorded(|app| app.open_target(app.mode.clone(), Target::Path(path, None), None));
        match self
            .files
            .iter()
            .position(|f| f.valid_path && f.path == path)
        {
            Some(i) => self.after_failed_open(result, i),
            None => result,
        }
    }

    /// A changed file that can't be shown (binary, too large) is still the
    /// one Space stages: select it in the list and focus the list, never the
    /// pane of the file that stays on screen.
    fn after_failed_open(&mut self, result: Result<()>, i: usize) -> Result<()> {
        if result.is_err() {
            self.index = i;
            self.load_due = None;
            self.focus = Focus::Files;
            self.list_mark = None;
        }
        result
    }

    /// Relists a live comparison's changes now, without waiting for the watcher.
    pub(super) fn sync_files(&mut self) -> Result<()> {
        if matches!(self.mode, Mode::Between(..)) {
            return Ok(());
        }
        let files = self.repo.files(&self.mode)?;
        if let Some(watch) = &mut self.watch {
            watch.listed();
        }
        if files != self.files {
            self.index = self.selection_in(&files);
            self.files = files;
            self.group.reconcile(&self.files);
        }
        Ok(())
    }

    /// Opens `path` as seen on `side` of `mode` in a tab. Everything that can
    /// fail happens first: a failed jump leaves the view and its popup intact.
    pub(super) fn open_target(
        &mut self,
        mode: Mode,
        target: Target<'_>,
        jump: Option<Jump>,
    ) -> Result<()> {
        let files = (self.mode != mode)
            .then(|| self.repo.files(&mode))
            .transpose()?;
        // Always resolve in the current list: a remembered status may be stale.
        let list = files.as_deref().unwrap_or(&self.files);
        let file = match target {
            Target::Entry(file) => file.refind(list)?,
            Target::Path(path, side) => File::resolve(list, path, side)?,
        };
        let reuse = self.mode == mode
            && self.current_file() == Some(&file)
            && self.review.docs.iter().any(|d| d.present);
        let review = if reuse {
            None
        } else {
            Some(self.review_for(&mode, &file)?)
        };
        let jump = match jump {
            Some(jump) => {
                let r = review.as_ref().map_or(&self.review, |(r, _)| r);
                Some(jump.fit(r)?)
            }
            None => None,
        };
        if let Some(files) = files {
            self.prepare_comparison(mode, None, files)?;
            self.group.active = None;
        }
        self.pin(file, review);
        if let Some(jump) = jump {
            self.focus = jump.focus;
            let r = &mut self.review;
            if jump.focus == Focus::Diff {
                self.show_diff = true;
                r.patch.jump(jump.row, jump.column);
                r.sync_patch();
            } else {
                let s = r.side(jump.focus);
                r.docs[s].jump(jump.row, jump.column);
                r.sync(s);
            }
        }
        Ok(())
    }

    fn group_for(&self, mode: &Mode) -> &Group {
        if mode == &self.mode {
            &self.group
        } else {
            &self
                .suspended
                .iter()
                .find(|s| &s.mode == mode)
                .unwrap()
                .group
        }
    }

    pub(super) fn switch_tab(&mut self, mode: Mode, i: usize) -> Result<()> {
        let file = self.group_for(&mode).tabs[i].file.clone();
        self.recorded(|app| {
            if mode != app.mode {
                let files = app.repo.files(&mode)?;
                let file = file.refind(&files)?;
                app.prepare_comparison(mode, None, files)?;
                app.group.activate(&file);
            } else {
                app.save_tab();
                app.group.activate(&file);
            }
            app.restore_view();
            Ok(())
        })
    }

    pub(super) fn cycle_tab(&mut self, forward: bool) -> Result<()> {
        let n = self.tabs().len();
        ensure!(n > 0, "No open files in this comparison");
        let i = match self.group.active {
            Some(i) if forward => (i + 1) % n,
            Some(i) => (i + n - 1) % n,
            None => self.group.recent().unwrap(),
        };
        self.switch_tab(self.mode.clone(), i)
    }

    pub(super) fn close_current(&mut self) -> Result<()> {
        let i = self.group.active.context("Preview · no active tab")?;
        self.close_tab(&self.mode.clone(), i, Action::TabClose);
        Ok(())
    }

    fn close_tab(&mut self, mode: &Mode, i: usize, action: Action) {
        self.forget_left(mode);
        if mode == &self.mode {
            if self.group.close(i, action) {
                self.focus = Focus::Files;
                self.restore_view();
            }
        } else if let Some(s) = self.suspended.iter_mut().find(|s| s.mode == *mode) {
            s.group.close(i, action);
            self.suspended.retain(|s| !s.group.tabs.is_empty());
        }
    }

    /// This comparison's tabs, then the others, most recently left first.
    pub(super) fn tab_picker(&self) -> Picker {
        let mut items = Vec::new();
        let mut add = |mode: &Mode, group: &Group| {
            let label = mode.label();
            for (i, tab) in group.tabs.iter().enumerate() {
                let path = &tab.file.path;
                let current = if mode == &self.mode && group.active == Some(i) {
                    "*"
                } else {
                    " "
                };
                let suffix = match tab.file.external_side() {
                    Some(0) => " · External Previous",
                    Some(_) => " · External Current",
                    None => "",
                };
                items.push((
                    format!("{current} {label}  {path}{suffix}"),
                    Choice::Tab(mode.clone(), i),
                ));
            }
        };
        add(&self.mode, &self.group);
        for session in self.suspended.iter().rev() {
            add(&session.mode, &session.group);
        }
        let mut p = Picker::new("Open files", items);
        p.open_files = true;
        p.selected = self.active_tab().unwrap_or(0);
        p
    }

    /// Typing filters; `Context::Tabs` commands act on the selected tab.
    pub(super) fn tab_picker_key(&mut self, mut p: Picker, event: &KeyEvent) -> Result<()> {
        let Some(action) = self.keys.action(config::Context::Tabs, event) else {
            if let Some(index) = p.key(event, &self.keys) {
                return self.choose(p.items.swap_remove(index).1);
            }
            self.modal = Some(Modal::Pick(p));
            return Ok(());
        };
        let selected = p.matching().nth(p.selected);
        let Some(Choice::Tab(mode, i)) = selected.map(|index| &p.items[index].1) else {
            self.modal = Some(Modal::Pick(p));
            return Ok(());
        };
        let (mode, i) = (mode.clone(), *i);
        if action == Action::TabHere {
            let file = self.group_for(&mode).tabs[i].file.clone();
            let result =
                self.recorded(|app| app.open_target(app.mode.clone(), Target::Entry(file), None));
            if result.is_err() {
                self.modal = Some(Modal::Pick(p));
            }
            return result;
        }
        self.close_tab(&mode, i, action);
        let mut next = self.tab_picker();
        if next.items.is_empty() {
            return Ok(());
        }
        // The exact filter and caret: trimming could widen what the next close hits.
        next.set_query(p.query().clone());
        let count = next.matching().len();
        next.selected = p.selected.min(count.saturating_sub(1));
        self.modal = Some(Modal::Pick(next));
        Ok(())
    }
}
