use crate::{
    brackets::Brackets,
    config::Action,
    highlight::Syntax,
    lsp::{Client, Location, Lookup, Summary},
    review::Document,
    semantic::Highlights,
};
use std::{
    cell::RefCell,
    collections::VecDeque,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::SystemTime,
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
    /// Recently shown files other than the selected one, least recent first.
    snapshots: RefCell<VecDeque<Rc<Snapshot>>>,
    /// The selected file: the preview, the reader and its list rows all show it.
    current: Option<Rc<Snapshot>>,
    /// Bytes of text `snapshots` may keep.
    budget: usize,
    pub index: usize,
    pub source: Document,
    /// Colours of `source`; the expanded reader takes them over.
    pub syntax: Syntax,
    pub root: PathBuf,
    pub expanded: Option<Expanded>,
}

/// Text kept for files that aren't selected, across all of them.
const SNAPSHOT_BUDGET: usize = 64 << 20;

type Stamp = (SystemTime, u64);

/// One read of a result file. Every view of the file comes from it, so the
/// list and the preview can't disagree.
#[derive(Default)]
struct Snapshot {
    group: usize,
    stamp: Option<Stamp>,
    text: Option<Arc<str>>,
    /// Per location in the group: its line's and its symbol's byte ranges.
    items: Vec<Option<(Range<usize>, Range<usize>)>>,
}

/// A location's source line and its symbol's byte range within that line.
pub struct Reference {
    snapshot: Rc<Snapshot>,
    line: Range<usize>,
    symbol: Range<usize>,
}

impl Reference {
    pub fn line(&self) -> &str {
        &self.snapshot.text.as_deref().unwrap_or_default()[self.line.clone()]
    }
    pub fn symbol(&self) -> Range<usize> {
        self.symbol.clone()
    }
}

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = path.metadata().ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Only text a reader could show: regular files within the size limit.
fn read_source(path: &Path) -> Option<String> {
    path.metadata()
        .ok()
        .filter(|m| m.is_file() && m.len() <= crate::git::MAX_BYTES)
        .and_then(|_| std::fs::read_to_string(path).ok())
}

/// Byte ranges of the symbols of `items`, all on `line` (row `row`), sorted
/// by column: the reported range, else the identifier starting there. Each
/// line is walked once, however many locations it holds.
fn symbols(line: &str, row: usize, items: &[Location]) -> Vec<Range<usize>> {
    let end_column = |item: &Location| item.end.filter(|e| e.0 == row).map(|e| e.1);
    let mut wanted: Vec<usize> = items
        .iter()
        .flat_map(|item| [Some(item.column), end_column(item)])
        .flatten()
        .collect();
    wanted.sort_unstable();
    wanted.dedup();
    let mut offsets = Vec::with_capacity(wanted.len());
    let (mut chars, mut units) = (line.char_indices().peekable(), 0);
    for &column in &wanted {
        while let Some(&(_, c)) = chars.peek()
            && units < column
        {
            units += c.len_utf16();
            chars.next();
        }
        offsets.push(chars.peek().map_or(line.len(), |&(n, _)| n));
    }
    let byte = |column| offsets[wanted.binary_search(&column).unwrap()];
    items
        .iter()
        .map(|item| {
            let start = byte(item.column);
            let end = match (end_column(item), item.end) {
                (Some(column), _) => byte(column),
                (None, Some((line_end, _))) if line_end > row => line.len(),
                _ => line[start..]
                    .find(|c: char| !(crate::text::is_ident(c) || c == '$'))
                    .map_or(line.len(), |n| start + n),
            };
            start..end.max(start)
        })
        .collect()
}

impl Snapshot {
    fn load(group: usize, items: &[Location]) -> Self {
        let path = &items[0].path;
        // Stamp first: a write during the read shows up as a change next time.
        let stamp = stamp(path);
        let Some(text) = read_source(path) else {
            return Self {
                group,
                stamp,
                ..Self::default()
            };
        };
        let mut found = Vec::with_capacity(items.len());
        let mut lines = text.split_inclusive('\n').enumerate();
        let mut offset = 0;
        // Locations are sorted by line, then column: one walk serves them all.
        for same_line in items.chunk_by(|a, b| a.line == b.line) {
            let row = same_line[0].line;
            let line = loop {
                match lines.next() {
                    Some((n, line)) if n == row => break Some(line),
                    Some((_, line)) => offset += line.len(),
                    None => break None,
                }
            };
            let Some(line) = line else {
                found.extend(same_line.iter().map(|_| None));
                continue;
            };
            let start = offset;
            offset += line.len();
            let line = line.trim_end_matches('\n').trim_end_matches('\r');
            let range = start..start + line.len();
            found.extend(
                symbols(line, row, same_line)
                    .into_iter()
                    .map(|symbol| Some((range.clone(), symbol))),
            );
        }
        Self {
            group,
            stamp,
            text: Some(text.into()),
            items: found,
        }
    }

    fn size(&self) -> usize {
        self.text.as_ref().map_or(0, |t| t.len())
    }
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
            groups,
            snapshots: RefCell::default(),
            current: None,
            budget: SNAPSHOT_BUDGET,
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
        let group = self.group_of(index);
        if self.current.as_ref().is_none_or(|c| c.group != group) {
            // Moving to another file rereads it if it changed since it was shown.
            let snapshot = self.snapshot(group, true);
            let text = snapshot.text.clone();
            if let Some(previous) = self.current.replace(snapshot) {
                self.park(previous);
            }
            self.syntax = match &text {
                Some(text) => {
                    Syntax::start(&self.items[index].path.to_string_lossy(), text.clone())
                }
                None => Syntax::default(),
            };
            self.source = Document::new(text);
        }
        self.index = index;
        let item = &self.items[index];
        self.source.jump(item.line, item.column);
    }
    /// The snapshot of `group`: the cached one, unless `fresh` finds its file changed.
    fn snapshot(&self, group: usize, fresh: bool) -> Rc<Snapshot> {
        let items = &self.items[self.groups[group].clone()];
        let mut cache = self.snapshots.borrow_mut();
        if let Some(i) = cache.iter().position(|s| s.group == group) {
            let cached = cache.remove(i).unwrap();
            if !fresh || cached.stamp == stamp(&items[0].path) {
                cache.push_back(Rc::clone(&cached));
                return cached;
            }
        }
        Rc::new(Snapshot::load(group, items))
    }
    /// Keeps a snapshot for later, within the byte budget.
    fn park(&self, snapshot: Rc<Snapshot>) {
        let mut cache = self.snapshots.borrow_mut();
        if cache.back().is_some_and(|s| Rc::ptr_eq(s, &snapshot)) {
            return;
        }
        cache.retain(|s| s.group != snapshot.group);
        cache.push_back(snapshot);
        let mut total: usize = cache.iter().map(|s| s.size()).sum();
        while total > self.budget && cache.len() > 1 {
            total -= cache.pop_front().unwrap().size();
        }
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
    /// The source line of item `index` and its symbol's byte range. A file is
    /// read when first shown, never for the whole list up front; the selected
    /// file's rows use the preview's own snapshot.
    pub fn reference(&self, index: usize) -> Option<Reference> {
        let group = self.group_of(index);
        let snapshot = if let Some(current) = &self.current
            && current.group == group
        {
            Rc::clone(current)
        } else {
            let snapshot = self.snapshot(group, false);
            self.park(Rc::clone(&snapshot));
            snapshot
        };
        let (line, symbol) = snapshot
            .items
            .get(index - self.groups[group].start)?
            .clone()?;
        Some(Reference {
            snapshot,
            line,
            symbol,
        })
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
            let reference = p.reference(i).unwrap();
            reference.line()[reference.symbol()].to_owned()
        };
        // Without a reported end, `$` counts as part of an identifier.
        assert_eq!(symbol(0), "$store");
        assert_eq!(symbol(500), "$store");
        let ranged = p.items.iter().position(|l| l.end == Some((0, 16))).unwrap();
        assert_eq!(symbol(ranged), "get$value");
        assert_eq!(symbol(p.items.len() - 1), "get$value");
        // Every location shares the preview's one read of the file.
        let (a, b) = (p.reference(0).unwrap(), p.reference(1001).unwrap());
        assert!(Rc::ptr_eq(&a.snapshot, &b.snapshot));
        let text = p.source.text.clone();
        assert!(Arc::ptr_eq(a.snapshot.text.as_ref().unwrap(), &text));
    }

    #[test]
    fn list_and_preview_reread_a_changed_file_together_within_a_byte_budget() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<_> = (0..4)
            .map(|n| {
                let path = dir.path().join(format!("{n}.rs"));
                std::fs::write(&path, format!("old {n}\n{}\n", "x".repeat(100))).unwrap();
                path
            })
            .collect();
        let items = files
            .iter()
            .map(|path| Location {
                path: path.clone(),
                line: 0,
                column: 0,
                end: None,
            })
            .collect();
        let mut p = Peek::new(
            Request::Lookup(Lookup::References),
            1,
            items,
            dir.path().into(),
        );
        // Room for two unselected files.
        p.budget = 250;
        for i in 1..4 {
            assert!(p.reference(i).is_some());
        }
        let cached =
            |p: &Peek| -> Vec<usize> { p.snapshots.borrow().iter().map(|s| s.group).collect() };
        assert_eq!(cached(&p), [2, 3]);

        // File 0 changes while another file is selected; returning to it
        // rereads it once for both the list and the preview.
        p.select(1);
        std::fs::write(&files[0], format!("new 0\n{}\n", "y".repeat(200))).unwrap();
        p.select(0);
        assert_eq!(p.reference(0).unwrap().line(), "new 0");
        assert_eq!(p.source.line(0), "new 0");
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
