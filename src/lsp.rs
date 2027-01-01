//! One server per workspace project, one open document at a time; the UI may
//! switch it. Only the worker touches the process; the UI replaces outstanding
//! requests, never waits for I/O.
mod discovery;
mod protocol;
mod transport;
mod tsserver;
use discovery::{Backend, Project};

use std::{
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use url::Url;

use crate::{config::lsp::Lsp, workspace::Workspace};
use transport::{Event, Protocol, Server};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: (usize, usize),
    pub end: (usize, usize),
    /// A write access (assignment, or a declaration the server marks as one).
    pub write: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: &'static str,
    pub line: usize,
    pub column: usize,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Lookup {
    Definition,
    References,
}

/// A hover summary: `code` holds signatures/types (code blocks joined by
/// newlines, without fences); `docs` holds plain-text documentation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Summary {
    pub code: String,
    pub docs: String,
}

/// An absolute file path and a zero-based position in UTF-16 code units.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Location {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
    /// The reported end (line, UTF-16 column) of the symbol's range, if any.
    pub end: Option<(usize, usize)>,
}

fn sorted_locations(items: impl Iterator<Item = Location>) -> Vec<Location> {
    let mut locations: Vec<_> = items.collect();
    locations.sort_unstable();
    locations.dedup_by(|a, b| (&a.path, a.line, a.column) == (&b.path, b.line, b.column));
    locations
}

#[derive(Debug)]
pub enum Reply {
    Highlights(u64, Result<Vec<Range>>),
    Symbols(u64, Result<Vec<Symbol>>),
    Locations(u64, Result<Vec<Location>>),
    Hover(u64, Result<Option<Summary>>),
}

#[derive(Clone, Copy)]
enum Query {
    Highlights(usize, usize),
    Symbols,
    Lookup(Lookup, usize, usize),
    Hover(usize, usize),
}

/// Each slot holds at most one request: highlights, symbols or lookups, and hover.
const SLOTS: usize = 3;

impl Query {
    /// Zero-based line and UTF-16 column of a positional query.
    const fn position(self) -> Option<(usize, usize)> {
        match self {
            Self::Highlights(line, column)
            | Self::Lookup(_, line, column)
            | Self::Hover(line, column) => Some((line, column)),
            Self::Symbols => None,
        }
    }
    /// Symbols and lookups replace each other; nothing else does.
    const fn slot(self) -> usize {
        match self {
            Self::Highlights(..) => 0,
            Self::Symbols | Self::Lookup(..) => 1,
            Self::Hover(..) => 2,
        }
    }
}

#[derive(Clone, Copy)]
struct Request {
    id: u64,
    query: Query,
    generation: u64,
}

impl Request {
    fn error(self, error: anyhow::Error) -> Reply {
        match self.query {
            Query::Highlights(..) => Reply::Highlights(self.id, Err(error)),
            Query::Symbols => Reply::Symbols(self.id, Err(error)),
            Query::Lookup(..) => Reply::Locations(self.id, Err(error)),
            Query::Hover(..) => Reply::Hover(self.id, Err(error)),
        }
    }
}

#[derive(Default)]
struct Mailbox {
    generation: u64,
    wanted: [Option<Request>; SLOTS],
    ready: [Option<Reply>; SLOTS],
    failure: Option<String>,
    stop: bool,
    /// The document to open next, relative to the workspace or absolute.
    document: Option<(PathBuf, Arc<str>)>,
    /// What the server was chosen for, once it is.
    served: Option<Served>,
}

struct Served {
    /// The revision root.
    repo: PathBuf,
    project: Project,
    /// The checkout tool directories the server was discovered in (see
    /// `Language::tools`); None for a custom command.
    tools: Option<Vec<PathBuf>>,
}

impl Mailbox {
    /// Replaces the document; requests and replies about the old one are dropped.
    fn switch(&mut self, path: PathBuf, text: Arc<str>) {
        self.generation += 1;
        self.wanted = [None; SLOTS];
        self.ready = Default::default();
        self.document = Some((path, text));
    }

    fn finish(&mut self, request: Request, reply: Reply) {
        let slot = request.query.slot();
        if self.wanted[slot].is_some_and(|r| r.generation == request.generation) {
            self.wanted[slot] = None;
            self.ready[slot] = Some(reply);
        }
    }
}

/// Workers of closed clients. Closing a client never waits for its worker (a
/// snapshot checkout or a server shutdown); the last owner of the reaper joins
/// the rest, so every server process group is killed before the program exits.
#[derive(Default)]
pub struct Reaper(Mutex<Vec<JoinHandle<()>>>);

impl Reaper {
    fn adopt(&self, worker: JoinHandle<()>) {
        self.0.lock().unwrap().push(worker);
    }

    /// Joins the workers that have already finished.
    pub fn reap(&self) {
        let finished: Vec<_> = self
            .0
            .lock()
            .unwrap()
            .extract_if(.., |worker| worker.is_finished())
            .collect();
        for worker in finished {
            let _ = worker.join();
        }
    }
}

impl Drop for Reaper {
    fn drop(&mut self) {
        let workers = self.0.get_mut().unwrap_or_else(PoisonError::into_inner);
        for worker in workers.drain(..) {
            let _ = worker.join();
        }
    }
}

/// Shared Cargo build directories unused for this long are removed.
const TARGET_AGE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Touched whenever a server starts with the directory beside it.
const TARGET_USED: &str = ".difflsp-used";

/// Cargo's build directory for servers in snapshots of `checkout`: one per
/// checkout, outside it (never listed as a change) and kept across runs in the
/// user's own cache. Cargo runs build scripts from it, so no other user may
/// be able to write there; without such a directory each snapshot uses its own.
fn cargo_target(cache: &Path, checkout: &Path) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};
    let parent = cache.join("diffLsp").join("cargo");
    private_dir(&parent)?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    checkout.hash(&mut hash);
    let dir = parent.join(format!("{:016x}", hash.finish()));
    private_dir(&dir)?;
    std::fs::write(dir.join(TARGET_USED), []).ok()?;
    remove_unused(&parent, TARGET_AGE);
    Some(dir)
}

/// `$XDG_CACHE_HOME`, else `~/.cache`.
fn cache_home() -> Option<PathBuf> {
    let absolute = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    absolute("XDG_CACHE_HOME").or_else(|| Some(absolute("HOME")?.join(".cache")))
}

/// Creates `dir` for this user only, or checks that an existing one is.
fn private_dir(dir: &Path) -> Option<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).ok()?;
    let meta = dir.symlink_metadata().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
            return None;
        }
    }
    meta.is_dir().then_some(())
}

/// Best effort: only directories this program marked, never by name alone.
fn remove_unused(parent: &Path, age: Duration) {
    for entry in std::fs::read_dir(parent).into_iter().flatten().flatten() {
        let used = entry.path().join(TARGET_USED);
        if used
            .symlink_metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|time| time.elapsed().is_ok_and(|idle| idle > age))
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn inside(path: &Path) -> bool {
    path.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Whether one server can read both files, going by their languages.
fn same_server(a: &Path, b: &Path) -> bool {
    matches!(
        (discovery::language(a), discovery::language(b)),
        (Ok(a), Ok(b)) if a.commands == b.commands
    )
}

fn file_uri(path: &Path) -> Result<String> {
    Url::from_file_path(path)
        .ok()
        .context("Invalid file path")
        .map(String::from)
}

pub struct Client {
    mailbox: Arc<Mutex<Mailbox>>,
    wake: SyncSender<Event>,
    worker: Option<JoinHandle<()>>,
    reaper: Arc<Reaper>,
    /// The servers of the languages this one reads (see `Language::commands`):
    /// one serves TS and TSX, or C and C++, documents alike.
    servers: &'static [&'static str],
    /// Where tools were discovered (see `Workspace::checkout`).
    checkout: PathBuf,
    /// The workspace the server was started in (see `Workspace::id`).
    workspace: u64,
}

impl Client {
    /// Starts a server for `document`. An ignored dependency may borrow the
    /// project of a compatible repository file, never its document identity.
    pub fn start(
        workspace: Workspace,
        document: &str,
        near: Option<&Path>,
        text: Arc<str>,
        reaper: &Arc<Reaper>,
        config: &Lsp,
    ) -> Result<Self> {
        ensure!(config.enabled, "Language servers disabled");
        let document = Path::new(document);
        let path = if document.is_absolute() {
            near.filter(|p| p.is_relative() && same_server(p, document))
                .context("Open a repository file in this language first")?
        } else {
            document
        }
        .to_path_buf();
        let lang = discovery::language(&path)?;
        let servers = lang.commands;
        ensure!(inside(&path), "Expected a path inside the workspace");
        let custom = config.server.clone();
        let timeout = config.timeout;
        let checkout = workspace.checkout().to_path_buf();
        let id = workspace.id();
        let mut state = Mailbox::default();
        state.switch(document.to_path_buf(), text);
        let mailbox = Arc::new(Mutex::new(state));
        let shared = Arc::clone(&mailbox);
        let (wake, events) = mpsc::sync_channel(16);
        let tx = wake.clone();
        let worker = thread::Builder::new().name("lsp".into()).spawn(move || {
            let run = || -> Result<()> {
                let stopped = || shared.lock().unwrap().stop;
                let (candidates, tools) = lang.discover(workspace.checkout(), &path, custom)?;
                if stopped() {
                    return Ok(());
                }
                let repo = workspace.prepare()?;
                if stopped() {
                    return Ok(());
                }
                let (mut command, project, backend) = lang.select(candidates, &repo, &path)?;
                if lang.id == "rust"
                    && repo != workspace.checkout()
                    && std::env::var_os("CARGO_TARGET_DIR").is_none()
                    && let Some(target) =
                        cache_home().and_then(|cache| cargo_target(&cache, workspace.checkout()))
                {
                    // Snapshots are replaced on every staging: build the
                    // dependencies once per checkout, not in each copy.
                    command
                        .env("CARGO_TARGET_DIR", target)
                        .env("CARGO_INCREMENTAL", "0");
                }
                let root = &project.root;
                let name = root.file_name().unwrap_or(root.as_os_str());
                let folder = json!({"uri":file_uri(root)?, "name":name.to_string_lossy()});
                shared.lock().unwrap().served = Some(Served {
                    repo: repo.clone(),
                    project,
                    tools,
                });
                let protocol = match backend {
                    Backend::TsServer => Protocol::TsServer,
                    _ => Protocol::Lsp {
                        folder: folder.clone(),
                    },
                };
                let server = Server::spawn(command, protocol, tx, events, timeout)?;
                run_server(&server, &shared, &folder, &repo, &backend)
            };
            if let Err(err) = run() {
                shared.lock().unwrap().failure = Some(format!("{err:#}"));
            }
            // In particular, don't release a temporary snapshot before wait().
            drop(workspace);
        })?;
        Ok(Self {
            mailbox,
            wake,
            worker: Some(worker),
            reaper: Arc::clone(reaper),
            servers,
            checkout,
            workspace: id,
        })
    }

    /// Whether the server was started in `workspace`; it serves no other one.
    pub fn belongs(&self, workspace: &Workspace) -> bool {
        self.workspace == workspace.id()
    }

    /// Whether `path` may be opened in this server: a document in a language
    /// it reads and, inside the workspace, in the same project with the same
    /// tools (discovery would pick this server for it). A path outside the
    /// workspace (absolute) only needs the language.
    pub fn accepts(&self, path: &Path) -> bool {
        let Ok(lang) = discovery::language(path) else {
            return false;
        };
        if lang.commands != self.servers {
            return false;
        }
        let state = self.mailbox.lock().unwrap();
        let Some(Served {
            repo,
            project,
            tools,
        }) = &state.served
        else {
            return false;
        };
        state.failure.is_none()
            && (path.is_absolute()
                || (inside(path)
                    && lang.project(project.program, repo, path) == *project
                    && tools
                        .as_ref()
                        .is_none_or(|tools| *tools == lang.tools(&self.checkout, path))))
    }

    /// Opens `path` (relative to the workspace, or absolute) in place of the
    /// current document. Outstanding requests and unread replies are dropped.
    pub fn open(&self, path: &Path, text: Arc<str>) {
        self.mailbox
            .lock()
            .unwrap()
            .switch(path.to_path_buf(), text);
        let _ = self.wake.try_send(Event::Wake);
    }

    fn request(&self, id: u64, query: Query) {
        let slot = query.slot();
        {
            let mut state = self.mailbox.lock().unwrap();
            state.generation += 1;
            state.ready[slot] = None;
            state.wanted[slot] = Some(Request {
                id,
                query,
                generation: state.generation,
            });
        }
        // A full channel already guarantees a wake-up.
        let _ = self.wake.try_send(Event::Wake);
    }

    /// Whether the worker gave up; every request then fails with its reason.
    pub fn failed(&self) -> bool {
        self.mailbox.lock().unwrap().failure.is_some()
    }

    pub fn highlight(&self, id: u64, line: usize, column: usize) {
        self.request(id, Query::Highlights(line, column));
    }

    pub fn symbols(&self, id: u64) {
        self.request(id, Query::Symbols);
    }

    /// Replaces the previous lookup or symbol request, leaving highlights alone.
    pub fn lookup(&self, id: u64, kind: Lookup, line: usize, column: usize) {
        self.request(id, Query::Lookup(kind, line, column));
    }

    /// Replaces only the previous hover request; column is in UTF-16 units.
    pub fn hover(&self, id: u64, line: usize, column: usize) {
        self.request(id, Query::Hover(line, column));
    }

    pub fn poll(&self) -> Option<Reply> {
        let mut state = self.mailbox.lock().unwrap();
        if let Some(result) = state.ready.iter_mut().find_map(Option::take) {
            return Some(result);
        }
        let Mailbox {
            failure: Some(reason),
            wanted,
            ..
        } = &mut *state
        else {
            return None;
        };
        let request = wanted.iter_mut().find_map(Option::take)?;
        let reason = reason.clone();
        drop(state);
        Some(request.error(anyhow!(reason)))
    }
}

impl Drop for Client {
    /// Never blocks: the worker notices `stop` and the reaper joins it later.
    fn drop(&mut self) {
        self.mailbox.lock().unwrap().stop = true;
        let _ = self.wake.try_send(Event::Wake);
        if let Some(worker) = self.worker.take() {
            self.reaper.adopt(worker);
        }
    }
}

#[cfg(test)]
impl Client {
    /// A client without a server: requests stay pending until a test answers them.
    pub(crate) fn idle() -> Self {
        let (wake, _) = mpsc::sync_channel(1);
        Self {
            mailbox: Arc::default(),
            wake,
            worker: None,
            reaper: Arc::default(),
            servers: &[],
            checkout: PathBuf::new(),
            workspace: 0,
        }
    }

    /// An idle client of `workspace` whose default server was chosen for
    /// `path` in its checkout.
    pub(crate) fn serving(workspace: &Workspace, path: &str) -> Self {
        let repo = workspace.checkout();
        let path = Path::new(path);
        let lang = discovery::language(path).unwrap();
        let mut client = Self::idle();
        client.servers = lang.commands;
        client.checkout = repo.into();
        client.workspace = workspace.id();
        client.mailbox.lock().unwrap().served = Some(Served {
            repo: repo.into(),
            project: lang.project(lang.default_program(), repo, path),
            tools: Some(lang.tools(repo, path)),
        });
        client
    }

    /// The document the worker opens next.
    pub(crate) fn queued(&self) -> Option<PathBuf> {
        let state = self.mailbox.lock().unwrap();
        state.document.as_ref().map(|(path, _)| path.clone())
    }

    pub(crate) fn answer_definition(&self, items: Vec<Location>) {
        let mut state = self.mailbox.lock().unwrap();
        let slot = Query::Lookup(Lookup::Definition, 0, 0).slot();
        let request = state.wanted[slot].unwrap();
        assert!(matches!(
            request.query,
            Query::Lookup(Lookup::Definition, ..)
        ));
        state.finish(request, Reply::Locations(request.id, Ok(items)));
    }

    /// Answers the pending highlight request and returns its ID.
    pub(crate) fn answer_highlights(&self, hits: Vec<Range>) -> Option<u64> {
        let mut state = self.mailbox.lock().unwrap();
        let request = state.wanted[Query::Highlights(0, 0).slot()]?;
        state.finish(request, Reply::Highlights(request.id, Ok(hits)));
        Some(request.id)
    }
}

struct Pending {
    request: Request,
    wire_id: u64,
    deadline: Instant,
}

/// How the worker talks about the open document once the server is ready.
enum Dialect {
    /// `references`: highlights of this document are answered by
    /// textDocument/references; `initial`: what initialization decided for
    /// every document.
    Lsp {
        uri: String,
        initial: bool,
        references: bool,
    },
    TsServer {
        file: PathBuf,
    },
}

impl Dialect {
    fn open(
        server: &Server,
        references: bool,
        backend: &Backend,
        file: PathBuf,
        language: &str,
        text: &str,
    ) -> Result<Self> {
        if let Backend::TsServer = backend {
            // Queries use wire IDs from 2 on.
            server.send(tsserver::open(1, &file, text))?;
            return Ok(Self::TsServer { file });
        }
        let uri = file_uri(&file)?;
        server.send(protocol::did_open(&uri, language, text))?;
        Ok(Self::Lsp {
            uri,
            initial: references,
            references,
        })
    }

    /// Closes the document and opens `file`; `seq` is the next free wire ID.
    /// A highlight fallback of the closed document does not carry over.
    fn switch(
        &mut self,
        server: &Server,
        file: PathBuf,
        language: &str,
        text: &str,
        seq: &mut u64,
    ) -> Result<()> {
        match self {
            Self::Lsp {
                uri,
                initial,
                references,
            } => {
                let next = file_uri(&file)?;
                server.send(protocol::did_close(uri))?;
                server.send(protocol::did_open(&next, language, text))?;
                *uri = next;
                *references = *initial;
            }
            Self::TsServer { file: current } => {
                server.send(tsserver::close(*seq, current))?;
                server.send(tsserver::open(*seq + 1, &file, text))?;
                *seq += 2;
                *current = file;
            }
        }
        Ok(())
    }

    fn query(&self, id: u64, query: Query) -> Value {
        match self {
            Self::Lsp {
                uri, references, ..
            } => protocol::query(id, query, uri, *references),
            Self::TsServer { file } => tsserver::query(id, query, file),
        }
    }

    /// The wire ID of the request a response answers.
    fn id<'m>(&self, message: &'m Value) -> &'m Value {
        match self {
            Self::Lsp { .. } => &message["id"],
            Self::TsServer { .. } => &message["request_seq"],
        }
    }

    fn cancel(&self, server: &Server, wire_id: u64) -> Result<()> {
        match self {
            Self::Lsp { .. } => server.send(protocol::cancel(wire_id)),
            // tsserver only cancels through a separate pipe; let the reply arrive and be ignored.
            Self::TsServer { .. } => Ok(()),
        }
    }

    /// None when the request must be reissued (with a fresh wire ID) as references.
    fn reply(&mut self, request: Request, message: &Value) -> Option<Reply> {
        match self {
            Self::Lsp {
                uri, references, ..
            } => {
                let reply = protocol::reply(request, message, uri, *references);
                *references |= reply.is_none();
                reply
            }
            Self::TsServer { file } => Some(tsserver::reply(request, message, file)),
        }
    }
}

/// Whether highlights must use references (never for tsserver, which needs no
/// handshake); None when the client closed during initialization.
fn initialize(
    server: &Server,
    mailbox: &Mutex<Mailbox>,
    folder: &Value,
    backend: &Backend,
) -> Result<Option<bool>> {
    if let Backend::TsServer = backend {
        return Ok(Some(false));
    }
    let mut init = protocol::initialize(folder, matches!(backend, Backend::Deno));
    if let Backend::TypeScript(path) = backend {
        init["params"]["initializationOptions"] = json!({"tsserver":{"path":path}});
    }
    server.send(init)?;
    let deadline = Instant::now() + server.timeout;
    let references = loop {
        if mailbox.lock().unwrap().stop {
            return Ok(None);
        }
        ensure!(Instant::now() < deadline, "initialize timed out");
        let Some(message) = server.receive(deadline)? else {
            continue;
        };
        if message["id"] == 1 {
            break protocol::highlight_via_references(&message)?;
        }
    };
    server.send(protocol::initialized())?;
    Ok(Some(references))
}

/// Serves documents of `repo` (or absolute paths) until the client closes.
fn run_server(
    server: &Server,
    mailbox: &Mutex<Mailbox>,
    folder: &Value,
    repo: &Path,
    backend: &Backend,
) -> Result<()> {
    // Each document names its own language: TSX in a TS server, say.
    let language = |path: &Path| discovery::language(path).map(|lang| lang.id);
    let Some(references) = initialize(server, mailbox, folder, backend)? else {
        return Ok(());
    };
    // Client::start queued the first document; a later switch replaced it.
    let (path, text) = mailbox.lock().unwrap().document.take().unwrap();
    let mut dialect = Dialect::open(
        server,
        references,
        backend,
        repo.join(&path),
        language(&path)?,
        &text,
    )?;
    drop(text);
    let timeout = server.timeout;

    let mut pending: [Option<Pending>; SLOTS] = Default::default();
    let mut next_id = 2;
    loop {
        let (wanted, document) = {
            let mut state = mailbox.lock().unwrap();
            if state.stop {
                break;
            }
            (state.wanted, state.document.take())
        };
        if let Some((path, text)) = document {
            for active in pending.iter_mut().filter_map(Option::take) {
                dialect.cancel(server, active.wire_id)?;
            }
            let id = language(&path)?;
            dialect.switch(server, repo.join(path), id, &text, &mut next_id)?;
        }
        let mut deadline = Instant::now() + timeout;
        for (active, request) in pending.iter_mut().zip(wanted) {
            let Some(request) = request else {
                continue;
            };
            if let Some(prev) = active {
                if prev.request.generation == request.generation && prev.deadline > Instant::now() {
                    deadline = deadline.min(prev.deadline);
                    continue;
                }
                dialect.cancel(server, prev.wire_id)?;
                if prev.request.generation == request.generation {
                    let reply = request.error(anyhow!("request timed out"));
                    mailbox.lock().unwrap().finish(request, reply);
                    *active = None;
                    continue;
                }
            }
            let wire_id = next_id;
            next_id += 1;
            server.send(dialect.query(wire_id, request.query))?;
            *active = Some(Pending {
                request,
                wire_id,
                deadline: Instant::now() + timeout,
            });
        }
        let Some(message) = server.receive(deadline)? else {
            continue;
        };
        let id = dialect.id(&message);
        let Some(active) = pending
            .iter_mut()
            .find(|p| p.as_ref().is_some_and(|p| *id == p.wire_id))
        else {
            continue;
        };
        let request = active.take().unwrap().request;
        // Otherwise the same, still wanted, request goes out again on the next pass.
        if let Some(reply) = dialect.reply(request, &message) {
            mailbox.lock().unwrap().finish(request, reply);
        }
    }
    server.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{Mode, Repo};

    #[cfg(unix)]
    #[test]
    fn cargo_builds_go_only_to_a_private_directory() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let cache = tempfile::tempdir().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = cargo_target(cache.path(), Path::new("/a")).unwrap();
        assert_eq!(
            cargo_target(cache.path(), Path::new("/a")),
            Some(dir.clone())
        );
        let other = cargo_target(cache.path(), Path::new("/b")).unwrap();
        assert_ne!(dir, other);
        assert_eq!((mode(&dir), mode(dir.parent().unwrap())), (0o700, 0o700));
        // Writable by others: whoever can write there could run code as us.
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(cargo_target(cache.path(), Path::new("/a")), None);
        fs::remove_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&other, &dir).unwrap();
        assert_eq!(cargo_target(cache.path(), Path::new("/a")), None);
        // Cleanup spares what it didn't mark.
        let parent = other.parent().unwrap();
        fs::create_dir(parent.join("unmarked")).unwrap();
        remove_unused(parent, TARGET_AGE);
        assert!(other.exists());
        thread::sleep(Duration::from_millis(20));
        remove_unused(parent, Duration::ZERO);
        assert!(!other.exists() && parent.join("unmarked").exists());
    }

    /// A workspace whose checkout is `repo`.
    fn workspace(repo: &Path) -> Workspace {
        let [_, current] = Workspace::pair(&Repo::from_root(repo.into()), &Mode::Working);
        current
    }

    /// A scripted language server, run in the project root. It logs each
    /// message as `method file-name` to `wire.log` there and answers:
    /// documentHighlight in `a.rs` never (until asked in `b.rs`, which first
    /// answers it on line 9, then on line 0); in `c.rs` as unsupported;
    /// references on line 5. None when python3 is unavailable.
    #[cfg(unix)]
    fn scripted(root: &Path) -> Option<Lsp> {
        use std::os::unix::fs::PermissionsExt;
        let python = std::process::Command::new("python3")
            .arg("--version")
            .output();
        if !python.is_ok_and(|output| output.status.success()) {
            eprintln!("skipped: python3 is unavailable");
            return None;
        }
        let script = root.join("server");
        std::fs::write(
            &script,
            r#"#!/usr/bin/env python3
import sys, json
stdin = sys.stdin.buffer
def send(msg):
    out = json.dumps(dict(msg, jsonrpc='2.0')).encode()
    sys.stdout.buffer.write(b'Content-Length: %d\r\n\r\n' % len(out) + out)
    sys.stdout.buffer.flush()
def hits(line, uri=None):
    hit = {'range': {'start': {'line': line, 'character': 0}, 'end': {'line': line, 'character': 1}}}
    if uri: hit['uri'] = uri
    return [hit]
held = None
while True:
    head = stdin.readline()
    if not head: break
    size = int(head.split(b':')[1]); stdin.readline()
    msg = json.loads(stdin.read(size))
    method = msg.get('method')
    uri = ((msg.get('params') or {}).get('textDocument') or {}).get('uri', '')
    name = uri.rsplit('/', 1)[-1]
    with open('wire.log', 'a') as log: print(method, name, file=log)
    if 'id' not in msg: continue
    reply = {'id': msg['id'], 'result': None}
    if method == 'initialize':
        reply['result'] = {'capabilities': {'documentHighlightProvider': True, 'referencesProvider': True}}
    elif method == 'textDocument/documentHighlight' and name == 'a.rs':
        held = msg['id']
        continue
    elif method == 'textDocument/documentHighlight' and name == 'b.rs':
        if held is not None:
            send({'id': held, 'result': hits(9)})
            held = None
        reply['result'] = hits(0)
    elif method == 'textDocument/documentHighlight':
        reply = {'id': msg['id'], 'error': {'code': -32601, 'message': 'Method not found'}}
    elif method == 'textDocument/references':
        reply['result'] = hits(5, uri)
    send(reply)
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        Some(Lsp {
            server: Some((script.as_os_str().into(), "test")),
            ..Lsp::default()
        })
    }

    /// Waits for the next reply of a running server.
    fn receive(client: &Client) -> Reply {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(reply) = client.poll() {
                return reply;
            }
            assert!(Instant::now() < deadline, "the server never replied");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// The messages the scripted server received so far, once `line` is among them.
    fn wire_until(root: &Path, line: &str) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let log = std::fs::read_to_string(root.join("wire.log")).unwrap_or_default();
            let lines: Vec<String> = log.lines().map(str::to_owned).collect();
            if lines.iter().any(|l| l == line) {
                return lines;
            }
            assert!(Instant::now() < deadline, "server never got {line:?}");
            thread::sleep(Duration::from_millis(2));
        }
    }

    /// Whether `expected` occur in `lines` in this order.
    fn in_order(lines: &[String], expected: &[&str]) -> bool {
        let mut rest = lines.iter();
        expected.iter().all(|e| rest.any(|l| l == e))
    }

    #[test]
    #[cfg(unix)]
    fn ignored_reader_opens_only_its_document_in_a_compatible_project() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let Some(lsp) = scripted(&root) else {
            return;
        };
        let reaper = Arc::default();
        let dependency = root.join("ignored/b.rs");
        let start = |near: &Path| {
            Client::start(
                workspace(&root),
                dependency.to_str().unwrap(),
                Some(near),
                "fn b() {}".into(),
                &reaper,
                &lsp,
            )
        };
        assert!(start(&root.join("ignored/a.rs")).is_err());
        assert!(start(Path::new("main.ts")).is_err());
        let client = start(Path::new("main.rs")).unwrap();
        client.highlight(1, 0, 3);
        let wire = wire_until(&root, "textDocument/documentHighlight b.rs");
        assert!(wire.iter().any(|line| line == "textDocument/didOpen b.rs"));
        assert!(!wire.iter().any(|line| line.contains("main.rs")));
    }

    #[test]
    #[cfg(unix)]
    fn switched_server_queries_the_new_document_and_ignores_late_replies_about_the_old() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let Some(lsp) = scripted(&root) else {
            return;
        };
        let reaper = Arc::default();
        let client = Client::start(
            workspace(&root),
            "a.rs",
            None,
            "fn a() {}".into(),
            &reaper,
            &lsp,
        )
        .unwrap();
        client.highlight(1, 0, 3);
        wire_until(&root, "textDocument/documentHighlight a.rs");
        assert!(client.accepts(Path::new("b.rs")));
        client.open(Path::new("b.rs"), "fn b() {}".into());
        client.highlight(2, 0, 3);
        // The held reply about a.rs (line 9) arrives first and is dropped.
        let Reply::Highlights(2, Ok(hits)) = receive(&client) else {
            panic!("no highlights for b.rs")
        };
        assert_eq!(hits.iter().map(|h| h.start).collect::<Vec<_>>(), [(0, 0)]);
        let wire = wire_until(&root, "textDocument/documentHighlight b.rs");
        assert!(
            in_order(
                &wire,
                &[
                    "initialize ",
                    "initialized ",
                    "textDocument/didOpen a.rs",
                    "textDocument/documentHighlight a.rs",
                    "$/cancelRequest ",
                    "textDocument/didClose a.rs",
                    "textDocument/didOpen b.rs",
                    "textDocument/documentHighlight b.rs",
                ]
            ),
            "{wire:#?}"
        );
        assert!(client.poll().is_none());
    }

    #[test]
    #[cfg(unix)]
    fn highlight_fallback_to_references_ends_with_the_document() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let Some(lsp) = scripted(&root) else {
            return;
        };
        let reaper = Arc::default();
        let client = Client::start(
            workspace(&root),
            "c.rs",
            None,
            "fn c() {}".into(),
            &reaper,
            &lsp,
        )
        .unwrap();
        client.highlight(1, 0, 3);
        let Reply::Highlights(1, Ok(hits)) = receive(&client) else {
            panic!("no fallback highlights for c.rs")
        };
        assert_eq!(hits.iter().map(|h| h.start).collect::<Vec<_>>(), [(5, 0)]);
        client.open(Path::new("b.rs"), "fn b() {}".into());
        client.highlight(2, 0, 3);
        let Reply::Highlights(2, Ok(hits)) = receive(&client) else {
            panic!("no highlights for b.rs")
        };
        assert_eq!(hits.iter().map(|h| h.start).collect::<Vec<_>>(), [(0, 0)]);
        let wire = wire_until(&root, "textDocument/documentHighlight b.rs");
        assert!(!wire.iter().any(|l| l == "textDocument/references b.rs"));
    }

    #[test]
    fn lookup_replaces_symbols_and_preserves_highlights_on_failure() {
        let client = Client::idle();
        client.highlight(1, 0, 0);
        client.symbols(2);
        let [Some(highlight), Some(symbols), None] = client.mailbox.lock().unwrap().wanted else {
            panic!()
        };
        client.lookup(3, Lookup::References, 0, 0);
        {
            let mut state = client.mailbox.lock().unwrap();
            state.finish(symbols, Reply::Symbols(2, Ok(vec![])));
            state.finish(highlight, Reply::Highlights(1, Ok(vec![])));
            state.failure = Some("disconnected".into());
        }
        assert!(matches!(client.poll(), Some(Reply::Highlights(1, Ok(_)))));
        assert!(matches!(client.poll(), Some(Reply::Locations(3, Err(_)))));
        assert!(client.poll().is_none());
    }

    #[test]
    fn hover_and_lookup_never_replace_each_other() {
        let client = Client::idle();
        client.lookup(1, Lookup::Definition, 0, 0);
        client.hover(2, 0, 0);
        let [None, Some(lookup), Some(hover)] = client.mailbox.lock().unwrap().wanted else {
            panic!()
        };
        client.lookup(3, Lookup::Definition, 0, 1);
        client.hover(4, 0, 1);
        {
            let mut state = client.mailbox.lock().unwrap();
            // Superseded replies are dropped, the replacements are still wanted.
            state.finish(lookup, Reply::Locations(1, Ok(vec![])));
            state.finish(hover, Reply::Hover(2, Ok(None)));
            let [None, Some(lookup), Some(hover)] = state.wanted else {
                panic!()
            };
            assert_eq!((lookup.id, hover.id), (3, 4));
            state.finish(hover, Reply::Hover(4, Ok(Some(Summary::default()))));
        }
        client.lookup(5, Lookup::References, 0, 2);
        assert!(matches!(client.poll(), Some(Reply::Hover(4, Ok(Some(_))))));
        client.hover(6, 0, 2);
        client.mailbox.lock().unwrap().failure = Some("disconnected".into());
        assert!(matches!(client.poll(), Some(Reply::Locations(5, Err(_)))));
        assert!(matches!(client.poll(), Some(Reply::Hover(6, Err(_)))));
        assert!(client.poll().is_none());
    }

    #[test]
    fn closing_a_client_never_waits_and_the_last_reaper_owner_joins() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let reaper = Arc::new(Reaper::default());
        let (release, blocked) = mpsc::channel::<()>();
        let done = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&done);
        let (wake, _events) = mpsc::sync_channel(1);
        let client = Client {
            mailbox: Arc::default(),
            wake,
            worker: Some(thread::spawn(move || {
                let _ = blocked.recv();
                finished.store(true, Ordering::SeqCst);
            })),
            reaper: Arc::clone(&reaper),
            servers: &[],
            checkout: PathBuf::new(),
            workspace: 0,
        };
        let mailbox = Arc::clone(&client.mailbox);
        // Joining here would deadlock: the worker waits for `release`.
        drop(client);
        assert!(mailbox.lock().unwrap().stop);
        reaper.reap();
        assert_eq!(reaper.0.lock().unwrap().len(), 1);
        reaper.adopt(thread::spawn(|| ()));
        while !reaper.0.lock().unwrap()[1].is_finished() {
            thread::yield_now();
        }
        reaper.reap();
        assert_eq!(reaper.0.lock().unwrap().len(), 1);
        release.send(()).unwrap();
        drop(reaper);
        assert!(done.load(Ordering::SeqCst));
    }

    #[test]
    fn switching_documents_drops_requests_and_replies_about_the_old_one() {
        let client = Client::idle();
        client.highlight(1, 0, 0);
        client.symbols(2);
        let [Some(highlight), Some(symbols), None] = client.mailbox.lock().unwrap().wanted else {
            panic!()
        };
        client
            .mailbox
            .lock()
            .unwrap()
            .finish(highlight, Reply::Highlights(1, Ok(vec![])));
        client.open(Path::new("b.rs"), "fn b() {}".into());
        assert_eq!(client.queued().as_deref(), Some(Path::new("b.rs")));
        // The unread highlight reply and the pending symbols are gone.
        assert!(client.poll().is_none());
        client.symbols(3);
        {
            let mut state = client.mailbox.lock().unwrap();
            assert!(state.wanted[0].is_none());
            // A late reply about the old document cannot answer the new request.
            state.finish(symbols, Reply::Symbols(2, Ok(vec![])));
            assert!(state.wanted[1].is_some_and(|r| r.id == 3));
        }
        assert!(client.poll().is_none());
    }

    #[test]
    fn accepts_documents_of_the_same_language_and_project_or_outside_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        std::fs::create_dir(repo.join("tool")).unwrap();
        std::fs::write(repo.join("tool/Cargo.toml"), "").unwrap();
        let workspace = workspace(repo);
        let client = Client::serving(&workspace, "src/main.rs");
        assert!(client.accepts(Path::new("src/lib.rs")));
        assert!(client.accepts(Path::new("/elsewhere/lib.rs")));
        // Another language, or the same one in a nested project.
        assert!(!client.accepts(Path::new("src/main.go")));
        assert!(!client.accepts(Path::new("/elsewhere/main.go")));
        assert!(!client.accepts(Path::new("tool/main.rs")));
        // One server reads related languages: TSX in a TS server.
        let ts = Client::serving(&workspace, "src/app.ts");
        assert!(ts.accepts(Path::new("src/view.tsx")));
        assert!(!ts.accepts(Path::new("src/lib.rs")));
        assert!(!client.accepts(Path::new("../main.rs")));
        client.mailbox.lock().unwrap().failure = Some("crashed".into());
        assert!(!client.accepts(Path::new("src/lib.rs")));
        // Before the worker has chosen a server.
        let starting = Client::serving(&workspace, "src/main.rs");
        starting.mailbox.lock().unwrap().served = None;
        assert!(!starting.accepts(Path::new("/elsewhere/lib.rs")));
    }

    #[test]
    fn languages_of_one_server_share_it() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = workspace(tmp.path());
        for (served, others) in [
            ("app.ts", &["app.tsx", "app.js", "app.mjs", "app.jsx"][..]),
            ("a.cpp", &["a.h", "a.c", "a.mm"]),
        ] {
            let client = Client::serving(&workspace, served);
            for other in others {
                assert!(client.accepts(Path::new(other)), "{served} {other}");
            }
            assert!(!client.accepts(Path::new("a.rs")));
        }
    }

    #[test]
    fn accepts_only_documents_whose_discovery_searches_the_same_bin_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        for dir in [".venv/bin", "pkg/.venv/bin", "lib"] {
            std::fs::create_dir_all(repo.join(dir)).unwrap();
        }
        let workspace = workspace(repo);
        let client = Client::serving(&workspace, "main.py");
        assert!(client.accepts(Path::new("lib/util.py")));
        // A nested virtual environment may provide another server.
        assert!(!client.accepts(Path::new("pkg/mod.py")));
        assert!(!client.accepts(Path::new("pkg/sub/mod.py")));
        let nested = Client::serving(&workspace, "pkg/mod.py");
        assert!(nested.accepts(Path::new("pkg/sub/mod.py")));
        assert!(!nested.accepts(Path::new("main.py")));
        // A custom command serves every document of the project.
        client
            .mailbox
            .lock()
            .unwrap()
            .served
            .as_mut()
            .unwrap()
            .tools = None;
        assert!(client.accepts(Path::new("pkg/mod.py")));
    }

    #[test]
    fn a_nested_typescript_sdk_without_bin_directory_needs_another_server() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        for dir in ["lib", "pkg/node_modules/typescript/lib", "pkg/sub"] {
            std::fs::create_dir_all(repo.join(dir)).unwrap();
        }
        let workspace = workspace(repo);
        let client = Client::serving(&workspace, "main.ts");
        assert!(client.accepts(Path::new("lib/util.ts")));
        assert!(!client.accepts(Path::new("pkg/app.ts")));
        assert!(!client.accepts(Path::new("pkg/sub/app.ts")));
        let nested = Client::serving(&workspace, "pkg/app.ts");
        assert!(nested.accepts(Path::new("pkg/sub/app.ts")));
        assert!(!nested.accepts(Path::new("main.ts")));
        // Only JavaScript servers come from the SDK.
        let python = Client::serving(&workspace, "main.py");
        assert!(python.accepts(Path::new("pkg/mod.py")));
    }

    #[test]
    fn clients_belong_only_to_the_workspace_they_started_in() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = Repo::from_root(tmp.path().into());
        let [old, new] = Workspace::pair(&repo, &Mode::Working);
        let client = Client::serving(&new, "main.rs");
        assert!(client.belongs(&new.clone()));
        assert!(!client.belongs(&old));
        // The same sources, refreshed: a server of the previous pair is stale.
        let [_, refreshed] = Workspace::pair(&repo, &Mode::Working);
        assert!(!client.belongs(&refreshed));
    }

    #[test]
    fn cursor_change_discards_queued_and_late_replies_only_for_highlights() {
        let client = Client::idle();
        client.symbols(3);
        client.highlight(8, 0, 1);
        let [Some(old), Some(symbols), None] = client.mailbox.lock().unwrap().wanted else {
            panic!()
        };
        {
            let mut state = client.mailbox.lock().unwrap();
            state.finish(old, Reply::Highlights(8, Ok(vec![])));
            state.finish(symbols, Reply::Symbols(3, Ok(vec![])));
        }
        client.highlight(9, 0, 4);
        client
            .mailbox
            .lock()
            .unwrap()
            .finish(old, old.error(anyhow!("stale")));
        assert!(matches!(client.poll(), Some(Reply::Symbols(3, Ok(_)))));
        assert!(client.poll().is_none());
    }
}
