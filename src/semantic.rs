use crate::{
    app::{Choice, Modal, Picker},
    git::{File, Mode, Repo},
    lsp::{Client, Lookup, Range, Reply, Summary},
    navigation::{Action, Hover, Peek},
    review::{Focus, Review},
    workspace::Workspace,
};
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Semantic {
    pub trust: Option<bool>,
    workspaces: Option<[Workspace; 2]>,
    clients: [Option<Client>; 2],
    next: u64,
    position: Option<(usize, usize, usize)>,
    due: Option<Instant>,
    active: Option<u64>,
    hits: Vec<Range>,
    /// The definition request whose hover is wanted, and a hover that beat its locations.
    hover: Option<(u64, Option<Option<Summary>>)>,
}

/// Result of occurrence navigation: the new 1-based position, or the end that stopped it.
#[derive(Debug, PartialEq, Eq)]
pub enum Occurrence {
    Moved(usize, usize),
    First(usize),
    Last(usize),
}

fn side_path(file: &File, side: usize) -> &str {
    if side == 0 {
        &file.old_path
    } else {
        &file.path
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
    fn client(&mut self, file: &File, r: &Review, s: usize) -> Result<&Client> {
        let doc = &r.docs[s];
        ensure!(doc.present, "No source on this side");
        if self.clients[s].is_none() {
            let workspace = self.workspaces.as_ref().unwrap()[s].clone();
            self.clients[s] = Some(Client::start(
                workspace,
                side_path(file, s),
                doc.text.clone(),
            )?);
        }
        Ok(self.clients[s].as_ref().unwrap())
    }
    pub fn request(
        &mut self,
        file: &File,
        r: &Review,
        focus: Focus,
        action: Action,
    ) -> Result<u64> {
        self.next += 1;
        let id = self.next;
        let s = r.side(focus);
        let client = self.client(file, r, s)?;
        let doc = &r.docs[s];
        match action {
            Action::Symbols => client.symbols(id),
            Action::Lookup(kind) => {
                client.lookup(id, kind, doc.row, doc.utf16());
                if kind == Lookup::Definition {
                    // Runs alongside the definition lookup in its own request slot.
                    client.hover(id, doc.row, doc.utf16());
                }
            }
        }
        self.hover = matches!(action, Action::Lookup(Lookup::Definition)).then_some((id, None));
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
            self.next += 1;
            let id = self.next;
            match self.client(file, r, side) {
                Ok(client) => {
                    client.highlight(id, doc.row, doc.utf16());
                    self.active = Some(id);
                }
                Err(e) => {
                    *notice = format!("LSP: {e:#}");
                    dirty = true;
                }
            }
        }
        for (s, client) in self.clients.iter().enumerate() {
            let Some(client) = client else { continue };
            while let Some(reply) = client.poll() {
                match reply {
                    Reply::Highlights(id, result) if self.active == Some(id) => {
                        self.active = None;
                        match result {
                            Ok(mut hits) => {
                                hits.sort_unstable_by_key(|h| h.start);
                                hits.dedup_by_key(|h| h.start);
                                self.hits = hits;
                            }
                            Err(e) => *notice = format!("LSP: {e:#}"),
                        }
                    }
                    Reply::Locations(id, result) if matches!(modal,Some(Modal::Waiting(request,_)) if *request==id) =>
                    {
                        let Some(Modal::Waiting(_, action)) = modal.take() else {
                            unreachable!()
                        };
                        match result {
                            Err(e) => *notice = format!("LSP: {e:#}"),
                            Ok(items) if items.is_empty() => {
                                *notice = format!("{} · no results", action.title())
                            }
                            Ok(items) => match self.workspaces.as_ref().unwrap()[s].prepare() {
                                Ok(root) => {
                                    let mut peek = Peek::new(action, s, items, root);
                                    if let Some((wanted, early)) = &mut self.hover
                                        && *wanted == id
                                    {
                                        peek.hover = match early.take() {
                                            None => Hover::Loading,
                                            Some(summary) => {
                                                Hover::ready(side_path(file, s), summary)
                                            }
                                        };
                                    }
                                    *modal = Some(Modal::Peek(Box::new(peek)))
                                }
                                Err(e) => *notice = format!("Preview: {e:#}"),
                            },
                        }
                    }
                    Reply::Hover(id, result) if self.hover.as_ref().is_some_and(|h| h.0 == id) => {
                        // A failed hover only drops the summary; the definition still shows.
                        let summary = result.ok().flatten();
                        match modal {
                            Some(Modal::Peek(peek)) => {
                                self.hover = None;
                                peek.hover = Hover::ready(side_path(file, s), summary);
                            }
                            Some(Modal::Waiting(request, _)) if *request == id => {
                                self.hover = Some((id, Some(summary)));
                            }
                            _ => self.hover = None,
                        }
                    }
                    Reply::Symbols(id, result) if matches!(modal,Some(Modal::Waiting(request,_)) if *request==id) =>
                    {
                        *modal = None;
                        match result {
                            Err(e) => *notice = format!("LSP: {e:#}"),
                            Ok(symbols) if symbols.is_empty() => {
                                *notice = "No classes or functions found".into()
                            }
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
                                            format!(
                                                " {:>5}  {:<11} {}",
                                                sym.line + 1,
                                                sym.kind,
                                                sym.name
                                            ),
                                            Choice::Jump(s, sym.line, sym.column),
                                        )
                                    })
                                    .collect();
                                *modal = Some(Modal::Pick(Picker::new(title, choices)));
                            }
                        }
                    }
                    _ => continue,
                }
                dirty = true;
            }
        }
        dirty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn occurrence_wraps_from_inside_identifier_and_retains_utf16_hits() {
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
}
