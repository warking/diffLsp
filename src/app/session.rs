//! Comparison sessions: every comparison keeps its tabs while another one is
//! shown. The one live Review belongs to the active tab or the list preview.
use super::tabs::Group;
use super::*;
use std::mem;

/// Where a review handed to `display` comes from.
#[derive(Clone, Copy, Default, PartialEq)]
pub(super) enum Origin {
    /// Built from the comparison: it still needs syntax colours.
    #[default]
    New,
    /// Parked earlier, coloured.
    Parked,
    /// The shown review itself, unchanged: its selections still apply.
    Shown,
}

pub(super) struct Session {
    pub(super) mode: Mode,
    pub(super) group: Group,
    selection: Option<String>,
    branch: Option<ReviewBranch>,
    view: Option<Action>,
}

/// Language servers of comparisons left most recently, kept warm for a return.
const SUSPENDED_SERVERS: usize = 2;
/// Server processes kept across the shown and the suspended comparisons.
const WARM_SERVERS: usize = 6;

/// What a comparison's snapshots were taken from, recorded when its servers
/// were (re)started: the index (Worktree, Staged) and HEAD (Staged). They
/// resume while HEAD is unchanged; a changed index resets the index side.
#[derive(Default)]
pub(super) struct Basis {
    index: Option<watch::IndexStamp>,
    /// HEAD in Staged, `Some(None)` while unborn: the first commit moves it.
    head: Option<Option<String>>,
}

impl Basis {
    fn now(repo: &Repo, mode: &Mode) -> Self {
        Self {
            index: index_side(mode).and_then(|_| watch::IndexStamp::new(repo).ok()),
            head: matches!(mode, Mode::Staged).then(|| head(repo)),
        }
    }

    fn head_moved(&self, repo: &Repo) -> bool {
        self.head
            .as_ref()
            .is_some_and(|recorded| *recorded != head(repo))
    }
}

/// The commit HEAD names; None while the branch is unborn.
fn head(repo: &Repo) -> Option<String> {
    repo.resolve("HEAD", "commit").ok()
}

/// The side whose snapshot is the index: only it goes stale when staging.
fn index_side(mode: &Mode) -> Option<usize> {
    match mode {
        Mode::Working => Some(0),
        Mode::Staged => Some(1),
        Mode::Base(_) | Mode::Between(..) => None,
    }
}

/// A comparison's language servers while another comparison is shown.
pub(super) struct Servers {
    mode: Mode,
    basis: Basis,
    pub(super) servers: crate::semantic::Suspended,
}

/// Recently shown reviews keep their syntax colours. Content decides reuse,
/// so live comparisons never show a stale review.
const PARKED_REVIEWS: usize = 4;

#[derive(Default)]
pub(super) struct Parked(VecDeque<(Mode, File, Review)>);

impl Parked {
    pub(super) fn clear_folds(&mut self) {
        for (_, _, review) in &mut self.0 {
            review.clear_folds();
        }
    }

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
        if &self.mode == mode {
            // A refresh (staging included) keeps them: showing the next
            // review restarts exactly the sides whose snapshots changed.
            if !self.semantic.ready() {
                self.restart_servers(mode);
            }
            return;
        }
        let outgoing = Servers {
            mode: self.mode.clone(),
            basis: mem::take(&mut self.basis),
            servers: self.semantic.suspend(),
        };
        self.servers.retain(|s| s.mode != outgoing.mode);
        // Without servers, only snapshot copies would be kept: not worth the disk.
        if outgoing.servers.servers() > 0 {
            self.servers.push_back(outgoing);
        }
        let target = self
            .servers
            .iter()
            .position(|s| &s.mode == mode)
            .and_then(|i| self.servers.remove(i));
        // An index change only invalidates the index side, which `display`
        // (always next) resets: the other side's servers stay warm.
        match target.filter(|s| !s.basis.head_moved(&self.repo)) {
            Some(s) => {
                self.semantic.resume(s.servers);
                self.basis = s.basis;
            }
            None => self.restart_servers(mode),
        }
        while self.servers.len() > SUSPENDED_SERVERS {
            self.servers.pop_front();
        }
        self.cap_servers();
    }

    /// Bounds server processes (and their snapshot copies) across the shown
    /// comparison, its lookup reader and the suspended ones: suspended go
    /// first, then the shown comparison's idle ones.
    pub(super) fn cap_servers(&mut self) {
        let reader = matches!(
            &self.modal,
            Some(Modal::Peek(peek)) if matches!(
                peek.expanded.as_ref().map(|e| &e.client),
                Some(crate::navigation::ReaderClient::Dedicated(_))
            )
        );
        let current = self.semantic.servers() + usize::from(reader);
        let mut suspended: usize = self.servers.iter().map(|s| s.servers.servers()).sum();
        while current + suspended > WARM_SERVERS
            && let Some(dropped) = self.servers.pop_front()
        {
            suspended -= dropped.servers.servers();
        }
        if current > WARM_SERVERS {
            self.semantic.trim(WARM_SERVERS - usize::from(reader));
        }
    }

    /// Restarts every server, e.g. on an explicit refresh.
    pub(super) fn restart_servers(&mut self, mode: &Mode) {
        self.semantic.reset(&self.repo, mode);
        self.basis = Basis::now(&self.repo, mode);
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
    /// content is unchanged.
    pub(super) fn review_for(&mut self, mode: &Mode, file: &File) -> Result<(Review, Origin)> {
        if mode == &self.mode
            && let Some(watch) = &self.watch
        {
            self.read_stamps = Some(watch.before_read(&self.repo, Some(file)));
        } else if mode != &self.mode && matches!(mode, Mode::Working | Mode::Base(_)) {
            // The destination's watcher starts after this read: hand it these.
            self.read_stamps = watch::ReadStamps::now(&self.repo, file).ok();
        }
        let c = self.comparison(mode, file)?;
        if self.loaded.as_ref() == Some(file)
            && &self.review_mode == mode
            && self.review.matches(&c)
        {
            return Ok((mem::take(&mut self.review), Origin::Shown));
        }
        Ok(match self.parked.take(mode, file, &c) {
            Some(review) => (review, Origin::Parked),
            None => (Review::new(c), Origin::New),
        })
    }

    pub(super) fn display(&mut self, file: Option<File>, mut review: Review, origin: Origin) {
        self.load_due = None;
        // Reloading an unchanged review (another file staged, say) keeps the
        // selections, so the next Space still applies to the marked lines.
        if origin != Origin::Shown {
            let path = |f: Option<&File>| f.map(|f| f.path.clone());
            if (self.review.mark.is_some() || self.comments.mark.is_some())
                && path(self.loaded.as_ref()) == path(file.as_ref())
            {
                self.notice = "File changed · selection cleared".into();
            }
            self.comments.mark = None;
            self.search.clear();
            review.mark = None;
        }
        review.set_folding(
            self.preferences.fold_unchanged,
            self.preferences.fold_context,
        );
        let shown = mem::replace(&mut self.review, review);
        if let Some(previous) = self.loaded.take()
            && shown.docs.iter().any(|d| d.present)
        {
            self.parked.park(self.review_mode.clone(), previous, shown);
        }
        self.review_mode = self.mode.clone();
        self.loaded = file;
        self.follow_comments();
        // Servers stay warm across files until the snapshots they read change.
        let read = self
            .read_stamps
            .take()
            .filter(|stamps| stamps.file.as_ref() == self.loaded.as_ref());
        if let Some(w) = &mut self.watch {
            let stamps = read.unwrap_or_else(|| w.before_read(&self.repo, self.loaded.as_ref()));
            w.record(stamps);
        }
        self.semantic.close_file();
        // Checked against what the servers' snapshots were taken from, however
        // the change came (staging here, another tool, a moved HEAD): a moved
        // HEAD restarts both sides, an index change only the index side.
        if self.basis.head_moved(&self.repo) {
            let mode = self.mode.clone();
            self.restart_servers(&mode);
        } else if let Some(side) = index_side(&self.mode)
            && !self
                .basis
                .index
                .as_ref()
                .is_some_and(watch::IndexStamp::unchanged)
        {
            self.semantic.reset_side(&self.repo, &self.mode, side);
            self.basis.index = watch::IndexStamp::new(&self.repo).ok();
        }
        if origin == Origin::New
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
        let (review, origin) = file
            .as_ref()
            .and_then(|f| match self.review_for(&self.mode.clone(), f) {
                Ok(review) => Some(review),
                Err(e) => {
                    self.notice = format!("{e:#}");
                    None
                }
            })
            .unwrap_or_default();
        // A preview has no saved tab state. Only keep focus on the same
        // file and pane, so a hunk command cannot move to the next file.
        if self.group.active.is_none()
            && (!self
                .current_file()
                .zip(file.as_ref())
                .is_some_and(|(a, b)| tabs::same_entry(a, b))
                || match self.focus {
                    Focus::Old | Focus::New => !review.docs[review.side(self.focus)].present,
                    Focus::Diff => review.rows.is_empty(),
                    Focus::Files => false,
                })
        {
            self.focus = Focus::Files;
        }
        self.display(file, review, origin);
        if let Some(i) = self.group.active {
            self.restore_tab(i);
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
            // Enter returns to this tab while the list highlights its file.
            self.list_mark = Some(file.path.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_commit_invalidates_servers_started_on_an_unborn_head() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("a"), "a\n")?;
        repo.run(&["add", "a"])?;
        let basis = Basis::now(&repo, &Mode::Staged);
        assert!(!basis.head_moved(&repo));
        repo.run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "first",
        ])?;
        assert!(basis.head_moved(&repo));
        Ok(())
    }
}
