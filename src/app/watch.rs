//! Poll Git's own worktree list so ignore rules, renames and linked worktrees
//! behave exactly like manual refresh. At most one scan is in flight per view.
use super::{App, File, Focus, Mode, Repo};
use anyhow::Result;
use std::{
    fs,
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

type Stamp = (SystemTime, u64, fs::Permissions);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::symlink_metadata(path).ok()?;
    Some((m.modified().ok()?, m.len(), m.permissions()))
}

/// Index writes in views without a watcher (Staged, or watching disabled):
/// only they make the language-server snapshots stale.
pub(super) struct IndexStamp {
    path: PathBuf,
    stamp: Option<Stamp>,
}

impl IndexStamp {
    pub(super) fn new(repo: &Repo) -> Result<Self> {
        let path = repo.run(&["rev-parse", "--git-path", "index"])?;
        let path = repo.root.join(path.trim_end_matches('\n'));
        Ok(Self {
            stamp: stamp(&path),
            path,
        })
    }

    pub(super) fn changed(&mut self) -> bool {
        let stamp = stamp(&self.path);
        let changed = stamp != self.stamp;
        self.stamp = stamp;
        changed
    }
}

struct Scan {
    files: Vec<File>,
    branch: String,
}

pub(super) struct Watch {
    /// The comparison to rescan: `Working` or `Base`.
    mode: Mode,
    index_path: PathBuf,
    index: Option<Stamp>,
    disk: Option<Stamp>,
    interval: Duration,
    next: Instant,
    pending: Option<JoinHandle<Result<Scan>>>,
}

impl Watch {
    pub(super) fn new(repo: &Repo, mode: Mode, interval: Duration) -> Result<Self> {
        let path = repo.run(&["rev-parse", "--git-path", "index"])?;
        Ok(Self {
            mode,
            index_path: repo.root.join(path.trim_end_matches('\n')),
            index: None,
            disk: None,
            interval,
            next: Instant::now() + interval,
            pending: None,
        })
    }

    // A file switch may observe staging before the next poll.
    pub(super) fn record(&mut self, repo: &Repo, file: Option<&File>) -> bool {
        let index = stamp(&self.index_path);
        let changed = self.index != index;
        self.index = index;
        self.disk = file.and_then(|f| stamp(&repo.root.join(&f.path)));
        changed
    }

    fn poll(&mut self, repo: &Repo) -> Option<Result<Scan>> {
        if let Some(job) = &self.pending {
            if !job.is_finished() {
                return None;
            }
            self.next = Instant::now() + self.interval;
            return self.pending.take()?.join().ok();
        }
        if Instant::now() >= self.next {
            let repo = repo.clone();
            let mode = self.mode.clone();
            self.pending = Some(thread::spawn(move || {
                Ok(Scan {
                    files: repo.files(&mode)?,
                    branch: repo.head_name()?,
                })
            }));
        }
        None
    }
}

impl App {
    pub(super) fn poll_worktree(&mut self) -> bool {
        // Pickers hold file indices, and text-entry dialogs may hold locations.
        if self.modal.is_some() || self.load_due.is_some() {
            return false;
        }
        let Some(result) = self.watch.as_mut().and_then(|w| w.poll(&self.repo)) else {
            return false;
        };
        match result {
            Ok(scan) => self.apply_scan(scan),
            Err(error) => {
                self.notice = format!("Worktree watch: {error:#}");
                true
            }
        }
    }

    fn apply_scan(&mut self, scan: Scan) -> bool {
        let watch = self.watch.as_ref().unwrap();
        let index = self.selection_in(&scan.files);
        if let Some(file) = self.current_file().filter(|_| self.active_tab().is_some()) {
            // Only the shown file's own change, its contents or the index can
            // alter the open tab. Anything else keeps its cursor and selections.
            let entry = File::resolve(&scan.files, &file.path, file.external_side()).ok();
            let reload = entry.as_ref() != Some(file)
                || watch.disk != stamp(&self.repo.root.join(&file.path))
                || watch.index != stamp(&watch.index_path);
            let changed = scan.files != self.files || scan.branch != self.branch;
            if !changed && !reload {
                return false;
            }
            self.files = scan.files;
            self.index = index;
            self.branch = scan.branch;
            if reload {
                let sidebar = self.focus == Focus::Files;
                self.reload_tabs();
                if sidebar {
                    self.focus = Focus::Files;
                }
            } else {
                self.group.reconcile(&self.files);
            }
            return true;
        }
        let current = self.files.get(self.index);
        let next = scan.files.get(index);
        let same_path = current.zip(next).is_some_and(|(a, b)| a.path == b.path);
        let reload = current != next
            || next.is_some_and(|f| {
                watch.index != stamp(&watch.index_path)
                    || watch.disk != stamp(&self.repo.root.join(&f.path))
            });
        let changed = scan.files != self.files || scan.branch != self.branch;
        if !changed && !reload {
            return false;
        }
        self.branch = scan.branch;
        self.files = scan.files;
        self.index = index;
        if !reload {
            self.loaded = self.files.get(index).cloned();
            return true;
        }

        let focus = self.focus;
        let cursor = match focus {
            Focus::Old => &self.review.docs[0],
            Focus::New => &self.review.docs[1],
            Focus::Diff | Focus::Files => &self.review.patch,
        };
        let (row, col) = (cursor.row, cursor.col);
        self.notice.clear();
        self.load();
        if !same_path {
            // Never move a pending hunk action onto a different file.
            self.focus = Focus::Files;
        } else if self.focus != Focus::Files {
            let r = &mut self.review;
            match focus {
                Focus::Diff if !r.rows.is_empty() => r.goto_patch(row, col),
                Focus::Old | Focus::New => {
                    let side = r.side(focus);
                    if r.docs[side].present {
                        r.docs[side].set(row, col);
                        r.sync(side);
                    } else {
                        self.focus = Focus::Files;
                    }
                }
                _ => self.focus = Focus::Files,
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_worktree_changes_keep_the_open_tab_and_its_selection() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        fs::write(dir.path().join("a"), "1\n2\nthree\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.open_path("a")?;
        app.focus = Focus::Diff;
        app.review.mark = Some(1);
        let text = app.review.docs[1].text.clone();
        fs::write(dir.path().join("other"), "new file\n")?;
        let files = app.repo.files(&Mode::Working)?;
        let branch = app.repo.head_name()?;
        assert!(app.apply_scan(Scan { files, branch }));
        assert_eq!(app.files.len(), 2);
        assert_eq!(app.review.mark, Some(1));
        assert!(std::sync::Arc::ptr_eq(&app.review.docs[1].text, &text));
        Ok(())
    }

    #[test]
    fn open_tab_follows_staging_edits_and_deletion() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let path = dir.path().join("b");
        fs::write(&path, "one\ntwo\n")?;
        fs::write(dir.path().join("a"), "other")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.open_path("b")?;
        app.review.docs[1].set(1, 1);
        let scan = |app: &mut App| -> Result<bool> {
            Ok(app.apply_scan(Scan {
                files: app.repo.files(&Mode::Working)?,
                branch: app.repo.head_name()?,
            }))
        };
        app.repo.run(&["add", "b"])?;
        assert!(scan(&mut app)?);
        assert_eq!(app.loaded_path(), Some("b"));
        assert!(app.review.rows.is_empty());
        assert_eq!(app.review.docs[1].row, 1);
        fs::write(&path, "one\nnew contents\n")?;
        assert!(scan(&mut app)?);
        assert_eq!(app.review.docs[1].cursor_line(), "new contents");
        assert_eq!(app.review.hunks.len(), 1);
        fs::remove_file(path)?;
        assert!(scan(&mut app)?);
        assert_eq!(app.focus, Focus::Old);
        Ok(())
    }
    #[test]
    fn watch_preserves_selection_and_follows_external_edits_and_staging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let path = dir.path().join("b");
        fs::write(&path, "first\nsecond\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let scan = |app: &mut App| -> Result<bool> {
            Ok(app.apply_scan(Scan {
                files: app.repo.files(&Mode::Working)?,
                branch: app.repo.head_name()?,
            }))
        };
        app.focus = Focus::New;
        app.review.docs[1].set(1, 2);
        fs::write(dir.path().join("a"), "other")?;
        assert!(scan(&mut app)?);
        assert_eq!(app.loaded_path(), Some("b"));
        assert_eq!(app.index, 1);
        fs::write(&path, "first\nupdated\n")?;
        assert!(scan(&mut app)?);
        assert_eq!(app.review.docs[1].cursor_line(), "updated");
        assert_eq!(app.review.docs[1].col, 2);
        assert_eq!(app.focus, Focus::New);
        assert!(!scan(&mut app)?);
        app.repo.run(&["add", "b"])?;
        assert!(scan(&mut app)?);
        assert_eq!(app.loaded_path(), Some("a"));
        assert_eq!(app.focus, Focus::Files);
        fs::remove_file(dir.path().join("a"))?;
        assert!(scan(&mut app)?);
        assert!(app.loaded_path().is_none());
        fs::write(&path, "another save")?;
        assert!(scan(&mut app)?);
        assert_eq!(app.review.docs[1].text.as_ref(), "another save");
        app.refresh(Mode::Staged, None)?;
        assert!(app.watch.is_none());
        Ok(())
    }
}
