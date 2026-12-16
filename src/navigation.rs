use crate::{
    brackets::Brackets,
    config::Action,
    highlight::Syntax,
    lsp::{Client, Location, Lookup, Summary},
    review::Document,
    semantic::Highlights,
};
use std::{
    cell::OnceCell,
    ops::Range,
    path::{Path, PathBuf},
};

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

/// A row of the results list: a file heading, then each of its locations.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ResultRow {
    File(usize),
    Item(usize),
}

pub struct Peek {
    pub action: Request,
    pub hover: Hover,
    pub side: usize,
    pub items: Vec<Location>,
    /// Item ranges that share a file, in list order.
    pub groups: Vec<Range<usize>>,
    /// Per group, its locations' source lines, read when the group is first shown.
    lines: Vec<OnceCell<GroupLines>>,
    pub index: usize,
    pub source: Document,
    /// Colours of `source`; the expanded reader takes them over.
    pub syntax: Syntax,
    pub root: PathBuf,
    pub expanded: Option<Expanded>,
}

/// One file's location lines. Locations sharing a line share its text, so a
/// group never holds more than its file.
struct GroupLines {
    lines: Vec<String>,
    /// Per location: its entry in `lines` and the symbol's byte range there.
    items: Vec<Option<(usize, Range<usize>)>>,
}

/// Byte range of the symbol at `item` in `line`: the reported range, else the
/// identifier starting there.
fn symbol_bytes(line: &str, item: &Location) -> Range<usize> {
    let byte = |column: usize| {
        let mut units = 0;
        line.char_indices()
            .find(|(_, c)| {
                let reached = units >= column;
                units += c.len_utf16();
                reached
            })
            .map_or(line.len(), |(n, _)| n)
    };
    let start = byte(item.column);
    let end = match item.end {
        Some((line_end, column)) if line_end == item.line => byte(column),
        Some((line_end, _)) if line_end > item.line => line.len(),
        _ => line[start..]
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .map_or(line.len(), |n| start + n),
    };
    start..end.max(start)
}

/// Only text a reader could show: regular files within the size limit.
fn read_source(path: &Path) -> Option<String> {
    path.metadata()
        .ok()
        .filter(|m| m.is_file() && m.len() <= crate::git::MAX_BYTES)
        .and_then(|_| std::fs::read_to_string(path).ok())
}

impl Peek {
    /// `root` is canonical (see `Workspace::prepare`), like the paths servers return.
    pub fn new(action: Request, side: usize, items: Vec<Location>, root: PathBuf) -> Self {
        // Both backends return locations sorted by path, line and column.
        let mut groups = Vec::new();
        let mut start = 0;
        for chunk in items.chunk_by(|a, b| a.path == b.path) {
            groups.push(start..start + chunk.len());
            start += chunk.len();
        }
        let mut peek = Self {
            action,
            hover: Hover::Unavailable,
            side,
            items,
            lines: groups.iter().map(|_| OnceCell::new()).collect(),
            groups,
            index: 0,
            source: Document::default(),
            syntax: Syntax::default(),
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
            let text: Option<std::sync::Arc<str>> = read_source(&item.path).map(Into::into);
            self.syntax = match &text {
                Some(text) => Syntax::start(&item.path.to_string_lossy(), text.clone()),
                None => Syntax::default(),
            };
            self.source = Document::new(text);
        }
        self.index = index;
        self.source.jump(item.line, item.column);
    }
    /// The group holding item `index`.
    pub fn group_of(&self, index: usize) -> usize {
        self.groups.partition_point(|g| g.end <= index)
    }
    /// Results list rows, each file heading followed by its locations.
    pub fn rows(&self) -> impl Iterator<Item = ResultRow> + '_ {
        self.groups.iter().enumerate().flat_map(|(g, items)| {
            std::iter::once(ResultRow::File(g)).chain(items.clone().map(ResultRow::Item))
        })
    }
    pub fn row_count(&self) -> usize {
        self.items.len() + self.groups.len()
    }
    /// The list row of item `index`, below its own and earlier file headings.
    pub fn row_of(&self, index: usize) -> usize {
        index + self.group_of(index) + 1
    }
    /// The source line of item `index` and its symbol's byte range. Reads the
    /// file once, and only when shown: a project-wide reference list never
    /// loads every file up front.
    pub fn reference(&self, index: usize) -> Option<(&str, Range<usize>)> {
        let g = self.group_of(index);
        let range = self.groups[g].clone();
        let cache = self.lines[g].get_or_init(|| {
            let text = read_source(&self.items[range.start].path);
            let all: Vec<&str> = text
                .as_deref()
                .map_or_else(Vec::new, |t| t.lines().collect());
            let mut lines: Vec<String> = Vec::new();
            let mut last = None;
            // Sorted by line, so repeated lines are adjacent.
            let items = self.items[range.clone()]
                .iter()
                .map(|item| {
                    let line = *all.get(item.line)?;
                    if last != Some(item.line) {
                        lines.push(line.to_owned());
                        last = Some(item.line);
                    }
                    Some((lines.len() - 1, symbol_bytes(line, item)))
                })
                .collect();
            GroupLines { lines, items }
        });
        let (slot, symbol) = cache.items[index - range.start].clone()?;
        Some((&cache.lines[slot], symbol))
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
    fn reference_lines_are_shared_and_symbols_use_reported_ranges() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("min.js");
        // One long line with many references, as in minified code.
        let line = "$store.get$value();".repeat(2000);
        std::fs::write(&path, format!("{line}\nlet get$value = 1;\n")).unwrap();
        let at = |line, column, end| Location {
            path: path.clone(),
            line,
            column,
            end,
        };
        let mut items: Vec<_> = (0..1000).map(|n| at(0, n * 19, None)).collect();
        items.push(at(0, 7, Some((0, 16))));
        items.push(at(1, 4, Some((1, 13))));
        items.sort();
        let p = Peek::new(
            Request::Lookup(Lookup::References),
            1,
            items,
            dir.path().into(),
        );
        let symbol = |i: usize| {
            let (line, range) = p.reference(i).unwrap();
            &line[range]
        };
        // Without a reported end, `$` counts as part of an identifier.
        assert_eq!(symbol(0), "$store");
        let ranged = p.items.iter().position(|l| l.end == Some((0, 16))).unwrap();
        assert_eq!(symbol(ranged), "get$value");
        assert_eq!(symbol(p.items.len() - 1), "get$value");
        let cache = p.lines[0].get().unwrap();
        assert_eq!(cache.lines.len(), 2, "each distinct line is stored once");
    }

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
