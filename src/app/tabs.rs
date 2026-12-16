//! Tabs own navigation state only. The visible tab or preview owns the one live Review.
#[cfg(test)]
mod tests;
use super::*;
use std::mem;

pub struct Tab {
    pub file: File,
    state: Option<ViewState>,
    used: u64,
}

struct ViewState {
    focus: Focus,
    cursors: [(usize, usize); 3],
    search: String,
}

#[derive(Default)]
pub(super) struct Group {
    tabs: Vec<Tab>,
    active: Option<usize>,
    clock: u64,
}

pub(super) struct Session {
    mode: Mode,
    group: Group,
    selection: Option<String>,
    branch: Option<ReviewBranch>,
    view: Option<Action>,
}

#[derive(Clone)]
struct Location {
    mode: Mode,
    file: File,
    focus: Focus,
    row: usize,
    column: usize,
}

#[derive(Default)]
pub(super) struct History {
    back: Vec<Location>,
    forward: Vec<Location>,
}

impl Group {
    fn find(&self, file: &File) -> Option<usize> {
        self.tabs.iter().position(|t| {
            t.file.path == file.path && t.file.external_side() == file.external_side()
        })
    }

    fn recent(&self) -> Option<usize> {
        self.tabs
            .iter()
            .enumerate()
            .max_by_key(|(_, t)| t.used)
            .map(|(i, _)| i)
    }

    fn activate(&mut self, file: &File) -> usize {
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

    // A staged hunk may leave the same document unchanged or remove one side.
    fn reconcile(&mut self, files: &[File]) {
        for tab in &mut self.tabs {
            if tab.file.external_side().is_none()
                && let Ok(file) = File::resolve(files, &tab.file.path, None)
            {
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
            tab.state
                .as_ref()
                .map_or_else(|| self.review.preferred(), |s| s.focus)
        } else {
            self.focus
        };
        let r = &self.review;
        tab.state = Some(ViewState {
            focus,
            cursors: [&r.docs[0], &r.docs[1], &r.patch].map(|d| (d.row, d.col)),
            search: self.search.clone(),
        });
    }

    pub(super) fn install_comparison(
        &mut self,
        mode: Mode,
        view: Option<Action>,
        files: Vec<File>,
        branch: String,
        watch: Option<watch::Watch>,
    ) {
        self.save_tab();
        self.load_due = None;
        let mut index = self.selection_in(&files);
        let mut header = view;
        if self.mode != mode {
            let previous = self
                .suspended
                .iter()
                .position(|s| s.mode == mode)
                .map(|i| self.suspended.swap_remove(i));
            let next_branch = if view == Some(Action::Commits) {
                self.review_branch.clone()
            } else {
                None
            };
            if !self.group.tabs.is_empty() {
                self.suspended.push(Session {
                    mode: self.mode.clone(),
                    group: mem::take(&mut self.group),
                    selection: self.files.get(self.index).map(|f| f.path.clone()),
                    branch: self.review_branch.take(),
                    view: self.view,
                });
            }
            self.review_branch = next_branch;
            self.focus = Focus::Files;
            if let Some(session) = previous {
                index = files
                    .iter()
                    .position(|f| Some(&f.path) == session.selection.as_ref())
                    .unwrap_or(index);
                self.group = session.group;
                self.group.active = self.group.recent();
                header = view.or(session.view);
                if view.is_none() || self.review_branch.is_none() {
                    self.review_branch = session.branch;
                }
            }
        }
        self.view = match &mode {
            Mode::Working | Mode::Base(_) => Some(Action::Worktree),
            Mode::Staged => Some(Action::Staged),
            Mode::Between(..) => header,
        };
        if !matches!(self.view, Some(Action::Branches | Action::Commits)) {
            self.review_branch = None;
        }
        self.index = index;
        self.mode = mode;
        self.files = files;
        self.branch = branch;
        self.watch = watch;
        self.semantic.reset(&self.repo, &self.mode);
        self.group.reconcile(&self.files);
    }

    fn comparison(&mut self, mode: &Mode, file: &File) -> Result<Comparison> {
        if !matches!(mode, Mode::Between(..)) || file.external_side().is_some() {
            return self.repo.load(mode, file);
        }
        if let Some(c) = self.cache.get(mode, file) {
            return Ok(c);
        }
        let c = self.repo.load(mode, file)?;
        self.cache.insert(mode, file, &c);
        Ok(c)
    }

    fn display(&mut self, file: Option<File>, review: Review) {
        self.load_due = None;
        self.comments.mark = None;
        self.search.clear();
        self.loaded = file;
        self.review = review;
        let changed = self
            .watch
            .as_mut()
            .is_some_and(|w| w.record(&self.repo, self.loaded.as_ref()));
        if changed || matches!(self.mode, Mode::Staged) {
            self.semantic.reset(&self.repo, &self.mode);
        } else {
            self.semantic.close_file();
        }
        if let Some(f) = &self.loaded
            && self.review.docs.iter().any(|d| d.present)
        {
            self.review.highlight(&f.old_path, &f.path);
        }
    }

    fn restore_tab(&mut self, i: usize) {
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
        match state.focus {
            Focus::Diff if self.show_diff && !r.rows.is_empty() => self.focus = Focus::Diff,
            f @ (Focus::Old | Focus::New) if r.docs[r.side(f)].present => self.focus = f,
            _ => {}
        }
    }

    pub(super) fn restore_view(&mut self) {
        let file = match self.group.active {
            Some(i) => Some(self.group.tabs[i].file.clone()),
            None => self.files.get(self.index).cloned(),
        };
        let review = file
            .as_ref()
            .and_then(|f| match self.comparison(&self.mode.clone(), f) {
                Ok(c) => Some(Review::new(c)),
                Err(e) => {
                    self.notice = format!("{e:#}");
                    None
                }
            })
            .unwrap_or_default();
        self.display(file, review);
        if let Some(i) = self.group.active {
            self.restore_tab(i);
        } else if !self.review.docs.iter().any(|d| d.present) {
            self.focus = Focus::Files;
        }
    }

    pub(super) fn load(&mut self) {
        self.save_tab();
        self.group.active = None;
        self.restore_view();
    }

    pub(super) fn reload_tabs(&mut self) {
        self.save_tab();
        self.group.reconcile(&self.files);
        self.restore_view();
    }

    fn pin(&mut self, file: File, review: Option<Review>) {
        self.save_tab();
        let i = self.group.activate(&file);
        self.group.tabs[i].file = file.clone();
        if let Some(review) = review {
            self.display(Some(file), review);
        }
        self.load_due = None;
        self.clear_marks();
        self.restore_tab(i);
    }

    pub(super) fn open_file(&mut self, i: usize) -> Result<()> {
        let file = self.files[i].clone();
        if self.current_file() == Some(&file) && self.review.docs.iter().any(|d| d.present) {
            self.pin(file, None);
            return Ok(());
        }
        self.open_target(self.mode.clone(), file, None)
    }

    pub(super) fn open_path(&mut self, path: &str) -> Result<()> {
        let file = File::resolve(&self.files, path, None)?;
        self.open_target(self.mode.clone(), file, None)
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
        if mode != self.mode {
            let files = self.repo.files(&mode)?;
            let file = File::resolve(&files, &file.path, file.external_side())?;
            self.prepare_comparison(mode, None, files)?;
            self.group.activate(&file);
        } else {
            self.save_tab();
            self.group.activate(&file);
        }
        self.restore_view();
        Ok(())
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

    pub(super) fn tab_picker(&self) -> Picker {
        let mut items = Vec::new();
        let mut add = |mode: &Mode, group: &Group| {
            let label = comments::comparison_label(mode);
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
        for session in &self.suspended {
            add(&session.mode, &session.group);
        }
        let mut p = Picker::new("Open files", items);
        p.tab_filter = Some(false);
        p.selected = self.active_tab().unwrap_or(0);
        p
    }

    pub(super) fn tab_picker_key(&mut self, mut p: Picker, event: &KeyEvent) -> Result<()> {
        let typing = p.tab_filter == Some(true);
        let action = self.keys.action(config::Context::Tabs, event);
        if event.code == Esc {
            if !typing {
                return Ok(());
            }
            p.tab_filter = Some(false);
        } else if !typing && action == Some(Action::TabFilter) {
            p.tab_filter = Some(true);
        } else if let Some(action) = action.filter(|_| !typing) {
            let selected = p.matching().nth(p.selected);
            if let Some(index) = selected
                && let Choice::Tab(mode, i) = &p.items[index].1
            {
                if action == Action::TabHere {
                    let file = &self.group_for(mode).tabs[*i].file;
                    let target = File::resolve(&self.files, &file.path, file.external_side())?;
                    let result = self.open_target(self.mode.clone(), target, None);
                    if result.is_err() {
                        self.modal = Some(Modal::Pick(p));
                    }
                    return result;
                }
                self.close_tab(mode, *i, action);
                let mut next = self.tab_picker();
                if next.items.is_empty() {
                    return Ok(());
                }
                next.paste(&p.query().text);
                next.tab_filter = Some(false);
                let count = next.matching().len();
                next.selected = p.selected.min(count.saturating_sub(1));
                p = next;
            }
        } else if let Some(index) = p.key(event, &self.keys) {
            return self.choose(p.items.swap_remove(index).1);
        }
        self.modal = Some(Modal::Pick(p));
        Ok(())
    }

    fn position(&self) -> Option<Location> {
        let file = self.current_file()?;
        let focus = if self.focus == Focus::Files {
            self.active_tab()
                .and_then(|i| self.tabs()[i].state.as_ref())
                .map_or_else(|| self.review.preferred(), |s| s.focus)
        } else {
            self.focus
        };
        let r = &self.review;
        let doc = if focus == Focus::Diff {
            &r.patch
        } else {
            &r.docs[r.side(focus)]
        };
        doc.present.then(|| Location {
            mode: self.mode.clone(),
            file: file.clone(),
            focus,
            row: doc.row,
            column: doc.utf16(),
        })
    }

    pub(super) fn remember_jump(&mut self) {
        if let Some(pos) = self.position() {
            self.history.back.push(pos);
        }
        self.history.forward.clear();
    }

    pub(super) fn traverse(&mut self, forward: bool) -> Result<()> {
        let start = self.position();
        let stack = if forward {
            &self.history.forward
        } else {
            &self.history.back
        };
        let pos = stack.last().context("No more navigation history")?.clone();
        self.open_target(pos.mode, pos.file, Some((pos.focus, pos.row, pos.column)))?;
        let h = &mut self.history;
        let (from, to) = if forward {
            (&mut h.forward, &mut h.back)
        } else {
            (&mut h.back, &mut h.forward)
        };
        from.pop();
        to.extend(start);
        Ok(())
    }

    pub(super) fn open_location(&mut self, peek: &Peek) -> Result<()> {
        let item = &peek.items[peek.index];
        let path = peek
            .relative(&item.path)
            .to_str()
            .context("Non-UTF-8 source path")?;
        let file = File::resolve(&self.files, path, Some(peek.side))?;
        let (row, column) = if peek.expanded.is_some() {
            (peek.source.row, peek.source.utf16())
        } else {
            (item.line, item.column)
        };
        let origin = self.position();
        self.open_target(
            self.mode.clone(),
            file,
            Some((Focus::source(peek.side), row, column)),
        )?;
        self.history.back.extend(origin);
        self.history.forward.clear();
        Ok(())
    }

    // Prepare content before changing comparisons: a failed jump must leave Peek usable.
    fn open_target(
        &mut self,
        mode: Mode,
        file: File,
        jump: Option<(Focus, usize, usize)>,
    ) -> Result<()> {
        let files = (self.mode != mode)
            .then(|| self.repo.files(&mode))
            .transpose()?;
        let file = if let Some(files) = &files {
            File::resolve(files, &file.path, file.external_side())?
        } else {
            file
        };
        let reuse = self.mode == mode
            && self.current_file() == Some(&file)
            && self.review.docs.iter().any(|d| d.present);
        let review = if reuse {
            None
        } else {
            Some(Review::new(self.comparison(&mode, &file)?))
        };
        let r = review.as_ref().unwrap_or(&self.review);
        if let Some((focus, row, _)) = jump {
            let doc = if focus == Focus::Diff {
                &r.patch
            } else {
                &r.docs[r.side(focus)]
            };
            ensure!(
                doc.present && row < doc.len(),
                "Location unavailable on this revision"
            );
        }
        if let Some(files) = files {
            self.prepare_comparison(mode, None, files)?;
            self.group.active = None;
        }
        self.pin(file, review);
        if let Some((focus, row, column)) = jump {
            self.focus = focus;
            let r = &mut self.review;
            if focus == Focus::Diff {
                self.show_diff = true;
                r.patch.jump(row, column);
                r.goto_patch(row, r.patch.col);
            } else {
                let s = r.side(focus);
                r.docs[s].jump(row, column);
                r.sync(s);
            }
        }
        Ok(())
    }

    pub(super) fn open_comment_file(&mut self, mode: Mode, path: &str, focus: Focus) -> Result<()> {
        let origin = self.position();
        let file = File::resolve(
            if self.mode == mode { &self.files } else { &[] },
            path,
            std::path::Path::new(path)
                .is_absolute()
                .then_some(usize::from(focus != Focus::Old)),
        )?;
        self.open_target(mode, file, None)?;
        self.history.back.extend(origin);
        self.history.forward.clear();
        Ok(())
    }

    fn close_tab(&mut self, mode: &Mode, i: usize, action: Action) {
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
}
