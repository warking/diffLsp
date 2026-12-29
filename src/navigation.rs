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
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone, Copy)]
pub enum Request {
    Symbols,
    GotoDefinition,
    Lookup(Lookup),
}
impl Request {
    pub fn title(self) -> &'static str {
        match self {
            Self::Symbols => "Symbols",
            Self::GotoDefinition => "Go to definition",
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
    snapshots: RefCell<VecDeque<Parked>>,
    /// The selected file: the preview, the reader and its list rows all show it.
    current: Option<Rc<Snapshot>>,
    /// Bytes of text and colours `snapshots` may keep.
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
/// Parked files that keep their preview colours. An unfinished highlighter
/// waits on its channel, so this also bounds idle highlighting threads.
const PARKED_COLOURS: usize = 16;
/// List rows keep only their lines of a larger file: every visible file must
/// fit the budget, or each frame would read the evicted ones again.
const LISTED_WHOLE: usize = 1 << 20;
/// How often list rows of unselected files look for edits.
const RECHECK: Duration = Duration::from_secs(1);

type Stamp = (SystemTime, u64);

/// One read of a result file. Every view of the file comes from it, so the
/// list and the preview can't disagree.
#[derive(Default)]
struct Snapshot {
    group: usize,
    stamp: Option<Stamp>,
    text: Option<Arc<str>>,
    /// `text` holds the locations' lines only: enough for the list, not to read.
    excerpt: bool,
    /// Per location in the group: its line's and its symbol's byte ranges.
    items: Vec<Option<(Range<usize>, Range<usize>)>>,
}

/// A file that was shown and isn't selected.
struct Parked {
    snapshot: Rc<Snapshot>,
    /// The preview's colours, when the file was selected before.
    syntax: Option<Syntax>,
    /// When `snapshot.stamp` was last compared with the file.
    checked: Instant,
    /// Bytes charged against the budget.
    size: usize,
}

impl Parked {
    fn new(snapshot: Rc<Snapshot>, syntax: Option<Syntax>) -> Self {
        let mut parked = Self {
            snapshot,
            syntax,
            checked: Instant::now(),
            size: 0,
        };
        parked.measure();
        parked
    }
    /// The text plus, for kept colours, the token lists received so far.
    fn measure(&mut self) {
        let text = self.snapshot.text.as_deref().unwrap_or_default();
        let colours = self.syntax.as_ref().map_or(0, |syntax| {
            (0..text.split_inclusive('\n').count())
                .map(|row| syntax.tokens(row))
                .filter(|tokens| !tokens.is_empty())
                .map(|tokens| size_of::<Vec<crate::highlight::Token>>() + size_of_val(tokens))
                .sum()
        });
        self.size = text.len() + colours;
    }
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
            excerpt: false,
            items: found,
        }
    }
    /// Without the lines that hold no location.
    fn excerpt(mut self) -> Self {
        let Some(text) = self.text.take() else {
            return self;
        };
        let mut lines = String::new();
        // The last line kept: where it was and where it is now.
        let mut kept = (0..0, 0..0);
        for (line, _) in self.items.iter_mut().flatten() {
            if *line != kept.0 {
                let start = lines.len();
                lines.push_str(&text[line.clone()]);
                kept = (line.clone(), start..lines.len());
            }
            *line = kept.1.clone();
        }
        self.text = Some(lines.into());
        self.excerpt = true;
        self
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
        // An unreadable file is retried on every selection: it may be back.
        if self
            .current
            .as_ref()
            .is_none_or(|c| c.group != group || c.text.is_none())
        {
            let items = &self.items[self.groups[group].clone()];
            let path = &items[0].path;
            // Moving to another file rereads it if it changed since it was
            // shown, else reuses its colours too.
            let (snapshot, syntax) = match self.unpark(group) {
                Some(parked)
                    if parked.snapshot.text.is_some()
                        && !parked.snapshot.excerpt
                        && parked.snapshot.stamp == stamp(path) =>
                {
                    (parked.snapshot, parked.syntax)
                }
                _ => (Rc::new(Snapshot::load(group, items)), None),
            };
            let syntax = syntax.unwrap_or_else(|| match &snapshot.text {
                Some(text) => Syntax::start(&path.to_string_lossy(), text.clone()),
                None => Syntax::default(),
            });
            let syntax = std::mem::replace(&mut self.syntax, syntax);
            self.source = Document::new(snapshot.text.clone());
            if let Some(previous) = self.current.replace(snapshot)
                && previous.group != group
            {
                let syntax = previous.text.is_some().then_some(syntax);
                self.park(Parked::new(previous, syntax));
            }
        }
        self.index = index;
        let item = &self.items[index];
        self.source.jump(item.line, item.column);
    }
    /// Takes `group` out of the cache: the selected file isn't parked.
    fn unpark(&self, group: usize) -> Option<Parked> {
        let mut cache = self.snapshots.borrow_mut();
        let i = cache.iter().position(|p| p.snapshot.group == group)?;
        cache.remove(i)
    }
    /// The snapshot of unselected `group` for its list rows: the cached one,
    /// rechecked against the file at most every `RECHECK`.
    fn listed(&self, group: usize) -> Rc<Snapshot> {
        let items = &self.items[self.groups[group].clone()];
        let mut cache = self.snapshots.borrow_mut();
        if let Some(i) = cache.iter().position(|p| p.snapshot.group == group) {
            let now = Instant::now();
            let entry = &mut cache[i];
            let fresh = now.duration_since(entry.checked) < RECHECK || {
                entry.checked = now;
                entry.snapshot.stamp == stamp(&items[0].path)
            };
            if fresh {
                let snapshot = Rc::clone(&entry.snapshot);
                if i + 1 != cache.len() {
                    let entry = cache.remove(i).unwrap();
                    cache.push_back(entry);
                }
                return snapshot;
            }
            // Changed: its colours are stale too.
            cache.remove(i);
        }
        drop(cache);
        let mut snapshot = Snapshot::load(group, items);
        if snapshot
            .text
            .as_ref()
            .is_some_and(|t| t.len() > LISTED_WHOLE)
        {
            snapshot = snapshot.excerpt();
        }
        let snapshot = Rc::new(snapshot);
        self.park(Parked::new(Rc::clone(&snapshot), None));
        snapshot
    }
    /// Keeps a file for later, within the byte budget.
    fn park(&self, parked: Parked) {
        let mut cache = self.snapshots.borrow_mut();
        cache.retain(|p| p.snapshot.group != parked.snapshot.group);
        cache.push_back(parked);
        // Only the most recent files keep their colours.
        for entry in cache
            .iter_mut()
            .rev()
            .filter(|p| p.syntax.is_some())
            .skip(PARKED_COLOURS)
        {
            entry.syntax = None;
            entry.measure();
        }
        let mut total: usize = cache.iter().map(|p| p.size).sum();
        while total > self.budget && cache.len() > 1 {
            total -= cache.pop_front().unwrap().size;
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
        let snapshot = match &self.current {
            Some(current) if current.group == group => Rc::clone(current),
            _ => self.listed(group),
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

pub fn move_cursor(doc: &mut Document, action: Action) -> bool {
    match action {
        Action::Left | Action::Right => doc.move_horizontal(action == Action::Right),
        Action::LineStart => doc.set(doc.row, 0),
        Action::LineEnd => doc.set(doc.row, usize::MAX),
        Action::NextWord | Action::PrevWord => doc.word(action == Action::NextWord),
        _ => {
            let page = doc.view.get().1 as isize;
            if page == 0 {
                return false;
            }
            let step = vertical_step(action, page, (page / 2).max(1));
            if step == 0 {
                return false;
            }
            doc.move_rows(step);
        }
    }
    true
}

pub fn match_bracket(doc: &mut Document, col: usize, brackets: &Brackets) -> anyhow::Result<()> {
    let at = (doc.row, col);
    let (row, col) = brackets
        .partner(at)
        .or_else(|| brackets.enclosing(at, false).map(|pair| pair.close))
        .ok_or_else(|| anyhow::anyhow!("No enclosing bracket"))?;
    doc.set(row, col);
    Ok(())
}

// Search the two slices on either side of the cursor in travel order, wrapping
// once. Same-line multiple matches and multibyte text use character columns.
pub fn find(
    doc: &mut Document,
    col: usize,
    query: &str,
    forward: bool,
    include_cursor: bool,
) -> bool {
    if query.is_empty() || doc.len() == 0 {
        return false;
    }
    let line = doc.cursor_line();
    let offset = line.char_indices().nth(col).map_or(line.len(), |(n, _)| n);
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
                offset
                    + crate::text::graphemes(&line[offset..])
                        .next()
                        .map_or(0, |(_, g)| g.len())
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
        let cached = |p: &Peek| -> Vec<usize> {
            p.snapshots
                .borrow()
                .iter()
                .map(|s| s.snapshot.group)
                .collect()
        };
        assert_eq!(cached(&p), [2, 3]);

        // File 0 changes while another file is selected; returning to it
        // rereads it once for both the list and the preview.
        p.select(1);
        std::fs::write(&files[0], format!("new 0\n{}\n", "y".repeat(200))).unwrap();
        p.select(0);
        assert_eq!(p.reference(0).unwrap().line(), "new 0");
        assert_eq!(p.source.line(0), "new 0");
    }

    /// A peek at line 1 of each file `0{extension}`, `1{extension}`, ….
    fn peek_files(dir: &Path, extension: &str, texts: &[&[u8]]) -> Peek {
        let items = texts
            .iter()
            .enumerate()
            .map(|(n, text)| {
                let path = dir.join(format!("{n}{extension}"));
                std::fs::write(&path, text).unwrap();
                Location {
                    path,
                    line: 0,
                    column: 0,
                    end: None,
                }
            })
            .collect();
        Peek::new(Request::Lookup(Lookup::References), 1, items, dir.into())
    }

    #[test]
    fn unreadable_files_are_retried_when_selected() {
        let dir = tempfile::tempdir().unwrap();
        // Two locations in a file that is missing when the results arrive.
        let path = dir.path().join("generated.rs");
        let items = (0..2)
            .map(|line| Location {
                path: path.clone(),
                line,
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
        assert!(!p.source.present);
        std::fs::write(&path, "a\nb\n").unwrap();
        p.select(1);
        assert_eq!(p.source.line(1), "b");
        assert_eq!(p.reference(0).unwrap().line(), "a");

        // A cached unreadable file whose stamp is unchanged once it's readable.
        let mut p = peek_files(dir.path(), "", &[b"a\n".as_slice(), &[0xff, b'\n']]);
        assert!(p.reference(1).is_none());
        let modified = std::fs::metadata(&p.items[1].path)
            .unwrap()
            .modified()
            .unwrap();
        std::fs::write(&p.items[1].path, "b\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&p.items[1].path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        p.select(1);
        assert_eq!(p.source.line(0), "b");
    }

    #[test]
    fn the_selected_file_is_not_charged_against_parked_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = peek_files(dir.path(), "", &[b"f\n".as_slice(); 3]);
        // Room for two unselected files.
        p.budget = 4;
        let b = p.reference(1).unwrap();
        p.reference(2).unwrap();
        p.select(2);
        // File 2 left the cache when selected; parking file 0 keeps file 1.
        let groups: Vec<_> = p
            .snapshots
            .borrow()
            .iter()
            .map(|s| s.snapshot.group)
            .collect();
        assert_eq!(groups, [1, 0]);
        assert!(Rc::ptr_eq(&b.snapshot, &p.reference(1).unwrap().snapshot));
    }

    #[test]
    fn rows_of_large_files_stay_cached_and_selecting_one_reads_it_whole() {
        let dir = tempfile::tempdir().unwrap();
        let text = format!("first\n{}", "filler\n".repeat(LISTED_WHOLE / 7 + 1));
        let mut p = peek_files(dir.path(), "", &[text.as_bytes(); 4]);
        p.budget = 2 * LISTED_WHOLE;
        let rows = |p: &Peek| [1, 2, 3].map(|i| p.reference(i).unwrap());
        let first = rows(&p);
        for (a, b) in first.iter().zip(&rows(&p)) {
            assert_eq!(&a.line()[a.symbol()], "first");
            assert!(Rc::ptr_eq(&a.snapshot, &b.snapshot));
        }
        p.select(2);
        assert_eq!(p.source.text.len(), text.len());
        assert_eq!(p.reference(2).unwrap().line(), "first");
    }

    #[test]
    fn unselected_rows_follow_edits_after_a_recheck_interval() {
        let dir = tempfile::tempdir().unwrap();
        let p = peek_files(dir.path(), "", &[b"a\n".as_slice(), b"old\n"]);
        assert_eq!(p.reference(1).unwrap().line(), "old");
        std::fs::write(&p.items[1].path, "newer\n").unwrap();
        // Within the interval rows don't stat the file.
        assert_eq!(p.reference(1).unwrap().line(), "old");
        p.snapshots.borrow_mut()[0].checked -= RECHECK;
        assert_eq!(p.reference(1).unwrap().line(), "newer");
    }

    #[test]
    fn returning_to_a_file_reuses_its_colours() {
        let dir = tempfile::tempdir().unwrap();
        let texts = [b"fn a() {}\n".as_slice(), b"fn b() {}\n"];
        let mut p = peek_files(dir.path(), ".rs", &texts);
        let deadline = Instant::now() + Duration::from_secs(5);
        while p.syntax.tokens(0).is_empty() && Instant::now() < deadline {
            p.syntax.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        let colours = p.syntax.tokens(0).len();
        assert!(colours > 0);
        p.select(1);
        p.select(0);
        // Coloured at once, without restarting the highlighter.
        assert_eq!(p.syntax.tokens(0).len(), colours);

        // Colours are dropped with a changed file.
        p.select(1);
        std::fs::write(&p.items[0].path, "fn changed() {}\n").unwrap();
        p.select(0);
        assert_eq!(p.source.line(0), "fn changed() {}");
        assert!(p.syntax.tokens(0).is_empty());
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
            let start = d.col;
            assert!(find(&mut d, start, "ab", forward, false));
            assert_eq!((d.row, d.col), (row, col));
        }
        let start = d.col;
        assert!(!find(&mut d, start, "missing", true, false));
        assert_eq!((d.row, d.col), (2, 0));
    }

    #[test]
    fn vertical_motion_keeps_screen_column_until_horizontal_motion_or_jump() {
        use Action::*;
        let mut d = Document::new(Some("abcdefg\nx\n\n\t界z\ne\u{301}123456\n".into()));
        d.view.set((20, 4));
        d.set(0, 6);
        for (action, row, col) in [
            (Down, 1, 0),
            (Down, 2, 0),
            (Down, 3, 2),
            (Down, 4, 7),
            (HalfPageUp, 2, 0),
            (HalfPageUp, 0, 6),
            (PageDown, 4, 7),
            (Up, 3, 2),
            (Left, 3, 1),
            (Up, 2, 0),
            (HalfPageUp, 0, 4),
        ] {
            move_cursor(&mut d, action);
            assert_eq!((d.row, d.col), (row, col));
        }
        d.jump(1, 0);
        move_cursor(&mut d, Up);
        assert_eq!((d.row, d.col), (0, 0));
    }

    #[test]
    fn horizontal_cursor_motion_steps_by_grapheme_cluster() {
        let mut d = Document::new(Some("a❤️e\u{0301}👨‍👩‍👧b".into()));
        let mut cols = vec![d.col];
        for _ in 0..4 {
            move_cursor(&mut d, Action::Right);
            cols.push(d.col);
        }
        assert_eq!(cols, [0, 1, 3, 5, 10]);
        move_cursor(&mut d, Action::Left);
        assert_eq!(d.col, 5);
        move_cursor(&mut d, Action::Left);
        assert_eq!(d.col, 3);
        move_cursor(&mut d, Action::Left);
        assert_eq!(d.col, 1);
        move_cursor(&mut d, Action::LineEnd);
        assert_eq!(d.col, 10);
    }
}
