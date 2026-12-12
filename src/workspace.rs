use crate::git::{self, Mode, Repo};
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use tempfile::TempDir;

// Keep one lazy snapshot per side until Git refresh. Client clones keep the
// directory alive for the entire lifetime of the language server.
#[derive(Clone)]
pub struct Workspace {
    repo: PathBuf,
    source: Source,
    snapshot: Arc<OnceLock<Snapshot>>,
}
struct Snapshot {
    _dir: TempDir,
    root: PathBuf,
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
    pub fn pair(repo: &Repo, mode: &Mode) -> [Self; 2] {
        use Source::*;
        let sources = match mode {
            Mode::Working => [Index, Disk],
            Mode::Staged => [Tree("HEAD".into()), Index],
            Mode::Between(a, b) => [Tree(a.clone()), Tree(b.clone())],
        };
        sources.map(|source| Self {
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
        let dir = tempfile::Builder::new().prefix("difflsp-").tempdir()?;
        let root = dir.path().canonicalize()?.join("project");
        std::fs::create_dir(&root)?;
        let run = |args: &[&str]| -> Result<()> {
            let mut cmd = git::command(&self.repo);
            // Never replace the real index while materializing a revision.
            if matches!(self.source, Source::Tree(_)) {
                cmd.env("GIT_INDEX_FILE", dir.path().join("index"));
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
        let snapshot = self.snapshot.get_or_init(|| Snapshot { _dir: dir, root });
        Ok(snapshot.root.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
        assert!(!history.exists());
        Ok(())
    }
}
