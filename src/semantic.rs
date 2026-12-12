use crate::{
    app::{Choice, Modal, Picker},
    git::{File, Mode, Repo},
    lsp::{Client, Range, Reply},
    navigation::{Action, Peek},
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
    }
    fn client(&mut self, file: &File, r: &Review, s: usize) -> Result<&Client> {
        let doc = &r.docs[s];
        ensure!(doc.present, "No source on this side");
        if self.clients[s].is_none() {
            let workspace = self.workspaces.as_ref().unwrap()[s].clone();
            let path = if s == 0 { &file.old_path } else { &file.path };
            self.clients[s] = Some(Client::start(workspace, path, doc.text.clone())?);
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
            Action::Lookup(kind) => client.lookup(id, kind, doc.row, doc.utf16()),
        }
        Ok(id)
    }
    pub fn occurrence(
        &mut self,
        r: &mut Review,
        focus: Focus,
        forward: bool,
    ) -> Result<(usize, usize)> {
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
        let index = if forward {
            self.hits.partition_point(|h| h.start <= cursor) % count
        } else {
            (self.hits.partition_point(|h| h.end <= cursor) + count - 1) % count
        };
        let (row, col) = self.hits[index].start;
        doc.jump(row, col);
        // Retain the entire set during rapid, repeated key presses.
        self.position = Some((side, doc.row, doc.col));
        r.sync(side);
        Ok((index + 1, count))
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
                                    *modal = Some(Modal::Peek(Box::new(Peek::new(
                                        action, s, items, root,
                                    ))))
                                }
                                Err(e) => *notice = format!("Preview: {e:#}"),
                            },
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
        for (forward, col) in [(false, 5), (true, 1), (true, 5), (false, 1)] {
            state.occurrence(&mut review, Focus::New, forward).unwrap();
            assert_eq!(review.docs[1].col, col);
        }
        assert!(state.occurrence(&mut review, Focus::Old, true).is_err());
    }
}
