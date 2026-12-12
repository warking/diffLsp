use crate::git::{Mode, Repo};
use anyhow::{Context, Result, ensure};
use std::{
    path::PathBuf,
    process::Command,
    sync::{Arc, OnceLock},
};
use tempfile::TempDir;

// Keep one lazy snapshot per side until Git refresh. Client clones keep the
// directory alive for the entire lifetime of the language server.
#[derive(Clone)]
pub struct Workspace {
    repo: PathBuf,
    source: Source,
    snapshot: Arc<OnceLock<TempDir>>,
}
#[derive(Clone)]
enum Source {
    Disk,
    Index,
    Tree(String),
}

impl Workspace {
    // Installed tools live in the trusted checkout, not in Git snapshots.
    pub fn checkout(&self) -> &std::path::Path {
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
    pub fn prepare(&self) -> Result<PathBuf> {
        if matches!(self.source, Source::Disk) {
            return Ok(self.repo.clone());
        }
        if let Some(dir) = self.snapshot.get() {
            return Ok(dir.path().join("project"));
        }
        let dir = tempfile::Builder::new().prefix("difflsp-").tempdir()?;
        let root = dir.path().join("project");
        std::fs::create_dir(&root)?;
        let git = |args: &[&str]| -> Result<()> {
            let mut cmd = Command::new("git");
            cmd.current_dir(&self.repo).env("GIT_TERMINAL_PROMPT", "0");
            for name in [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_INDEX_FILE",
                "GIT_OBJECT_DIRECTORY",
                "GIT_COMMON_DIR",
            ] {
                cmd.env_remove(name);
            }
            // Never replace the real index while materializing a revision.
            if matches!(self.source, Source::Tree(_)) {
                cmd.env("GIT_INDEX_FILE", dir.path().join("index"));
            }
            let output = cmd.args(args).output().context("preparing LSP workspace")?;
            ensure!(
                output.status.success(),
                "git {}: {}",
                args[0],
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        if let Source::Tree(rev) = &self.source {
            git(&["read-tree", rev])?;
        }
        git(&[
            "checkout-index",
            "--all",
            "--ignore-skip-worktree-bits",
            &format!(
                "--prefix={}/",
                root.to_str().context("Non-UTF8 temporary path")?
            ),
        ])?;
        Ok(self.snapshot.get_or_init(|| dir).path().join("project"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshots_use_their_own_imports_and_leave_real_index_alone() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        assert!(
            Command::new("git")
                .current_dir(root)
                .args(["init", "-q"])
                .status()?
                .success()
        );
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
