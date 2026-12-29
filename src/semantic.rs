use crate::{
    app::{Modal, Picker, SymbolOrder},
    config::lsp::Lsp,
    git::{File, Mode, Repo},
    lsp::{Client, Location, Lookup, Range, Reaper, Reply, Summary, Symbol, same_server},
    navigation::{Hover, Peek, ReaderClient, Request},
    review::{Document, Focus, Review},
    workspace::Workspace,
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// Warm servers kept per side for files opened later.
const PARKED: usize = 2;

#[derive(Default)]
pub struct Semantic {
    pub trust: Option<bool>,
    lsp: Lsp,
    workspaces: Option<[Workspace; 2]>,
    /// Per side, for the open file: no client yet, its client, or why none
    /// could serve it. A failure is kept until the file closes, so it is
    /// neither retried nor re-reported.
    clients: [Option<Result<Client, String>>; 2],
    /// Per side, most recently used first: healthy clients of closed files,
    /// all started in the current workspace of that side.
    parked: [Vec<Client>; 2],
    /// Workers of closed clients; joined when finished, the rest when this drops.
    reaper: Arc<Reaper>,
    next: u64,
    pub highlights: Highlights,
    /// The definition request whose hover is wanted; Loading until the hover arrives.
    hover: Option<(u64, Hover)>,
}

/// A unique definition to open in the originating revision.
pub struct Definition {
    pub side: usize,
    pub root: PathBuf,
    pub location: Location,
}

/// The workspaces and warm servers of a comparison that is not shown.
/// Dropping it closes the servers without waiting for them.
pub struct Suspended {
    parked: [Vec<Client>; 2],
    workspaces: Option<[Workspace; 2]>,
}

impl Suspended {
    /// The live servers held.
    pub fn servers(&self) -> usize {
        self.parked.iter().map(Vec::len).sum()
    }
}

#[derive(Default)]
pub struct Highlights {
    position: Option<(usize, usize, usize)>,
    due: Option<Instant>,
    active: Option<u64>,
    hits: Vec<Range>,
}

/// Result of occurrence navigation: the new 1-based position, or the end that stopped it.
#[derive(Debug, PartialEq, Eq)]
pub enum Occurrence {
    Moved(usize, usize),
    First(usize),
    Last(usize),
}

impl Occurrence {
    pub fn notice(self) -> String {
        match self {
            Self::Moved(i, n) => format!("Occurrence {i} of {n}"),
            Self::First(n) => format!("First occurrence · 1 of {n}"),
            Self::Last(n) => format!("Last occurrence · {n} of {n}"),
        }
    }
}

/// The only place language-server errors gain their prefix.
fn lsp_notice(error: &anyhow::Error) -> String {
    format!("LSP: {error:#}")
}

/// The action of the request `id`, if the modal still waits for it.
fn waiting_for(modal: Option<&Modal>, id: u64) -> Option<Request> {
    match modal {
        Some(Modal::Waiting(request, action)) if *request == id => Some(*action),
        _ => None,
    }
}

impl Semantic {
    pub fn new(trust: Option<bool>, mut lsp: Lsp) -> Self {
        lsp.apply_env(|key| std::env::var_os(key));
        Self {
            trust: if lsp.enabled { trust } else { Some(false) },
            lsp,
            ..Self::default()
        }
    }
    pub fn enabled(&self) -> bool {
        self.lsp.enabled
    }
    /// Whether workspaces are set up (by `reset` or `resume`).
    pub fn ready(&self) -> bool {
        self.workspaces.is_some()
    }
    /// Drops every client: the workspaces change.
    pub fn reset(&mut self, repo: &Repo, mode: &Mode) {
        self.close_file();
        self.parked = Default::default();
        self.workspaces = Some(Workspace::pair(repo, mode));
    }
    /// Replaces the workspace of `side` only (both without workspaces) and
    /// drops its clients; the other side keeps its workspace and servers.
    pub fn reset_side(&mut self, repo: &Repo, mode: &Mode, side: usize) {
        let [old, new] = Workspace::pair(repo, mode);
        match &mut self.workspaces {
            Some(workspaces) => workspaces[side] = if side == 0 { old } else { new },
            None => self.workspaces = Some([old, new]),
        }
        self.clients[side] = None;
        self.parked[side].clear();
        if self.highlights.side() == Some(side) {
            self.highlights = Highlights::default();
        }
    }
    /// The live servers held: active and parked, without expanded readers.
    pub fn servers(&self) -> usize {
        let active = self.clients.iter().flatten().flatten().count();
        active + self.parked.iter().map(Vec::len).sum::<usize>()
    }
    /// Drops parked servers, least recently used first, until at most `keep`
    /// servers remain. Active ones serve the open file and stay.
    pub fn trim(&mut self, keep: usize) {
        while self.servers() > keep {
            let Some(parked) = self
                .parked
                .iter_mut()
                .filter(|p| !p.is_empty())
                .max_by_key(|p| p.len())
            else {
                break;
            };
            parked.pop();
        }
    }
    /// A warm server parked on `side`, as if a file at `path` had been read there.
    #[cfg(test)]
    pub(crate) fn warm(&mut self, side: usize, path: &str) {
        let client = Client::serving(&self.workspaces.as_ref().unwrap()[side], path);
        self.parked[side].insert(0, client);
    }
    /// Identity of the current workspaces: a reset side gets a new one.
    #[cfg(test)]
    pub(crate) fn workspace_ids(&self) -> Option<[u64; 2]> {
        self.workspaces
            .as_ref()
            .map(|w| w.each_ref().map(Workspace::id))
    }
    /// Sets the workspaces and their servers aside, warm: active clients are
    /// parked first. Leaves no workspace until `resume` or `reset`.
    pub fn suspend(&mut self) -> Suspended {
        self.close_file();
        Suspended {
            parked: std::mem::take(&mut self.parked),
            workspaces: self.workspaces.take(),
        }
    }
    /// Replaces the workspaces and every client with suspended ones.
    pub fn resume(&mut self, suspended: Suspended) {
        self.clients = Default::default();
        self.parked = suspended.parked;
        self.workspaces = suspended.workspaces;
        self.highlights = Highlights::default();
        self.hover = None;
    }
    /// Closes the current document; healthy clients are parked for reuse.
    pub fn close_file(&mut self) {
        for side in 0..2 {
            if let Some(Ok(client)) = self.clients[side].take() {
                self.park(side, client);
            }
        }
        self.highlights = Highlights::default();
        self.hover = None;
    }
    /// Keeps the server of a closed reader warm for side `side`, unless the
    /// workspace it was started in was replaced meanwhile.
    pub fn release_reader(&mut self, client: ReaderClient, side: usize) {
        if let ReaderClient::Dedicated(client) = client {
            self.park(side, client);
        }
    }
    /// Parks a healthy client of the current workspace of `side` as the most
    /// recently used one; others are dropped.
    fn park(&mut self, side: usize, client: Client) {
        let current = self
            .workspaces
            .as_ref()
            .is_some_and(|workspaces| client.belongs(&workspaces[side]));
        if current && !client.failed() {
            let parked = &mut self.parked[side];
            parked.insert(0, client);
            parked.truncate(PARKED);
        }
    }
    /// A parked client of side `s` that accepts `path`, now reading `text`,
    /// or a new one. An absolute path has no project of its own: its server is
    /// started for that of `near`, unless that is outside the workspace too.
    fn acquire(&mut self, path: &str, near: &str, text: &Arc<str>, s: usize) -> Result<Client> {
        let parked = &mut self.parked[s];
        parked.retain(|client| !client.failed());
        let file = Path::new(path);
        if let Some(i) = parked.iter().position(|c| c.accepts(file)) {
            let client = parked.remove(i);
            client.open(file, text.clone());
            return Ok(client);
        }
        let workspace = &self.workspaces.as_ref().unwrap()[s];
        let first = if file.is_absolute() { near } else { path };
        let client = Client::start(
            workspace.clone(),
            first,
            text.clone(),
            &self.reaper,
            &self.lsp,
        )?;
        if first != path {
            client.open(file, text.clone());
        }
        Ok(client)
    }
    /// The client for `path` on side `s` (see `acquire`).
    fn client(&mut self, path: &str, doc: &Document, s: usize) -> Result<&Client> {
        ensure!(doc.present, "No source on this side");
        if self.clients[s].is_none() {
            let client = self
                .acquire(path, path, &doc.text, s)
                .map_err(|e| format!("{e:#}"));
            self.clients[s] = Some(client);
        }
        self.clients[s]
            .as_ref()
            .unwrap()
            .as_ref()
            .map_err(|reason| anyhow!("{reason}"))
    }
    pub fn request(
        &mut self,
        file: &File,
        doc: &Document,
        side: usize,
        col: usize,
        action: Request,
    ) -> Result<u64> {
        self.next += 1;
        let id = self.next;
        let client = self
            .client(file.side_path(side), doc, side)
            .context("LSP")?;
        match action {
            Request::Symbols => client.symbols(id),
            Request::GotoDefinition => {
                client.lookup(id, Lookup::Definition, doc.row, doc.utf16_at(col))
            }
            Request::Lookup(kind) => {
                let column = doc.utf16_at(col);
                client.lookup(id, kind, doc.row, column);
                if kind == Lookup::Definition {
                    // Runs alongside the definition lookup in its own request slot.
                    client.hover(id, doc.row, column);
                }
            }
        }
        self.hover =
            matches!(action, Request::Lookup(Lookup::Definition)).then_some((id, Hover::Loading));
        Ok(id)
    }
    pub fn occurrence(
        &mut self,
        r: &mut Review,
        focus: Focus,
        forward: bool,
    ) -> Result<Occurrence> {
        ensure!(
            matches!(focus, Focus::Old | Focus::New),
            "No highlighted occurrences"
        );
        let side = r.side(focus);
        let result = self
            .highlights
            .occurrence(&mut r.docs[side], side, forward)?;
        if matches!(result, Occurrence::Moved(..)) {
            r.sync(side);
        }
        Ok(result)
    }

    /// Opens the selected result, named `path` (see `App::document_path`), in
    /// the reader. Another file than the loaded one gets its own client: a
    /// warm one that accepts it, else a new one.
    pub fn expand(
        &mut self,
        peek: &mut Peek,
        file: &File,
        path: &str,
        notice: &mut String,
    ) -> Result<()> {
        let item = &peek.items[peek.index];
        let doc = &peek.source;
        ensure!(
            doc.present && item.line < doc.len(),
            "Source preview unavailable"
        );
        // The loaded file may be absolute (external or ignored, read-only).
        let loaded = Path::new(file.side_path(peek.side));
        let client = if item.path == peek.root.join(loaded) {
            ReaderClient::Review
        } else if self.trust == Some(true) && self.workspaces.is_some() {
            // An ignored file (node_modules) is read by the loaded file's project.
            let inside = peek.relative(&item.path);
            let near =
                if inside.is_relative() && loaded.is_relative() && same_server(loaded, inside) {
                    loaded
                } else {
                    inside
                };
            match self.acquire(path, &near.to_string_lossy(), &doc.text, peek.side) {
                Ok(client) => ReaderClient::Dedicated(client),
                Err(e) => {
                    *notice = lsp_notice(&e);
                    ReaderClient::Unavailable
                }
            }
        } else {
            ReaderClient::Unavailable
        };
        peek.expanded = Some(crate::navigation::Expanded {
            // The list preview already coloured this file.
            syntax: std::mem::take(&mut peek.syntax),
            brackets: crate::brackets::Brackets::scan(path, &doc.text),
            highlights: Highlights::default(),
            client,
        });
        Ok(())
    }
}

impl Highlights {
    fn track(&mut self, target: Option<(usize, usize, usize)>) -> bool {
        if self.position == target {
            return false;
        }
        self.position = target;
        self.active = None;
        self.hits.clear();
        self.due = target.map(|_| Instant::now() + Duration::from_millis(120));
        true
    }

    fn ready(&mut self) -> bool {
        if self.due.is_some_and(|t| Instant::now() >= t) {
            self.due = None;
            true
        } else {
            false
        }
    }

    pub fn occurrence(
        &mut self,
        doc: &mut Document,
        side: usize,
        forward: bool,
    ) -> Result<Occurrence> {
        ensure!(
            self.position == Some((side, doc.row, doc.col)) && !self.hits.is_empty(),
            "No highlighted occurrences"
        );
        let cursor = (doc.row, doc.utf16());
        let count = self.hits.len();
        // Stop at the first and last occurrence instead of wrapping around.
        let index = if forward {
            let next = self.hits.partition_point(|h| h.start <= cursor);
            if next == count {
                return Ok(Occurrence::Last(count));
            }
            next
        } else {
            match self
                .hits
                .partition_point(|h| h.end <= cursor)
                .checked_sub(1)
            {
                Some(previous) => previous,
                None => return Ok(Occurrence::First(count)),
            }
        };
        let (row, col) = self.hits[index].start;
        doc.jump(row, col);
        // Retain the entire set during rapid, repeated key presses.
        self.position = Some((side, doc.row, doc.col));
        Ok(Occurrence::Moved(index + 1, count))
    }
    /// The side whose cursor the hits were requested for.
    pub fn side(&self) -> Option<usize> {
        self.position.map(|(side, ..)| side)
    }
    pub fn ranges(&self, row: usize) -> &[Range] {
        &self.hits[self.hits.partition_point(|range| range.end.0 < row)..]
    }
    // A client has one highlight slot. When the reader takes it, a pending
    // review request must be scheduled again on return, even at the same cursor.
    fn yield_slot(&mut self) {
        if self.active.take().is_some() {
            self.due = Some(Instant::now());
        }
    }

    fn receive(&mut self, id: u64, result: Result<Vec<Range>>, notice: &mut String) -> bool {
        if self.active != Some(id) {
            return false;
        }
        self.active = None;
        match result {
            Ok(mut hits) => {
                hits.sort_unstable_by_key(|h| h.start);
                hits.dedup_by_key(|h| h.start);
                self.hits = hits;
            }
            Err(e) => *notice = lsp_notice(&e),
        }
        true
    }
}

impl Semantic {
    fn tick_reader(
        &mut self,
        reader: &mut crate::navigation::Expanded,
        doc: &Document,
        side: usize,
        notice: &mut String,
    ) -> bool {
        let mut dirty = reader.syntax.poll();
        let hits = &mut reader.highlights;
        dirty |= hits.track(Some((side, doc.row, doc.col)));
        if self.trust != Some(true) {
            return dirty;
        }
        if hits.ready() {
            let client = match &reader.client {
                ReaderClient::Review => {
                    self.highlights.yield_slot();
                    self.clients[side].as_ref().and_then(|c| c.as_ref().ok())
                }
                ReaderClient::Dedicated(client) => Some(client),
                ReaderClient::Unavailable => None,
            };
            if let Some(client) = client.filter(|c| !c.failed()) {
                self.next += 1;
                hits.active = Some(self.next);
                client.highlight(self.next, doc.row, doc.utf16());
            }
        }
        if let ReaderClient::Dedicated(client) = &reader.client
            && let Some(Reply::Highlights(id, result)) = client.poll()
        {
            dirty |= hits.receive(id, result, notice);
        }
        dirty
    }

    pub fn tick(
        &mut self,
        file: &File,
        r: &Review,
        focus: Focus,
        symbol_order: SymbolOrder,
        modal: &mut Option<Modal>,
        notice: &mut String,
    ) -> (bool, Option<Definition>) {
        self.reaper.reap();
        let mut dirty = false;
        let mut definition = None;
        if let Some(Modal::Peek(peek)) = modal
            && let Some(reader) = &mut peek.expanded
        {
            dirty |= self.tick_reader(reader, &peek.source, peek.side, notice);
        } else if self.trust == Some(true) {
            let side = r.side(focus);
            let doc = &r.docs[side];
            let target =
                matches!(focus, Focus::Old | Focus::New).then_some((side, doc.row, doc.col));
            dirty |= self.highlights.track(target);
            if self.highlights.ready() {
                dirty |= self.highlight(file.side_path(side), doc, side, notice);
            }
        }
        for s in 0..2 {
            while let Some(reply) = self.poll(s) {
                dirty |= match reply {
                    Reply::Highlights(id, result) => {
                        if let Some(Modal::Peek(peek)) = modal
                            && let Some(reader) = &mut peek.expanded
                            && reader.highlights.active == Some(id)
                        {
                            reader.highlights.receive(id, result, notice)
                        } else {
                            self.highlights.receive(id, result, notice)
                        }
                    }
                    Reply::Locations(id, result) => {
                        let Some(action) = waiting_for(modal.as_ref(), id) else {
                            continue;
                        };
                        definition = self.on_locations((id, action), result, s, modal, notice);
                        true
                    }
                    Reply::Hover(id, result) => self.on_hover(id, result, file.side_path(s), modal),
                    Reply::Symbols(id, result) => {
                        on_symbols(id, result, s, symbol_order, modal, notice)
                    }
                };
            }
        }
        (dirty, definition)
    }
    fn poll(&self, s: usize) -> Option<Reply> {
        self.clients[s].as_ref()?.as_ref().ok()?.poll()
    }
    /// Requests highlights at the cursor. A side whose server failed was
    /// already reported and stays quiet until the file closes.
    fn highlight(&mut self, path: &str, doc: &Document, side: usize, notice: &mut String) -> bool {
        match &self.clients[side] {
            Some(Err(_)) => return false,
            Some(Ok(client)) if client.failed() => return false,
            _ => {}
        }
        self.next += 1;
        let id = self.next;
        match self.client(path, doc, side) {
            Ok(client) => {
                client.highlight(id, doc.row, doc.utf16());
                self.highlights.active = Some(id);
                false
            }
            Err(e) => {
                *notice = lsp_notice(&e);
                true
            }
        }
    }
    fn on_locations(
        &mut self,
        (id, action): (u64, Request),
        result: Result<Vec<Location>>,
        s: usize,
        modal: &mut Option<Modal>,
        notice: &mut String,
    ) -> Option<Definition> {
        *modal = None;
        match result {
            Err(e) => *notice = lsp_notice(&e),
            Ok(items) if items.is_empty() => *notice = format!("{} · no results", action.title()),
            Ok(mut items) => match self.workspaces.as_ref().unwrap()[s].prepare() {
                Ok(root) if matches!(action, Request::GotoDefinition) && items.len() == 1 => {
                    return Some(Definition {
                        side: s,
                        root,
                        location: items.pop().unwrap(),
                    });
                }
                Ok(root) => {
                    let mut peek = Peek::new(action, s, items, root);
                    if let Some((wanted, hover)) = &mut self.hover
                        && *wanted == id
                    {
                        peek.hover = std::mem::replace(hover, Hover::Loading);
                    }
                    *modal = Some(Modal::Peek(Box::new(peek)));
                }
                Err(e) => *notice = format!("{}: {e:#}", action.title()),
            },
        }
        None
    }
    fn on_hover(
        &mut self,
        id: u64,
        result: Result<Option<Summary>>,
        path: &str,
        modal: &mut Option<Modal>,
    ) -> bool {
        if self.hover.as_ref().is_none_or(|(wanted, _)| *wanted != id) {
            return false;
        }
        // A failed hover only drops the summary; the definition still shows.
        let hover = Hover::ready(path, result.ok().flatten());
        let waiting = waiting_for(modal.as_ref(), id).is_some();
        match modal {
            Some(Modal::Peek(peek)) => {
                self.hover = None;
                peek.hover = hover;
            }
            _ if waiting => self.hover = Some((id, hover)),
            _ => self.hover = None,
        }
        true
    }
}

fn on_symbols(
    id: u64,
    result: Result<Vec<Symbol>>,
    s: usize,
    order: SymbolOrder,
    modal: &mut Option<Modal>,
    notice: &mut String,
) -> bool {
    if waiting_for(modal.as_ref(), id).is_none() {
        return false;
    }
    *modal = None;
    match result {
        Err(e) => *notice = lsp_notice(&e),
        Ok(symbols) if symbols.is_empty() => *notice = "No classes or functions found".into(),
        Ok(symbols) => *modal = Some(Modal::Pick(Picker::symbols(s, symbols, order))),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Semantic {
        /// An idle client of the current workspace of `side`, chosen for `path`.
        fn serving(&self, side: usize, path: &str) -> Client {
            Client::serving(&self.workspaces.as_ref().unwrap()[side], path)
        }
    }

    /// A semantic state of `repo` that trusts it, but never starts a server.
    fn offline(repo: &Repo) -> Semantic {
        let mut lsp = Lsp::default();
        lsp.configure(&"enabled = false".parse().unwrap()).unwrap();
        let mut state = Semantic {
            trust: Some(true),
            lsp,
            ..Semantic::default()
        };
        state.reset(repo, &Mode::Working);
        state
    }

    /// The client `expand` gives a reader of `path` on `side`, loaded `file`.
    fn reader(
        state: &mut Semantic,
        file: &File,
        side: usize,
        root: &Path,
        path: &Path,
    ) -> ReaderClient {
        let item = Location {
            path: path.into(),
            line: 0,
            column: 3,
            end: None,
        };
        let action = Request::Lookup(Lookup::References);
        let mut peek = Peek::new(action, side, vec![item], root.into());
        let name = path.strip_prefix(root).unwrap_or(path).to_str().unwrap();
        state
            .expand(&mut peek, file, name, &mut String::new())
            .unwrap();
        peek.expanded.unwrap().client
    }

    #[test]
    fn readers_of_replaced_workspaces_are_never_parked() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let repo = Repo::from_root(root.clone());
        for name in ["main.rs", "lib.rs"] {
            std::fs::write(root.join(name), "fn main() {}\n")?;
        }
        let file = File::resolve(&[], "main.rs", None)?;
        let lib = root.join("lib.rs");
        let mut state = offline(&repo);
        let take = |state: &mut Semantic, side| {
            let warm = state.serving(side, "main.rs");
            state.parked[side].push(warm);
            let reader = reader(state, &file, side, &root, &lib);
            assert!(matches!(reader, ReaderClient::Dedicated(_)));
            reader
        };

        // The index changed while the reader was open.
        let reader = take(&mut state, 1);
        state.reset(&repo, &Mode::Working);
        state.release_reader(reader, 1);
        assert_eq!(state.servers(), 0);

        // Only the side that was reset drops its reader.
        let (old, new) = (take(&mut state, 0), take(&mut state, 1));
        state.reset_side(&repo, &Mode::Working, 0);
        state.release_reader(old, 0);
        state.release_reader(new, 1);
        assert_eq!(state.parked.each_ref().map(Vec::len), [0, 1]);

        // Readers return only to the comparison they were opened in.
        let reader = take(&mut state, 1);
        let suspended = state.suspend();
        state.reset(&repo, &Mode::Staged);
        state.release_reader(reader, 1);
        assert_eq!(state.servers(), 0);
        let other = take(&mut state, 1);
        state.resume(suspended);
        state.release_reader(other, 1);
        assert_eq!(state.parked.each_ref().map(Vec::len), [0, 1]);
        Ok(())
    }

    #[test]
    fn resetting_one_side_keeps_the_servers_of_the_other() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = Repo::from_root(tmp.path().into());
        let mut state = offline(&repo);
        for side in 0..2 {
            let active = state.serving(side, "main.rs");
            state.clients[side] = Some(Ok(active));
            let warm = state.serving(side, "main.go");
            state.parked[side].push(warm);
        }
        state.clients[0] = Some(Err("failed".into()));
        assert_eq!(state.servers(), 3);
        let ids = |state: &Semantic| {
            state
                .workspaces
                .as_ref()
                .unwrap()
                .each_ref()
                .map(Workspace::id)
        };
        let before = ids(&state);
        state.highlights.position = Some((1, 0, 0));
        state.highlights.active = Some(3);
        state.reset_side(&repo, &Mode::Working, 1);
        let after = ids(&state);
        assert_eq!(after[0], before[0]);
        assert_ne!(after[1], before[1]);
        assert!(state.clients[0].is_some() && state.clients[1].is_none());
        assert_eq!(state.parked.each_ref().map(Vec::len), [1, 0]);
        assert_eq!(state.servers(), 1);
        // Highlights asked of the dropped side are asked again.
        assert_eq!(state.highlights.side(), None);
        let doc = Document::new(Some("text".into()));
        assert!(state.client("lib.go", &doc, 0).is_err());
        state.close_file();
        assert!(state.client("lib.go", &doc, 0).is_ok());
        state.close_file();
        let suspended = state.suspend();
        assert_eq!((suspended.servers(), state.servers()), (1, 0));
    }

    #[test]
    fn reader_on_an_absolute_loaded_file_uses_the_review_client() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let dependency = root.join("node_modules/dep/index.ts");
        std::fs::create_dir_all(dependency.parent().unwrap())?;
        std::fs::write(&dependency, "export const dep = 1;\n")?;
        // An ignored file opened read-only keeps its absolute path.
        let file = File::resolve(&[], dependency.to_str().unwrap(), Some(1))?;
        let mut state = offline(&Repo::from_root(root.clone()));
        let client = reader(&mut state, &file, 1, &root, &dependency);
        assert!(matches!(client, ReaderClient::Review));
        Ok(())
    }

    #[test]
    fn configuration_never_grants_trust_or_prompts_when_disabled() {
        for trust in [None, Some(true)] {
            let mut lsp = Lsp::default();
            lsp.configure(&"enabled = false".parse().unwrap()).unwrap();
            assert_eq!(Semantic::new(trust, lsp).trust, Some(false));
        }
        assert_eq!(
            Semantic::new(Some(false), Lsp::default()).trust,
            Some(false)
        );
        assert_ne!(Semantic::new(None, Lsp::default()).trust, Some(true));
    }

    #[test]
    fn occurrence_stops_at_the_ends_from_inside_identifier_and_retains_utf16_hits() {
        let mut review = Review::default();
        review.docs[1] = crate::review::Document::new(Some("𐐀foo foo".into()));
        review.docs[1].set(0, 2);
        let mut state = Semantic {
            highlights: Highlights {
                position: Some((1, 0, 2)),
                hits: vec![
                    Range {
                        start: (0, 2),
                        end: (0, 5),
                        write: false,
                    },
                    Range {
                        start: (0, 6),
                        end: (0, 9),
                        write: false,
                    },
                ],
                ..Highlights::default()
            },
            ..Semantic::default()
        };
        // Cursor starts inside the first hit: backward stays, forward stops at the last.
        for (forward, col, result) in [
            (false, 2, Occurrence::First(2)),
            (true, 5, Occurrence::Moved(2, 2)),
            (true, 5, Occurrence::Last(2)),
            (false, 1, Occurrence::Moved(1, 2)),
            (false, 1, Occurrence::First(2)),
        ] {
            let got = state.occurrence(&mut review, Focus::New, forward).unwrap();
            assert_eq!((review.docs[1].col, got), (col, result));
        }
        assert!(state.occurrence(&mut review, Focus::Old, true).is_err());
    }

    #[test]
    fn switching_files_before_the_next_poll_refreshes_the_index_snapshot() -> Result<()> {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let tmp = tempfile::tempdir()?;
        let repo = Repo::from_root(tmp.path().into());
        repo.run(&["init", "-q"])?;
        for name in ["a", "b"] {
            std::fs::write(tmp.path().join(name), "index")?;
        }
        repo.run(&["add", "a", "b"])?;
        for name in ["a", "b"] {
            std::fs::write(tmp.path().join(name), "disk")?;
        }
        let mut app =
            crate::app::App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let old = app.semantic.workspaces.as_ref().unwrap()[0].prepare()?;
        assert_eq!(std::fs::read_to_string(old.join("a"))?, "index");
        std::fs::write(tmp.path().join("dependency"), "staged")?;
        app.repo.run(&["add", "dependency"])?;
        for key in [KeyCode::Char('j'), KeyCode::Enter] {
            app.key(KeyEvent::new(key, KeyModifiers::NONE))?;
        }
        let new = app.semantic.workspaces.as_ref().unwrap()[0].prepare()?;
        assert_eq!(std::fs::read_to_string(new.join("dependency"))?, "staged");
        Ok(())
    }

    #[test]
    fn goto_definition_opens_only_a_live_unique_result_and_records_history() -> Result<()> {
        use crate::app::App;
        use crossterm::event::{KeyCode::*, KeyEvent, KeyModifiers};

        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("caller.rs"), "    target()\n")?;
        std::fs::write(dir.path().join("target.rs"), "first\n𐐀 target\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.key(Enter.into())?;
        app.review.docs[1].set(0, 4);
        app.semantic.trust = Some(true);
        app.semantic.clients[1] = Some(Ok(app.semantic.serving(1, "caller.rs")));
        let target = Location {
            path: dir.path().join("target.rs"),
            line: 1,
            column: 3,
            end: None,
        };
        let answer = |app: &mut App, items| {
            let client = app.semantic.clients[1].as_ref().unwrap().as_ref().unwrap();
            client.answer_definition(items);
            app.tick();
        };

        app.key(Tab.into())?;
        app.key(Char('v').into())?;
        let marked = app.review.selected().unwrap();
        app.key(F(12).into())?;
        app.key(Esc.into())?;
        answer(&mut app, vec![target.clone()]);
        assert!(app.modal.is_none());
        assert_eq!(app.loaded_path(), Some("caller.rs"));

        app.key(F(12).into())?;
        answer(&mut app, vec![]);
        assert!(app.modal.is_none() && app.notice.contains("no results"));
        assert_eq!(app.loaded_path(), Some("caller.rs"));

        app.key(F(11).into())?;
        answer(&mut app, vec![target.clone()]);
        assert!(matches!(app.modal, Some(Modal::Peek(_))));
        app.key(Esc.into())?;
        assert_eq!(app.focus, Focus::Diff);
        assert_eq!(app.review.selected(), Some(marked));
        app.key(Esc.into())?;
        app.key(BackTab.into())?;

        app.key(F(12).into())?;
        answer(&mut app, vec![target.clone()]);
        assert!(app.modal.is_none());
        assert_eq!(app.loaded_path(), Some("target.rs"));
        assert_eq!((app.review.docs[1].row, app.review.docs[1].col), (1, 2));
        app.key(KeyEvent::new(Char('o'), KeyModifiers::CONTROL))?;
        assert_eq!(app.loaded_path(), Some("caller.rs"));
        assert_eq!(app.review.docs[1].col, 4);

        app.key(F(12).into())?;
        let mut first = target.clone();
        first.line = 0;
        answer(&mut app, vec![first, target]);
        assert_eq!(app.loaded_path(), Some("caller.rs"));
        app.key(Down.into())?;
        app.key(Enter.into())?;
        assert!(app.modal.is_none());
        assert_eq!(app.loaded_path(), Some("target.rs"));
        assert_eq!(app.review.docs[1].row, 1);
        Ok(())
    }

    #[test]
    fn reader_on_the_loaded_file_returns_the_highlight_slot_to_the_review() -> Result<()> {
        fn client(state: &Semantic) -> &Client {
            state.clients[1].as_ref().unwrap().as_ref().unwrap()
        }
        let tmp = tempfile::tempdir()?;
        let repo = Repo::from_root(tmp.path().into());
        repo.run(&["init", "-q"])?;
        std::fs::write(tmp.path().join("main.rs"), "fn main() {}\n")?;
        let file = repo.files(&Mode::Working)?.remove(0);
        let mut state = Semantic {
            trust: Some(true),
            ..Semantic::default()
        };
        state.reset(&repo, &Mode::Working);
        state.clients[1] = Some(Ok(Client::idle()));
        let mut review = Review::default();
        review.docs[1] = Document::new(Some("fn main() {}\n".into()));
        let mut notice = String::new();
        let mut tick = |state: &mut Semantic, modal: &mut Option<Modal>| {
            state.tick(
                &file,
                &review,
                Focus::New,
                SymbolOrder::File,
                modal,
                &mut notice,
            );
        };
        let hit = |column| Range {
            start: (0, column),
            end: (0, column + 4),
            write: false,
        };

        // The review asks for highlights at its cursor.
        state.highlights.position = Some((1, 0, 0));
        state.highlights.due = Some(Instant::now());
        let mut modal = None;
        tick(&mut state, &mut modal);
        assert!(state.highlights.active.is_some());

        // Expanding a result in the loaded file takes the client's only highlight slot.
        let item = Location {
            path: tmp.path().join("main.rs"),
            line: 0,
            column: 3,
            end: None,
        };
        let mut peek = Peek::new(
            Request::Lookup(Lookup::References),
            1,
            vec![item],
            tmp.path().into(),
        );
        let position = (1, peek.source.row, peek.source.col);
        peek.expanded = Some(crate::navigation::Expanded {
            syntax: Default::default(),
            brackets: Default::default(),
            highlights: Highlights {
                position: Some(position),
                due: Some(Instant::now()),
                ..Highlights::default()
            },
            client: ReaderClient::Review,
        });
        let mut modal = Some(Modal::Peek(Box::new(peek)));
        tick(&mut state, &mut modal);
        assert!(state.highlights.active.is_none());
        assert!(client(&state).answer_highlights(vec![hit(3)]).is_some());
        tick(&mut state, &mut modal);
        let Some(Modal::Peek(peek)) = &modal else {
            panic!("lookup closed")
        };
        assert_eq!(
            peek.expanded.as_ref().unwrap().highlights.ranges(0).len(),
            1
        );
        assert!(state.highlights.ranges(0).is_empty());

        // Closing the reader asks again at the unchanged review cursor.
        modal = None;
        tick(&mut state, &mut modal);
        let retried = client(&state).answer_highlights(vec![hit(0)]);
        assert!(retried.is_some() && retried == state.highlights.active);
        tick(&mut state, &mut modal);
        assert_eq!(state.highlights.ranges(0).len(), 1);
        Ok(())
    }

    #[test]
    fn interrupted_review_highlights_retry_once_and_discard_late_replies() {
        let mut hits = Highlights {
            position: Some((1, 3, 5)),
            active: Some(9),
            ..Highlights::default()
        };
        hits.yield_slot();
        let mut notice = String::new();
        hits.receive(9, Err(anyhow!("stale")), &mut notice);
        assert!(notice.is_empty());
        hits.track(Some((1, 3, 5)));
        assert!(hits.ready());
        hits.yield_slot();
        assert!(!hits.ready());
    }

    #[test]
    fn late_highlight_cannot_move_the_reader_after_a_cursor_change() {
        let mut hits = Highlights::default();
        let mut doc = Document::new(Some("one two one".into()));
        hits.track(Some((1, 0, 0)));
        hits.active = Some(7);
        doc.set(0, 4);
        hits.track(Some((1, 0, 4)));
        hits.active = Some(8);
        let mut notice = String::new();
        let old = Range {
            start: (0, 8),
            end: (0, 11),
            write: false,
        };
        assert!(!hits.receive(7, Ok(vec![old]), &mut notice));
        assert!(hits.occurrence(&mut doc, 1, true).is_err());
        assert_eq!(doc.col, 4);
        let current = Range {
            start: (0, 4),
            end: (0, 7),
            write: false,
        };
        assert!(hits.receive(8, Ok(vec![current]), &mut notice));
        assert_eq!(
            hits.occurrence(&mut doc, 1, true).unwrap(),
            Occurrence::Last(1)
        );
    }

    #[test]
    fn closed_files_park_warm_clients_for_later_and_outside_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repo = Repo::from_root(root.into());
        let mut lsp = Lsp::default();
        // Every start attempt fails at once: a served file proves reuse.
        lsp.configure(&"enabled = false".parse().unwrap()).unwrap();
        let mut state = Semantic {
            lsp,
            ..Semantic::default()
        };
        state.reset(&repo, &Mode::Working);
        let doc = Document::new(Some("text".into()));
        for path in ["main.rs", "main.go", "main.py"] {
            state.clients[1] = Some(Ok(state.serving(1, path)));
            state.close_file();
        }
        // Only the two most recently used stay warm.
        assert!(state.client("lib.rs", &doc, 1).is_err());
        state.close_file();
        let client = state.client("/outside/lib.go", &doc, 1).unwrap();
        assert_eq!(
            client.queued().as_deref(),
            Some(Path::new("/outside/lib.go"))
        );
        state.close_file();
        let client = state.client("util.py", &doc, 1).unwrap();
        assert_eq!(client.queued().as_deref(), Some(Path::new("util.py")));
        assert!(state.client("util.py", &doc, 0).is_err());
        state.close_file();
        assert_eq!(state.parked.each_ref().map(Vec::len), [0, 2]);

        // Outside the workspace, nothing is started without a warm server.
        state.lsp = Lsp::default();
        let Err(error) = state.client("/outside/lib.rs", &doc, 1) else {
            panic!("started a server outside the workspace")
        };
        assert_eq!(
            error.to_string(),
            "Open a repository file in this language first"
        );
        state.reset(&repo, &Mode::Working);
        assert!(state.parked.iter().all(Vec::is_empty));
    }

    #[test]
    fn suspended_servers_stay_warm_and_replace_the_current_ones_on_resume() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repo = Repo::from_root(root.into());
        let mut lsp = Lsp::default();
        // Every start attempt fails at once: a served file proves reuse.
        lsp.configure(&"enabled = false".parse().unwrap()).unwrap();
        let mut state = Semantic {
            lsp,
            ..Semantic::default()
        };
        state.reset(&repo, &Mode::Working);
        let doc = Document::new(Some("text".into()));
        state.clients[1] = Some(Ok(state.serving(1, "main.rs")));
        let warm = state.serving(0, "main.go");
        state.parked[0].push(warm);
        let suspended = state.suspend();
        assert!(state.workspaces.is_none());
        assert!(state.clients.iter().all(Option::is_none));
        assert!(state.parked.iter().all(Vec::is_empty));

        // Another comparison and its server, all dropped on resume.
        state.reset(&repo, &Mode::Staged);
        state.clients[1] = Some(Ok(state.serving(1, "main.py")));
        state.resume(suspended);
        assert!(state.workspaces.is_some());
        assert!(state.clients.iter().all(Option::is_none));
        assert!(state.client("util.py", &doc, 1).is_err());
        state.close_file();
        assert!(state.client("lib.rs", &doc, 1).is_ok());
        assert!(state.client("lib.go", &doc, 0).is_ok());
    }

    #[test]
    fn quit_prompt_keeps_the_peek_reader_until_switching_to_comments() -> Result<()> {
        use crossterm::event::{KeyCode::*, KeyEvent, KeyModifiers};
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let repo = Repo::from_root(root.into());
        repo.run(&["init", "-q"])?;
        std::fs::write(root.join("a.rs"), "fn a() {}\n")?;
        std::fs::write(root.join("b.rs"), "fn b() {}\n")?;
        let mut app =
            crate::app::App::new(repo, Mode::Working, true, Some(true), Default::default())?;
        app.key(Enter.into())?;
        app.key(Char('a').into())?;
        app.paste("note");
        app.key(Enter.into())?;
        let warm = app.semantic.serving(1, "a.rs");
        app.semantic.parked[1].push(warm);
        let item = Location {
            path: root.join("b.rs"),
            line: 0,
            column: 3,
            end: None,
        };
        let peek = Peek::new(
            Request::Lookup(Lookup::References),
            1,
            vec![item],
            root.into(),
        );
        app.modal = Some(Modal::Peek(Box::new(peek)));
        app.key(Enter.into())?;
        let interrupt = KeyEvent::new(Char('c'), KeyModifiers::CONTROL);
        assert!(!app.key(interrupt)?);
        app.key(Esc.into())?;
        assert!(matches!(&app.modal, Some(Modal::Peek(p)) if p.expanded.is_some()));
        assert!(app.semantic.parked[1].is_empty());
        assert!(!app.key(interrupt)?);
        app.key(Char('C').into())?;
        assert!(matches!(app.modal, Some(Modal::Comments(_))));
        assert_eq!(app.semantic.parked[1].len(), 1);
        Ok(())
    }

    #[test]
    fn reader_takes_warm_servers_and_parks_them_on_release() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().to_path_buf();
        let repo = Repo::from_root(root.clone());
        repo.run(&["init", "-q"])?;
        for name in ["main.rs", "lib.rs"] {
            std::fs::write(root.join(name), "fn main() {}\n")?;
        }
        let file = repo
            .files(&Mode::Working)?
            .into_iter()
            .find(|f| f.side_path(1) == "main.rs")
            .unwrap();
        let outside = tempfile::tempdir()?;
        let other = outside.path().join("other.rs");
        std::fs::write(&other, "fn other() {}\n")?;
        let mut state = Semantic {
            trust: Some(true),
            ..Semantic::default()
        };
        state.reset(&repo, &Mode::Working);
        let mut notice = String::new();
        let mut expand = |state: &mut Semantic, path: &Path| {
            let item = Location {
                path: path.into(),
                line: 0,
                column: 3,
                end: None,
            };
            let action = Request::Lookup(Lookup::References);
            let mut peek = Peek::new(action, 1, vec![item], root.clone());
            let name = path.strip_prefix(&root).unwrap_or(path).to_str().unwrap();
            state.expand(&mut peek, &file, name, &mut notice).unwrap();
            peek.expanded.unwrap().client
        };

        // Outside the workspace, nothing is started without a warm server.
        let ReaderClient::Unavailable = expand(&mut state, &other) else {
            panic!("started a server outside the workspace")
        };
        let warm = state.serving(1, "main.rs");
        state.parked[1].push(warm);
        let reader = expand(&mut state, &root.join("lib.rs"));
        let ReaderClient::Dedicated(client) = &reader else {
            panic!("no warm server")
        };
        assert_eq!(client.queued().as_deref(), Some(Path::new("lib.rs")));
        assert!(state.parked[1].is_empty());
        state.release_reader(reader, 1);
        let reader = expand(&mut state, &other);
        let ReaderClient::Dedicated(client) = &reader else {
            panic!("released server not reused")
        };
        assert_eq!(client.queued().as_deref(), Some(other.as_path()));
        state.release_reader(reader, 1);
        assert_eq!(state.parked.each_ref().map(Vec::len), [0, 1]);
        assert_eq!(notice, "LSP: Open a repository file in this language first");
        Ok(())
    }

    #[test]
    fn reader_of_an_ignored_file_takes_the_warm_server_of_the_language() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let dependency = root.join("node_modules/dep/index.ts");
        std::fs::create_dir_all(dependency.parent().unwrap())?;
        // A project of its own, were it part of the comparison.
        std::fs::write(root.join("node_modules/dep/package.json"), "{}")?;
        std::fs::write(&dependency, "export const dep = 1;\n")?;
        let mut state = offline(&Repo::from_root(root.clone()));
        let warm = state.serving(1, "main.tsx");
        state.parked[1].push(warm);
        let item = Location {
            path: dependency.clone(),
            line: 0,
            column: 0,
            end: None,
        };
        let mut peek = Peek::new(Request::Lookup(Lookup::References), 1, vec![item], root);
        let file = File::resolve(&[], "main.tsx", None)?;
        let name = dependency.to_str().unwrap();
        state.expand(&mut peek, &file, name, &mut String::new())?;
        let ReaderClient::Dedicated(client) = peek.expanded.unwrap().client else {
            panic!("the warm server was not used")
        };
        assert_eq!(client.queued(), Some(dependency));
        Ok(())
    }

    #[test]
    fn failed_start_is_reported_once_until_the_file_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = Semantic {
            trust: Some(true),
            ..Semantic::default()
        };
        state.reset(&Repo::from_root(tmp.path().into()), &Mode::Working);
        let doc = Document::new(Some("text".into()));
        let mut notice = String::new();
        // No language server handles this extension: Client::start fails at once.
        assert!(state.highlight("notes.unknown", &doc, 1, &mut notice));
        assert!(notice.starts_with("LSP: ") && !notice.starts_with("LSP: LSP"));
        notice.clear();
        assert!(!state.highlight("notes.unknown", &doc, 1, &mut notice));
        assert!(notice.is_empty() && state.highlights.active.is_none());
        // Explicit requests still explain the remembered failure.
        assert!(state.client("notes.unknown", &doc, 1).is_err());
        state.close_file();
        assert!(state.highlight("notes.unknown", &doc, 1, &mut notice));
        assert!(notice.starts_with("LSP: "));
    }
}
