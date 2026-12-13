use crate::{
    brackets::Brackets,
    config::Action,
    highlight::Syntax,
    lsp::{Client, Location, Lookup, Summary},
    review::Document,
    semantic::Highlights,
};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub enum Request {
    Symbols,
    Lookup(Lookup),
}
impl Request {
    pub fn title(self) -> &'static str {
        match self {
            Self::Symbols => "Symbols",
            Self::Lookup(Lookup::Definition) => "Peek definition",
            Self::Lookup(Lookup::References) => "All references",
        }
    }
}

/// Hover text for the symbol under the cursor, shown above a peeked definition.
pub enum Hover {
    Loading,
    /// The summary and syntax colors for each line of its `code`.
    Ready(Summary, Vec<Vec<crate::highlight::Token>>),
    Unavailable,
}
impl Hover {
    /// Colors the signature with the grammar of the file the cursor is in.
    pub fn ready(path: &str, summary: Option<Summary>) -> Self {
        match summary {
            Some(summary) => {
                let colors = crate::highlight::snippet(path, &summary.code);
                Self::Ready(summary, colors)
            }
            None => Self::Unavailable,
        }
    }
}

pub enum ReaderClient {
    Review,
    Dedicated(Client),
    Unavailable,
}

pub struct Expanded {
    pub syntax: Syntax,
    pub brackets: Brackets,
    pub highlights: Highlights,
    pub page: std::cell::Cell<isize>,
    pub client: ReaderClient,
}

pub struct Peek {
    pub action: Request,
    pub hover: Hover,
    pub side: usize,
    pub items: Vec<Location>,
    pub file_count: usize,
    pub index: usize,
    pub source: Document,
    pub root: PathBuf,
    pub expanded: Option<Expanded>,
}
impl Peek {
    /// `root` is canonical (see `Workspace::prepare`), like the paths servers return.
    pub fn new(action: Request, side: usize, items: Vec<Location>, root: PathBuf) -> Self {
        // Both backends return locations sorted by path, line and column.
        let file_count = items.chunk_by(|a, b| a.path == b.path).count();
        let mut peek = Self {
            action,
            hover: Hover::Unavailable,
            side,
            items,
            file_count,
            index: 0,
            source: Document::default(),
            root,
            expanded: None,
        };
        peek.select(0);
        peek
    }
    pub fn relative<'a>(&self, path: &'a Path) -> &'a Path {
        path.strip_prefix(&self.root).unwrap_or(path)
    }
    pub fn select(&mut self, index: usize) {
        let index = index.min(self.items.len() - 1);
        let item = &self.items[index];
        if !self.source.present || item.path != self.items[self.index].path {
            // Read only the selected target, never eagerly load a project's references.
            let text = item
                .path
                .metadata()
                .ok()
                .filter(|m| m.is_file() && m.len() <= crate::git::MAX_BYTES)
                .and_then(|_| std::fs::read_to_string(&item.path).ok());
            self.source = Document::new(text.map(Into::into));
        }
        self.index = index;
        self.source.jump(item.line, item.column);
    }
}

pub fn vertical_step(action: Action, page: isize, half: isize) -> isize {
    match action {
        Action::Up => -1,
        Action::Down => 1,
        Action::HalfPageUp => -half,
        Action::HalfPageDown => half,
        Action::PageUp => -page,
        Action::PageDown => page,
        Action::FirstLine => isize::MIN,
        Action::LastLine => isize::MAX,
        _ => 0,
    }
}

pub fn move_cursor(doc: &mut Document, action: Action, page: isize) -> bool {
    match action {
        Action::Left => doc.set(doc.row, doc.col.saturating_sub(1)),
        Action::Right => doc.set(doc.row, doc.col + 1),
        Action::LineStart => doc.set(doc.row, 0),
        Action::LineEnd => doc.set(doc.row, usize::MAX),
        Action::NextWord | Action::PrevWord => doc.word(action == Action::NextWord),
        _ => {
            let step = vertical_step(action, page, (page / 2).max(1));
            if step == 0 {
                return false;
            }
            doc.set(doc.row.saturating_add_signed(step), doc.col);
        }
    }
    true
}

pub fn match_bracket(doc: &mut Document, brackets: &Brackets) -> anyhow::Result<()> {
    let at = (doc.row, doc.col);
    let (row, col) = brackets
        .partner(at)
        .or_else(|| brackets.enclosing(at, false).map(|pair| pair.close))
        .ok_or_else(|| anyhow::anyhow!("No enclosing bracket"))?;
    doc.set(row, col);
    Ok(())
}

// Search the two slices on either side of the cursor in travel order, wrapping
// once. Same-line multiple matches and multibyte text use character columns.
pub fn find(doc: &mut Document, query: &str, forward: bool, include_cursor: bool) -> bool {
    if query.is_empty() || doc.len() == 0 {
        return false;
    }
    let line = doc.cursor_line();
    let offset = line
        .char_indices()
        .nth(doc.col)
        .map_or(line.len(), |(n, _)| n);
    let mut found = None;
    for step in 0..=doc.len() {
        let row = if forward {
            (doc.row + step) % doc.len()
        } else {
            (doc.row + doc.len() - step) % doc.len()
        };
        let text = doc.line(row);
        let at = if forward {
            let start = if step == 0 && !include_cursor {
                offset + line[offset..].chars().next().map_or(0, char::len_utf8)
            } else if step == 0 {
                offset
            } else {
                0
            };
            text[start..].find(query).map(|n| start + n)
        } else {
            text.match_indices(query)
                .take_while(|(n, _)| step > 0 || *n < offset)
                .last()
                .map(|(n, _)| n)
        };
        if let Some(n) = at {
            found = Some((row, text[..n].chars().count()));
            break;
        }
    }
    if let Some((row, col)) = found {
        doc.set(row, col);
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unicode_search_wraps_in_both_directions() {
        let mut d = Document::new(Some("𐐀ab ab\nno\nab".into()));
        for (forward, row, col) in [
            (true, 0, 1),
            (true, 0, 4),
            (true, 2, 0),
            (true, 0, 1),
            (false, 2, 0),
        ] {
            assert!(find(&mut d, "ab", forward, false));
            assert_eq!((d.row, d.col), (row, col));
        }
        assert!(!find(&mut d, "missing", true, false));
        assert_eq!((d.row, d.col), (2, 0));
    }
}
