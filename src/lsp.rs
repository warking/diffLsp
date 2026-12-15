//! A single immutable document, owned by a single workspace. Only the worker
//! touches the process; the UI replaces outstanding requests, never waits for I/O.
mod discovery;
mod protocol;
mod transport;
mod tsserver;
use discovery::Backend;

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

use crate::workspace::Workspace;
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
}

fn sorted_locations(items: impl Iterator<Item = Location>) -> Vec<Location> {
    let mut locations: Vec<_> = items.collect();
    locations.sort_unstable();
    locations.dedup();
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
}

impl Mailbox {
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

pub struct Client {
    mailbox: Arc<Mutex<Mailbox>>,
    wake: SyncSender<Event>,
    worker: Option<JoinHandle<()>>,
    reaper: Arc<Reaper>,
}

impl Client {
    pub fn start(
        workspace: Workspace,
        path: &str,
        text: Arc<str>,
        reaper: &Arc<Reaper>,
    ) -> Result<Self> {
        ensure!(
            std::env::var("DIFFLSP_NO_LSP").as_deref() != Ok("1"),
            "disabled by DIFFLSP_NO_LSP"
        );
        let path = Path::new(path).to_path_buf();
        ensure!(
            path.components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir)),
            "Expected a path inside the workspace"
        );
        let lang = discovery::language(&path)?;
        let mailbox = Arc::new(Mutex::new(Mailbox::default()));
        let shared = Arc::clone(&mailbox);
        let (wake, events) = mpsc::sync_channel(16);
        let tx = wake.clone();
        let worker = thread::Builder::new().name("lsp".into()).spawn(move || {
            let run = || -> Result<()> {
                let stopped = || shared.lock().unwrap().stop;
                let candidates = lang.discover(workspace.checkout(), &path)?;
                if stopped() {
                    return Ok(());
                }
                let repo = workspace.prepare()?;
                if stopped() {
                    return Ok(());
                }
                let (command, root, backend) = lang.select(candidates, &repo, &path)?;
                let uri = |path: &Path| {
                    Url::from_file_path(path)
                        .ok()
                        .context("Invalid file path")
                        .map(String::from)
                };
                let document = uri(&repo.join(path))?;
                let name = root.file_name().unwrap_or(root.as_os_str());
                let folder = json!({"uri":uri(&root)?, "name":name.to_string_lossy()});
                let protocol = match backend {
                    Backend::TsServer(_) => Protocol::TsServer,
                    _ => Protocol::Lsp {
                        folder: folder.clone(),
                    },
                };
                let server = Server::spawn(command, protocol, tx, events)?;
                run_server(
                    &server, &shared, &folder, &document, lang.id, text, &backend,
                )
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
        })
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
        }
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
enum Dialect<'a> {
    /// `references`: highlights are answered by textDocument/references.
    Lsp {
        uri: &'a str,
        references: bool,
    },
    TsServer {
        file: &'a Path,
    },
}

impl Dialect<'_> {
    fn query(&self, id: u64, query: Query) -> Value {
        match self {
            Self::Lsp { uri, references } => protocol::query(id, query, uri, *references),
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
            Self::Lsp { uri, references } => {
                let reply = protocol::reply(request, message, uri, *references);
                *references |= reply.is_none();
                reply
            }
            Self::TsServer { file } => Some(tsserver::reply(request, message, file)),
        }
    }
}

fn timeout() -> Duration {
    let ms = std::env::var("DIFFLSP_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30_000_u64);
    Duration::from_millis(ms.clamp(1, 300_000))
}

/// Opens the document; None when the client closed during initialization.
fn open<'a>(
    server: &Server,
    mailbox: &Mutex<Mailbox>,
    folder: &Value,
    uri: &'a str,
    language: &str,
    text: &str,
    backend: &'a Backend,
) -> Result<Option<Dialect<'a>>> {
    if let Backend::TsServer(file) = backend {
        server.send(tsserver::open(file, text))?;
        return Ok(Some(Dialect::TsServer { file }));
    }
    let mut init = protocol::initialize(folder, matches!(backend, Backend::Deno));
    if let Backend::TypeScript(path) = backend {
        init["params"]["initializationOptions"] = json!({"tsserver":{"path":path}});
    }
    server.send(init)?;
    let deadline = Instant::now() + timeout();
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
    server.send(protocol::did_open(uri, language, text))?;
    Ok(Some(Dialect::Lsp { uri, references }))
}

fn run_server(
    server: &Server,
    mailbox: &Mutex<Mailbox>,
    folder: &Value,
    uri: &str,
    language: &str,
    text: Arc<str>,
    backend: &Backend,
) -> Result<()> {
    let Some(mut dialect) = open(server, mailbox, folder, uri, language, &text, backend)? else {
        return Ok(());
    };
    drop(text);
    let timeout = timeout();

    let mut pending: [Option<Pending>; SLOTS] = Default::default();
    let mut next_id = 2;
    loop {
        let wanted = {
            let state = mailbox.lock().unwrap();
            if state.stop {
                break;
            }
            state.wanted
        };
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

    #[test]
    fn lookup_replaces_symbols_and_preserves_highlights_on_failure() {
        let (wake, _events) = mpsc::sync_channel(1);
        let client = Client {
            mailbox: Arc::default(),
            wake,
            worker: None,
            reaper: Arc::default(),
        };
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
        let (wake, _events) = mpsc::sync_channel(1);
        let client = Client {
            mailbox: Arc::default(),
            wake,
            worker: None,
            reaper: Arc::default(),
        };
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
    fn cursor_change_discards_queued_and_late_replies_only_for_highlights() {
        let (wake, _events) = mpsc::sync_channel(1);
        let client = Client {
            mailbox: Arc::default(),
            wake,
            worker: None,
            reaper: Arc::default(),
        };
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
