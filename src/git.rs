use std::fmt::{self, Write as _};
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::ops::{Range, RangeInclusive};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Output, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context, Result, bail, ensure};

use crate::review;

pub struct Repo {
    pub root: PathBuf,
    batch: Mutex<BatchState>,
}

impl Clone for Repo {
    fn clone(&self) -> Self {
        Self::from_root(self.root.clone())
    }
}

impl fmt::Debug for Repo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Repo").field("root", &self.root).finish()
    }
}

#[derive(Default)]
struct BatchState {
    process: Option<Batch>,
    /// Set if the installed git does not support `cat-file --batch-command`.
    unsupported: bool,
}

/// Long-running `git cat-file --batch-command` process for reading blobs
/// without spawning two git processes per side.
struct Batch {
    child: Child,
    stdin: Option<BufWriter<ChildStdin>>,
    stdout: BufReader<ChildStdout>,
    succeeded: bool,
}

enum BatchError {
    /// Logical error (missing object, non-blob, >10 MiB); stream stays in sync.
    Object(anyhow::Error),
    /// Process or protocol error; caller should drop the process and fall back.
    Transport,
}

fn parse_batch_header(line: &str) -> Option<(&str, u64)> {
    let line = line.strip_suffix('\n').unwrap_or(line);
    let line = line.strip_suffix('\r').unwrap_or(line);
    let mut parts = line.split(' ');
    let oid = parts.next()?;
    let kind = parts.next()?;
    let size = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() || oid.is_empty() || !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((kind, size))
}

impl Batch {
    fn spawn(root: &Path) -> Result<Self> {
        let mut child = command(root)
            .args(["cat-file", "--batch-command"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("Starting git cat-file")?;
        let stdin = BufWriter::new(child.stdin.take().context("Missing git stdin")?);
        let stdout = BufReader::new(child.stdout.take().context("Missing git stdout")?);
        Ok(Self {
            child,
            stdin: Some(stdin),
            stdout,
            succeeded: false,
        })
    }

    fn send(&mut self, verb: &str, spec: &str) -> Result<(), BatchError> {
        let stdin = self.stdin.as_mut().ok_or(BatchError::Transport)?;
        writeln!(stdin, "{verb} {spec}").map_err(|_| BatchError::Transport)?;
        stdin.flush().map_err(|_| BatchError::Transport)
    }

    fn read_header(&mut self) -> Result<String, BatchError> {
        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|_| BatchError::Transport)?;
        if n == 0 {
            return Err(BatchError::Transport);
        }
        Ok(line)
    }

    fn blob(&mut self, spec: &str, path: &str) -> Result<Vec<u8>, BatchError> {
        // Check type and size first so oversized blobs are never streamed.
        self.send("info", spec)?;
        let header = self.read_header()?;
        let Some((kind, size)) = parse_batch_header(&header) else {
            self.succeeded = true;
            return Err(BatchError::Object(anyhow::anyhow!(
                "git cat-file: {}",
                header.trim()
            )));
        };
        self.succeeded = true;
        if kind != "blob" {
            return Err(BatchError::Object(anyhow::anyhow!(
                "git cat-file: expected blob, got {kind}: {path}"
            )));
        }
        if size > MAX_BYTES {
            return Err(BatchError::Object(anyhow::anyhow!(
                "Blob exceeds 10 MiB: {path}"
            )));
        }
        self.send("contents", spec)?;
        let header = self.read_header()?;
        let Some((kind, size)) = parse_batch_header(&header) else {
            return Err(BatchError::Transport);
        };
        if kind != "blob" || size > MAX_BYTES {
            return Err(BatchError::Transport);
        }
        let mut bytes = vec![0u8; size as usize];
        self.stdout
            .read_exact(&mut bytes)
            .map_err(|_| BatchError::Transport)?;
        let mut lf = [0u8; 1];
        self.stdout
            .read_exact(&mut lf)
            .map_err(|_| BatchError::Transport)?;
        if lf[0] != b'\n' {
            return Err(BatchError::Transport);
        }
        Ok(bytes)
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mode {
    Working,
    Staged,
    /// A commit id → disk, untracked files included; read-only.
    Base(String),
    Between(String, String),
}

impl Mode {
    /// Names of the Previous and Current revisions.
    pub fn sides(&self) -> [&str; 2] {
        match self {
            Self::Working => ["Index", "Worktree"],
            Self::Staged => ["HEAD", "Index"],
            Self::Base(base) => [short(base), "Worktree"],
            Self::Between(a, b) => [short(a), short(b)],
        }
    }

    /// `Previous → Current`, as shown in comments and the open-files picker.
    pub fn label(&self) -> String {
        let [old, new] = self.sides();
        format!("{old} → {new}")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub old_path: String,
    pub status: char,
    /// A lossy display name must never be used to open or stage another file.
    pub valid_path: bool,
    // An MM file otherwise has identical entries in both views.
    staged: bool,
}

impl File {
    fn listed(path: &[u8], old: &[u8], status: char, staged: bool) -> Self {
        let path = String::from_utf8_lossy(path);
        let old = String::from_utf8_lossy(old);
        let valid_path = matches!(path, std::borrow::Cow::Borrowed(_))
            && matches!(old, std::borrow::Cow::Borrowed(_));
        Self {
            path: path.into_owned(),
            old_path: old.into_owned(),
            status,
            valid_path,
            staged,
        }
    }

    /// Resolve a lookup in its originating revision, or a picker entry by name.
    pub fn resolve(files: &[File], path: &str, side: Option<usize>) -> Result<Self> {
        ensure!(side.is_none_or(|s| s < 2), "Invalid file side");
        let target = Path::new(path);
        let external = target.is_absolute();
        ensure!(
            !path.contains('\0')
                && target.file_name().is_some()
                && path.split(std::path::is_separator).all(|part| {
                    (external || !part.is_empty())
                        && !matches!(part, "." | "..")
                        && !part.eq_ignore_ascii_case(".git")
                })
                && (external
                    || target
                        .components()
                        .all(|p| matches!(p, Component::Normal(_)))),
            "Invalid file path: {path}"
        );
        if external {
            return Ok(Self {
                path: path.into(),
                old_path: if side == Some(0) {
                    path.into()
                } else {
                    String::new()
                },
                status: 'E',
                valid_path: true,
                staged: false,
            });
        }

        let found = match side {
            // A copy's source remains a separate file in the comparison.
            Some(s) => files.iter().find(|f| {
                f.valid_path
                    && f.side_path(s) == path
                    && !matches!((s, f.status), (0, 'A' | '?' | 'C') | (1, 'D'))
            }),
            None => files
                .iter()
                .find(|f| f.valid_path && f.path == path)
                .or_else(|| {
                    files
                        .iter()
                        .find(|f| f.valid_path && f.status == 'R' && f.old_path == path)
                }),
        };
        Ok(found.cloned().unwrap_or_else(|| Self {
            path: path.into(),
            old_path: path.into(),
            status: '=',
            valid_path: true,
            staged: false,
        }))
    }

    /// This entry in a newer listing of the same comparison. Two entries can
    /// share a path (a deletion and a new file), so the side this one has
    /// content on decides; a status change (deleted, staged) still finds it.
    pub fn refind(&self, files: &[File]) -> Result<Self> {
        ensure!(self.valid_path, "Non-UTF-8 Git path");
        if self.external_side().is_some() {
            return Ok(self.clone());
        }
        let side = usize::from(self.status != 'D');
        let found = Self::resolve(files, self.side_path(side), Some(side))?;
        if found.status != '=' {
            return Ok(found);
        }
        Self::resolve(files, &self.path, None)
    }

    pub fn external_side(&self) -> Option<usize> {
        (self.status == 'E').then_some(usize::from(self.old_path.is_empty()))
    }

    /// The path on side 0 (previous revision) or 1 (current).
    pub fn side_path(&self, side: usize) -> &str {
        if side == 0 {
            &self.old_path
        } else {
            &self.path
        }
    }
}

#[derive(Clone, Debug)]
pub struct Comparison {
    pub old: Option<Arc<str>>,
    pub new: Option<Arc<str>>,
    pub patch: Arc<str>,
}

impl Comparison {
    pub fn byte_len(&self) -> usize {
        self.old.as_deref().map_or(0, str::len)
            + self.new.as_deref().map_or(0, str::len)
            + self.patch.len()
    }
}

/// One git invocation per page, with one extra record to detect the end.
pub const COMMIT_PAGE: usize = 64;

pub struct Commit {
    pub id: String,
    /// First parent, empty for a root commit.
    pub parent: String,
    /// Abbreviated id.
    pub short: String,
    /// Relative author date, e.g. "3 hours ago".
    pub age: String,
    /// Author date as `YYYY-MM-DD HH:MM`.
    pub date: String,
    /// `Name <email>`.
    pub author: String,
    /// Full message without trailing whitespace.
    pub message: String,
    pub files: Vec<Change>,
}

impl Commit {
    pub fn subject(&self) -> &str {
        self.message.lines().next().unwrap_or_default()
    }
}

/// `git log` format read by `parse_log`; the message comes last so it may contain tabs.
const LOG_FORMAT: &str = "--format=%x1e%H%x09%P%x09%h%x09%ar%x09%ad%x09%an <%ae>%x09%B";

/// A changed file: its status letter and path (`old → new` for renames and copies).
pub struct Change {
    pub status: char,
    pub path: String,
}

/// Parses `git log -z --name-status` with `LOG_FORMAT`: NUL-separated fields,
/// where a header starts with 0x1E and is followed by its status and path fields
/// (two paths for renames and copies). Messages and paths may hold any byte but
/// NUL, so only a field's position tells what it is.
fn parse_log(log: &str) -> Vec<Commit> {
    let mut commits: Vec<Commit> = Vec::new();
    let mut fields = log.split('\0');
    while let Some(field) = fields.next() {
        let field = field.trim_start_matches('\n');
        if let Some(header) = field.strip_prefix('\x1e') {
            commits.extend(parse_header(header));
            continue;
        }
        let (Some(status), Some(commit)) = (field.chars().next(), commits.last_mut()) else {
            continue;
        };
        let Some(path) = fields.next() else { break };
        let path = if matches!(status, 'R' | 'C')
            && let Some(new) = fields.next()
        {
            format!("{path} → {new}")
        } else {
            path.to_owned()
        };
        commit.files.push(Change { status, path });
    }
    commits
}

/// A commit without its files. The ids become git arguments: only hex may pass.
fn parse_header(header: &str) -> Option<Commit> {
    let hex = |id: &str| id.bytes().all(|b| b.is_ascii_hexdigit());
    let mut fields = header.splitn(7, '\t');
    let mut next = || fields.next().map(str::to_owned);
    let id = next().filter(|id| !id.is_empty() && hex(id))?;
    let parent = next()?
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned();
    if !hex(&parent) {
        return None;
    }
    Some(Commit {
        id,
        parent,
        short: next()?,
        age: next()?,
        date: next()?,
        author: next()?,
        message: next()?.trim_end().to_owned(),
        files: Vec::new(),
    })
}

/// The first 8 bytes of a hex object id, or the whole id if shorter.
pub fn short(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// Largest file diffLsp loads or previews.
pub(crate) const MAX_BYTES: u64 = 10 * 1024 * 1024;

fn text(bytes: Vec<u8>) -> Result<String> {
    ensure!(!bytes.contains(&0), "Binary file; use whole-file staging");
    String::from_utf8(bytes).context("Not UTF-8 text; use whole-file staging")
}

fn regular_bytes(path: &Path, meta: &fs::Metadata) -> Result<Vec<u8>> {
    ensure!(meta.is_file(), "Not a regular file: {}", path.display());
    ensure!(
        meta.len() <= MAX_BYTES,
        "File exceeds 10 MiB: {}",
        path.display()
    );
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        // Do not follow a link or block on a FIFO swapped in after the stat.
        options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32);
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
    options
        .open(path)?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "File exceeds 10 MiB: {}",
        path.display()
    );
    Ok(bytes)
}

/// The bytes of the `diff --git` section comparing `old` to `new` in `patch`.
fn section(patch: &str, old: &str, new: &str) -> Option<Range<usize>> {
    let header = format!("diff --git {} {}\n", quoted("a/", old), quoted("b/", new));
    let start = if patch.starts_with(&header) {
        0
    } else {
        patch.find(&format!("\n{header}"))? + 1
    };
    // Hunk lines start with a space, +, - or \, never with `diff`.
    let body = start + header.len();
    let end = patch[body..]
        .find("\ndiff --git ")
        .map_or(patch.len(), |n| body + n + 1);
    Some(start..end)
}

/// The Current side of a one-file patch.
enum NewSide<'a> {
    /// A hunk's first row on each side and its number of previous lines.
    Hunk([usize; 2], usize),
    /// A context or added line.
    Line(&'a str),
    /// The line before it has no newline.
    Unterminated,
}

fn new_side(patch: &str) -> impl Iterator<Item = NewSide<'_>> {
    let mut left = [0usize; 2];
    let mut current = false;
    patch.split_terminator('\n').filter_map(move |row| {
        let sign = row.as_bytes().first();
        if sign == Some(&b'\\') {
            return std::mem::take(&mut current).then_some(NewSide::Unterminated);
        }
        if left == [0, 0] {
            current = false;
            let [at, count] = review::header(row)?;
            left = count;
            return Some(NewSide::Hunk(at, count[0]));
        }
        current = sign != Some(&b'-');
        if sign != Some(&b'+') {
            left[0] = left[0].saturating_sub(1);
        }
        if current {
            left[1] = left[1].saturating_sub(1);
        }
        current.then(|| NewSide::Line(row.get(1..).unwrap_or_default()))
    })
}

/// Compare the complete patched line sequence without allocating it. A clean
/// filter can remove lines even after the last hunk, or leave no added lines.
fn describes(old: &str, patch: &str, disk: &str) -> bool {
    let mut before = old.lines();
    let mut after = disk.lines();
    let mut next = 0;
    let mut saw_hunk = false;
    for part in new_side(patch) {
        match part {
            NewSide::Hunk([at, _], count) => {
                saw_hunk = true;
                for line in before.by_ref().take(at.saturating_sub(next)) {
                    if after.next() != Some(line) {
                        return false;
                    }
                }
                if count > 0 {
                    before.nth(count - 1);
                }
                next = at + count;
            }
            NewSide::Line(line) => {
                if after.next() != Some(line.strip_suffix('\r').unwrap_or(line)) {
                    return false;
                }
            }
            NewSide::Unterminated => {}
        }
    }
    !saw_hunk || before.eq(after)
}

/// `old` with `patch` applied.
fn patched(old: &str, patch: &str) -> String {
    let mut out = String::with_capacity(old.len());
    let mut lines = old.split_inclusive('\n');
    let mut next = 0;
    for part in new_side(patch) {
        match part {
            NewSide::Hunk([at, _], count) => {
                out.extend(lines.by_ref().take(at.saturating_sub(next)));
                if count > 0 {
                    lines.nth(count - 1);
                }
                next = at + count;
            }
            NewSide::Line(line) => {
                out.push_str(line);
                out.push('\n');
            }
            NewSide::Unterminated => {
                out.pop();
            }
        }
    }
    out.extend(lines);
    out
}

/// `prefix` + `path` as a `diff --git` header names it with
/// core.quotePath=false: C-quoted when it holds a control char, `"` or `\`.
fn quoted(prefix: &str, path: &str) -> String {
    let name = format!("{prefix}{path}");
    if !name.contains(|c: char| c.is_ascii_control() || c == '"' || c == '\\') {
        return name;
    }
    let mut out = String::from("\"");
    for c in name.chars() {
        match c {
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0b' => out.push_str("\\v"),
            '\x0c' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii_control() => {
                let _ = write!(out, "\\{:03o}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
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
            return text(regular_bytes(&full, &meta)?);
        }
    }
    bail!("Empty repository path")
}

/// A git command for the repository at `root`, isolated from the caller's
/// environment: a process started by a hook may otherwise write to another index.
pub(crate) fn command(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(root).env("GIT_TERMINAL_PROMPT", "0");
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

/// Keeps the meaningful lines of git's output, dropping blank lines and
/// trailing `hint:` advice when there is an actual error line to show.
fn error_text(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.rsplit('\r').next().unwrap_or(line).trim_end())
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    let without_hints: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|line| !line.trim_start().starts_with("hint:"))
        .collect();
    let kept = if without_hints.is_empty() {
        lines
    } else {
        without_hints
    };
    kept.join("\n")
}

/// Stdout of a finished git process, or its stderr as the error. Some failures
/// (`git commit` with nothing staged, many hook runners) explain themselves on
/// stdout instead, so an empty stderr falls back to it.
pub(crate) fn check(output: Output) -> Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    let reason = [error_text(&output.stderr), error_text(&output.stdout)]
        .into_iter()
        .find(|s| !s.is_empty());
    match reason {
        Some(reason) => bail!("git: {reason}"),
        None => bail!("git failed ({})", output.status),
    }
}

/// Nonempty records from Git's NUL-delimited path listings.
fn git_fields(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    bytes.split(|&b| b == 0).filter(|field| !field.is_empty())
}

const UNMERGED: &str = "Unmerged path · resolve the conflict and stage it outside diffLsp";

impl Repo {
    pub(crate) fn from_root(root: PathBuf) -> Self {
        Self {
            root,
            batch: Mutex::default(),
        }
    }

    pub fn open(path: &Path) -> Result<Self> {
        let mut root = path.canonicalize()?;
        if root.is_file() {
            root.pop();
        }
        let repo = Self::from_root(root);
        let top = repo.run(&["rev-parse", "--show-toplevel"])?;
        Ok(Self::from_root(
            top.strip_suffix('\n').unwrap_or(&top).into(),
        ))
    }

    fn git(&self) -> Command {
        command(&self.root)
    }

    fn bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        check(self.git().args(args).output().context("Starting git")?)
    }

    pub(crate) fn run(&self, args: &[&str]) -> Result<String> {
        String::from_utf8(self.bytes(args)?).context("Non-UTF-8 git output")
    }

    /// Only for display text and ASCII object IDs. Paths and refs need exact names.
    fn list(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8(self.bytes(args)?)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
    }

    /// The full id of `rev` peeled to `kind` ("commit", "tree", …).
    pub fn resolve(&self, rev: &str, kind: &str) -> Result<String> {
        let id = self.run(&[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{rev}^{{{kind}}}"),
        ])?;
        Ok(id.trim_end().to_owned())
    }

    /// Compares two revisions, resolved once to commit ids.
    pub fn between(&self, base: &str, tip: &str) -> Result<Mode> {
        Ok(Mode::Between(
            self.resolve(base, "commit")?,
            self.resolve(tip, "commit")?,
        ))
    }

    /// The id of the empty tree, the base of a root commit.
    pub fn empty_tree(&self) -> Result<String> {
        Ok(self.run(&["mktree"])?.trim().to_owned())
    }

    /// The current branch, or the short HEAD id when detached.
    pub fn head_name(&self) -> Result<String> {
        Ok(self
            .run(&["symbolic-ref", "--short", "-q", "HEAD"])
            .or_else(|_| self.run(&["rev-parse", "--short", "HEAD"]))?
            .trim()
            .into())
    }

    /// Full refs keep same-named local and remote-tracking branches unambiguous.
    pub fn branches(&self) -> Result<Vec<String>> {
        Ok(self
            .bytes(&[
                "for-each-ref",
                "--format=%(refname)%09%(symref)",
                "refs/heads",
                "refs/remotes",
            ])?
            .split(|&b| b == b'\n')
            .filter_map(|line| std::str::from_utf8(line).ok())
            // Skip symbolic aliases such as origin/HEAD.
            .filter_map(|line| line.strip_suffix('\t').map(str::to_owned))
            .collect())
    }

    /// A page in Git's traversal order, plus whether older commits remain.
    /// Skip from the same tip, not the last row's parent: merges have multiple
    /// lines of history even though we show changes against the first parent.
    pub fn commits(&self, tip: &str, offset: usize) -> Result<(Vec<Commit>, bool)> {
        let log = self.list(&[
            "log",
            &format!("--skip={offset}"),
            &format!("--max-count={}", COMMIT_PAGE + 1),
            "-z",
            "--no-show-signature",
            "--diff-merges=first-parent",
            "--name-status",
            "--date=format:%Y-%m-%d %H:%M",
            LOG_FORMAT,
            tip,
            "--",
        ])?;
        let mut commits = parse_log(&log);
        let more = commits.len() > COMMIT_PAGE;
        commits.truncate(COMMIT_PAGE);
        Ok((commits, more))
    }

    /// Stashes as (name and subject, id).
    pub fn stashes(&self) -> Result<Vec<(String, String)>> {
        Ok(self
            .list(&["stash", "list", "--format=%H%x09%gd %s"])?
            .lines()
            .filter_map(|l| {
                l.split_once('\t')
                    .map(|(id, name)| (name.into(), id.into()))
            })
            .collect())
    }

    pub fn commit(&self, message: &str) -> Result<()> {
        self.run(&["commit", "-m", message])?;
        Ok(())
    }

    /// One git process: stop reading an oversized blob instead of asking its size first.
    fn blob_oneshot(&self, rev: &str, path: &str) -> Result<String> {
        let mut child = self
            .git()
            .args(["cat-file", "blob", &format!("{rev}:{path}")])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Starting git")?;
        let mut bytes = Vec::new();
        let read = child
            .stdout
            .take()
            .context("Missing git stdout")?
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes);
        if bytes.len() as u64 > MAX_BYTES {
            let _ = child.kill();
            let _ = child.wait();
            bail!("Blob exceeds 10 MiB: {path}");
        }
        // Git's own error explains a failed read better than the broken pipe.
        check(child.wait_with_output()?)?;
        read?;
        text(bytes)
    }

    fn blob(&self, rev: &str, path: &str) -> Result<String> {
        let spec = format!("{rev}:{path}");
        // A long-lived process can retain the index. Only batch resolved revisions,
        // and never put a line break into the line-oriented protocol.
        if matches!(rev, ":0" | "HEAD") || spec.contains(['\n', '\r']) {
            return self.blob_oneshot(rev, path);
        }
        let mut state = self.batch.lock().unwrap_or_else(PoisonError::into_inner);
        if state.unsupported {
            drop(state);
            return self.blob_oneshot(rev, path);
        }
        if state.process.is_none() {
            match Batch::spawn(&self.root) {
                Ok(batch) => state.process = Some(batch),
                Err(_) => {
                    drop(state);
                    return self.blob_oneshot(rev, path);
                }
            }
        }
        let result = state.process.as_mut().unwrap().blob(&spec, path);
        match result {
            Ok(bytes) => {
                drop(state);
                text(bytes)
            }
            Err(BatchError::Object(err)) => Err(err),
            Err(BatchError::Transport) => {
                let succeeded = state.process.as_ref().is_some_and(|b| b.succeeded);
                state.process = None;
                if !succeeded {
                    state.unsupported = true;
                }
                drop(state);
                self.blob_oneshot(rev, path)
            }
        }
    }

    // With -z, rename destinations come FIRST in porcelain, but LAST in diff --name-status.
    fn status(&self, staged: bool) -> Result<Vec<File>> {
        let untracked = if staged {
            "--untracked-files=no"
        } else {
            "--untracked-files=all"
        };
        let raw = self.bytes(&[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--find-renames",
            untracked,
        ])?;
        let mut fields = git_fields(&raw);
        let mut files = Vec::new();
        while let Some(record) = fields.next() {
            let xy = std::str::from_utf8(record.get(..2).context("Malformed git status")?)?;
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
                files.push(File::listed(path, old, status, staged));
            }
        }
        Ok(files)
    }

    /// Changed files; `Between` takes commit or tree ids (diff accepts both).
    pub fn files(&self, mode: &Mode) -> Result<Vec<File>> {
        let mut args = vec![
            "diff",
            "--name-status",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames",
        ];
        match mode {
            Mode::Working => return self.status(false),
            Mode::Staged => return self.status(true),
            // One revision compares its tree to the working tree.
            Mode::Base(base) => args.push(base),
            Mode::Between(a, b) => args.extend([a.as_str(), b]),
        }
        args.push("--");
        let raw = self.bytes(&args)?;
        let mut fields = git_fields(&raw);
        let mut files = Vec::new();
        while let Some(kind) = fields.next() {
            let status = *kind.first().context("Missing diff status")? as char;
            let old_path = fields.next().context("Missing diff path")?;
            let path = if matches!(status, 'R' | 'C') {
                fields.next().context("Missing rename destination")?
            } else {
                old_path
            };
            files.push(File::listed(path, old_path, status, false));
        }
        if matches!(mode, Mode::Base(_)) {
            // Like `status --untracked-files=all`, after the tracked changes.
            let untracked = self.bytes(&["ls-files", "-z", "--others", "--exclude-standard"])?;
            files.extend(git_fields(&untracked).map(|path| File::listed(path, path, '?', false)));
        }
        Ok(files)
    }

    /// Repository picker names, including both sides of renames and deletions.
    pub fn paths(&self, mode: &Mode, files: &[File]) -> Result<Vec<String>> {
        let tree = |rev: &str| self.bytes(&["ls-tree", "-r", "-z", "--name-only", rev, "--"]);
        let current = match mode {
            Mode::Working | Mode::Base(_) => self.bytes(&[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])?,
            Mode::Staged => self.bytes(&["ls-files", "-z"])?,
            Mode::Between(_, tip) => tree(tip)?,
        };
        let previous = match mode {
            Mode::Base(base) | Mode::Between(base, _) => tree(base)?,
            // The index already includes the old names in Working. For Staged,
            // restore the names removed from it without requiring a born HEAD.
            Mode::Working | Mode::Staged => Vec::new(),
        };
        let mut paths: Vec<_> = git_fields(&current)
            .chain(git_fields(&previous))
            .filter_map(|name| std::str::from_utf8(name).ok())
            .collect();
        if matches!(mode, Mode::Staged) {
            paths.extend(
                files
                    .iter()
                    .filter(|f| f.valid_path && matches!(f.status, 'R' | 'D'))
                    .map(|f| f.old_path.as_str()),
            );
        }
        paths.sort_unstable();
        paths.dedup();
        Ok(paths.into_iter().map(str::to_owned).collect())
    }

    fn has_head(&self) -> Result<bool> {
        let out = self
            .git()
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
            .output()?;
        if out.status.code() == Some(1) {
            return Ok(false);
        }
        check(out)?;
        Ok(true)
    }

    pub fn load(&self, mode: &Mode, file: &File) -> Result<Comparison> {
        ensure!(file.valid_path, "Non-UTF-8 Git path");
        if let Some(side) = file.external_side() {
            let path = Path::new(&file.path);
            let bytes = regular_bytes(path, &path.symlink_metadata()?)?;
            ensure!(!bytes.contains(&0), "Binary external file: {}", file.path);
            let source: Arc<str> = String::from_utf8(bytes)
                .context("External file is not UTF-8 text")?
                .into();
            let (old, new) = if side == 0 {
                (Some(source), None)
            } else {
                (None, Some(source))
            };
            return Ok(Comparison {
                old,
                new,
                patch: Arc::default(),
            });
        }
        ensure!(file.status != 'U', "{UNMERGED}");
        let mut diff = self.git();
        // Blank context lines keep their leading space: rows are counted by it.
        diff.args([
            "--literal-pathspecs",
            "-c",
            "core.quotePath=false",
            "-c",
            "diff.suppressBlankEmpty=false",
            "diff",
        ]);
        let untracked = matches!(mode, Mode::Working | Mode::Base(_)) && file.status == '?';
        diff.arg(if untracked {
            "--no-index"
        } else {
            "--find-renames"
        });
        if file.status == 'C' {
            // Status lists copies only when configured to; pair them here too.
            diff.arg("--find-copies");
        }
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
        let (old, mut new) = match mode {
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
                let has_old = !added && (file.status != '=' || self.has_head()?);
                (
                    has_old
                        .then(|| self.blob("HEAD", &file.old_path))
                        .transpose()?,
                    (!deleted)
                        .then(|| self.blob(":0", &file.path))
                        .transpose()?,
                )
            }
            Mode::Base(base) => {
                if !untracked {
                    diff.arg(base);
                }
                (
                    (!added)
                        .then(|| self.blob(base, &file.old_path))
                        .transpose()?,
                    (!deleted)
                        .then(|| worktree_text(&self.root, &file.path))
                        .transpose()?,
                )
            }
            Mode::Between(a, b) => {
                diff.args([a, b]);
                (
                    (!added).then(|| self.blob(a, &file.old_path)).transpose()?,
                    (!deleted).then(|| self.blob(b, &file.path)).transpose()?,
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
        let mut patch = text(bytes)?;
        if !untracked && file.old_path != file.path {
            // A copy's source, or a new file under a renamed one's old name,
            // has a section of its own.
            let range = section(&patch, &file.old_path, &file.path).with_context(|| {
                format!("Git did not pair {} with {}", file.old_path, file.path)
            })?;
            patch.truncate(range.end);
            patch.drain(..range.start);
        }
        if untracked && file.path == "-" {
            // git apply rejects the `./` that keeps `-` from meaning stdin.
            patch = patch
                .replacen("a/./-", "a/-", 1)
                .replacen("b/./-", "b/-", 2);
        }
        // Git diffs the worktree file as a clean filter would stage it. When that
        // moves lines, show what the hunks describe rather than the raw file.
        if matches!(mode, Mode::Working | Mode::Base(_))
            && let Some(disk) = new.as_deref()
        {
            let before = old.as_deref().unwrap_or_default();
            if !describes(before, &patch, disk) {
                new = Some(patched(before, &patch));
            }
        }
        Ok(Comparison {
            old: old.map(Into::into),
            new: new.map(Into::into),
            patch: patch.into(),
        })
    }

    pub fn toggle(&self, file: &File) -> Result<()> {
        ensure!(file.valid_path, "Non-UTF-8 Git path");
        ensure!(
            !matches!(file.status, 'E' | '='),
            "Not a changed repository file"
        );
        // The sidebar may predate a merge. Check both paths of a rename
        // before allowing add or reset to replace conflict stages.
        let paths = std::iter::once(file.path.as_str())
            .chain((file.status == 'R').then_some(file.old_path.as_str()));
        ensure!(file.status != 'U', "{UNMERGED}");
        let unmerged = self
            .git()
            .args(["--literal-pathspecs", "ls-files", "--unmerged", "-z", "--"])
            .args(paths.clone())
            .output()?;
        ensure!(check(unmerged)?.is_empty(), "{UNMERGED}");
        let mut cmd = self.git();
        cmd.arg("--literal-pathspecs");
        if file.staged {
            // Path-limited reset defaults to HEAD (empty tree before the first
            // commit). It never writes to the working tree.
            cmd.args(["reset", "-q", "--"]);
        } else {
            cmd.args(["add", "--"]);
        }
        check(cmd.args(paths).output()?)?;
        Ok(())
    }

    /// Stage (or reverse in the index) a single zero-based hunk.
    pub fn apply(&self, patch: &str, hunk: usize, reverse: bool) -> Result<()> {
        self.apply_selection(patch, reverse, |index, _| index == hunk)
    }

    /// Select +/- rows by zero-based absolute line number in Comparison::patch.
    /// Headers, context and newline markers count as rows but are not selectable.
    pub fn apply_lines(
        &self,
        patch: &str,
        rows: RangeInclusive<usize>,
        reverse: bool,
    ) -> Result<()> {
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
        writeln!(
            result,
            "@@ -{},{} +{},{} @@",
            starts[0], counts[0], starts[1], counts[1]
        )
        .unwrap();
        result.push_str(&body);
    }
    ensure!(changed, "No changed lines selected");
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_records_carry_their_changed_files() {
        // Shape of `git log -z --name-status` with LOG_FORMAT: a merge with a
        // multi-line message containing a tab, a rename, a path with a tab and
        // spaces, a commit without file changes, and a root commit.
        let log = "\x1eaaa\tddd eee\taaa1\t2 days ago\t2026-12-10 09:41\tAda <a@x>\tMerge x\n\nBody\tline\n\0\n\
                   M\0src/a.rs\0R087\0old name.rs\0new\tname.rs\0\
                   \x1ebbb\tddd\tbbb1\t3 days ago\t2026-12-09 08:00\tBo <b@x>\tEmpty\n\0\
                   \x1eccc\t\tccc1\t1 year ago\t2025-01-01 00:00\tCy <c@x>\tRoot\n\0\nA\0README.md\0";
        let commits = parse_log(log);
        let summary: Vec<_> = commits
            .iter()
            .map(|c| {
                let files: Vec<_> = c
                    .files
                    .iter()
                    .map(|f| (f.status, f.path.as_str()))
                    .collect();
                (
                    c.id.as_str(),
                    c.parent.as_str(),
                    c.short.as_str(),
                    c.subject(),
                    files,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "aaa",
                    "ddd",
                    "aaa1",
                    "Merge x",
                    vec![('M', "src/a.rs"), ('R', "old name.rs → new\tname.rs")]
                ),
                ("bbb", "ddd", "bbb1", "Empty", vec![]),
                ("ccc", "", "ccc1", "Root", vec![('A', "README.md")]),
            ]
        );
        let merge = &commits[0];
        assert_eq!(merge.message, "Merge x\n\nBody\tline");
        assert_eq!(
            (
                merge.age.as_str(),
                merge.date.as_str(),
                merge.author.as_str()
            ),
            ("2 days ago", "2026-12-10 09:41", "Ada <a@x>")
        );
    }

    #[test]
    fn a_commit_message_cannot_forge_a_commit() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("a"), "one\n")?;
        repo.run(&["add", "a"])?;
        let tree = repo.run(&["write-tree"])?;
        let message = "Real\n\n\x1e--output=x\t--output=y\tdeadbee\tnow\tnow\tEve <e@x>\tForged";
        let id = repo.run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "commit-tree",
            tree.trim(),
            "-m",
            message,
        ])?;
        let (commits, more) = repo.commits(id.trim(), 0)?;
        assert!(!more);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].id, id.trim());
        assert_eq!(commits[0].message, message);
        assert_eq!(commits[0].files[0].path, "a");
        // Whatever else git may print, only object ids become arguments.
        assert!(parse_log("\x1e--output=x\t\ts\ta\td\tn\tm\0").is_empty());
        assert!(parse_log("\x1eabc\t--output=x\ts\ta\td\tn\tm\0").is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_name_that_is_not_utf8_only_fails_itself() -> Result<()> {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("a"), "one\n")?;
        repo.run(&["add", "a"])?;
        let blob = repo.run(&["rev-parse", ":a"])?;
        let entry = [b"100644,", blob.trim().as_bytes(), b",caf\xe9"].concat();
        let mut add = repo.git();
        add.args(["update-index", "--add", "--cacheinfo"]);
        check(add.arg(OsStr::from_bytes(&entry)).output()?)?;
        let files = repo.files(&Staged)?;
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["a", "caf\u{fffd}"]);
        assert!(repo.load(&Staged, &files[0]).is_ok());
        assert!(repo.load(&Staged, &files[1]).is_err());
        assert_eq!(repo.paths(&Working, &[])?, ["a"]);
        // A real U+FFFD in a different name must remain independently selectable.
        let name = "caf\u{fffd}";
        fs::write(repo.root.join(name), "other\n")?;
        repo.run(&["add", name])?;
        let files = repo.files(&Staged)?;
        let invalid = files.iter().find(|f| !f.valid_path).unwrap();
        assert!(repo.load(&Staged, invalid).is_err());
        assert!(repo.toggle(invalid).is_err());
        assert_eq!(repo.blob(":0", name)?, "other\n");
        let valid = File::resolve(&files, name, None)?;
        assert_eq!(repo.load(&Staged, &valid)?.new.as_deref(), Some("other\n"));
        repo.toggle(&valid)?;
        assert!(repo.blob(":0", name).is_err());
        Ok(())
    }

    #[test]
    fn hunks_match_the_sources_whatever_the_git_configuration() -> Result<()> {
        let (_dir, repo) = setup()?;
        let path = repo.root.join("a");
        fs::write(&path, "a\n\n\nb\n")?;
        repo.run(&["add", "a"])?;
        commit(&repo)?;
        fs::write(&path, "a\n\n\nB\n")?;
        repo.run(&["config", "diff.suppressBlankEmpty", "true"])?;
        let review = review::Review::new(repo.load(&Working, &repo.files(&Working)?[0])?);
        assert_eq!(review.docs[1].cursor_line(), "B");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_clean_filter_that_drops_lines_keeps_hunks_aligned() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join(".gitattributes"), "f filter=strip\n")?;
        repo.run(&["config", "filter.strip.clean", "sed '/^#/d'"])?;
        let path = repo.root.join("f");
        fs::write(&path, "1\n2\n3\n4\n5\n6\n7\n8\nend")?;
        repo.run(&["add", "."])?;
        commit(&repo)?;
        fs::write(&path, "# note\n1\n2\n3\n4\n# note\n5\nsix\n7\n8\nEND")?;
        let base = Mode::Base(repo.resolve("HEAD", "commit")?);
        for mode in [Working, base] {
            let cmp = repo.load(&mode, &repo.files(&mode)?[0])?;
            assert_eq!(cmp.new.as_deref(), Some("1\n2\n3\n4\n5\nsix\n7\n8\nEND"));
        }
        for (disk, expected) in [
            ("# note\n", ""),
            ("1\n2\n# note\n", "1\n2\n"),
            (
                "one\n2\n3\n4\n5\n6\n7\n8\nend\n# note\n",
                "one\n2\n3\n4\n5\n6\n7\n8\nend\n",
            ),
        ] {
            fs::write(&path, disk)?;
            let cmp = repo.load(&Working, &repo.files(&Working)?[0])?;
            assert_eq!(cmp.new.as_deref(), Some(expected));
        }
        // Without the filter's work, the file is shown as it is on disk.
        fs::write(&path, "1\r\n2\n3\n4\n5\nsix\n7\n8\nend")?;
        let cmp = repo.load(&Working, &repo.files(&Working)?[0])?;
        assert_eq!(cmp.new.as_deref(), Some(&*fs::read_to_string(&path)?));
        Ok(())
    }

    #[test]
    fn lines_of_an_untracked_file_named_dash_can_be_staged() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("-"), "one\ntwo b/./-\n")?;
        let patch = repo.load(&Working, &repo.files(&Working)?[0])?.patch;
        repo.apply(&patch, 0, false)?;
        assert_eq!(repo.blob(":0", "-")?, "one\ntwo b/./-\n");
        Ok(())
    }

    use Mode::{Staged, Working};

    fn setup() -> Result<(tempfile::TempDir, Repo)> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        repo.run(&["config", "core.autocrlf", "false"])?;
        Ok((dir, repo))
    }

    #[test]
    fn errors_fall_back_to_stdout_when_stderr_is_empty() -> Result<()> {
        let (_dir, repo) = setup()?;
        // `git commit` explains an empty index on stdout only.
        let err = format!(
            "{:#}",
            repo.run(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "commit",
                "--no-gpg-sign",
                "-m",
                "empty",
            ])
            .unwrap_err()
        );
        assert!(
            err.starts_with("git: ") && !err.contains("exit status"),
            "{err}"
        );
        assert!(err.contains("nothing to commit"), "{err}");
        // stderr still wins when git writes there, without the exit-status prefix.
        let err = format!(
            "{:#}",
            repo.run(&["rev-parse", "--verify", "missing"]).unwrap_err()
        );
        assert!(err.starts_with("git: ") && err.contains("fatal"), "{err}");
        // `hint:` advice lines are stripped when a real error line is present.
        assert_eq!(
            error_text(b"error: failed\nhint: some advice\n\nerror: second line\n"),
            "error: failed\nerror: second line"
        );
        Ok(())
    }

    #[test]
    fn branches_distinguish_namespaces_and_skip_remote_aliases() -> Result<()> {
        let (_dir, repo) = setup()?;
        repo.run(&["symbolic-ref", "HEAD", "refs/heads/origin/main"])?;
        fs::write(repo.root.join("file"), "base")?;
        repo.run(&["add", "file"])?;
        commit(&repo)?;
        repo.run(&["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        repo.run(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ])?;
        repo.run(&["update-ref", "refs/tags/main", "HEAD"])?;
        assert_eq!(
            repo.branches()?,
            ["refs/heads/origin/main", "refs/remotes/origin/main"]
        );
        Ok(())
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
    fn index_blob_reads_text_and_rejects_oversized_or_missing_entries() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("big"), vec![b'a'; MAX_BYTES as usize + 1])?;
        fs::write(repo.root.join("small"), "index\n")?;
        repo.run(&["add", "big", "small"])?;
        assert_eq!(repo.blob(":0", "small")?, "index\n");
        let err = format!("{:#}", repo.blob(":0", "big").unwrap_err());
        assert!(err.contains("exceeds 10 MiB"), "{err}");
        let err = format!("{:#}", repo.blob(":0", "missing").unwrap_err());
        assert!(err.contains("missing") && err.starts_with("git"), "{err}");
        Ok(())
    }

    #[test]
    fn whole_file_staging_preserves_conflict_stages_even_from_a_stale_list() -> Result<()> {
        let (_dir, repo) = setup()?;
        let path = repo.root.join("a");
        fs::write(&path, "base\n")?;
        repo.run(&["add", "a"])?;
        commit(&repo)?;
        fs::write(&path, "ours\n")?;
        let stale = repo.files(&Working)?.remove(0);
        repo.run(&["add", "a"])?;
        commit(&repo)?;
        fs::write(&path, "theirs\n")?;
        repo.run(&["add", "a"])?;
        let theirs = repo.run(&["write-tree"])?;
        repo.run(&["read-tree", "HEAD"])?;
        repo.run(&["read-tree", "-i", "-m", "HEAD^", "HEAD", theirs.trim()])?;
        let before = repo.run(&["ls-files", "-u"])?;
        assert_eq!(before.lines().count(), 3);
        let conflict = repo.files(&Working)?.remove(0);
        for file in [&conflict, &stale] {
            assert!(
                repo.toggle(file)
                    .unwrap_err()
                    .to_string()
                    .contains("resolve")
            );
            assert_eq!(repo.run(&["ls-files", "-u"])?, before);
        }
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
        repo.apply_lines(&cmp.patch, row..=row, true)?;
        assert_eq!(repo.blob(":0", name)?, "one\n");
        repo.toggle(&staged[0])?;
        assert!(repo.files(&Staged)?.is_empty());
        assert_eq!(fs::read_to_string(repo.root.join(name))?, "one\ntwo\n");
        Ok(())
    }

    #[test]
    fn partial_staging_uses_the_original_row_of_an_unpaired_removal() -> Result<()> {
        let (_dir, repo) = setup()?;
        let path = repo.root.join("a");
        fs::write(&path, "open(1)\nobsolete()\nclose(2)\n")?;
        repo.run(&["add", "a"])?;
        fs::write(&path, "open(3)\nclose(4)\n")?;
        let mut r = review::Review::new(repo.load(&Working, &repo.files(&Working)?[0])?);
        r.docs[1].set(1, 0);
        r.sync(1);
        assert_eq!(r.docs[0].cursor_line(), "close(2)");
        r.docs[0].set(1, 0);
        r.sync(0);
        let row = r.patch.row;
        repo.apply_lines(&r.patch.text, row..=row, false)?;
        assert_eq!(repo.blob(":0", "a")?, "open(1)\nclose(2)\n");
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
        repo.apply_lines(&cmp.patch, row..=row, false)?;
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
    fn picker_and_lookups_follow_the_comparison_not_disk() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("old"), "original\n")?;
        fs::write(repo.root.join("deleted"), "gone\n")?;
        fs::write(repo.root.join("same"), "tracked\n")?;
        repo.run(&["add", "."])?;
        commit(&repo)?;
        repo.run(&["mv", "old", "new\tname"])?;
        repo.run(&["rm", "deleted"])?;
        fs::write(repo.root.join("loose"), "untracked\n")?;
        let names = ["deleted", "new\tname", "old", "same"];
        assert_eq!(repo.paths(&Staged, &repo.files(&Staged)?)?, names);
        assert_eq!(
            repo.paths(&Working, &repo.files(&Working)?)?,
            ["loose", "new\tname", "same"]
        );
        let base = Mode::Base(repo.resolve("HEAD", "commit")?);
        assert_eq!(
            repo.paths(&base, &repo.files(&base)?)?,
            ["deleted", "loose", "new\tname", "old", "same"]
        );
        commit(&repo)?;
        fs::write(repo.root.join("same"), "different on disk\n")?;
        let mode = repo.between("HEAD~1", "HEAD")?;
        let files = repo.files(&mode)?;
        assert_eq!(repo.paths(&mode, &files)?, names);
        let rename = File::resolve(&files, "old", Some(0))?;
        assert_eq!(rename, File::resolve(&files, "new\tname", Some(1))?);
        assert_eq!(rename, File::resolve(&files, "old", None)?);
        assert_eq!(
            repo.load(&mode, &rename)?.old.as_deref(),
            Some("original\n")
        );
        let deleted = File::resolve(&files, "deleted", Some(0))?;
        assert_eq!(repo.load(&mode, &deleted)?.new, None);
        let absent = File::resolve(&files, "deleted", Some(1))?;
        assert!(repo.load(&mode, &absent).is_err());
        let same = File::resolve(&files, "same", Some(0))?;
        let cmp = repo.load(&mode, &same)?;
        assert_eq!(cmp.old.as_deref(), Some("tracked\n"));
        assert_eq!(cmp.old, cmp.new);
        assert!(cmp.patch.is_empty());
        let invalid = Mode::Base("no-such-revision".into());
        assert!(repo.paths(&invalid, &[]).is_err());
        assert!(repo.load(&invalid, &same).is_err());
        Ok(())
    }

    #[test]
    fn copy_sources_and_reused_names_resolve_on_the_requested_side() -> Result<()> {
        let mut rename = File::resolve(&[], "destination", None)?;
        rename.old_path = "source".into();
        rename.status = 'R';
        let mut added = File::resolve(&[], "source", None)?;
        added.status = 'A';
        let files = [rename.clone(), added.clone()];
        assert_eq!(File::resolve(&files, "source", None)?, added);
        assert_eq!(File::resolve(&files, "source", Some(1))?, added);
        assert_eq!(File::resolve(&files, "source", Some(0))?, rename);
        rename.status = 'C';
        let files = [rename, added];
        assert_eq!(File::resolve(&files, "source", Some(0))?.status, '=');
        Ok(())
    }

    #[test]
    fn staged_copy_shows_only_its_own_section() -> Result<()> {
        let (_dir, repo) = setup()?;
        repo.run(&["config", "status.renames", "copies"])?;
        let lines = "one\ntwo\nthree\nfour\nfive\n";
        fs::write(repo.root.join("source"), lines)?;
        repo.run(&["add", "."])?;
        commit(&repo)?;
        fs::write(repo.root.join("copy\t\"name\""), lines)?;
        fs::write(repo.root.join("source"), format!("{lines}six\n"))?;
        repo.run(&["add", "."])?;
        let files = repo.files(&Staged)?;
        let copy = File::resolve(&files, "copy\t\"name\"", Some(1))?;
        assert_eq!((copy.status, copy.old_path.as_str()), ('C', "source"));
        let patch = repo.load(&Staged, &copy)?.patch;
        assert!(patch.starts_with("diff --git a/source \"b/copy\\t\\\"name\\\"\"\n"));
        assert_eq!(patch.matches("diff --git").count(), 1);
        assert!(patch.contains("\ncopy from source\n"));
        Ok(())
    }

    #[test]
    fn blank_context_lines_keep_their_space_despite_user_config() -> Result<()> {
        let (_dir, repo) = setup()?;
        repo.run(&["config", "diff.suppressBlankEmpty", "true"])?;
        fs::write(repo.root.join("f"), "a\n\nb\n")?;
        repo.run(&["add", "."])?;
        commit(&repo)?;
        fs::write(repo.root.join("f"), "a\n\nc\n")?;
        let file = File::resolve(&repo.files(&Working)?, "f", None)?;
        let patch = repo.load(&Working, &file)?.patch;
        assert!(patch.ends_with("\n a\n \n-b\n+c\n"), "{patch}");
        Ok(())
    }

    #[test]
    fn repository_files_open_before_the_first_commit() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("new"), "index\n")?;
        repo.run(&["add", "new"])?;
        assert_eq!(repo.paths(&Staged, &repo.files(&Staged)?)?, ["new"]);
        let file = File::resolve(&repo.files(&Working)?, "new", None)?;
        let cmp = repo.load(&Working, &file)?;
        assert_eq!(cmp.old.as_deref(), Some("index\n"));
        assert_eq!(cmp.old, cmp.new);
        assert!(cmp.patch.is_empty());
        let staged = repo.load(&Staged, &file)?;
        assert_eq!(staged.old, None);
        assert_eq!(staged.new.as_deref(), Some("index\n"));
        Ok(())
    }

    #[test]
    fn external_targets_are_bounded_one_sided_and_read_only() -> Result<()> {
        for bad in [
            "",
            "./a",
            "a/../b",
            "a/./b",
            "a//b",
            ".git/config",
            "a/.GIT/x",
            "a\0b",
        ] {
            assert!(File::resolve(&[], bad, None).is_err(), "{bad:?}");
        }
        let (_dir, repo) = setup()?;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("dependency");
        fs::write(&path, "library\n")?;
        let resolve = |path: &Path, side| File::resolve(&[], path.to_str().unwrap(), Some(side));
        for side in 0..2 {
            let file = resolve(&path, side)?;
            assert_eq!(file.external_side(), Some(side));
            let cmp = repo.load(&Working, &file)?;
            let sources = [cmp.old, cmp.new];
            assert_eq!(sources[side].as_deref(), Some("library\n"));
            assert_eq!(sources[1 - side], None);
            assert!(cmp.patch.is_empty());
        }
        let inside = repo.root.join("untracked");
        fs::write(&inside, "must not be staged")?;
        assert!(repo.toggle(&resolve(&inside, 1)?).is_err());
        assert!(repo.files(&Staged)?.is_empty());
        assert!(repo.load(&Working, &resolve(dir.path(), 1)?).is_err());
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&path, &link)?;
            assert!(repo.load(&Working, &resolve(&link, 1)?).is_err());
        }
        let file = resolve(&path, 1)?;
        for invalid in [b"a\0", b"a\xff"] {
            fs::write(&path, invalid)?;
            assert!(repo.load(&Working, &file).is_err());
        }
        fs::File::create(&path)?.set_len(MAX_BYTES + 1)?;
        assert!(repo.load(&Working, &file).is_err());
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
        assert!(repo.apply_lines(&patch, last..=last, false).is_err());
        repo.apply(&patch, 1, false)?;
        assert_eq!(repo.blob(":0", "a")?, base.replace("end", "last"));
        let patch = repo.load(&Staged, &repo.files(&Staged)?[0])?.patch;
        repo.apply(&patch, 0, true)?;
        assert_eq!(repo.blob(":0", "a")?, base);
        repo.run(&["add", "a"])?;
        commit(&repo)?;
        let mode = Mode::Between(tree.trim().into(), repo.resolve("HEAD", "commit")?);
        let cmp = repo.load(&mode, &repo.files(&mode)?[0])?;
        assert_eq!(cmp.old.as_deref(), Some(base));
        assert_eq!(cmp.new.as_deref(), Some(next.as_str()));
        Ok(())
    }

    #[test]
    fn root_commit_compares_against_the_empty_tree() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("a"), "one\n")?;
        repo.run(&["add", "a"])?;
        commit(&repo)?;
        let root = repo.commits("HEAD", 0)?.0.remove(0);
        assert!(root.parent.is_empty());
        // The real `git log` output parses into the root commit's added file.
        let files: Vec<_> = root
            .files
            .iter()
            .map(|f| (f.status, f.path.as_str()))
            .collect();
        assert_eq!(files, [('A', "a")]);
        let mode = Mode::Between(repo.empty_tree()?, root.id);
        let file = &repo.files(&mode)?[0];
        assert_eq!(file.status, 'A');
        assert_eq!(repo.load(&mode, file)?.new.as_deref(), Some("one\n"));
        Ok(())
    }

    #[test]
    fn short_ids() {
        assert_eq!(short("0123456789abcdef"), "01234567");
        assert_eq!(short("abc"), "abc");
    }

    #[test]
    fn batch_blob_reuses_worker_recovers_from_missing_and_refreshes_index() -> Result<()> {
        let (_dir, repo) = setup()?;
        fs::write(repo.root.join("a b"), "alpha\n")?;
        fs::write(repo.root.join("empty"), "")?;
        repo.run(&["add", "."])?;
        commit(&repo)?;

        let rev = repo.resolve("HEAD", "commit")?;
        let worker = || {
            repo.batch
                .lock()
                .unwrap()
                .process
                .as_ref()
                .map(|p| p.child.id())
        };
        assert_eq!(repo.blob(&rev, "a b")?, "alpha\n");
        let pid = worker();
        assert!(pid.is_some() || repo.batch.lock().unwrap().unsupported);
        assert!(repo.blob(&rev, "no such file").is_err());
        assert_eq!(repo.blob(&rev, "empty")?, "");
        assert_eq!(worker(), pid);

        // An external git add must not need a refresh to invalidate the index.
        assert_eq!(repo.blob(":0", "a b")?, "alpha\n");
        fs::write(repo.root.join("a b"), "beta\n")?;
        repo.run(&["add", "a b"])?;
        assert_eq!(repo.blob(":0", "a b")?, "beta\n");
        assert_eq!(repo.blob(&rev, "a b")?, "alpha\n");

        // Exercise the older-Git path even on systems with --batch-command.
        let fallback = repo.clone();
        fallback.batch.lock().unwrap().unsupported = true;
        assert_eq!(fallback.blob(&rev, "a b")?, "alpha\n");
        assert!(fallback.blob(&rev, "missing").is_err());
        Ok(())
    }

    #[test]
    fn batch_header_parser_rejects_missing_and_non_hex() {
        assert_eq!(
            parse_batch_header("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391 blob 0\n"),
            Some(("blob", 0))
        );
        assert_eq!(parse_batch_header("HEAD:a b missing\n"), None);
        assert_eq!(parse_batch_header("not-hex blob 12\n"), None);
        assert_eq!(parse_batch_header("abcd blob 12 extra\n"), None);
    }
}
