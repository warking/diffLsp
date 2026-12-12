use crate::{
    config::{self, Action, Keymap},
    git::{Comparison, File, Mode, Repo},
    lsp::Lookup,
    navigation::{self, Peek, Request},
    review::{Focus, Review},
    semantic::{Occurrence, Semantic},
};
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode::*, KeyEvent, KeyModifiers as Mod};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

const CACHE_MAX_ENTRIES: usize = 16;
const CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const FILE_LOAD_DELAY: Duration = Duration::from_millis(30);

// Only immutable comparisons are cached. File indices are stable until refresh.
#[derive(Default)]
struct ComparisonCache {
    entries: VecDeque<(usize, Comparison)>,
    bytes: usize,
}

impl ComparisonCache {
    fn get(&mut self, index: usize) -> Option<Comparison> {
        let pos = self.entries.iter().position(|(i, _)| *i == index)?;
        let entry = self.entries.remove(pos)?;
        let comparison = entry.1.clone();
        self.entries.push_back(entry);
        Some(comparison)
    }

    fn insert(&mut self, index: usize, comparison: &Comparison) {
        let size = comparison.byte_len();
        if size > CACHE_MAX_BYTES {
            return;
        }
        while self.entries.len() >= CACHE_MAX_ENTRIES || self.bytes + size > CACHE_MAX_BYTES {
            let Some((_, oldest)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= oldest.byte_len();
        }
        self.bytes += size;
        self.entries.push_back((index, comparison.clone()));
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

pub(crate) mod comments;
mod input;
mod picker;
mod watch;
use comments::{Comments, Panel};
pub use input::Input;
pub use picker::{Choice, Details, Picker};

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
    /// Active header view among 1–5 (`None` for CLI `BASE TIP` comparisons).
    pub view: Option<Action>,
    pub files: Vec<File>,
    pub index: usize,
    /// Index of the file currently loaded in `review` (may trail `index` while
    /// scrolling the file list).
    loaded: Option<usize>,
    /// When a deferred file-list selection should be loaded.
    load_due: Option<Instant>,
    cache: ComparisonCache,
    watch: Option<watch::Watch>,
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
    pub current_line: config::CurrentLine,
}

impl App {
    pub fn new(
        repo: Repo,
        mode: Mode,
        show_diff: bool,
        trust: Option<bool>,
        config: config::Config,
    ) -> Result<Self> {
        let mut a = Self {
            repo,
            branch: String::new(),
            mode,
            view: None,
            files: vec![],
            index: 0,
            loaded: None,
            load_due: None,
            cache: ComparisonCache::default(),
            watch: None,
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
            keys: config.keys,
            current_line: config.current_line,
        };
        let mut files = a.repo.files(&a.mode)?;
        if matches!(a.mode, Mode::Working) && files.is_empty() {
            let staged = a.repo.files(&Mode::Staged)?;
            if !staged.is_empty() {
                a.mode = Mode::Staged;
                files = staged;
            }
        }
        a.set_comparison(a.mode.clone(), None, files)?;
        Ok(a)
    }
    fn refresh(&mut self, mode: Mode, view: Option<Action>) -> Result<()> {
        let files = self.repo.files(&mode)?;
        self.set_comparison(mode, view, files)
    }
    fn set_comparison(&mut self, mode: Mode, view: Option<Action>, files: Vec<File>) -> Result<()> {
        let branch = self.repo.head_name()?;
        let watch = matches!(mode, Mode::Working)
            .then(|| watch::Watch::new(&self.repo))
            .transpose()?;
        self.watch = watch;
        self.cache.clear();
        self.index = self.selection_in(&files);
        self.view = match &mode {
            Mode::Working => Some(Action::Worktree),
            Mode::Staged => Some(Action::Staged),
            Mode::Between(..) => view,
        };
        self.mode = mode;
        self.files = files;
        self.branch = branch;
        self.load_preview(true);
        Ok(())
    }
    fn selection_in(&self, files: &[File]) -> usize {
        let selected = self.files.get(self.index).map(|f| &f.path);
        files
            .iter()
            .position(|f| Some(&f.path) == selected)
            .unwrap_or(self.index.min(files.len().saturating_sub(1)))
    }
    /// Path of the file currently loaded in `review`, if any.
    pub fn loaded_path(&self) -> Option<&str> {
        self.loaded
            .and_then(|i| self.files.get(i))
            .map(|f| f.path.as_str())
    }
    /// Next poll duration so deferred file loads fire promptly without extra lag.
    pub fn poll_timeout(&self) -> Duration {
        let max = Duration::from_millis(50);
        match self.load_due {
            Some(due) => due.saturating_duration_since(Instant::now()).min(max),
            None => max,
        }
    }
    /// Even cache hits need parsing and highlighting. Skip intermediate previews.
    fn select_file(&mut self, i: usize) {
        if i == self.index {
            return;
        }
        self.index = i;
        self.load_due = (self.loaded != Some(i)).then(|| Instant::now() + FILE_LOAD_DELAY);
    }
    /// Ensures the currently selected file is loaded before inspecting `review`.
    fn flush_load(&mut self) {
        if self.loaded != Some(self.index) && !self.files.is_empty() {
            self.load();
        }
    }
    /// Selects file `i`, loading it unless already selected and loaded.
    fn open_file(&mut self, i: usize) {
        self.select_file(i);
        self.flush_load();
    }
    fn clear_marks(&mut self) {
        self.comments.mark = None;
        self.review.mark = None;
    }
    fn load(&mut self) {
        self.load_preview(false);
    }
    fn load_preview(&mut self, new_comparison: bool) {
        self.load_due = None;
        self.comments.mark = None;
        self.search.clear();
        self.review = Review::default();
        let index_changed = self
            .watch
            .as_mut()
            .is_some_and(|watch| watch.record(&self.repo, self.files.get(self.index)));
        if new_comparison || index_changed {
            self.semantic.reset(&self.repo, &self.mode);
        } else {
            self.semantic.close_file();
        }
        let Some(f) = self.files.get(self.index) else {
            self.loaded = None;
            self.focus = Focus::Files;
            return;
        };
        self.loaded = Some(self.index);
        let loaded = if matches!(self.mode, Mode::Between(..)) {
            match self.cache.get(self.index) {
                Some(c) => Ok(c),
                None => self
                    .repo
                    .load(&self.mode, f)
                    .inspect(|c| self.cache.insert(self.index, c)),
            }
        } else {
            self.repo.load(&self.mode, f)
        };
        match loaded {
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
            Choice::Branch(branch) => {
                self.refresh(self.repo.between(&branch, "HEAD")?, Some(Action::Branches))?
            }
            Choice::Commit(parent, id) => {
                let base = if parent.is_empty() {
                    self.repo.empty_tree()?
                } else {
                    parent
                };
                self.refresh(Mode::Between(base, id), Some(Action::Commits))?;
            }
            Choice::Stash(id) => self.refresh(
                self.repo.between(&format!("{id}^1"), &id)?,
                Some(Action::Stashes),
            )?,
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
                        self.refresh(Mode::Working, None)?;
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
                if let Some(index) = picker.key(event) {
                    self.choose(picker.items.swap_remove(index).1)?;
                } else {
                    self.modal = Some(Modal::Pick(picker));
                }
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
        self.refresh(self.mode.clone(), self.view)?;
        self.notice = if reverse { "Unstaged" } else { "Staged" }.into();
        Ok(())
    }
    fn cycle(&mut self, forward: bool) {
        let r = &self.review;
        let mut panes = [Focus::Files, Focus::Old, Focus::New, Focus::Diff];
        if !forward {
            panes.reverse();
        }
        let current = panes.iter().position(|&f| f == self.focus).unwrap();
        panes.rotate_left(current + 1);
        self.focus = panes
            .into_iter()
            .find(|&focus| match focus {
                Focus::Files => true,
                Focus::Old | Focus::New => r.docs[r.side(focus)].present,
                Focus::Diff => self.show_diff && !r.rows.is_empty(),
            })
            .unwrap();
        self.review.mark = None;
    }
    fn navigate(&mut self, action: Action) {
        let step = match action {
            Action::HalfPageDown | Action::HalfPageUp if self.focus != Focus::Files => {
                let (width, height) = crossterm::terminal::size().unwrap_or_default();
                let half = crate::ui::half_page(self, width, height);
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
            self.select_file(next);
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
        let mut dirty = self.poll_worktree();
        if self.load_due.is_some_and(|due| Instant::now() >= due) {
            self.load();
            dirty = true;
        }
        let Some(file) = self.loaded.and_then(|i| self.files.get(i)) else {
            return dirty;
        };
        let colors_changed = self.review.poll_colors();
        self.semantic.tick(
            file,
            &self.review,
            self.focus,
            &mut self.modal,
            &mut self.notice,
        ) || colors_changed
            || dirty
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
        // Only list movement can skip the preview. All other commands see the
        // selected file, even if the timer hasn't fired yet.
        if self.focus == Focus::Files
            && let Some(
                movement @ (Action::Down
                | Action::Up
                | Action::PageDown
                | Action::PageUp
                | Action::FirstLine
                | Action::LastLine),
            ) = action
        {
            self.navigate(movement);
            return Ok(false);
        }
        self.flush_load();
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
                self.refresh(
                    if action == Action::Worktree {
                        Mode::Working
                    } else {
                        Mode::Staged
                    },
                    None,
                )?;
                self.focus = Focus::Files;
            }
            Action::FindFile | Action::Branches | Action::Commits | Action::Stashes => {
                self.modal = Some(Modal::Pick(self.picker(action)?))
            }
            Action::Refresh => self.refresh(self.mode.clone(), self.view)?,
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
    fn comparison_cache_lru_and_clear() {
        let mut cache = ComparisonCache::default();
        let c = Comparison {
            old: None,
            new: Some("body".into()),
            patch: "patch".into(),
        };
        for i in 0..=CACHE_MAX_ENTRIES {
            cache.insert(i, &c);
        }
        assert!(cache.get(0).is_none());
        let hit = cache.get(1).unwrap();
        assert!(std::sync::Arc::ptr_eq(&hit.patch, &c.patch));
        cache.insert(CACHE_MAX_ENTRIES + 1, &c);
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        cache.clear();
        assert!(cache.get(1).is_none());
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn file_list_navigation_defers_load_and_flushes_on_enter() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(repo.root.join("a.txt"), "aaa\n")?;
        std::fs::write(repo.root.join("b.txt"), "bbb\n")?;
        std::fs::write(repo.root.join("c.txt"), "ccc\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        assert_eq!(app.index, 0);
        assert_eq!(app.loaded, Some(0));
        assert!(app.load_due.is_none());

        // Moving twice in the file list only moves selection and defers loading.
        app.key(KeyEvent::new(Char('j'), Mod::NONE))?;
        app.key(KeyEvent::new(Char('j'), Mod::NONE))?;
        assert_eq!(app.index, 2);
        assert_eq!(app.loaded, Some(0));
        assert!(app.load_due.is_some());

        // Returning to the already-loaded file cancels the pending load.
        app.key(KeyEvent::new(Char('k'), Mod::NONE))?;
        app.key(KeyEvent::new(Char('k'), Mod::NONE))?;
        assert_eq!(app.index, 0);
        assert_eq!(app.loaded, Some(0));
        assert!(app.load_due.is_none());

        // Moving to c.txt then pressing Enter flushes the load before focusing.
        app.key(KeyEvent::new(Char('j'), Mod::NONE))?;
        app.key(KeyEvent::new(Char('j'), Mod::NONE))?;
        assert!(app.load_due.is_some());
        app.key(KeyEvent::new(Enter, Mod::NONE))?;
        assert_eq!(app.loaded, Some(2));
        assert!(app.load_due.is_none());
        assert_eq!(app.focus, Focus::New);
        assert_eq!(app.review.docs[1].text.as_ref(), "ccc\n");

        // Returning must pick up external edits, even when status is unchanged.
        std::fs::write(app.repo.root.join("a.txt"), "AAA\n")?;
        app.key(KeyEvent::new(Esc, Mod::NONE))?;
        app.key(KeyEvent::new(Char('g'), Mod::NONE))?;
        assert_eq!(app.index, 0);
        assert_eq!(app.loaded, Some(2));
        assert!(
            app.refresh(Mode::Between("invalid".into(), "HEAD".into()), None)
                .is_err()
        );
        assert!(app.load_due.is_some());
        app.key(KeyEvent::new(Enter, Mod::NONE))?;
        assert_eq!(app.loaded, Some(0));
        assert!(app.load_due.is_none());
        assert_eq!(app.review.docs[1].text.as_ref(), "AAA\n");
        Ok(())
    }
}
