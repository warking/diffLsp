//! Shared filtering and keyboard handling for file, revision and symbol pickers.
use super::{Action, Input, Keymap};
use crate::{
    config::Context,
    git::{COMMIT_PAGE, Commit, Repo},
    lsp::Symbol,
};
use anyhow::Result;
use crossterm::event::{KeyCode::Enter, KeyEvent};
use std::cell::Cell;

pub enum Choice {
    File(usize),
    Path(String),
    Tab(crate::git::Mode, usize),
    Commit(Box<Commit>),
    /// A commit to compare the worktree against.
    Base(Box<Commit>),
    Branch(String),
    Stash(String),
    Jump(usize, usize, usize),
}

pub(super) fn branch_name(reference: &str) -> &str {
    reference.splitn(3, '/').nth(2).unwrap_or(reference)
}

impl Choice {
    pub fn is_remote_branch(&self) -> bool {
        matches!(self, Self::Branch(name) if name.starts_with("refs/remotes/"))
    }

    pub fn commit(&self) -> Option<&Commit> {
        match self {
            Self::Commit(c) | Self::Base(c) => Some(c),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum BranchFilter {
    Local,
    Remote,
    Both,
}

impl BranchFilter {
    fn cycle(self, reverse: bool) -> Self {
        use BranchFilter::*;
        match (self, reverse) {
            (Both, false) | (Remote, true) => Local,
            (Local, false) | (Both, true) => Remote,
            (Remote, false) | (Local, true) => Both,
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum SymbolOrder {
    Name,
    File,
    Type,
}

struct SymbolRow {
    item: usize,
    name_start: usize,
    position: (usize, usize),
    rank: u8,
}

struct SymbolList {
    order: SymbolOrder,
    rows: Vec<SymbolRow>,
}

impl SymbolList {
    fn cycle(&mut self, reverse: bool, lower: &[String]) {
        use SymbolOrder::*;
        self.order = match (self.order, reverse) {
            (Type, false) | (File, true) => Name,
            (Name, false) | (Type, true) => File,
            (File, false) | (Name, true) => Type,
        };
        self.sort(lower);
    }

    fn sort(&mut self, lower: &[String]) {
        match self.order {
            SymbolOrder::Name => self
                .rows
                .sort_unstable_by_key(|r| (&lower[r.item][r.name_start..], r.position, r.item)),
            SymbolOrder::File => self.rows.sort_unstable_by_key(|r| (r.position, r.item)),
            SymbolOrder::Type => self
                .rows
                .sort_unstable_by_key(|r| (r.rank, r.position, r.item)),
        }
    }
}

fn symbol_rank(kind: &str) -> u8 {
    match kind {
        "class" => 0,
        "struct" => 1,
        "interface" => 2,
        "enum" => 3,
        "function" => 4,
        "constructor" => 5,
        "method" => 6,
        "operator" => 7,
        "local function" => 8,
        _ => 9,
    }
}

/// Keep at most two adjacent pages, so reversing direction doesn't jump
/// straight back to Git. `offset` counts unfiltered rows from the pinned tip.
struct CommitWindow {
    tip: String,
    offset: usize,
    older: bool,
    choice: fn(Box<Commit>) -> Choice,
}

pub struct Picker {
    pub title: &'static str,
    pub items: Vec<(String, Choice)>,
    pub branch_filter: Option<BranchFilter>,
    /// The open-files picker: commands from `Context::Tabs` apply on top.
    pub(super) open_files: bool,
    symbols: Option<SymbolList>,
    history: Option<Box<CommitWindow>>,
    pub list_rows: Cell<usize>,
    pub details: Details,
    query: Input,
    pub selected: usize,
    lower: Vec<String>,
    /// Original indices, only populated when a filter is active.
    filtered: Vec<usize>,
}

impl Picker {
    pub fn new(title: &'static str, items: Vec<(String, Choice)>) -> Self {
        Self {
            title,
            lower: items
                .iter()
                .map(|(label, _)| label.to_lowercase())
                .collect(),
            items,
            branch_filter: None,
            open_files: false,
            symbols: None,
            history: None,
            list_rows: Cell::default(),
            details: Details::default(),
            query: Input::default(),
            selected: 0,
            filtered: Vec::new(),
        }
    }

    pub fn branches(refs: Vec<String>, filter: BranchFilter) -> Self {
        let items = refs
            .into_iter()
            .map(|reference| {
                (
                    branch_name(&reference).to_owned(),
                    Choice::Branch(reference),
                )
            })
            .collect();
        let mut picker = Self::new("Compare branch to HEAD", items);
        picker.branch_filter = Some(filter);
        picker.refilter();
        picker
    }

    pub fn symbols(side: usize, symbols: Vec<Symbol>, order: SymbolOrder) -> Self {
        let title = if side == 0 {
            "Previous · Symbols"
        } else {
            "Current · Symbols"
        };
        let mut rows = Vec::with_capacity(symbols.len());
        let items = symbols
            .into_iter()
            .enumerate()
            .map(|(item, sym)| {
                let label = format!(" {:>5}  {:<11} {}", sym.line + 1, sym.kind, sym.name);
                rows.push(SymbolRow {
                    item,
                    // The line and kind prefix is ASCII, unchanged by lowercasing.
                    name_start: label.len() - sym.name.len(),
                    position: (sym.line, sym.column),
                    rank: symbol_rank(sym.kind),
                });
                (label, Choice::Jump(side, sym.line, sym.column))
            })
            .collect();
        let mut picker = Self::new(title, items);
        let mut list = SymbolList { order, rows };
        list.sort(&picker.lower);
        picker.symbols = Some(list);
        picker
    }

    pub(super) fn symbol_order(&self) -> Option<SymbolOrder> {
        self.symbols.as_ref().map(|list| list.order)
    }

    pub fn tabs(&self) -> Option<([&'static str; 3], usize)> {
        if let Some(filter) = self.branch_filter {
            Some(([" Local ", " Remote ", " Both "], filter as usize))
        } else {
            let symbols = self.symbols.as_ref()?;
            Some(([" Name ", " File ", " Type "], symbols.order as usize))
        }
    }

    pub(super) fn commits(
        repo: &Repo,
        title: &'static str,
        tip: String,
        offset: usize,
        choice: fn(Box<Commit>) -> Choice,
    ) -> Result<Self> {
        let (page, older) = repo.commits(&tip, offset)?;
        let mut picker = Self::new(title, Vec::new());
        picker.items.extend(Self::commit_rows(page, choice));
        picker.history = Some(Box::new(CommitWindow {
            tip,
            offset,
            older,
            choice,
        }));
        Ok(picker)
    }

    fn commit_rows(
        page: Vec<Commit>,
        choice: fn(Box<Commit>) -> Choice,
    ) -> impl Iterator<Item = (String, Choice)> {
        page.into_iter()
            .map(move |c| (format!("{}  {}", c.short, c.age), choice(Box::new(c))))
    }

    pub fn commit_range(&self) -> Option<(usize, usize, bool)> {
        let window = self.history.as_ref()?;
        Some((
            window.offset,
            window.offset + self.items.len(),
            window.older,
        ))
    }

    /// List motion can fetch at most one page per key, even with no matches.
    pub(super) fn pick(
        &mut self,
        repo: &Repo,
        event: &KeyEvent,
        keys: &Keymap,
    ) -> Result<Option<usize>> {
        if self.history.is_none() || (self.details.shown.get() && self.details.focused) {
            return Ok(self.key(event, keys));
        }
        let page = self.list_rows.get().max(1);
        let (down, step) = match keys.action(Context::Picker, event) {
            Some(Action::PickerDown) => (true, 1),
            Some(Action::PickerUp) => (false, 1),
            Some(Action::PickerPageDown) => (true, page),
            Some(Action::PickerPageUp) => (false, page),
            _ => return Ok(self.key(event, keys)),
        };
        let len = self.matching().len();
        let remaining = if down {
            len.saturating_sub(self.selected + 1)
        } else {
            self.selected
        };
        let window = self.history.as_mut().unwrap();
        let more = if down {
            window.older
        } else {
            window.offset > 0
        };
        if step <= remaining || !more {
            let delta = step.min(remaining);
            if delta > 0 {
                self.selected = if down {
                    self.selected + delta
                } else {
                    self.selected - delta
                };
                self.details.scroll = 0;
            }
            return Ok(None);
        }

        let offset = if down {
            window.offset + self.items.len()
        } else {
            window.offset - COMMIT_PAGE
        };
        let (page, older) = repo.commits(&window.tip, offset)?;
        let rows = Self::commit_rows(page, window.choice);
        if down {
            let drop = self.items.len().saturating_sub(COMMIT_PAGE);
            self.items.drain(..drop);
            window.offset += drop;
            window.older = older;
            self.items.extend(rows);
        } else {
            window.older |= self.items.len() > COMMIT_PAGE;
            self.items.truncate(COMMIT_PAGE);
            window.offset = offset;
            self.items.splice(..0, rows);
        }
        self.refilter();
        // Continue from the seam between the two pages in filtered coordinates.
        let seam = if self.unfiltered() {
            COMMIT_PAGE
        } else {
            self.filtered.partition_point(|&i| i < COMMIT_PAGE)
        };
        let beyond = step - remaining;
        self.selected = if down {
            (seam + beyond - 1).min(self.matching().len().saturating_sub(1))
        } else {
            seam.saturating_sub(beyond)
        };
        Ok(None)
    }

    pub fn is_open_files(&self) -> bool {
        self.open_files
    }

    pub fn query(&self) -> &Input {
        &self.query
    }

    fn item_at(&self, i: usize) -> usize {
        self.symbols.as_ref().map_or(i, |list| list.rows[i].item)
    }

    fn unfiltered(&self) -> bool {
        self.query.text.is_empty() && matches!(self.branch_filter, None | Some(BranchFilter::Both))
    }

    fn refilter(&mut self) {
        self.selected = 0;
        self.details.focused = false;
        self.details.scroll = 0;
        self.filtered.clear();
        if self.unfiltered() {
            return;
        }
        let query = self.query.text.to_lowercase();
        for position in 0..self.items.len() {
            let i = self.item_at(position);
            let include = match self.branch_filter {
                Some(BranchFilter::Local) => !self.items[i].1.is_remote_branch(),
                Some(BranchFilter::Remote) => self.items[i].1.is_remote_branch(),
                _ => true,
            };
            if !include {
                continue;
            }
            // Don't keep a second, lowercased copy of every message and path.
            let (label, choice) = &self.items[i];
            let matches = if let Some(c) = choice.commit() {
                [label.as_str(), &c.message, &c.author]
                    .into_iter()
                    .chain(c.files.iter().map(|f| f.path.as_str()))
                    .any(|s| {
                        if s.is_ascii() {
                            s.as_bytes()
                                .windows(query.len())
                                .any(|w| w.eq_ignore_ascii_case(query.as_bytes()))
                        } else {
                            s.to_lowercase().contains(&query)
                        }
                    })
            } else {
                self.lower[i].contains(&query)
            };
            if matches {
                self.filtered.push(i);
            }
        }
    }

    pub fn matching(&self) -> impl ExactSizeIterator<Item = usize> {
        let all = self.unfiltered();
        let len = if all {
            self.items.len()
        } else {
            self.filtered.len()
        };
        (0..len).map(move |i| {
            if all {
                self.item_at(i)
            } else {
                self.filtered[i]
            }
        })
    }

    pub fn commit(&self) -> Option<&Commit> {
        self.items[self.matching().nth(self.selected)?].1.commit()
    }

    /// Replaces the filter, caret included, exactly as given.
    pub(super) fn set_query(&mut self, query: Input) {
        self.query = query;
        self.refilter();
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.query.paste(text.trim_end());
        self.refilter();
    }

    /// Returns the original item index on confirmation, not its filtered position.
    pub(super) fn key(&mut self, event: &KeyEvent, keys: &Keymap) -> Option<usize> {
        if event.code == Enter {
            return self.matching().nth(self.selected);
        }
        let before = self.selected;
        let shown = self.details.shown.get();
        match keys.action(Context::Picker, event) {
            Some(Action::PickerNextTab | Action::PickerPrevTab) if shown => {
                self.details.focused = !self.details.focused
            }
            Some(tab @ (Action::PickerNextTab | Action::PickerPrevTab)) => {
                let reverse = tab == Action::PickerPrevTab;
                if let Some(filter) = self.branch_filter {
                    self.branch_filter = Some(filter.cycle(reverse));
                } else if let Some(symbols) = &mut self.symbols {
                    symbols.cycle(reverse, &self.lower);
                } else {
                    return None;
                }
                self.refilter();
            }
            Some(Action::PickerDetails)
                if shown
                    && (event.code != crossterm::event::KeyCode::Right
                        || self.query.cursor == self.query.text.len()) =>
            {
                self.details.focused = true;
            }
            Some(Action::PickerList) if shown && self.details.focused => {
                self.details.focused = false
            }
            Some(action) if shown && self.details.focused => self.details.scroll(action),
            Some(Action::PickerUp) => self.selected = self.selected.saturating_sub(1),
            Some(Action::PickerDown) if self.selected + 1 < self.matching().len() => {
                self.selected += 1
            }
            _ => {
                let len = self.query.text.len();
                if self.query.key(event) && self.query.text.len() != len {
                    self.refilter();
                }
            }
        }
        if self.selected != before {
            self.details.scroll = 0;
        }
        None
    }
}

/// Focus and scroll of the commit details beside the commit list.
#[derive(Default)]
pub struct Details {
    pub focused: bool,
    pub scroll: usize,
    /// Largest scroll and visible rows depend on wrapping at the last draw.
    pub extent: Cell<(usize, usize)>,
    pub shown: Cell<bool>,
}

impl Details {
    fn scroll(&mut self, action: Action) {
        let (max, page) = self.extent.get();
        let page = page.max(1);
        self.scroll = match action {
            Action::PickerUp => self.scroll.saturating_sub(1),
            Action::PickerDown => self.scroll + 1,
            Action::PickerPageUp => self.scroll.saturating_sub(page),
            Action::PickerPageDown => self.scroll + page,
            Action::PickerFirst => 0,
            Action::PickerLast => max,
            _ => self.scroll,
        }
        .min(max);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode::*, KeyModifiers as Mod};

    #[test]
    fn remapped_picker_commands_preserve_typing_and_caret_movement() {
        let keys = crate::config::Config::parse(
            "[keys]\npicker_down = 'ctrl+n'\npicker_next_tab = []\npicker_last = 'F3'",
        )
        .unwrap()
        .keys;
        let mut picker = Picker::new(
            "Files",
            vec![
                ("ja".into(), Choice::File(0)),
                ("jb".into(), Choice::File(1)),
            ],
        );
        picker.details.shown.set(true);
        picker.details.extent.set((10, 4));
        for code in [Char('j'), Down, Tab, Left, Right] {
            picker.key(&code.into(), &keys);
        }
        assert_eq!(picker.query.text, "j");
        assert!(!picker.details.focused);
        assert_eq!(picker.selected, 0);
        picker.key(&KeyEvent::new(Char('n'), Mod::CONTROL), &keys);
        assert_eq!(picker.selected, 1);
        picker.key(&Right.into(), &keys);
        picker.key(&F(3).into(), &keys);
        assert_eq!(picker.details.scroll, 10);
    }

    #[test]
    fn filtering_resets_scrolled_details_even_at_the_same_list_position() {
        let mut picker = Picker::new(
            "Files",
            vec![
                ("a".into(), Choice::File(0)),
                ("Beta".into(), Choice::File(1)),
            ],
        );
        let keys = Keymap::default();
        let key = |code| KeyEvent::new(code, Mod::NONE);
        picker.details.shown.set(true);
        picker.details.extent.set((10, 4));
        picker.key(&key(Tab), &keys);
        picker.key(&key(End), &keys);
        picker.paste("b\n");
        assert!(!picker.details.focused);
        assert_eq!(picker.details.scroll, 0);
        assert_eq!(picker.key(&key(Enter), &keys), Some(1));
        picker.key(&key(Char('x')), &keys);
        assert_eq!(picker.key(&key(Enter), &keys), None);
        picker.key(&key(Backspace), &keys);
        picker.key(&key(Backspace), &keys);
        assert_eq!(picker.key(&key(Enter), &keys), Some(0));
    }

    #[test]
    fn branch_filters_preserve_search_and_confirm_the_original_ref() {
        let mut picker = Picker::branches(
            vec![
                "refs/heads/feature/test".into(),
                "refs/heads/origin/main".into(),
                "refs/remotes/origin/main".into(),
                "refs/remotes/upstream/topic".into(),
            ],
            BranchFilter::Both,
        );
        let keys = Keymap::default();
        let key = |code| KeyEvent::new(code, Mod::NONE);
        assert!(picker.matching().eq(0..4));
        picker.key(&key(Down), &keys);
        picker.key(&key(Tab), &keys);
        assert!(picker.matching().eq([0, 1]));
        assert_eq!(picker.key(&key(Enter), &keys), Some(0));
        picker.paste("MAIN");
        assert_eq!(picker.key(&key(Enter), &keys), Some(1));
        picker.key(&key(Tab), &keys);
        assert!(picker.matching().eq([2]));
        assert_eq!(picker.key(&key(Enter), &keys), Some(2));
        picker.key(&key(Tab), &keys);
        assert!(picker.matching().eq([1, 2]));
        picker.key(&key(BackTab), &keys);
        assert!(picker.matching().eq([2]));
        picker.paste("x");
        assert_eq!(picker.key(&key(Enter), &keys), None);
    }

    #[test]
    fn symbol_order_uses_positions_and_preserves_filtered_jump_targets() {
        let symbol = |name: &str, kind, line, column| Symbol {
            name: name.into(),
            kind,
            line,
            column,
        };
        let mut picker = Picker::symbols(
            0,
            vec![
                symbol("run", "method", 9, 8),
                symbol("Zebra", "class", 7, 0),
                symbol("alpha", "function", 3, 10),
                symbol("run", "function", 3, 2),
                symbol("Data", "struct", 1, 0),
                symbol("Beta", "local function", 2, 0),
            ],
            SymbolOrder::Name,
        );
        let keys = Keymap::default();
        let key = |code| KeyEvent::new(code, Mod::NONE);
        let positions = |p: &Picker| {
            p.matching()
                .map(|i| match p.items[i].1 {
                    Choice::Jump(0, line, col) => (line, col),
                    _ => panic!("wrong jump target"),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            positions(&picker),
            [(3, 10), (2, 0), (1, 0), (3, 2), (9, 8), (7, 0)]
        );
        picker.key(&key(Tab), &keys);
        assert_eq!(
            positions(&picker),
            [(1, 0), (2, 0), (3, 2), (3, 10), (7, 0), (9, 8)]
        );
        picker.key(&key(Tab), &keys);
        assert_eq!(
            positions(&picker),
            [(7, 0), (1, 0), (3, 2), (3, 10), (9, 8), (2, 0)]
        );
        picker.paste("RUN");
        picker.key(&key(Tab), &keys);
        picker.key(&key(BackTab), &keys);
        assert_eq!(positions(&picker), [(3, 2), (9, 8)]);
        picker.key(&key(Down), &keys);
        let i = picker.key(&key(Enter), &keys).unwrap();
        assert!(matches!(picker.items[i].1, Choice::Jump(0, 9, 8)));
    }

    #[test]
    fn details_scroll_stays_within_the_drawn_range() {
        let mut details = Details::default();
        details.extent.set((10, 4));
        let mut at = |key| {
            details.scroll(key);
            details.scroll
        };
        use Action::*;
        assert_eq!(at(PickerUp), 0);
        assert_eq!(
            [at(PickerDown), at(PickerDown), at(PickerPageDown)],
            [1, 2, 6]
        );
        assert_eq!(
            [at(PickerPageDown), at(PickerPageDown), at(PickerDown)],
            [10, 10, 10]
        );
        assert_eq!(
            [at(PickerPageUp), at(PickerFirst), at(PickerLast)],
            [6, 0, 10]
        );
    }
}
