//! Comparison sessions: every comparison keeps its tabs while another one is
//! shown. The one live Review belongs to the active tab or the list preview.
use super::tabs::Group;
use super::*;
use std::mem;

pub(super) struct Session {
    pub(super) mode: Mode,
    pub(super) group: Group,
    selection: Option<String>,
    branch: Option<ReviewBranch>,
    view: Option<Action>,
}

/// Language servers of comparisons left most recently, kept warm for a return.
const SUSPENDED_SERVERS: usize = 2;

/// A comparison's language servers while another comparison is shown. Live
/// comparisons keep the index stamp their snapshots were taken at.
pub(super) struct Servers {
    mode: Mode,
    index: Option<watch::IndexStamp>,
    servers: crate::semantic::Suspended,
}

/// Recently shown reviews keep their syntax colours. Content decides reuse,
/// so live comparisons never show a stale review.
const PARKED_REVIEWS: usize = 4;

#[derive(Default)]
pub(super) struct Parked(VecDeque<(Mode, File, Review)>);

impl Parked {
    fn park(&mut self, mode: Mode, file: File, review: Review) {
        if self.0.len() == PARKED_REVIEWS {
            self.0.pop_front();
        }
        self.0.push_back((mode, file, review));
    }

    fn take(&mut self, mode: &Mode, file: &File, c: &Comparison) -> Option<Review> {
        let i = self.0.iter().position(|(m, f, _)| m == mode && f == file)?;
        let (.., review) = self.0.remove(i)?;
        review.matches(c).then_some(review)
    }
}

impl App {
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
                .map(|i| self.suspended.remove(i));
            let next_branch = if view == Some(Action::Commits) {
                self.review_branch.clone()
            } else {
                None
            };
            // Suspended sessions stay in most-recently-left order.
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
                // An explicit history choice keeps its own context, even none (HEAD).
                if view.is_none() {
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
        self.switch_servers(&mode);
        self.mode = mode;
        self.files = files;
        self.branch = branch;
        self.watch = watch;
        self.group.reconcile(&self.files);
    }

    /// Parks the current comparison's language servers and resumes the
    /// target's while its snapshots are still valid; else starts afresh.
    fn switch_servers(&mut self, mode: &Mode) {
        let live = |mode: &Mode| matches!(mode, Mode::Working | Mode::Staged);
        if &self.mode == mode {
            // Refreshing a commit pair can't change its snapshots.
            if !matches!(mode, Mode::Between(..)) || !self.semantic.ready() {
                self.semantic.reset(&self.repo, mode);
            }
            return;
        }
        let index = live(&self.mode)
            .then(|| watch::IndexStamp::new(&self.repo).ok())
            .flatten();
        let outgoing = Servers {
            mode: self.mode.clone(),
            index,
            servers: self.semantic.suspend(),
        };
        self.servers.retain(|s| s.mode != outgoing.mode);
        self.servers.push_back(outgoing);
        let target = self
            .servers
            .iter()
            .position(|s| &s.mode == mode)
            .and_then(|i| self.servers.remove(i));
        while self.servers.len() > SUSPENDED_SERVERS {
            self.servers.pop_front();
        }
        // Index snapshots are only valid while the index is unchanged.
        match target.filter(|s| s.index.as_ref().is_none_or(watch::IndexStamp::unchanged)) {
            Some(s) => self.semantic.resume(s.servers),
            None => self.semantic.reset(&self.repo, mode),
        }
    }

    pub(super) fn comparison(&mut self, mode: &Mode, file: &File) -> Result<Comparison> {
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

    /// The review of `file`, reusing the shown or a parked one when its
    /// content is unchanged. True when it still needs syntax colours.
    pub(super) fn review_for(&mut self, mode: &Mode, file: &File) -> Result<(Review, bool)> {
        if mode == &self.mode
            && let Some(watch) = &self.watch
        {
            self.read_stamps = Some(watch.before_read(&self.repo, Some(file)));
        }
        let c = self.comparison(mode, file)?;
        if self.loaded.as_ref() == Some(file)
            && &self.review_mode == mode
            && self.review.matches(&c)
        {
            return Ok((mem::take(&mut self.review), false));
        }
        Ok(match self.parked.take(mode, file, &c) {
            Some(review) => (review, false),
            None => (Review::new(c), true),
        })
    }

    pub(super) fn display(&mut self, file: Option<File>, mut review: Review, fresh: bool) {
        self.load_due = None;
        self.comments.mark = None;
        self.search.clear();
        review.mark = None;
        let shown = mem::replace(&mut self.review, review);
        if let Some(previous) = self.loaded.take()
            && shown.docs.iter().any(|d| d.present)
        {
            self.parked.park(self.review_mode.clone(), previous, shown);
        }
        self.review_mode = self.mode.clone();
        self.loaded = file;
        // Servers stay warm across files until the snapshots they read change.
        let read = self
            .read_stamps
            .take()
            .filter(|stamps| stamps.file.as_ref() == self.loaded.as_ref());
        let changed = match &mut self.watch {
            Some(w) => {
                let stamps =
                    read.unwrap_or_else(|| w.before_read(&self.repo, self.loaded.as_ref()));
                w.record(stamps)
            }
            None => self
                .index_stamp
                .as_mut()
                .is_some_and(watch::IndexStamp::changed),
        };
        if changed {
            self.semantic.reset(&self.repo, &self.mode);
        } else {
            self.semantic.close_file();
        }
        if fresh
            && let Some(f) = &self.loaded
            && self.review.docs.iter().any(|d| d.present)
        {
            self.review.highlight(&f.old_path, &f.path);
        }
    }

    pub(super) fn restore_view(&mut self) {
        let file = match self.group.active {
            Some(i) => Some(self.group.tabs[i].file.clone()),
            None => self.files.get(self.index).cloned(),
        };
        let (review, fresh) = file
            .as_ref()
            .and_then(|f| match self.review_for(&self.mode.clone(), f) {
                Ok(review) => Some(review),
                Err(e) => {
                    self.notice = format!("{e:#}");
                    None
                }
            })
            .unwrap_or_default();
        self.display(file, review, fresh);
        if let Some(i) = self.group.active {
            self.restore_tab(i);
        } else if !self.review.docs.iter().any(|d| d.present) {
            self.focus = Focus::Files;
        }
    }

    /// Shows the file-list selection: its tab when it has one, else a preview.
    /// Either way the list keeps focus.
    pub(super) fn load(&mut self) {
        self.save_tab();
        self.leave_tab();
        let focus = self.focus;
        self.group.active = None;
        if let Some(file) = self.files.get(self.index)
            && self.group.find(file).is_some()
        {
            self.group.activate(file);
        }
        self.restore_view();
        if focus == Focus::Files {
            self.focus = Focus::Files;
        }
    }

    pub(super) fn reload_tabs(&mut self) {
        self.save_tab();
        self.group.reconcile(&self.files);
        self.restore_view();
    }

    /// Repository paths for Open file. Commit pairs never change, so their
    /// list is kept until the comparison changes.
    pub(super) fn repository_paths(&mut self) -> Result<Vec<String>> {
        if let Some((mode, paths)) = &self.paths
            && *mode == self.mode
        {
            return Ok(paths.clone());
        }
        let paths = self.repo.paths(&self.mode, &self.files)?;
        if matches!(self.mode, Mode::Between(..)) {
            self.paths = Some((self.mode.clone(), paths.clone()));
        }
        Ok(paths)
    }
}
