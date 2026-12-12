use crate::{
    app::{Choice, Modal, Picker},
    git::{File, Mode, Repo},
    lsp::{Client, Location, Lookup, Range, Reaper, Reply, Summary, Symbol},
    navigation::{Hover, Peek, Request},
    review::{Document, Focus, Review},
    workspace::Workspace,
};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Default)]
pub struct Semantic {
    pub trust: Option<bool>,
    workspaces: Option<[Workspace; 2]>,
    /// Per side: not started, running, or why it failed to start. A failure is
    /// kept until the file closes, so it is neither retried nor re-reported.
    clients: [Option<Result<Client, String>>; 2],
    /// Workers of closed clients; joined when finished, the rest when this drops.
    reaper: Arc<Reaper>,
    next: u64,
    position: Option<(usize, usize, usize)>,
    due: Option<Instant>,
    active: Option<u64>,
    hits: Vec<Range>,
    /// The definition request whose hover is wanted; Loading until the hover arrives.
    hover: Option<(u64, Hover)>,
}

/// Result of occurrence navigation: the new 1-based position, or the end that stopped it.
#[derive(Debug, PartialEq, Eq)]
pub enum Occurrence {
    Moved(usize, usize),
    First(usize),
    Last(usize),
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
    pub fn new(trust: Option<bool>) -> Self {
        Self {
            trust,
            ..Self::default()
        }
    }
    pub fn reset(&mut self, repo: &Repo, mode: &Mode) {
        self.close_file();
        self.workspaces = Some(Workspace::pair(repo, mode));
    }
    pub fn close_file(&mut self) {
        self.clients = [None, None];
        self.position = None;
        self.active = None;
        self.due = None;
        self.hits.clear();
        self.hover = None;
    }
    fn client(&mut self, path: &str, doc: &Document, s: usize) -> Result<&Client> {
        ensure!(doc.present, "No source on this side");
        let workspace = &self.workspaces.as_ref().unwrap()[s];
        let reaper = &self.reaper;
        self.clients[s]
            .get_or_insert_with(|| {
                Client::start(workspace.clone(), path, doc.text.clone(), reaper)
                    .map_err(|e| format!("{e:#}"))
            })
            .as_ref()
            .map_err(|reason| anyhow!("{reason}"))
    }
    pub fn request(
        &mut self,
        file: &File,
        r: &Review,
        focus: Focus,
        action: Request,
    ) -> Result<u64> {
        self.next += 1;
        let id = self.next;
        let s = r.side(focus);
        let doc = &r.docs[s];
        let client = self.client(file.side_path(s), doc, s).context("LSP")?;
        match action {
            Request::Symbols => client.symbols(id),
            Request::Lookup(kind) => {
                client.lookup(id, kind, doc.row, doc.utf16());
                if kind == Lookup::Definition {
                    // Runs alongside the definition lookup in its own request slot.
                    client.hover(id, doc.row, doc.utf16());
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
        let side = r.side(focus);
        let doc = &mut r.docs[side];
        ensure!(
            matches!(focus, Focus::Old | Focus::New)
                && self.position == Some((side, doc.row, doc.col))
                && !self.hits.is_empty(),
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
        r.sync(side);
        Ok(Occurrence::Moved(index + 1, count))
    }
    pub fn ranges(&self, row: usize) -> &[Range] {
        &self.hits[self.hits.partition_point(|range| range.end.0 < row)..]
    }
    pub fn tick(
        &mut self,
        file: &File,
        r: &Review,
        focus: Focus,
        modal: &mut Option<Modal>,
        notice: &mut String,
    ) -> bool {
        if self.trust != Some(true) {
            return false;
        }
        self.reaper.reap();
        let side = r.side(focus);
        let doc = &r.docs[side];
        let target = matches!(focus, Focus::Old | Focus::New).then_some((side, doc.row, doc.col));
        let mut dirty = false;
        if self.position != target {
            self.position = target;
            self.active = None;
            self.hits.clear();
            self.due = target.map(|_| Instant::now() + Duration::from_millis(120));
            dirty = true;
        }
        if self.due.is_some_and(|t| Instant::now() >= t) {
            self.due = None;
            dirty |= self.highlight(file.side_path(side), doc, side, notice);
        }
        for s in 0..2 {
            while let Some(reply) = self.poll(s) {
                dirty |= match reply {
                    Reply::Highlights(id, result) => self.on_highlights(id, result, notice),
                    Reply::Locations(id, result) => self.on_locations(id, result, s, modal, notice),
                    Reply::Hover(id, result) => self.on_hover(id, result, file.side_path(s), modal),
                    Reply::Symbols(id, result) => on_symbols(id, result, s, modal, notice),
                };
            }
        }
        dirty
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
                self.active = Some(id);
                false
            }
            Err(e) => {
                *notice = lsp_notice(&e);
                true
            }
        }
    }
    fn on_highlights(&mut self, id: u64, result: Result<Vec<Range>>, notice: &mut String) -> bool {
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
    fn on_locations(
        &mut self,
        id: u64,
        result: Result<Vec<Location>>,
        s: usize,
        modal: &mut Option<Modal>,
        notice: &mut String,
    ) -> bool {
        let Some(action) = waiting_for(modal.as_ref(), id) else {
            return false;
        };
        *modal = None;
        match result {
            Err(e) => *notice = lsp_notice(&e),
            Ok(items) if items.is_empty() => *notice = format!("{} · no results", action.title()),
            Ok(items) => match self.workspaces.as_ref().unwrap()[s].prepare() {
                Ok(root) => {
                    let mut peek = Peek::new(action, s, items, root);
                    if let Some((wanted, hover)) = &mut self.hover
                        && *wanted == id
                    {
                        peek.hover = std::mem::replace(hover, Hover::Loading);
                    }
                    *modal = Some(Modal::Peek(Box::new(peek)));
                }
                Err(e) => *notice = format!("Preview: {e:#}"),
            },
        }
        true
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
        Ok(symbols) => {
            let title = if s == 0 {
                "Previous · Symbols"
            } else {
                "Current · Symbols"
            };
            let choices = symbols
                .into_iter()
                .map(|sym| {
                    (
                        format!(" {:>5}  {:<11} {}", sym.line + 1, sym.kind, sym.name),
                        Choice::Jump(s, sym.line, sym.column),
                    )
                })
                .collect();
            *modal = Some(Modal::Pick(Picker::new(title, choices)));
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn occurrence_stops_at_the_ends_from_inside_identifier_and_retains_utf16_hits() {
        let mut review = Review::default();
        review.docs[1] = crate::review::Document::new(Some("𐐀foo foo".into()));
        review.docs[1].set(0, 2);
        let mut state = Semantic {
            position: Some((1, 0, 2)),
            hits: vec![
                Range {
                    start: (0, 2),
                    end: (0, 5),
                },
                Range {
                    start: (0, 6),
                    end: (0, 9),
                },
            ],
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
    fn failed_start_is_reported_once_until_the_file_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut state = Semantic::new(Some(true));
        state.reset(&Repo::from_root(tmp.path().into()), &Mode::Working);
        let doc = Document::new(Some("text".into()));
        let mut notice = String::new();
        // No language server handles this extension: Client::start fails at once.
        assert!(state.highlight("notes.unknown", &doc, 1, &mut notice));
        assert!(notice.starts_with("LSP: ") && !notice.starts_with("LSP: LSP"));
        notice.clear();
        assert!(!state.highlight("notes.unknown", &doc, 1, &mut notice));
        assert!(notice.is_empty() && state.active.is_none());
        // Explicit requests still explain the remembered failure.
        assert!(state.client("notes.unknown", &doc, 1).is_err());
        state.close_file();
        assert!(state.highlight("notes.unknown", &doc, 1, &mut notice));
        assert!(notice.starts_with("LSP: "));
    }
}
