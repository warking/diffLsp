//! A single immutable document, owned by a single workspace. Only the worker
//! touches the process; the UI replaces outstanding requests, never waits for I/O.
mod discovery;
mod protocol;
mod transport;

use std::{
    path::{Component, Path},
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

#[derive(Debug)]
pub enum Reply {
    Highlights(u64, Result<Vec<Range>>),
    Symbols(u64, Result<Vec<Symbol>>),
}

#[derive(Clone, Copy)]
enum Query {
    Highlights(usize, usize),
    Symbols,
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
        }
    }
}

#[derive(Default)]
struct Mailbox {
    generation: u64,
    wanted: [Option<Request>; 2],
    ready: [Option<Reply>; 2],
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
                let candidates = lang.discover()?;
                if shared.lock().unwrap().stop { return Ok(()); }
                let repo = workspace.prepare()?;
                if shared.lock().unwrap().stop { return Ok(()); }
                let (command, root, deno) = lang.select(candidates, &repo, &path)?;
                let uri = |path: &Path| Url::from_file_path(path).ok().context("Invalid LSP file path").map(String::from);
                let document = uri(&repo.join(path))?;
                let folder = json!({"uri":uri(&root)?, "name":root.file_name().unwrap_or(root.as_os_str()).to_string_lossy()});
                let server = Server::spawn(command, tx, events)?;
                run_server(&server, &shared, folder, &document, lang.id, text, deno)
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
        let slot = usize::from(matches!(query, Query::Symbols));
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
    deno: bool,
) -> Result<()> {
    let timeout_ms = std::env::var("DIFFLSP_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(30_000_u64);
    let timeout = Duration::from_millis(timeout_ms.clamp(1, 300_000));
    server.send(protocol::initialize(&folder, deno))?;
    let deadline = Instant::now() + timeout;
    let mut references = loop {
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
    drop(text);

    let mut pending: [Option<Pending>; 2] = [None, None];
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
                server.send(json!({"jsonrpc":"2.0", "method":"$/cancelRequest", "params":{"id":prev.wire_id}}))?;
                if prev.request.generation == request.generation {
                    let reply = request.error(anyhow!("LSP request timed out"));
                    mailbox.lock().unwrap().finish(i, request, reply);
                    *active = None;
                    continue;
                }
            }
            let wire_id = next_id;
            next_id += 1;
            server.send(protocol::query(wire_id, request.query, uri, references))?;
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
        };
        mailbox.lock().unwrap().finish(i, request, reply);
    }
    server.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let [Some(old), Some(symbols)] = client.mailbox.lock().unwrap().wanted else {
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
