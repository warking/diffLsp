use crate::git::{self, Mode, Repo};
use anyhow::{Context, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};
use tempfile::TempDir;

// Keep one lazy snapshot per side until Git refresh. Client clones keep the
// directory alive for the entire lifetime of the language server.
#[derive(Clone)]
pub struct Workspace {
    /// Unique per `pair` call and side; clones share it.
    id: u64,
    repo: PathBuf,
    source: Source,
    snapshot: Arc<OnceLock<Snapshot>>,
}
impl Drop for Workspace {
    /// The last holder deletes a repository-sized copy off its own thread,
    /// which may be the UI's. The lease marker goes last: a crash midway
    /// leaves a snapshot that the next start reclaims.
    fn drop(&mut self) {
        let Some(snapshot) =
            Arc::into_inner(std::mem::take(&mut self.snapshot)).and_then(OnceLock::into_inner)
        else {
            return;
        };
        let deletion = thread::spawn(move || {
            let _ = fs::remove_dir_all(&snapshot.root);
            drop(snapshot);
        });
        let mut pending = DELETIONS.lock().unwrap_or_else(PoisonError::into_inner);
        pending.retain(|d| !d.is_finished());
        pending.push(deletion);
    }
}

/// Snapshot deletions still running (see `Deletions`).
static DELETIONS: Mutex<Vec<JoinHandle<()>>> = Mutex::new(Vec::new());

/// When dropped, after the last workspace, waits for the snapshot deletions
/// still running: quitting leaves no copies behind.
pub struct Deletions;

impl Drop for Deletions {
    fn drop(&mut self) {
        let pending = std::mem::take(&mut *DELETIONS.lock().unwrap_or_else(PoisonError::into_inner));
        for deletion in pending {
            let _ = deletion.join();
        }
    }
}

struct Snapshot {
    _dir: TempDir,
    // Held through checkout, server shutdown and TempDir removal, in that order.
    _lease: File,
    root: PathBuf,
}

const PREFIX: &str = "difflsp-";
const LEASE: &str = ".difflsp-snapshot-v1";

fn lease(dir: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(create);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(4); // FILE_SHARE_DELETE only, for TempDir cleanup.
    }
    let mut file = options.open(dir.join(LEASE))?;
    #[cfg(unix)]
    rustix::fs::flock(&file, rustix::fs::FlockOperation::NonBlockingLockExclusive)?;
    // Publish only after locking. A crash releases the OS lock, not the marker.
    if create {
        file.write_all(dir.file_name().unwrap().as_encoded_bytes())?;
    }
    Ok(file)
}

fn private_dir(parent: &Path) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(PREFIX);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(parent)
}

impl Snapshot {
    fn new(parent: &Path) -> io::Result<Self> {
        let dir = private_dir(parent)?;
        let lease = lease(dir.path(), true)?;
        let root = dir.path().canonicalize()?.join("project");
        fs::create_dir(&root)?;
        Ok(Self {
            _dir: dir,
            _lease: lease,
            root,
        })
    }
}

/// Best effort: never infer abandonment from age, PID, or the prefix alone.
pub(crate) fn cleanup_abandoned(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.as_encoded_bytes().starts_with(PREFIX.as_bytes()) {
            continue;
        }
        let dir = entry.path();
        let Ok(meta) = dir.symlink_metadata() else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
                continue;
            }
        }
        let Ok(marker) = dir.join(LEASE).symlink_metadata() else {
            continue;
        };
        if !marker.is_file() || marker.len() != name.len() as u64 {
            continue;
        }
        let Ok(mut guard) = lease(&dir, false) else {
            continue;
        };
        let mut expected = vec![0; name.len()];
        if guard.read_exact(&mut expected).is_ok() && expected == name.as_encoded_bytes() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[derive(Clone)]
enum Source {
    Disk,
    Index,
    Tree(String),
}

impl Workspace {
    // Installed tools live in the trusted checkout, not in Git snapshots.
    pub fn checkout(&self) -> &Path {
        &self.repo
    }
    /// Identifies this workspace among all created by `pair`: a server
    /// started in it serves no other one.
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn pair(repo: &Repo, mode: &Mode) -> [Self; 2] {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        use Source::*;
        let sources = match mode {
            Mode::Working => [Index, Disk],
            Mode::Base(base) => [Tree(base.clone()), Disk],
            // The commit HEAD names now, not whenever the snapshot is first
            // needed: servers are valid exactly while HEAD still names it.
            Mode::Staged => [
                Tree(
                    repo.resolve("HEAD", "commit")
                        .unwrap_or_else(|_| "HEAD".into()),
                ),
                Index,
            ],
            Mode::Between(a, b) => [Tree(a.clone()), Tree(b.clone())],
        };
        sources.map(|source| Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            repo: repo.root.clone(),
            source,
            snapshot: Arc::default(),
        })
    }
    /// The canonical project root, so document URIs, the workspace folder and
    /// server replies agree (macOS temporary directories sit behind /var).
    pub fn prepare(&self) -> Result<PathBuf> {
        if matches!(self.source, Source::Disk) {
            return Ok(self.repo.clone());
        }
        if let Some(snapshot) = self.snapshot.get() {
            return Ok(snapshot.root.clone());
        }
        let snapshot = Snapshot::new(&std::env::temp_dir())?;
        let root = &snapshot.root;
        let run = |args: &[&str]| -> Result<()> {
            let mut cmd = git::command(&self.repo);
            // Never replace the real index while materializing a revision.
            if matches!(self.source, Source::Tree(_)) {
                cmd.env("GIT_INDEX_FILE", snapshot._dir.path().join("index"));
            }
            let output = cmd.args(args).output().context("Preparing workspace")?;
            git::check(output)?;
            Ok(())
        };
        if let Source::Tree(rev) = &self.source {
            run(&["read-tree", rev])?;
        }
        run(&[
            "checkout-index",
            "--all",
            "--ignore-skip-worktree-bits",
            &format!(
                "--prefix={}/",
                root.to_str().context("Non-UTF8 temporary path")?
            ),
        ])?;
        let snapshot = self.snapshot.get_or_init(|| snapshot);
        Ok(snapshot.root.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_only_reclaims_unlocked_snapshots() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let parent = tmp.path();
        let active = Snapshot::new(parent)?;
        // What a crash leaves behind. Never lock it here: a child forked by a
        // concurrent test would inherit the lock until it execs.
        let stale = private_dir(parent)?.keep();
        fs::write(
            stale.join(LEASE),
            stale.file_name().unwrap().as_encoded_bytes(),
        )?;
        fs::create_dir(stale.join("project"))?;
        fs::write(stale.join("project/file"), "history")?;
        let legacy = tempfile::Builder::new().prefix(PREFIX).tempdir_in(parent)?;
        fs::create_dir(legacy.path().join("project"))?;
        let unrelated = Snapshot::new(parent)?;
        let other = unrelated._dir.keep();
        drop(unrelated._lease);
        fs::write(other.join(LEASE), "wrong marker!!")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&other, parent.join("difflsp-link"))?;

        cleanup_abandoned(parent);
        assert!(!stale.exists());
        assert!(active.root.is_dir());
        assert!(legacy.path().join("project").is_dir());
        assert!(other.join("project").is_dir());
        #[cfg(unix)]
        assert!(parent.join("difflsp-link").is_symlink());
        Ok(())
    }

    #[test]
    fn snapshots_use_their_own_imports_and_leave_real_index_alone() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git::check(git::command(root).args(["init", "-q"]).output()?)?;
        let repo = Repo::open(root)?;
        let file = root.join("dependency.h");
        std::fs::write(&file, "previous")?;
        repo.run(&["add", "."])?;
        repo.run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit",
            "--no-gpg-sign",
            "-m",
            "base",
        ])?;
        std::fs::write(&file, "staged")?;
        repo.run(&["add", "."])?;
        std::fs::write(&file, "current")?;
        let [prev, next] = Workspace::pair(&repo, &Mode::Staged);
        let history = prev.prepare()?;
        assert_eq!(history, history.canonicalize()?);
        assert_eq!(
            std::fs::read_to_string(history.join("dependency.h"))?,
            "previous"
        );
        assert_eq!(
            std::fs::read_to_string(next.prepare()?.join("dependency.h"))?,
            "staged"
        );
        assert_eq!(repo.run(&["show", ":dependency.h"])?, "staged");
        assert_eq!(std::fs::read_to_string(file)?, "current");
        drop(prev);
        // Deleted in the background.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while history.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!history.exists());
        Ok(())
    }
}
