use crate::{
    config::{self, Action, Keymap},
    git::{Commit, File, Mode, Repo},
    lsp::Lookup,
    navigation::{self, Peek, Request},
    review::{Focus, Review},
    semantic::{Occurrence, Semantic},
};
use anyhow::{Context, Result, ensure};
use crossterm::event::{
    KeyCode::{self, *},
    KeyEvent, KeyModifiers as Mod,
};

mod input;
pub use input::Input;

#[derive(Clone)]
pub enum Choice {
    File(usize),
    Commit(String, String),
    Branch(String),
    Stash(String),
    Jump(usize, usize, usize),
}
pub struct Picker {
    pub title: &'static str,
    pub items: Vec<(String, Choice)>,
    /// Commit details shown beside each item; empty unless this is the commit picker.
    pub commits: Vec<Commit>,
    pub details: Details,
    /// Lowercased search text per item: its label, plus its commit's details.
    lower: Vec<String>,
    pub query: Input,
    pub selected: usize,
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
            commits: Vec::new(),
            details: Details::default(),
            query: Input::default(),
            selected: 0,
        }
    }
    /// Commits to review. The query matches the message, author and changed paths
    /// too, since the list itself only shows the hash and age.
    pub fn commits(title: &'static str, commits: Vec<Commit>) -> Self {
        let items = commits
            .iter()
            .map(|c| {
                let label = format!("{}  {}", c.short, c.age);
                (label, Choice::Commit(c.parent.clone(), c.id.clone()))
            })
            .collect();
        let mut picker = Self::new(title, items);
        for (lower, c) in picker.lower.iter_mut().zip(&commits) {
            for text in [c.message.as_str(), c.author.as_str()]
                .into_iter()
                .chain(c.files.iter().map(|f| f.path.as_str()))
            {
                lower.push('\n');
                lower.push_str(&text.to_lowercase());
            }
        }
        picker.commits = commits;
        picker
    }
    /// Indices of the items matching the query, in order.
    pub fn matching(&self) -> impl Iterator<Item = usize> {
        let q = self.query.text.to_lowercase();
        self.lower
            .iter()
            .enumerate()
            .filter(move |(_, lower)| lower.contains(&q))
            .map(|(i, _)| i)
    }
    pub fn matches(&self) -> impl Iterator<Item = &(String, Choice)> {
        self.matching().map(|i| &self.items[i])
    }
    /// The selected commit, if this is the commit picker.
    pub fn commit(&self) -> Option<&Commit> {
        self.commits.get(self.matching().nth(self.selected)?)
    }
}

/// Focus and scroll of the commit details beside the commit list.
#[derive(Default)]
pub struct Details {
    pub focused: bool,
    /// First visible row; the renderer clamps it to `extent`.
    pub scroll: usize,
    /// Largest useful scroll and visible rows, recorded at the last draw, since
    /// both depend on how the message and paths wrap at the current width.
    pub extent: std::cell::Cell<(usize, usize)>,
    /// Whether the last draw had room for the details (not on narrow terminals).
    pub shown: std::cell::Cell<bool>,
}

impl Details {
    fn scroll(&mut self, key: KeyCode) {
        let (max, page) = self.extent.get();
        let page = page.max(1);
        self.scroll = match key {
            Up => self.scroll.saturating_sub(1),
            Down => self.scroll + 1,
            PageUp => self.scroll.saturating_sub(page),
            PageDown => self.scroll + page,
            Home => 0,
            End => max,
            _ => self.scroll,
        }
        .min(max);
    }
}
pub(crate) mod comments;
use comments::{Comments, Panel};
pub enum Modal {
    Help(usize),
    Comments(Panel),
    Search(Input),
    Line(Input),
    Peek(Box<Peek>),
    Commit(Input),
    Pick(Picker),
    Trust(Option<Request>),
    Waiting(u64, Request),
}

pub struct App {
    pub repo: Repo,
    pub branch: String,
    pub mode: Mode,
    pub files: Vec<File>,
    pub index: usize,
    pub focus: Focus,
    pub review: Review,
    pub show_diff: bool,
    /// Whether the file list shows beside the sources (wide terminals only).
    pub show_files: bool,
    /// Width of the previous-revision pane, in percent of the source area.
    pub split: u16,
    pub notice: String,
    pub modal: Option<Modal>,
    pub semantic: Semantic,
    pub search: String,
    pub comments: Comments,
    pub keys: Keymap,
}

impl App {
    pub fn new(
        repo: Repo,
        mode: Mode,
        show_diff: bool,
        trust: Option<bool>,
        keys: Keymap,
    ) -> Result<Self> {
        let mut a = Self {
            repo,
            branch: String::new(),
            mode,
            files: vec![],
            index: 0,
            focus: Focus::Files,
            review: Review::default(),
            show_diff,
            show_files: true,
            split: 50,
            notice: String::new(),
            modal: None,
            semantic: Semantic::new(trust),
            search: String::new(),
            comments: Comments::default(),
            keys,
        };
        a.refresh(a.mode.clone())?;
        if matches!(a.mode, Mode::Working)
            && a.files.is_empty()
            && !a.repo.files(&Mode::Staged)?.is_empty()
        {
            a.refresh(Mode::Staged)?;
        }
        Ok(a)
    }
    fn refresh(&mut self, mode: Mode) -> Result<()> {
        let files = self.repo.files(&mode)?;
        let selected = self.files.get(self.index).map(|f| &f.path);
        self.index = files
            .iter()
            .position(|f| Some(&f.path) == selected)
            .unwrap_or(self.index.min(files.len().saturating_sub(1)));
        self.mode = mode;
        self.files = files;
        self.branch = self.repo.head_name()?;
        self.semantic.reset(&self.repo, &self.mode);
        self.load();
        Ok(())
    }
    /// Selects file `i`, loading it unless already selected.
    fn open_file(&mut self, i: usize) {
        if i != self.index {
            self.index = i;
            self.load();
        }
    }
    fn clear_marks(&mut self) {
        self.comments.mark = None;
        self.review.mark = None;
    }
    fn load(&mut self) {
        self.comments.mark = None;
        self.search.clear();
        self.semantic.close_file();
        self.review = Review::default();
        let Some(f) = self.files.get(self.index) else {
            self.focus = Focus::Files;
            return;
        };
        match self.repo.load(&self.mode, f) {
            Ok(c) => {
                self.review = Review::new(c);
                self.review.highlight(&f.old_path, &f.path);
            }
            Err(e) => {
                self.notice = format!("{e:#}");
                self.focus = Focus::Files;
            }
        }
    }
    fn choose(&mut self, choice: Choice) -> Result<()> {
        match choice {
            Choice::File(i) => self.open_file(i),
            Choice::Branch(branch) => self.refresh(self.repo.between(&branch, "HEAD")?)?,
            Choice::Commit(parent, id) => {
                let base = if parent.is_empty() {
                    self.repo.empty_tree()?
                } else {
                    parent
                };
                self.refresh(Mode::Between(base, id))?;
            }
            Choice::Stash(id) => self.refresh(self.repo.between(&format!("{id}^1"), &id)?)?,
            Choice::Jump(s, line, col) => {
                self.clear_marks();
                self.focus = Focus::source(s);
                self.review.docs[s].jump(line, col);
                self.review.sync(s);
            }
        }
        Ok(())
    }
    fn picker(&self, key: Action) -> Result<Picker> {
        let (title, items) = match key {
            Action::FindFile => (
                "Find changed file",
                self.files
                    .iter()
                    .enumerate()
                    .map(|(i, f)| (f.path.clone(), Choice::File(i)))
                    .collect(),
            ),
            Action::Branches => (
                "Compare local branch to HEAD",
                self.repo
                    .branches()?
                    .into_iter()
                    .map(|b| (b.clone(), Choice::Branch(b)))
                    .collect(),
            ),
            Action::Commits => return Ok(Picker::commits("Review commit", self.repo.commits()?)),
            _ => (
                "Review stash",
                self.repo
                    .stashes()?
                    .into_iter()
                    .map(|(name, id)| (name, Choice::Stash(id)))
                    .collect(),
            ),
        };
        Ok(Picker::new(title, items))
    }
    /// Handles a key for the open modal; returns whether to quit.
    fn modal_key(&mut self, event: &KeyEvent) -> Result<bool> {
        let key = event.code;
        let modal = self.modal.take().unwrap();
        // Comment panels handle Esc themselves.
        if key == Esc && !matches!(modal, Modal::Comments(_)) {
            if matches!(modal, Modal::Trust(_)) {
                self.focus = Focus::Files;
            }
            return Ok(false);
        }
        match modal {
            Modal::Comments(panel) => return self.comment_key(panel, event),
            Modal::Help(scroll) => {
                if matches!(key, Char('?' | 'q')) {
                    return Ok(false);
                }
                self.modal = Some(Modal::Help(scroll));
                let (w, h) = crossterm::terminal::size()?;
                let page = h.saturating_sub(3).max(1) as isize;
                let step = match key {
                    Char('j') | Down => 1,
                    Char('k') | Up => -1,
                    PageDown => page,
                    PageUp => -page,
                    Home => isize::MIN,
                    End => isize::MAX,
                    _ => 0,
                };
                let max =
                    crate::ui::help::max_scroll(ratatui::layout::Rect::new(0, 0, w, h), &self.keys);
                self.modal = Some(Modal::Help(scroll.saturating_add_signed(step).min(max)));
            }
            Modal::Peek(mut peek) => {
                let step = match key {
                    Up | Char('k') => -1,
                    Down | Char('j') => 1,
                    PageUp => -8,
                    PageDown => 8,
                    Home => isize::MIN,
                    End => isize::MAX,
                    Enter if peek.expanded => {
                        peek.expanded = false;
                        peek.select(peek.index);
                        0
                    }
                    Enter => {
                        let item = &peek.items[peek.index];
                        let target = peek.relative(&item.path);
                        let s = peek.side;
                        if let Some(index) = self
                            .files
                            .iter()
                            .position(|f| std::path::Path::new(f.side_path(s)) == target)
                        {
                            self.open_file(index);
                            self.choose(Choice::Jump(s, item.line, item.column))?;
                            return Ok(false);
                        }
                        peek.expanded = true;
                        0
                    }
                    _ => 0,
                };
                if step != 0 {
                    if peek.expanded {
                        let doc = &mut peek.source;
                        doc.set(doc.row.saturating_add_signed(step), 0);
                    } else {
                        peek.select(peek.index.saturating_add_signed(step));
                    }
                }
                self.modal = Some(Modal::Peek(peek));
            }
            Modal::Search(mut query) => {
                if key == Enter {
                    let query = query.text;
                    let repeat = query.is_empty() || query == self.search;
                    if !query.is_empty() {
                        self.search = query;
                    }
                    self.find(true, !repeat)?;
                    return Ok(false);
                }
                query.key(event);
                self.modal = Some(Modal::Search(query));
            }
            Modal::Line(mut number) => {
                match key {
                    Char(c) if !c.is_ascii_digit() => {}
                    Enter => {
                        let s = self.review.side(self.focus);
                        let doc = &mut self.review.docs[s];
                        let line = number.text.parse::<usize>().unwrap_or(0);
                        if (1..=doc.len()).contains(&line) {
                            doc.set(line - 1, 0);
                            self.review.sync(s);
                            return Ok(false);
                        }
                        self.notice = format!("Enter a line from 1 to {}", doc.len());
                    }
                    _ => {
                        number.key(event);
                    }
                }
                self.modal = Some(Modal::Line(number));
            }
            Modal::Commit(mut msg) => {
                match key {
                    Enter if !msg.text.trim().is_empty() => {
                        // Keep the typed message when the commit fails.
                        if let Err(e) = self.repo.commit(&msg.text) {
                            self.modal = Some(Modal::Commit(msg));
                            return Err(e);
                        }
                        self.refresh(Mode::Working)?;
                        self.notice = "Committed staged changes".into();
                        return Ok(false);
                    }
                    _ => {
                        msg.key(event);
                    }
                }
                self.modal = Some(Modal::Commit(msg));
            }
            Modal::Pick(mut picker) => {
                let before = picker.selected;
                let has_details = picker.details.shown.get();
                let caret_at_end = picker.query.cursor == picker.query.text.len();
                let details = &mut picker.details;
                match key {
                    // Tab, or an arrow past the end of the query, moves between list and details.
                    Tab | BackTab if has_details => details.focused = !details.focused,
                    Right if has_details && !details.focused && caret_at_end => {
                        details.focused = true;
                    }
                    Left if details.focused => details.focused = false,
                    Up | Down | PageUp | PageDown | Home | End
                        if details.focused && has_details =>
                    {
                        details.scroll(key);
                    }
                    Up => picker.selected = picker.selected.saturating_sub(1),
                    Down => {
                        picker.selected =
                            (picker.selected + 1).min(picker.matches().count().saturating_sub(1))
                    }
                    Enter => {
                        if let Some((_, choice)) = picker.matches().nth(picker.selected) {
                            self.choose(choice.clone())?;
                            return Ok(false);
                        }
                    }
                    _ => {
                        let len = picker.query.text.len();
                        if picker.query.key(event) && picker.query.text.len() != len {
                            // Typing filters the list, so it takes the focus back.
                            picker.selected = 0;
                            picker.details.focused = false;
                        }
                    }
                }
                if picker.selected != before {
                    picker.details.scroll = 0;
                }
                self.modal = Some(Modal::Pick(picker));
            }
            Modal::Trust(action) => match key {
                Char('y') => {
                    self.semantic.trust = Some(true);
                    if let Some(action) = action {
                        self.request(action)?;
                    }
                }
                Char('n') => self.semantic.trust = Some(false),
                _ => self.modal = Some(Modal::Trust(action)),
            },
            m @ Modal::Waiting(..) => self.modal = Some(m),
        }
        Ok(false)
    }
    fn stage(&mut self) -> Result<()> {
        ensure!(
            !matches!(self.mode, Mode::Between(..)),
            "Revision comparisons are read-only"
        );
        let file = self.files.get(self.index).context("No file selected")?;
        let reverse = matches!(self.mode, Mode::Staged);
        if self.focus == Focus::Files {
            self.repo.toggle(file)?;
        } else {
            let r = &self.review;
            if let Some(range) = r.selected() {
                self.repo.apply_lines(&r.patch.text, range, reverse)?;
            } else {
                let i = if self.focus == Focus::Diff {
                    r.patch.row
                } else {
                    let s = r.side(self.focus);
                    r.patch_at(s, r.docs[s].row).context("Outside a hunk")?
                };
                self.repo.apply(
                    &r.patch.text,
                    r.rows
                        .get(i)
                        .and_then(|r| r.hunk)
                        .context("Select a hunk")?,
                    reverse,
                )?;
            }
        }
        self.refresh(self.mode.clone())?;
        self.notice = if reverse { "Unstaged" } else { "Staged" }.into();
        Ok(())
    }
    fn cycle(&mut self, forward: bool) {
        let r = &self.review;
        let mut available = vec![Focus::Files];
        for s in 0..2 {
            if r.docs[s].present {
                available.push(Focus::source(s));
            }
        }
        if self.show_diff && !r.rows.is_empty() {
            available.push(Focus::Diff);
        }
        let i = available
            .iter()
            .position(|&f| f == self.focus)
            .unwrap_or_default();
        let len = available.len();
        self.focus = available[if forward {
            (i + 1) % len
        } else {
            (i + len - 1) % len
        }];
        self.review.mark = None;
    }
    fn navigate(&mut self, action: Action) {
        let step = match action {
            Action::HalfPageDown | Action::HalfPageUp if self.focus != Focus::Files => {
                let height = crossterm::terminal::size().map_or(0, |(_, h)| h);
                let half = crate::ui::half_page(height, self.show_diff, self.focus);
                if action == Action::HalfPageDown {
                    half
                } else {
                    -half
                }
            }
            Action::Down => 1,
            Action::Up => -1,
            Action::PageUp => -12,
            Action::PageDown => 12,
            Action::LastLine => isize::MAX,
            Action::FirstLine => isize::MIN,
            _ => 0,
        };
        if self.focus == Focus::Files {
            let next = self
                .index
                .saturating_add_signed(step)
                .min(self.files.len().saturating_sub(1));
            self.open_file(next);
            return;
        }
        let r = &mut self.review;
        let s = r.side(self.focus);
        let diff = self.focus == Focus::Diff;
        let doc = if diff { &mut r.patch } else { &mut r.docs[s] };
        match action {
            Action::Left => doc.set(doc.row, doc.col.saturating_sub(1)),
            Action::Right => doc.set(doc.row, doc.col + 1),
            Action::LineStart => doc.set(doc.row, 0),
            Action::LineEnd => doc.set(doc.row, usize::MAX),
            Action::NextWord | Action::PrevWord => doc.word(action == Action::NextWord),
            _ if step != 0 => doc.set(doc.row.saturating_add_signed(step), doc.col),
            _ => return,
        }
        if diff {
            r.goto_patch(r.patch.row, r.patch.col);
        } else {
            r.sync(s);
        }
    }
    fn focus_source(&mut self) -> Result<usize> {
        let s = self.review.side(self.focus);
        let doc = &mut self.review.docs[s];
        ensure!(doc.present, "No source selected");
        if self.focus == Focus::Diff
            && self
                .review
                .rows
                .get(self.review.patch.row)
                .is_some_and(|r| r.lines[s].is_some())
        {
            doc.set(doc.row, self.review.patch.col.saturating_sub(1));
        }
        self.review.mark = None;
        self.focus = Focus::source(s);
        Ok(s)
    }
    fn find(&mut self, forward: bool, include_cursor: bool) -> Result<()> {
        ensure!(
            !self.search.is_empty(),
            "{} to search this file",
            self.keys.label(Action::Search)
        );
        let s = self.focus_source()?;
        let doc = &mut self.review.docs[s];
        ensure!(
            navigation::find(doc, &self.search, forward, include_cursor),
            "No match for {}",
            self.search
        );
        self.notice = format!(
            "{} · line {} · {} next / {} previous",
            self.search,
            doc.row + 1,
            self.keys.label(Action::SearchNext),
            self.keys.label(Action::SearchPrev),
        );
        self.review.sync(s);
        Ok(())
    }
    fn request(&mut self, action: Request) -> Result<()> {
        self.focus_source()?;
        ensure!(
            self.semantic.trust != Some(false),
            "Language servers disabled"
        );
        if self.semantic.trust.is_none() {
            self.modal = Some(Modal::Trust(Some(action)));
            return Ok(());
        }
        let file = self.files.get(self.index).context("No file selected")?;
        let id = self
            .semantic
            .request(file, &self.review, self.focus, action)?;
        self.modal = Some(Modal::Waiting(id, action));
        Ok(())
    }
    pub fn tick(&mut self) -> bool {
        let Some(file) = self.files.get(self.index) else {
            return false;
        };
        let colors_changed = self.review.poll_colors();
        self.semantic.tick(
            file,
            &self.review,
            self.focus,
            &mut self.modal,
            &mut self.notice,
        ) || colors_changed
    }
    pub fn key(&mut self, event: KeyEvent) -> Result<bool> {
        let key = event.code;
        self.notice.clear();
        let interrupt = key == Char('c') && event.modifiers.contains(Mod::CONTROL);
        // Ctrl+C quits from anywhere; a second press on the uncopied warning confirms.
        if interrupt && matches!(self.modal, Some(Modal::Comments(Panel::Quit))) {
            return Ok(true);
        }
        // Comment panels resolve their own keys, including Quit.
        if !interrupt && matches!(self.modal, Some(Modal::Comments(_))) {
            return self.modal_key(&event);
        }
        // Esc, Enter and Ctrl+C are reserved, so they never resolve to an action.
        let action = self.keys.action(config::Context::Normal, &event);
        if interrupt || (action == Some(Action::Quit) && self.modal.is_none()) {
            if self.comments.dirty {
                self.modal = Some(Modal::Comments(Panel::Quit));
                return Ok(false);
            }
            return Ok(true);
        }
        if matches!(self.modal, Some(Modal::Help(_)))
            && matches!(action, Some(Action::Help | Action::Quit))
        {
            self.modal = None;
            return Ok(false);
        }
        if self.modal.is_some() {
            return self.modal_key(&event);
        }
        match key {
            Esc => {
                self.search.clear();
                if self.comments.mark.take().is_none() && self.review.mark.take().is_none() {
                    self.focus = Focus::Files;
                }
            }
            Enter if self.focus == Focus::Files && self.review.docs.iter().any(|d| d.present) => {
                self.focus = self.review.preferred()
            }
            Enter if self.focus == Focus::Diff => {
                self.focus_source()?;
            }
            _ => {
                if let Some(action) = action {
                    self.run(action)?;
                }
            }
        }
        if self.modal.is_none()
            && self.semantic.trust.is_none()
            && matches!(self.focus, Focus::Old | Focus::New)
        {
            self.modal = Some(Modal::Trust(None));
        }
        Ok(false)
    }
    fn run(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Symbols => self.request(Request::Symbols)?,
            Action::Search => {
                self.focus_source()?;
                self.modal = Some(Modal::Search(Input::default()));
            }
            Action::GotoLine => {
                self.focus_source()?;
                self.modal = Some(Modal::Line(Input::default()));
            }
            Action::NextOccurrence | Action::PrevOccurrence => {
                let forward = action == Action::NextOccurrence;
                self.notice =
                    match self
                        .semantic
                        .occurrence(&mut self.review, self.focus, forward)?
                    {
                        Occurrence::Moved(i, n) => format!("Occurrence {i} of {n}"),
                        Occurrence::First(n) => format!("First occurrence · 1 of {n}"),
                        Occurrence::Last(n) => format!("Last occurrence · {n} of {n}"),
                    };
            }
            Action::Comments => self.modal = Some(Modal::Comments(Panel::List(0))),
            Action::Comment => {
                let location = self.comment_location()?;
                self.modal = Some(Modal::Comments(Panel::Edit {
                    index: None,
                    input: Input::default(),
                    location,
                }));
            }
            Action::Select => match self.focus {
                Focus::Old | Focus::New => {
                    let row = self.review.docs[self.review.side(self.focus)].row;
                    self.comments.mark = self.comments.mark.xor(Some(row));
                }
                Focus::Diff => self.review.mark = self.review.mark.xor(Some(self.review.patch.row)),
                Focus::Files => {}
            },
            Action::Help => self.modal = Some(Modal::Help(0)),
            Action::SearchNext | Action::SearchPrev => {
                self.find(action == Action::SearchNext, false)?
            }
            Action::PeekDefinition => self.request(Request::Lookup(Lookup::Definition))?,
            Action::References => self.request(Request::Lookup(Lookup::References))?,
            Action::Worktree | Action::Staged => {
                self.refresh(if action == Action::Worktree {
                    Mode::Working
                } else {
                    Mode::Staged
                })?;
                self.focus = Focus::Files;
            }
            Action::FindFile | Action::Branches | Action::Commits | Action::Stashes => {
                self.modal = Some(Modal::Pick(self.picker(action)?))
            }
            Action::Refresh => self.refresh(self.mode.clone())?,
            Action::Commit if !matches!(self.mode, Mode::Between(..)) => {
                self.modal = Some(Modal::Commit(Input::default()))
            }
            Action::Stage if self.comments.mark.is_some() => {
                self.notice = format!(
                    "{} comment · Esc clear selection",
                    self.keys.label(Action::Comment)
                )
            }
            Action::Stage => self.stage()?,
            Action::ToggleDiff => {
                if self.focus == Focus::Diff {
                    self.focus_source()?;
                }
                self.show_diff = !self.show_diff;
            }
            Action::NextPane | Action::PrevPane => {
                self.comments.mark = None;
                self.cycle(action == Action::NextPane);
            }
            Action::MatchBracket => {
                let s = self.focus_source()?;
                let r = &mut self.review;
                let doc = &mut r.docs[s];
                let at = (doc.row, doc.col);
                let brackets = &r.brackets[s];
                // On a bracket: its partner. Elsewhere: the end of the enclosing pair.
                let (row, col) = brackets
                    .partner(at)
                    .or_else(|| brackets.enclosing(at, false).map(|pair| pair.close))
                    .context("No enclosing bracket")?;
                doc.set(row, col);
                r.sync(s);
            }
            Action::ToggleFiles => {
                self.show_files = !self.show_files;
                if !self.show_files
                    && self.focus == Focus::Files
                    && self.review.docs.iter().any(|d| d.present)
                {
                    self.focus = self.review.preferred();
                }
            }
            Action::GrowPane | Action::ShrinkPane | Action::ResetPanes => {
                // Resize the focused side; from the file list, the previous (left) side.
                let left = match self.focus {
                    Focus::New => false,
                    Focus::Diff => self.review.side(self.focus) == 0,
                    Focus::Old | Focus::Files => true,
                };
                self.split = match action {
                    Action::ResetPanes => 50,
                    _ if (action == Action::GrowPane) == left => (self.split + 5).min(85),
                    _ => self.split.saturating_sub(5).max(15),
                };
                self.notice = format!("Previous {}% · Current {}%", self.split, 100 - self.split);
            }
            Action::NextHunk | Action::PrevHunk => {
                let forward = action == Action::NextHunk;
                if !self.review.hunk(forward) {
                    self.notice = match (self.review.hunks.is_empty(), forward) {
                        (true, _) => "No hunks",
                        (false, true) => "Last hunk",
                        (false, false) => "First hunk",
                    }
                    .into();
                }
            }
            _ => self.navigate(action),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_scroll_stays_within_the_drawn_range() {
        let mut details = Details::default();
        // 14 rows of content in 4 visible rows: scroll positions 0..=10.
        details.extent.set((10, 4));
        let mut at = |key| {
            details.scroll(key);
            details.scroll
        };
        assert_eq!(at(Up), 0);
        assert_eq!([at(Down), at(Down), at(PageDown)], [1, 2, 6]);
        assert_eq!([at(PageDown), at(PageDown), at(Down)], [10, 10, 10]);
        assert_eq!([at(PageUp), at(Home), at(End)], [6, 0, 10]);
    }
}
