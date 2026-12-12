use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, bail, ensure};

#[derive(Clone, Debug)]
pub struct Repo {
    pub root: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    Working,
    Staged,
    Between(String, String),
}

#[derive(Clone, Debug)]
pub struct File {
    pub path: String,
    pub old_path: String,
    pub status: char,
    // An MM file otherwise has identical entries in both views.
    staged: bool,
}

#[derive(Debug)]
pub struct Comparison {
    pub old: Option<String>,
    pub new: Option<String>,
    pub patch: String,
}

const MAX_BYTES: u64 = 10 * 1024 * 1024;

fn text(bytes: Vec<u8>) -> Result<String> {
    ensure!(!bytes.contains(&0), "Binary file; use whole-file staging");
    String::from_utf8(bytes).context("Not UTF-8 text; use whole-file staging")
}

fn worktree_text(root: &Path, path: &str) -> Result<String> {
    let mut full = root.to_owned();
    let mut parts = Path::new(path).components().peekable();
    while let Some(part) = parts.next() {
        ensure!(
            matches!(part, Component::Normal(_)),
            "Invalid repository path"
        );
        full.push(part);
        let meta = fs::symlink_metadata(&full)?;
        if parts.peek().is_some() {
            ensure!(meta.is_dir(), "Not a directory: {}", full.display());
        } else if meta.is_symlink() {
            // Like a 120000 blob, even a broken link contains its target name.
            return fs::read_link(full)?
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Non-UTF-8 symlink target"));
        } else {
            ensure!(meta.is_file(), "Not a regular file: {path}");
            ensure!(meta.len() <= MAX_BYTES, "File exceeds 10 MiB: {path}");
            return text(fs::read(full)?);
        }
    }
    bail!("Empty repository path")
}

fn check(output: Output) -> Result<Vec<u8>> {
    ensure!(
        output.status.success(),
        "git ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

impl Repo {
    pub fn open(path: &Path) -> Result<Self> {
        let mut root = path.canonicalize()?;
        if root.is_file() {
            root.pop();
        }
        let repo = Self { root };
        let top = repo.run(&["rev-parse", "--show-toplevel"])?;
        Ok(Self {
            root: top.strip_suffix('\n').unwrap_or(&top).into(),
        })
    }

    fn git(&self) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(&self.root).env("GIT_TERMINAL_PROMPT", "0");
        // A process started by a hook may otherwise write to another index.
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_OBJECT_DIRECTORY",
            "GIT_COMMON_DIR",
        ] {
            cmd.env_remove(name);
        }
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Result<String> {
        let out = self.git().args(args).output().context("Starting git")?;
        String::from_utf8(check(out)?).context("Non-UTF-8 git output")
    }

    fn tree(&self, rev: &str) -> Result<String> {
        // Accept commits and trees (including the empty tree for root commits).
        let id = self.run(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{tree}}"),
        ])?;
        Ok(id.trim_end().to_owned())
    }

    fn blob(&self, rev: &str, path: &str) -> Result<String> {
        let spec = format!("{rev}:{path}");
        let size = self.run(&["cat-file", "-s", &spec])?;
        ensure!(
            size.trim().parse::<u64>()? <= MAX_BYTES,
            "Blob exceeds 10 MiB: {path}"
        );
        text(check(
            self.git().args(["cat-file", "blob", &spec]).output()?,
        )?)
    }

    // With -z, rename destinations come FIRST in porcelain, but LAST in diff --name-status.
    fn status(&self, staged: bool) -> Result<Vec<File>> {
        let untracked = if staged {
            "--untracked-files=no"
        } else {
            "--untracked-files=all"
        };
        let raw = self.run(&[
            "status",
            "--porcelain=v1",
            "-z",
            "--find-renames",
            untracked,
        ])?;
        let mut fields = raw.split_terminator('\0');
        let mut files = Vec::new();
        while let Some(record) = fields.next() {
            let xy = record.get(..2).context("Malformed git status")?;
            let path = record.get(3..).context("Missing status path")?;
            let (x, y) = match xy {
                "??" => (' ', '?'),
                "DD" | "AU" | "UD" | "UA" | "DU" | "AA" | "UU" => (' ', 'U'),
                _ => (xy.as_bytes()[0] as char, xy.as_bytes()[1] as char),
            };
            let source = if xy.contains(['R', 'C']) {
                fields.next().context("Missing rename source")?
            } else {
                path
            };
            let status = if staged { x } else { y };
            if status != ' ' {
                // An RM entry compares the destination to itself in Working.
                let old = if matches!(status, 'R' | 'C') {
                    source
                } else {
                    path
                };
                files.push(File {
                    path: path.into(),
                    old_path: old.into(),
                    status,
                    staged,
                });
            }
        }
        Ok(files)
    }

    pub fn files(&self, mode: &Mode) -> Result<Vec<File>> {
        let (from, to) = match mode {
            Mode::Working => return self.status(false),
            Mode::Staged => return self.status(true),
            Mode::Between(a, b) => (self.tree(a)?, self.tree(b)?),
        };
        let raw = self.run(&[
            "diff",
            "--name-status",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
            &from,
            &to,
            "--",
        ])?;
        let mut fields = raw.split_terminator('\0');
        let mut files = Vec::new();
        while let Some(kind) = fields.next() {
            let status = kind.chars().next().context("Missing diff status")?;
            let old_path = fields.next().context("Missing diff path")?;
            let path = if matches!(status, 'R' | 'C') {
                fields.next().context("Missing rename destination")?
            } else {
                old_path
            };
            files.push(File {
                path: path.into(),
                old_path: old_path.into(),
                status,
                staged: false,
            });
        }
        Ok(files)
    }

    pub fn load(&self, mode: &Mode, file: &File) -> Result<Comparison> {
        ensure!(
            file.status != 'U',
            "Unmerged path has no stage-zero index entry"
        );
        let mut diff = self.git();
        diff.args(["--literal-pathspecs", "-c", "core.quotePath=false", "diff"]);
        let untracked = matches!(mode, Mode::Working) && file.status == '?';
        diff.arg(if untracked {
            "--no-index"
        } else {
            "--find-renames"
        });
        diff.args([
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "-U3",
        ]);
        let added = matches!(file.status, 'A' | '?');
        let deleted = file.status == 'D';
        let (old, new) = match mode {
            Mode::Working => (
                (!added)
                    .then(|| self.blob(":0", &file.old_path))
                    .transpose()?,
                (!deleted)
                    .then(|| worktree_text(&self.root, &file.path))
                    .transpose()?,
            ),
            Mode::Staged => {
                // No explicit HEAD: git diff --cached uses an empty tree on an unborn branch.
                diff.arg("--cached");
                (
                    (!added)
                        .then(|| self.blob("HEAD", &file.old_path))
                        .transpose()?,
                    (!deleted)
                        .then(|| self.blob(":0", &file.path))
                        .transpose()?,
                )
            }
            Mode::Between(a, b) => {
                let (a, b) = (self.tree(a)?, self.tree(b)?);
                diff.args([&a, &b]);
                (
                    (!added)
                        .then(|| self.blob(&a, &file.old_path))
                        .transpose()?,
                    (!deleted).then(|| self.blob(&b, &file.path)).transpose()?,
                )
            }
        };
        if untracked {
            diff.args([
                "--",
                "/dev/null",
                if file.path == "-" { "./-" } else { &file.path },
            ]);
        } else {
            diff.args(["--", &file.path]);
            if file.old_path != file.path {
                diff.arg(&file.old_path);
            }
        }
        let out = diff.output()?;
        // --no-index implies --exit-code: a difference exits 1.
        let bytes = if untracked && out.status.code() == Some(1) {
            out.stdout
        } else {
            check(out)?
        };
        Ok(Comparison {
            old,
            new,
            patch: text(bytes)?,
        })
    }

    pub fn toggle(&self, file: &File) -> Result<()> {
        let mut cmd = self.git();
        cmd.arg("--literal-pathspecs");
        if file.staged {
            // Path-limited reset defaults to HEAD (empty tree before the first
            // commit). It never writes to the working tree.
            cmd.args(["reset", "-q", "--"]);
        } else {
            cmd.args(["add", "--"]);
        }
        cmd.arg(&file.path);
        if file.status == 'R' {
            cmd.arg(&file.old_path);
        }
        check(cmd.output()?)?;
        Ok(())
    }

    /// Stage (or reverse in the index) a single zero-based hunk.
    pub fn apply(&self, patch: &str, hunk: usize, reverse: bool) -> Result<()> {
        self.apply_selection(patch, reverse, |index, _| index == hunk)
    }

    /// Select +/- rows by zero-based absolute line number in Comparison::patch.
    /// Headers, context and newline markers count as rows but are not selectable.
    pub fn apply_lines(&self, patch: &str, rows: &[usize], reverse: bool) -> Result<()> {
        let rows: HashSet<_> = rows.iter().copied().collect();
        self.apply_selection(patch, reverse, |_, row| rows.contains(&row))
    }

    fn apply_selection(
        &self,
        patch: &str,
        reverse: bool,
        selected: impl Fn(usize, usize) -> bool,
    ) -> Result<()> {
        let patch = selection_patch(patch, reverse, selected)?;
        let mut cmd = self.git();
        cmd.args(["apply", "--cached", "-p1", "--whitespace=nowarn"]);
        if reverse {
            cmd.arg("--reverse");
        }
        let mut child = cmd
            .arg("-")
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let written = child
            .stdin
            .take()
            .context("Missing git apply stdin")?
            .write_all(patch.as_bytes());
        check(child.wait_with_output()?)?;
        written?;
        Ok(())
    }
}

// Git applies each fragment against the result of the previous fragments.
// Anchor on the matching side (old for stage, new for unstage), adjusting
// the destination only by changes actually selected in earlier hunks.
fn selection_patch(
    patch: &str,
    reverse: bool,
    selected: impl Fn(usize, usize) -> bool,
) -> Result<String> {
    // Do not use str::lines(): CR in a CRLF blob is part of the patch payload.
    let mut rows = patch.split_terminator('\n').enumerate().peekable();
    let mut result = String::new();
    let mut hunk = 0;
    let mut offset = 0isize;
    let mut changed = false;
    let mut body = String::new();
    while let Some(&(_, line)) = rows.peek() {
        if line.starts_with("@@ ") {
            break;
        }
        rows.next();
        if line.starts_with("index ") && !line.ends_with(" 120000") && !line.ends_with(" 160000") {
            continue; // blob IDs are stale after a partial apply
        }
        ensure!(
            (result.is_empty() && line.starts_with("diff --git "))
                || line.starts_with("--- ")
                || line.starts_with("+++ ")
                || line.starts_with("new file mode 100")
                || line.starts_with("deleted file mode 100"),
            "Use whole-file staging for renames, mode changes, links or binary files"
        );
        result.push_str(line);
        result.push('\n');
    }
    let removing = if reverse {
        result.contains("\n--- /dev/null\n")
    } else {
        result.contains("\n+++ /dev/null\n")
    };
    while let Some((_, header)) = rows.next() {
        let mut fields = header.split_whitespace();
        ensure!(fields.next() == Some("@@"), "Not a unified hunk");
        let anchor = fields
            .nth(usize::from(reverse))
            .context("Missing hunk position")?;
        let pos: isize = anchor
            .get(1..)
            .context("Invalid hunk position")?
            .split(',')
            .next()
            .unwrap()
            .parse()?;
        let mut counts = [0isize; 2];
        let mut ended = [false; 2];
        let mut include = false;
        body.clear();
        while let Some(&(row, line)) = rows.peek() {
            if line.starts_with("@@ ") {
                break;
            }
            rows.next();
            let marker = rows.next_if(|(_, next)| next.starts_with("\\ "));
            let sign = match line.as_bytes().first() {
                Some(b'+' | b'-') if selected(hunk, row) => {
                    include = true;
                    line.as_bytes()[0]
                }
                // Unselected changes on the matching side become context;
                // unselected changes on the opposite side disappear.
                Some(b'+') if !reverse => continue,
                Some(b'-') if reverse => continue,
                Some(b' ' | b'+' | b'-') | None => b' ',
                _ => bail!("Expected one file's unified diff"),
            };
            for (side, absent) in [b'+', b'-'].into_iter().enumerate() {
                if sign != absent {
                    ensure!(
                        !ended[side],
                        "Selection splits a missing final newline; select the whole hunk"
                    );
                    ended[side] = marker.is_some();
                    counts[side] += 1;
                }
            }
            body.push(sign as char);
            body.push_str(line.get(1..).unwrap_or_default());
            body.push('\n');
            if let Some((_, marker)) = marker {
                body.push_str(marker);
                body.push('\n');
            }
        }
        hunk += 1;
        if !include {
            continue;
        }
        changed = true;
        let src = usize::from(reverse);
        let dst = 1 - src;
        // A partial deletion (or reverse of an addition) leaves a file on
        // both sides. Keep the existing path and drop the create/delete mode.
        if removing && counts[dst] > 0 {
            let prefix = if reverse { "+++ " } else { "--- " };
            let path = result
                .lines()
                .find_map(|line| line.strip_prefix(prefix))
                .context("Missing file header")?;
            result = format!("--- {path}\n+++ {path}\n");
        }
        let mut starts = [pos; 2];
        starts[dst] += offset + isize::from(counts[src] == 0) - isize::from(counts[dst] == 0);
        offset += counts[dst] - counts[src];
        result.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            starts[0], counts[0], starts[1], counts[1]
        ));
        result.push_str(&body);
    }
    ensure!(changed, "No changed lines selected");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Mode::{Staged, Working};

    fn setup() -> Result<(tempfile::TempDir, Repo)> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            root: dir.path().to_owned(),
        };
        repo.run(&["init", "-q"])?;
        repo.run(&["config", "core.autocrlf", "false"])?;
        Ok((dir, repo))
    }

    fn commit(repo: &Repo) -> Result<()> {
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
            "test",
        ])?;
        Ok(())
    }

    #[test]
    fn unborn_literal_path_and_partial_add() -> Result<()> {
        let (_dir, repo) = setup()?;
        let name = ":(glob)*";
        fs::write(repo.root.join(name), "one\ntwo\n")?;
        fs::write(repo.root.join("other"), "other\n")?;
        let file = repo
            .files(&Working)?
            .into_iter()
            .find(|f| f.path == name)
            .unwrap();
        let cmp = repo.load(&Working, &file)?;
        assert_eq!(cmp.old, None);
        assert_eq!(cmp.new.as_deref(), Some("one\ntwo\n"));
        repo.toggle(&file)?;
        let staged = repo.files(&Staged)?;
        assert_eq!(staged.len(), 1);
        let cmp = repo.load(&Staged, &staged[0])?;
        let row = cmp.patch.lines().position(|l| l == "+two").unwrap();
        repo.apply_lines(&cmp.patch, &[row], true)?;
        assert_eq!(repo.blob(":0", name)?, "one\n");
        repo.toggle(&staged[0])?;
        assert!(repo.files(&Staged)?.is_empty());
        assert_eq!(fs::read_to_string(repo.root.join(name))?, "one\ntwo\n");
        Ok(())
    }

    #[test]
    fn partial_deletion_keeps_remaining_index_lines() -> Result<()> {
        let (_dir, repo) = setup()?;
        let path = repo.root.join("a b");
        fs::write(&path, "first\nsecond\n")?;
        repo.run(&["add", "a b"])?;
        commit(&repo)?;
        fs::remove_file(&path)?;
        let cmp = repo.load(&Working, &repo.files(&Working)?[0])?;
        assert_eq!(cmp.new, None);
        let row = cmp.patch.lines().position(|l| l == "-first").unwrap();
        repo.apply_lines(&cmp.patch, &[row], false)?;
        assert_eq!(repo.blob(":0", "a b")?, "second\n");
        repo.toggle(&repo.files(&Working)?[0])?;
        let deleted = &repo.files(&Staged)?[0];
        assert_eq!(repo.load(&Staged, deleted)?.new, None);
        repo.toggle(deleted)?;
        assert_eq!(repo.blob(":0", "a b")?, "first\nsecond\n");
        assert!(!path.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlink_is_the_target_name_not_its_contents() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("target"), b"\x00binary")?;
        std::os::unix::fs::symlink("target", repo.root.join("link"))?;
        let files = repo.files(&Working)?;
        let binary = files.iter().find(|f| f.path == "target").unwrap();
        assert!(repo.load(&Working, binary).is_err());
        let link = files.iter().find(|f| f.path == "link").unwrap();
        assert_eq!(repo.load(&Working, link)?.new.as_deref(), Some("target"));
        Ok(())
    }

    #[test]
    fn rename_and_unstaged_edits_have_distinct_sources() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("old"), "one\n")?;
        repo.run(&["add", "old"])?;
        commit(&repo)?;
        repo.run(&["mv", "old", "new\tname"])?;
        fs::write(repo.root.join("new\tname"), "changed\n")?;
        let rename = &repo.files(&Staged)?[0];
        assert_eq!(rename.old_path, "old");
        let cmp = repo.load(&Staged, rename)?;
        assert_eq!(cmp.old, cmp.new);
        let edit = &repo.files(&Working)?[0];
        assert_eq!(edit.old_path, edit.path);
        assert_eq!(repo.load(&Working, edit)?.old.as_deref(), Some("one\n"));
        repo.toggle(rename)?;
        assert!(repo.files(&Staged)?.is_empty());
        assert_eq!(repo.blob(":0", "old")?, "one\n");
        Ok(())
    }

    #[test]
    fn hunk_and_rows_preserve_crlf_and_missing_newline() -> Result<()> {
        let (_dir, repo) = setup()?;
        let path = repo.root.join("a");
        let base = "start\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\nend";
        fs::write(&path, base)?;
        repo.run(&["add", "a"])?;
        commit(&repo)?;
        let tree = repo.run(&["rev-parse", "HEAD^{tree}"])?;
        let next = base
            .replace("start", "first\r\nsecond")
            .replace("end", "last");
        fs::write(&path, &next)?;
        let patch = repo.load(&Working, &repo.files(&Working)?[0])?.patch;
        let last = patch.lines().position(|l| l == "+last").unwrap();
        assert!(repo.apply_lines(&patch, &[last], false).is_err());
        repo.apply(&patch, 1, false)?;
        assert_eq!(repo.blob(":0", "a")?, base.replace("end", "last"));
        let patch = repo.load(&Staged, &repo.files(&Staged)?[0])?.patch;
        repo.apply(&patch, 0, true)?;
        assert_eq!(repo.blob(":0", "a")?, base);
        repo.run(&["add", "a"])?;
        commit(&repo)?;
        let mode = Mode::Between(tree.trim().into(), "HEAD".into());
        let cmp = repo.load(&mode, &repo.files(&mode)?[0])?;
        assert_eq!(cmp.old.as_deref(), Some(base));
        assert_eq!(cmp.new.as_deref(), Some(next.as_str()));
        Ok(())
    }
}
