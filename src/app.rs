use crate::{
    config::{self, Action as Key, Keymap},
    git::{File, Mode, Repo},
    lsp::Lookup,
    navigation::{self, Action, Peek},
    review::{Focus, Review},
    semantic::Semantic,
};
use anyhow::{Context, Result, ensure};
use crossterm::event::{
    KeyCode::{self, *},
    KeyEvent, KeyModifiers as Mod,
};

pub fn between(repo: &Repo, base: &str, tip: &str) -> Result<Mode> {
    let resolve = |rev: &str| -> Result<String> {
        Ok(repo
            .run(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{rev}^{{commit}}"),
            ])?
            .trim()
            .into())
    };
    Ok(Mode::Between(resolve(base)?, resolve(tip)?))
}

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
    pub query: String,
    pub selected: usize,
}
impl Picker {
    pub fn new(title: &'static str, items: Vec<(String, Choice)>) -> Self {
        Self {
            title,
            items,
            query: String::new(),
            selected: 0,
        }
    }
    pub fn matches(&self) -> impl Iterator<Item = &(String, Choice)> {
        let q = self.query.to_lowercase();
        self.items
            .iter()
            .filter(move |(label, _)| q.is_empty() || label.to_lowercase().contains(&q))
    }
}
pub(crate) mod comments;
use comments::{Comments, Panel};
pub enum Modal {
    Help(usize),
    Comments(Panel),
    Search(String),
    Line(String),
    Peek(Box<Peek>),
    Commit(String),
    Pick(Picker),
    Trust(Option<Action>),
    Waiting(u64, Action),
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
        let old_path = self.files.get(self.index).map(|f| &f.path);
        self.index = files
            .iter()
            .position(|f| Some(&f.path) == old_path)
            .unwrap_or(self.index.min(files.len().saturating_sub(1)));
        self.mode = mode;
        self.files = files;
        self.branch = self
            .repo
            .run(&["symbolic-ref", "--short", "-q", "HEAD"])
            .or_else(|_| self.repo.run(&["rev-parse", "--short", "HEAD"]))?
            .trim()
            .into();
        self.semantic.reset(&self.repo, &self.mode);
        self.load();
        Ok(())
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
            Choice::File(i) => {
                self.index = i;
                self.load();
            }
            Choice::Branch(branch) => self.refresh(between(&self.repo, &branch, "HEAD")?)?,
            Choice::Commit(parent, id) => {
                let base = if parent.is_empty() {
                    self.repo.run(&["mktree"])?.trim().to_owned()
                } else {
                    parent
                };
                self.refresh(Mode::Between(base, id))?;
            }
            Choice::Stash(id) => self.refresh(between(&self.repo, &format!("{id}^1"), &id)?)?,
            Choice::Jump(s, line, col) => {
                self.comments.mark = None;
                self.review.mark = None;
                self.focus = Focus::source(s);
                self.review.docs[s].jump(line, col);
                self.review.sync(s);
            }
        }
        Ok(())
    }
    fn picker(&self, key: Key) -> Result<Picker> {
        let (title, items) = match key {
            Key::FindFile => (
                "Find changed file",
                self.files
                    .iter()
                    .enumerate()
                    .map(|(i, f)| (f.path.clone(), Choice::File(i)))
                    .collect(),
            ),
            Key::Branches => (
                "Compare local branch to HEAD",
                self.repo
                    .run(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])?
                    .lines()
                    .map(|s| (s.into(), Choice::Branch(s.into())))
                    .collect(),
            ),
            Key::Commits => (
                "Review commit",
                self.repo
                    .run(&["log", "-200", "--format=%H%x09%P%x09%h %s"])?
                    .lines()
                    .filter_map(|l| {
                        let mut fields = l.splitn(3, '\t');
                        let id = fields.next()?.into();
                        let parent = fields
                            .next()?
                            .split_whitespace()
                            .next()
                            .unwrap_or_default()
                            .into();
                        Some((fields.next()?.into(), Choice::Commit(parent, id)))
                    })
                    .collect(),
            ),
            _ => (
                "Review stash",
                self.repo
                    .run(&["stash", "list", "--format=%H%x09%gd %s"])?
                    .lines()
                    .filter_map(|l| {
                        l.split_once('\t')
                            .map(|(id, name)| (name.into(), Choice::Stash(id.into())))
                    })
                    .collect(),
            ),
        };
        Ok(Picker::new(title, items))
    }
    fn modal_key(&mut self, key: KeyCode) -> Result<()> {
        if key == Esc {
            if matches!(self.modal, Some(Modal::Trust(_))) {
                self.focus = Focus::Files;
            }
            self.modal = None;
            return Ok(());
        }
        match self.modal.take().unwrap() {
            Modal::Help(scroll) => {
                let (w, h) = crossterm::terminal::size()?;
                let page = h.saturating_sub(3).max(1) as isize;
                let step = match key {
                    Char('?' | 'q') => return Ok(()),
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
                        if let Some(index) = self.files.iter().position(|f| {
                            let path = if s == 0 { &f.old_path } else { &f.path };
                            std::path::Path::new(path) == target
                        }) {
                            if self.index != index {
                                self.index = index;
                                self.load();
                            }
                            return self.choose(Choice::Jump(s, item.line, item.column));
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
                match key {
                    Char(c) => query.push(c),
                    Backspace => {
                        query.pop();
                    }
                    Enter => {
                        let repeat = query.is_empty() || query == self.search;
                        if !query.is_empty() {
                            self.search = query;
                        }
                        return self.find(true, !repeat);
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Search(query));
            }
            Modal::Line(mut number) => {
                match key {
                    Char(c) if c.is_ascii_digit() => number.push(c),
                    Backspace => {
                        number.pop();
                    }
                    Enter => {
                        let s = self.review.side(self.focus);
                        let doc = &mut self.review.docs[s];
                        let line = number.parse::<usize>().unwrap_or(0);
                        if (1..=doc.len()).contains(&line) {
                            doc.set(line - 1, 0);
                            self.review.sync(s);
                            return Ok(());
                        }
                        self.notice = format!("Enter a line from 1 to {}", doc.len());
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Line(number));
            }
            Modal::Commit(mut msg) => {
                match key {
                    Char(c) => msg.push(c),
                    Backspace => {
                        msg.pop();
                    }
                    Enter if !msg.trim().is_empty() => {
                        self.repo.run(&["commit", "-m", &msg])?;
                        self.refresh(Mode::Working)?;
                        self.notice = "Committed staged changes".into();
                        return Ok(());
                    }
                    _ => {}
                }
                self.modal = Some(Modal::Commit(msg));
            }
            Modal::Pick(mut picker) => {
                match key {
                    Up => picker.selected = picker.selected.saturating_sub(1),
                    Down => {
                        picker.selected =
                            (picker.selected + 1).min(picker.matches().count().saturating_sub(1))
                    }
                    Char(c) => {
                        picker.query.push(c);
                        picker.selected = 0;
                    }
                    Backspace => {
                        picker.query.pop();
                        picker.selected = 0;
                    }
                    Enter => {
                        if let Some((_, choice)) = picker.matches().nth(picker.selected) {
                            return self.choose(choice.clone());
                        }
                    }
                    _ => {}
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
            Modal::Comments(_) => unreachable!(),
        }
        Ok(())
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
                self.repo
                    .apply_lines(&r.patch.text, &range.collect::<Vec<_>>(), reverse)?;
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
    fn navigate(&mut self, action: Key) {
        let step = match action {
            Key::HalfPageDown | Key::HalfPageUp if self.focus != Focus::Files => {
                let height = crossterm::terminal::size().map_or(0, |(_, h)| h);
                let half = crate::ui::half_page(height, self.show_diff, self.focus);
                if action == Key::HalfPageDown {
                    half
                } else {
                    -half
                }
            }
            Key::Down => 1,
            Key::Up => -1,
            Key::PageUp => -12,
            Key::PageDown => 12,
            Key::LastLine => isize::MAX,
            Key::FirstLine => isize::MIN,
            _ => 0,
        };
        if self.focus == Focus::Files {
            let next = self
                .index
                .saturating_add_signed(step)
                .min(self.files.len().saturating_sub(1));
            if next != self.index {
                self.index = next;
                self.load();
            }
            return;
        }
        let r = &mut self.review;
        let s = r.side(self.focus);
        let diff = self.focus == Focus::Diff;
        if diff && step != 0 {
            r.from_patch_row(r.patch.row.saturating_add_signed(step));
            return;
        }
        let doc = if diff { &mut r.patch } else { &mut r.docs[s] };
        match action {
            Key::Left => doc.set(doc.row, doc.col.saturating_sub(1)),
            Key::Right => doc.set(doc.row, doc.col + 1),
            Key::LineStart => doc.set(doc.row, 0),
            Key::LineEnd => doc.set(doc.row, usize::MAX),
            Key::NextWord | Key::PrevWord => doc.word(action == Key::NextWord),
            _ if step != 0 => doc.set(doc.row.saturating_add_signed(step), doc.col),
            _ => return,
        }
        if !diff {
            r.sync(s);
        } else {
            let (row, col) = (r.patch.row, r.patch.col);
            r.from_patch_row(row);
            r.patch.set(row, col);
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
        ensure!(!self.search.is_empty(), "Ctrl+F to search this file");
        let s = self.focus_source()?;
        let doc = &mut self.review.docs[s];
        ensure!(
            navigation::find(doc, &self.search, forward, include_cursor),
            "No match for {}",
            self.search
        );
        self.notice = format!(
            "{} · line {} · n next / N previous",
            self.search,
            doc.row + 1
        );
        self.review.sync(s);
        Ok(())
    }
    fn request(&mut self, action: Action) -> Result<()> {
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
        if !interrupt && matches!(self.modal, Some(Modal::Comments(_))) {
            return self.comment_key(event);
        }
        // Esc, Enter and Ctrl+C are reserved, so they never resolve to an action.
        let action = self.keys.action(config::Context::Normal, &event);
        if interrupt || (action == Some(Key::Quit) && self.modal.is_none()) {
            if self.comments.dirty {
                self.modal = Some(Modal::Comments(Panel::Quit));
                return Ok(false);
            }
            return Ok(true);
        }
        if matches!(self.modal, Some(Modal::Help(_)))
            && matches!(action, Some(Key::Help | Key::Quit))
        {
            self.modal = None;
            return Ok(false);
        }
        if self.modal.is_some() {
            self.modal_key(key)?;
            return Ok(false);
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
                self.focus = Focus::source(self.review.side(self.focus));
                self.review.mark = None;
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
    fn run(&mut self, action: Key) -> Result<()> {
        match action {
            Key::Symbols => self.request(Action::Symbols)?,
            Key::Search => {
                self.focus_source()?;
                self.modal = Some(Modal::Search(String::new()));
            }
            Key::GotoLine => {
                self.focus_source()?;
                self.modal = Some(Modal::Line(String::new()));
            }
            Key::NextOccurrence | Key::PrevOccurrence => {
                let forward = action == Key::NextOccurrence;
                use crate::semantic::Occurrence;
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
            Key::Comments => self.modal = Some(Modal::Comments(Panel::List(0))),
            Key::Comment => {
                self.comment_location()?;
                self.modal = Some(Modal::Comments(Panel::Edit {
                    index: None,
                    text: String::new(),
                    cursor: 0,
                }));
            }
            Key::Select if matches!(self.focus, Focus::Old | Focus::New) => {
                let row = self.review.docs[self.review.side(self.focus)].row;
                self.comments.mark = if self.comments.mark.is_some() {
                    None
                } else {
                    Some(row)
                };
            }
            Key::Help => self.modal = Some(Modal::Help(0)),
            Key::SearchNext | Key::SearchPrev => self.find(action == Key::SearchNext, false)?,
            Key::PeekDefinition => self.request(Action::Lookup(Lookup::Definition))?,
            Key::References => self.request(Action::Lookup(Lookup::References))?,
            Key::Worktree | Key::Staged => {
                self.refresh(if action == Key::Worktree {
                    Mode::Working
                } else {
                    Mode::Staged
                })?;
                self.focus = Focus::Files;
            }
            Key::FindFile | Key::Branches | Key::Commits | Key::Stashes => {
                self.modal = Some(Modal::Pick(self.picker(action)?))
            }
            Key::Refresh => self.refresh(self.mode.clone())?,
            Key::Commit if !matches!(self.mode, Mode::Between(..)) => {
                self.modal = Some(Modal::Commit(String::new()))
            }
            Key::Stage if self.comments.mark.is_some() => {
                self.notice = format!(
                    "{} comment · Esc clear selection",
                    self.keys.label(Key::Comment)
                )
            }
            Key::Stage => self.stage()?,
            Key::ToggleDiff => {
                self.show_diff = !self.show_diff;
                if self.focus == Focus::Diff {
                    self.focus = Focus::source(self.review.side(self.focus));
                    self.review.mark = None;
                }
            }
            Key::Select if self.focus == Focus::Diff => {
                self.review.mark = if self.review.mark.is_none() {
                    Some(self.review.patch.row)
                } else {
                    None
                }
            }
            Key::NextPane | Key::PrevPane => {
                self.comments.mark = None;
                self.cycle(action == Key::NextPane);
            }
            Key::MatchBracket => {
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
            Key::ToggleFiles => {
                self.show_files = !self.show_files;
                if !self.show_files
                    && self.focus == Focus::Files
                    && self.review.docs.iter().any(|d| d.present)
                {
                    self.focus = self.review.preferred();
                }
            }
            Key::GrowPane | Key::ShrinkPane | Key::ResetPanes => {
                // Resize the focused side; from the file list, the previous (left) side.
                let left = match self.focus {
                    Focus::New => false,
                    Focus::Diff => self.review.side(self.focus) == 0,
                    Focus::Old | Focus::Files => true,
                };
                self.split = match action {
                    Key::ResetPanes => 50,
                    _ if (action == Key::GrowPane) == left => (self.split + 5).min(85),
                    _ => self.split.saturating_sub(5).max(15),
                };
                self.notice = format!("Previous {}% · Current {}%", self.split, 100 - self.split);
            }
            Key::NextHunk | Key::PrevHunk => {
                let forward = action == Key::NextHunk;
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
