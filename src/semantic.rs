use crate::{
    app::{Choice, Modal, Picker},
    git::{File, Mode, Repo},
    lsp::{Client, Range, Reply},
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
    pub fn symbols(&mut self, file: &File, r: &Review, focus: Focus) -> Result<u64> {
        self.next += 1;
        let id = self.next;
        self.client(file, r, r.side(focus))?.symbols(id);
        Ok(id)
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
                                self.hits = hits;
                            }
                            Err(e) => *notice = format!("LSP: {e:#}"),
                        }
                    }
                    Reply::Symbols(id, result) if matches!(modal,Some(Modal::Waiting(request)) if *request==id) =>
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
