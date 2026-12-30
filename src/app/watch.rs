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

    pub(super) fn unchanged(&self) -> bool {
        stamp(&self.path) == self.stamp
    }
}

struct Scan {
    files: Vec<File>,
    branch: String,
}

/// Index and file stamps taken before reading what is shown: a write during
/// the read then still differs from them at the next poll.
pub(super) struct ReadStamps {
    pub(super) file: Option<File>,
    index: Option<Stamp>,
    disk: Option<Stamp>,
}

impl ReadStamps {
    /// Stamps for a comparison whose watcher doesn't exist yet.
    pub(super) fn now(repo: &Repo, file: &File) -> Result<Self> {
        let path = repo.run(&["rev-parse", "--git-path", "index"])?;
        Ok(Self {
            file: Some(file.clone()),
            index: stamp(&repo.root.join(path.trim_end_matches('\n'))),
            disk: stamp(&repo.root.join(&file.path)),
        })
    }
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
    /// A dialog or synchronous listing superseded the in-flight scan.
    stale: bool,
}

impl Watch {
    pub(super) fn new(repo: &Repo, mode: Mode, interval: Duration) -> Result<Self> {
        let path = repo.run(&["rev-parse", "--git-path", "index"])?;
        let index_path = repo.root.join(path.trim_end_matches('\n'));
        Ok(Self {
            mode,
            // The comparison was just listed from this index.
            index: stamp(&index_path),
            index_path,
            disk: None,
            interval,
            next: Instant::now() + interval,
            pending: None,
            stale: false,
        })
    }

    pub(super) fn before_read(&self, repo: &Repo, file: Option<&File>) -> ReadStamps {
        ReadStamps {
            file: file.cloned(),
            index: stamp(&self.index_path),
            disk: file.and_then(|f| stamp(&repo.root.join(&f.path))),
        }
    }

    /// Remembers the stamps of what is now shown; true when the index changed
    /// since the last read. A file switch may observe staging before the next poll.
    pub(super) fn record(&mut self, stamps: ReadStamps) -> bool {
        let changed = self.index != stamps.index;
        self.index = stamps.index;
        self.disk = stamps.disk;
        changed
    }

    pub(super) fn invalidate(&mut self) {
        self.stale = self.pending.is_some();
    }

    /// A synchronous listing counts as this interval's scan. A dialog alone
    /// invalidates the result but leaves the deadline due when it closes.
    pub(super) fn listed(&mut self) {
        self.invalidate();
        self.next = Instant::now() + self.interval;
    }

    fn poll(&mut self, repo: &Repo) -> Option<Result<Scan>> {
        if let Some(job) = &self.pending {
            if !job.is_finished() {
                return None;
            }
            let result = self.pending.take()?.join().ok();
            if !std::mem::take(&mut self.stale) {
                self.next = Instant::now() + self.interval;
                return result;
            }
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
            Ok(scan) => {
                // A Space intended for a hunk must not stage a whole file if
                // the watcher moved focus while the key was on its way.
                let in_pane = self.focus != Focus::Files;
                let changed = self.apply_scan(scan);
                self.stage_blocked |= in_pane && self.focus == Focus::Files;
                changed
            }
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
            let entry = file.refind(&scan.files).ok();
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
        // A lookup may have relisted the sidebar without replacing its preview.
        let current = self.current_file();
        let next = scan.files.get(index);
        let same_entry = current
            .zip(next)
            .is_some_and(|(a, b)| super::tabs::same_entry(a, b));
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
        // Open tabs keep the status their file has now, also behind a preview.
        self.group.reconcile(&self.files);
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
        // Hunks above may move: the diff cursor follows its source line, so a
        // pending hunk action stays on the same change.
        let source = (focus == Focus::Diff && row < self.review.rows.len())
            .then(|| self.review.source_row(Focus::Diff, row))
            .flatten();
        self.notice.clear();
        self.load();
        if !same_entry {
            // Never move a pending hunk action onto a different file.
            self.focus = Focus::Files;
        } else if self.focus != Focus::Files {
            let r = &mut self.review;
            match focus {
                Focus::Diff if !r.rows.is_empty() => match source {
                    Some((s, line)) if line < r.docs[s].len() => {
                        r.docs[s].set(line, 0);
                        r.sync(s);
                        r.goto_patch(r.patch.row, col);
                    }
                    _ => r.goto_patch(row, col),
                },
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
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    /// Hold a completed listing until after the next user action.
    fn pending_scan(app: &mut App) -> Result<()> {
        let scan = Scan {
            files: app.repo.files(&app.mode)?,
            branch: app.repo.head_name()?,
        };
        let job = thread::spawn(move || Ok(scan));
        while !job.is_finished() {
            thread::yield_now();
        }
        app.watch.as_mut().unwrap().pending = Some(job);
        Ok(())
    }

    #[test]
    fn losing_a_pane_during_a_scan_blocks_staging_the_next_file() -> Result<()> {
        for pinned in [false, true] {
            let dir = tempfile::tempdir()?;
            let repo = committed(dir.path(), &[("base", "one\n")])?;
            for name in ["a", "b"] {
                fs::write(dir.path().join(name), "new\n")?;
            }
            let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
            if pinned {
                app.open_file(0)?;
            }
            app.focus = Focus::Diff;
            fs::remove_file(dir.path().join("a"))?;
            pending_scan(&mut app)?;
            assert!(app.poll_worktree());
            assert_eq!(app.focus, Focus::Files);
            assert!(app.key(KeyCode::Char(' ').into()).is_err());
            assert!(app.repo.files(&Mode::Staged)?.is_empty());
            app.key(KeyCode::Esc.into())?;
            app.key(KeyCode::Enter.into())?;
            assert_eq!((app.loaded_path(), app.focus), (Some("b"), Focus::New));
        }
        Ok(())
    }

    #[test]
    fn a_scan_from_before_a_dialog_cannot_replace_the_preview() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n")])?;
        let path = dir.path().join("a");
        fs::write(&path, "two\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        fs::write(&path, "one\n")?;
        pending_scan(&mut app)?;
        app.key(KeyCode::Char('?').into())?;
        fs::write(&path, "two\n")?;
        app.key(KeyCode::Esc.into())?;
        app.poll_worktree();
        assert_eq!(app.loaded_path(), Some("a"));
        assert_eq!(app.review.docs[1].line(0), "two");
        Ok(())
    }

    #[test]
    fn an_old_scan_cannot_downgrade_a_newly_opened_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n")])?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        pending_scan(&mut app)?;
        // In production the pending job was started at an expired deadline.
        let watch = app.watch.as_mut().unwrap();
        watch.next = Instant::now();
        watch.interval = Duration::from_secs(60);
        fs::write(dir.path().join("b"), "new\n")?;
        app.open_path("b")?;
        app.poll_worktree();
        assert!(
            app.watch.as_ref().unwrap().pending.is_none(),
            "opening b already listed the worktree, so no second scan is due"
        );
        assert_eq!(app.current_file().unwrap().status, '?');
        assert_eq!(app.focus, Focus::New);
        assert_eq!(app.review.docs[1].line(0), "new");
        Ok(())
    }

    #[test]
    fn refresh_leaves_a_missing_preview_side_or_a_replaced_diff() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n"), ("b", "one\n")])?;
        for name in ["a", "b"] {
            fs::write(dir.path().join(name), "two\n")?;
        }
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.focus = Focus::New;
        fs::remove_file(dir.path().join("a"))?;
        app.key(KeyCode::Char('r').into())?;
        assert_eq!((app.loaded_path(), app.focus), (Some("a"), Focus::Files));
        app.focus = Focus::Diff;
        app.repo.run(&["add", "a"])?;
        app.key(KeyCode::Char('r').into())?;
        assert_eq!((app.loaded_path(), app.focus), (Some("b"), Focus::Files));
        Ok(())
    }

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
        // Staging another file rewrites the index, but nothing shown changes.
        app.repo.run(&["add", "other"])?;
        assert!(rescan(&mut app)?);
        assert_eq!((app.focus, app.review.mark), (Focus::Diff, Some(1)));
        // An edit of the shown file does drop the selection.
        fs::write(dir.path().join("a"), "1\n2\nthree\nfour\n")?;
        assert!(rescan(&mut app)?);
        assert_eq!(app.review.mark, None);
        Ok(())
    }

    fn rescan(app: &mut App) -> Result<bool> {
        let files = app.repo.files(&Mode::Working)?;
        let branch = app.repo.head_name()?;
        Ok(app.apply_scan(Scan { files, branch }))
    }

    fn committed(dir: &Path, files: &[(&str, &str)]) -> Result<Repo> {
        let repo = Repo::from_root(dir.to_owned());
        repo.run(&["init", "-q"])?;
        for (name, text) in files {
            fs::write(dir.join(name), text)?;
        }
        repo.run(&["add", "-A"])?;
        repo.run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "base",
        ])?;
        Ok(repo)
    }

    #[test]
    fn a_relisted_sidebar_cannot_hide_a_vanished_preview_from_the_watcher() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n")])?;
        let path = dir.path().join("a");
        fs::write(&path, "two\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.focus = Focus::Diff;
        fs::write(&path, "one\n")?;
        app.sync_files()?;
        assert!(rescan(&mut app)?);
        assert_eq!((app.loaded_path(), app.focus), (None, Focus::Files));
        assert!(app.review.rows.is_empty());
        Ok(())
    }

    #[test]
    fn a_deleted_entry_does_not_inherit_its_replacements_diff_focus() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n")])?;
        let mode = Mode::Base(repo.resolve("HEAD", "commit")?);
        repo.run(&["rm", "--cached", "a"])?;
        let mut app = App::new(repo, mode.clone(), true, Some(false), Default::default())?;
        for watch in [true, false] {
            let path = dir.path().join("a");
            fs::write(&path, "new\n")?;
            app.refresh(mode.clone(), None)?;
            app.index = app.files.iter().position(|f| f.status == '?').unwrap();
            app.load();
            app.focus = Focus::Diff;
            fs::remove_file(path)?;
            if watch {
                app.apply_scan(Scan {
                    files: app.repo.files(&mode)?,
                    branch: app.repo.head_name()?,
                });
            } else {
                app.refresh(mode.clone(), None)?;
            }
            assert_eq!(app.current_file().unwrap().status, 'D');
            assert_eq!(app.focus, Focus::Files);
        }
        Ok(())
    }

    #[test]
    fn a_reload_that_moves_hunks_keeps_diff_and_source_on_the_same_line() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lines: Vec<String> = (1..=30).map(|n| n.to_string()).collect();
        let text = |lines: &[String]| lines.join("\n") + "\n";
        let repo = committed(dir.path(), &[("f", &text(&lines))])?;
        let mut edited = lines.clone();
        edited[19] = "twenty".into();
        fs::write(dir.path().join("f"), text(&edited))?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.open_path("f")?;
        let row = app
            .review
            .patch
            .text
            .lines()
            .position(|l| l == "+twenty")
            .unwrap();
        app.focus = Focus::Diff;
        app.review.goto_patch(row, 1);
        assert_eq!(app.review.docs[1].row, 19);
        // A new hunk above moves every patch row of the old one.
        edited[4] = "five".into();
        fs::write(dir.path().join("f"), text(&edited))?;
        assert!(rescan(&mut app)?);
        let r = &app.review;
        assert_eq!(r.docs[1].row, 19);
        assert_eq!(r.rows[r.patch.row].lines[1], Some(19));
        Ok(())
    }

    #[test]
    fn a_preview_reload_keeps_the_diff_cursor_on_its_change() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let lines: Vec<String> = (1..=30).map(|n| n.to_string()).collect();
        let text = |lines: &[String]| lines.join("\n") + "\n";
        let repo = committed(dir.path(), &[("f", &text(&lines))])?;
        let mut edited = lines.clone();
        edited[19] = "twenty".into();
        fs::write(dir.path().join("f"), text(&edited))?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        assert_eq!((app.active_tab(), app.loaded_path()), (None, Some("f")));
        let row = app
            .review
            .patch
            .text
            .lines()
            .position(|l| l == "+twenty")
            .unwrap();
        app.focus = Focus::Diff;
        app.review.goto_patch(row, 1);
        // A new hunk above moves the patch rows of the one at the cursor.
        edited[4] = "five".into();
        fs::write(dir.path().join("f"), text(&edited))?;
        assert!(rescan(&mut app)?);
        assert_eq!(app.focus, Focus::Diff);
        assert_eq!(app.review.patch.cursor_line(), "+twenty");
        Ok(())
    }

    #[test]
    fn an_index_write_keeps_the_marked_lines_for_staging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "a\nb\nc\n"), ("g", "g\n")])?;
        fs::write(dir.path().join("a"), "a\nB1\nB2\nc\n")?;
        fs::write(dir.path().join("g"), "G\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.open_path("a")?;
        app.focus = Focus::Diff;
        let row = app
            .review
            .patch
            .text
            .lines()
            .position(|l| l == "+B1")
            .unwrap();
        app.review.goto_patch(row, 0);
        app.review.mark = Some(row);
        app.repo.run(&["add", "g"])?;
        assert!(rescan(&mut app)?);
        assert_eq!(app.review.mark, Some(row));
        app.key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE))?;
        let staged = app.repo.run(&["diff", "--cached", "--", "a"])?;
        assert!(
            staged.contains("+B1\n") && !staged.contains("+B2"),
            "{staged}"
        );
        Ok(())
    }

    #[test]
    fn staging_a_previews_last_hunk_keeps_the_diff_on_the_same_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n"), ("b", "one\n")])?;
        fs::write(dir.path().join("a"), "two\n")?;
        fs::write(dir.path().join("b"), "two\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        assert_eq!((app.active_tab(), app.loaded_path()), (None, Some("a")));
        app.focus = Focus::Diff;
        app.key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE))?;
        assert_eq!(app.loaded_path(), Some("a"));
        assert!(app.active_tab().is_some());
        assert!(app.review.rows.is_empty());
        assert!(app.key(KeyCode::Char(' ').into()).is_err());
        assert_eq!(app.repo.run(&["show", ":b"])?, "one\n");
        Ok(())
    }

    #[test]
    fn a_write_during_loading_is_noticed_at_the_next_poll() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n")])?;
        fs::write(dir.path().join("a"), "two\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.open_path("a")?;
        let file = app.current_file().cloned().unwrap();
        let (review, fresh) = app.review_for(&Mode::Working, &file)?;
        // Lands after the read, before the review is shown.
        fs::write(dir.path().join("a"), "three, longer\n")?;
        app.display(Some(file), review, fresh);
        assert_eq!(app.review.docs[1].line(0), "two");
        assert!(rescan(&mut app)?);
        assert_eq!(app.review.docs[1].line(0), "three, longer");
        Ok(())
    }

    #[test]
    fn a_write_while_entering_the_worktree_is_noticed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n"), ("b", "one\n")])?;
        fs::write(dir.path().join("a"), "two\n")?;
        fs::write(dir.path().join("b"), "staged\n")?;
        repo.run(&["add", "b"])?;
        let mut app = App::new(repo, Mode::Staged, true, Some(false), Default::default())?;
        // The steps of a jump into the worktree, with a write after the read.
        let files = app.repo.files(&Mode::Working)?;
        let file = File::resolve(&files, "a", None)?;
        let (review, fresh) = app.review_for(&Mode::Working, &file)?;
        fs::write(dir.path().join("a"), "three, longer\n")?;
        app.prepare_comparison(Mode::Working, None, files)?;
        app.group.activate(&file);
        app.display(Some(file), review, fresh);
        assert_eq!(app.review.docs[1].line(0), "two");
        assert!(rescan(&mut app)?);
        assert_eq!(app.review.docs[1].line(0), "three, longer");
        Ok(())
    }

    #[test]
    fn tabs_behind_a_preview_follow_their_file_status() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = committed(dir.path(), &[("a", "one\n"), ("b", "one\n")])?;
        fs::write(dir.path().join("b"), "two\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.open_path("a")?;
        assert_eq!(app.current_file().map(|f| f.status), Some('='));
        app.key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))?;
        app.index = 0;
        app.load();
        assert_eq!((app.active_tab(), app.loaded_path()), (None, Some("b")));
        fs::write(dir.path().join("a"), "edited\n")?;
        assert!(rescan(&mut app)?);
        assert_eq!(app.tabs()[0].file.status, 'M');
        app.cycle_tab(true)?;
        assert_eq!(app.loaded_path(), Some("a"));
        assert!(!app.review.rows.is_empty());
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
