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
        Arc, Mutex,
        mpsc::{self, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use serde_json::{Value, json};
use url::Url;

use crate::workspace::Workspace;
use transport::{Event, Server};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    pub start: (usize, usize),
    pub end: (usize, usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    pub kind: String,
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
#[derive(Debug, Clone)]
pub struct Location {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
}

fn sorted_locations(items: impl Iterator<Item = Location>) -> Vec<Location> {
    let mut locations: Vec<_> = items.collect();
    fn key(item: &Location) -> (&Path, usize, usize) {
        (&item.path, item.line, item.column)
    }
    locations.sort_unstable_by(|a, b| key(a).cmp(&key(b)));
    locations.dedup_by(|a, b| key(a) == key(b));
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
    wanted: [Option<Request>; 3],
    ready: [Option<Reply>; 3],
    failure: Option<String>,
    stop: bool,
}

impl Mailbox {
    fn finish(&mut self, slot: usize, request: Request, reply: Reply) {
        if self.wanted[slot].is_some_and(|r| r.generation == request.generation) {
            self.wanted[slot] = None;
            self.ready[slot] = Some(reply);
        }
    }
}

pub struct Client {
    mailbox: Arc<Mutex<Mailbox>>,
    wake: SyncSender<Event>,
    worker: Option<JoinHandle<()>>,
}

impl Client {
    pub fn start(workspace: Workspace, path: &str, text: Arc<str>) -> Result<Self> {
        ensure!(
            std::env::var("DIFFLSP_NO_LSP").as_deref() != Ok("1"),
            "LSP disabled"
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
                let candidates = lang.discover(workspace.checkout(), &path)?;
                if shared.lock().unwrap().stop { return Ok(()); }
                let repo = workspace.prepare()?;
                if shared.lock().unwrap().stop { return Ok(()); }
                let (command, root, backend) = lang.select(candidates, &repo, &path)?;
                let uri = |path: &Path| Url::from_file_path(path).ok().context("Invalid LSP file path").map(String::from);
                let document = uri(&repo.join(path))?;
                let folder = json!({"uri":uri(&root)?, "name":root.file_name().unwrap_or(root.as_os_str()).to_string_lossy()});
                let server = Server::spawn(command, tx, events)?;
                run_server(&server, &shared, folder, &document, lang.id, text, backend)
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
        })
    }

    fn request(&self, id: u64, query: Query) {
        let slot = match query {
            Query::Highlights(..) => 0,
            Query::Symbols | Query::Lookup(..) => 1,
            Query::Hover(..) => 2,
        };
        let mut state = self.mailbox.lock().unwrap();
        state.generation += 1;
        state.ready[slot] = None;
        state.wanted[slot] = Some(Request {
            id,
            query,
            generation: state.generation,
        });
        // A full channel already guarantees a wake-up.
        let _ = self.wake.try_send(Event::Wake);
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
            failure, wanted, ..
        } = &mut *state;
        let reason = failure.as_deref()?;
        let request = wanted.iter_mut().find_map(Option::take)?;
        Some(request.error(anyhow!("{reason}")))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.mailbox.lock().unwrap().stop = true;
        let _ = self.wake.try_send(Event::Wake);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Pending {
    request: Request,
    wire_id: u64,
    deadline: Instant,
}

fn run_server(
    server: &Server,
    mailbox: &Mutex<Mailbox>,
    folder: Value,
    uri: &str,
    language: &str,
    text: Arc<str>,
    backend: Backend,
) -> Result<()> {
    let timeout_ms = std::env::var("DIFFLSP_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30_000_u64);
    let timeout = Duration::from_millis(timeout_ms.clamp(1, 300_000));
    let mut references = false;
    if let Backend::TsServer(file) = &backend {
        server.send(json!({"type":"request","seq":1,"command":"open","arguments":{"file":file,"fileContent":text.as_ref()}}))?;
    } else {
        let mut init = protocol::initialize(&folder, matches!(backend, Backend::Deno));
        if let Backend::TypeScript(path) = &backend {
            init["params"]["initializationOptions"] = json!({"tsserver":{"path":path}});
        }
        server.send(init)?;
        let deadline = Instant::now() + timeout;
        references = loop {
            if mailbox.lock().unwrap().stop {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "LSP initialize timed out");
            let Some(message) = server.receive(deadline, &folder)? else {
                continue;
            };
            if message["id"] != 1 {
                continue;
            }
            let caps = &protocol::result(&message)?["capabilities"];
            ensure!(
                caps["positionEncoding"]
                    .as_str()
                    .is_none_or(|s| s.eq_ignore_ascii_case("utf-16")),
                "LSP server must support UTF-16"
            );
            let provider = &caps["documentHighlightProvider"];
            let refs = &caps["referencesProvider"];
            break provider.as_bool() == Some(false)
                || (provider.is_null() && (refs.is_object() || refs.as_bool() == Some(true)));
        };
        server.send(json!({"jsonrpc":"2.0", "method":"initialized", "params":{}}))?;
        server.send(
            json!({"jsonrpc":"2.0", "method":"textDocument/didOpen", "params":{
                "textDocument":{"uri":uri, "version":1, "languageId":language, "text":text.as_ref()}
            }}),
        )?;
    }
    drop(text);

    let mut pending: [Option<Pending>; 3] = [None, None, None];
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
        for (i, active) in pending.iter_mut().enumerate() {
            let Some(request) = wanted[i] else {
                continue;
            };
            if let Some(prev) = active {
                if prev.request.generation == request.generation && prev.deadline > Instant::now() {
                    deadline = deadline.min(prev.deadline);
                    continue;
                }
                if !matches!(backend, Backend::TsServer(_)) {
                    server.send(json!({"jsonrpc":"2.0", "method":"$/cancelRequest", "params":{"id":prev.wire_id}}))?;
                }
                if prev.request.generation == request.generation {
                    let reply = request.error(anyhow!("LSP request timed out"));
                    mailbox.lock().unwrap().finish(i, request, reply);
                    *active = None;
                    continue;
                }
            }
            let wire_id = next_id;
            next_id += 1;
            let query = match &backend {
                Backend::TsServer(file) => tsserver::query(wire_id, request.query, file),
                _ => protocol::query(wire_id, request.query, uri, references),
            };
            server.send(query)?;
            *active = Some(Pending {
                request,
                wire_id,
                deadline: Instant::now() + timeout,
            });
        }
        let Some(message) = server.receive(deadline, &folder)? else {
            continue;
        };
        let Some(i) = pending
            .iter()
            .position(|p| p.as_ref().is_some_and(|p| message["id"] == p.wire_id))
        else {
            continue;
        };
        let request = pending[i].take().unwrap().request;
        if let Backend::TsServer(file) = &backend {
            let reply = if message["success"] != true {
                // quickinfo fails with "No content available" when there is nothing to show.
                if let Query::Hover(..) = request.query {
                    Reply::Hover(request.id, Ok(None))
                } else {
                    request.error(anyhow!("tsserver: {}", message["message"]))
                }
            } else {
                match request.query {
                    Query::Highlights(..) => {
                        Reply::Highlights(request.id, Ok(tsserver::ranges(&message["body"], file)))
                    }
                    Query::Symbols => {
                        Reply::Symbols(request.id, Ok(tsserver::symbols(&message["body"])))
                    }
                    Query::Lookup(kind, ..) => Reply::Locations(
                        request.id,
                        Ok(tsserver::locations(&message["body"], kind)),
                    ),
                    Query::Hover(..) => {
                        Reply::Hover(request.id, Ok(tsserver::summary(&message["body"])))
                    }
                }
            };
            mailbox.lock().unwrap().finish(i, request, reply);
            continue;
        }
        let response = protocol::result(&message);
        let reply = match request.query {
            Query::Highlights(..) if !references && protocol::unsupported(&message) => {
                // Reissue the same (still wanted) request, with a fresh wire ID.
                references = true;
                continue;
            }
            Query::Highlights(..) => Reply::Highlights(
                request.id,
                response.map(|raw| protocol::ranges(raw, uri, references)),
            ),
            Query::Symbols => {
                Reply::Symbols(request.id, response.map(|raw| protocol::symbols(raw, uri)))
            }
            Query::Lookup(..) => Reply::Locations(request.id, response.map(protocol::locations)),
            Query::Hover(..) => Reply::Hover(request.id, response.map(protocol::hover)),
        };
        mailbox.lock().unwrap().finish(i, request, reply);
    }
    if matches!(backend, Backend::TsServer(_)) {
        let _ = server.send(json!({"type":"request","seq":0,"command":"exit"}));
    } else {
        server.shutdown();
    }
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
        };
        client.highlight(1, 0, 0);
        client.symbols(2);
        let [Some(highlight), Some(symbols), None] = client.mailbox.lock().unwrap().wanted else {
            panic!()
        };
        client.lookup(3, Lookup::References, 0, 0);
        {
            let mut state = client.mailbox.lock().unwrap();
            state.finish(1, symbols, Reply::Symbols(2, Ok(vec![])));
            state.finish(0, highlight, Reply::Highlights(1, Ok(vec![])));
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
            state.finish(1, lookup, Reply::Locations(1, Ok(vec![])));
            state.finish(2, hover, Reply::Hover(2, Ok(None)));
            let [None, Some(lookup), Some(hover)] = state.wanted else {
                panic!()
            };
            assert_eq!((lookup.id, hover.id), (3, 4));
            state.finish(2, hover, Reply::Hover(4, Ok(Some(Summary::default()))));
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
    fn cursor_change_discards_queued_and_late_replies_only_for_highlights() {
        let (wake, _events) = mpsc::sync_channel(1);
        let client = Client {
            mailbox: Arc::default(),
            wake,
            worker: None,
        };
        client.symbols(3);
        client.highlight(8, 0, 1);
        let [Some(old), Some(symbols), None] = client.mailbox.lock().unwrap().wanted else {
            panic!()
        };
        {
            let mut state = client.mailbox.lock().unwrap();
            state.finish(0, old, Reply::Highlights(8, Ok(vec![])));
            state.finish(1, symbols, Reply::Symbols(3, Ok(vec![])));
        }
        client.highlight(9, 0, 4);
        client
            .mailbox
            .lock()
            .unwrap()
            .finish(0, old, old.error(anyhow!("stale")));
        assert!(matches!(client.poll(), Some(Reply::Symbols(3, Ok(_)))));
        assert!(client.poll().is_none());
    }
}
