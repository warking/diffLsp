use crate::{
    config::{self, Action, Keymap},
    git::{COMMIT_PAGE, Comparison, File, Mode, Repo},
    lsp::Lookup,
    navigation::{self, Peek, Request},
    review::{Focus, Review},
    semantic::Semantic,
};
use anyhow::{Context, Result, ensure};
use crossterm::event::{KeyCode::*, KeyEvent, KeyModifiers as Mod};
use std::{
    collections::VecDeque,
    thread,
    time::{Duration, Instant},
};

const CACHE_MAX_ENTRIES: usize = 16;
const CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

// Only immutable, repository-relative pairs can survive a comparison switch.
#[derive(Default)]
struct ComparisonCache {
    entries: VecDeque<(Mode, File, Comparison)>,
    bytes: usize,
}

impl ComparisonCache {
    fn get(&mut self, mode: &Mode, file: &File) -> Option<Comparison> {
        let pos = self
            .entries
            .iter()
            .position(|(m, f, _)| m == mode && f == file)?;
        let entry = self.entries.remove(pos)?;
        let comparison = entry.2.clone();
        self.entries.push_back(entry);
        Some(comparison)
    }

    fn insert(&mut self, mode: &Mode, file: &File, comparison: &Comparison) {
        let size = comparison.byte_len();
        if size > CACHE_MAX_BYTES {
            return;
        }
        while self.entries.len() >= CACHE_MAX_ENTRIES || self.bytes + size > CACHE_MAX_BYTES {
            let Some((_, _, oldest)) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= oldest.byte_len();
        }
        self.bytes += size;
        self.entries
            .push_back((mode.clone(), file.clone(), comparison.clone()));
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

pub(crate) mod comments;
mod history;
mod input;
mod picker;
mod session;
mod tabs;
pub use tabs::Tab;
mod watch;
use comments::{Comments, Panel};
pub use input::Input;
pub use picker::{BranchFilter, Choice, Details, Picker, SymbolOrder};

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

/// A quit prompt can cover a running commit without taking ownership of it.
struct PendingCommit {
    message: Input,
    job: thread::JoinHandle<Result<()>>,
}

/// A key that would lose work, armed by its first press and done by a second.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Discard {
    /// Esc in the comment editor.
    Close,
    /// Ctrl+C with a draft or a commit running.
    Quit,
    /// The configured quit key with a retained commit message.
    QuitKey,
}

/// Keep history anchored at the selected tip even when browsing older commits.
#[derive(Clone, PartialEq)]
struct ReviewBranch {
    reference: String,
    tip: String,
}

pub struct App {
    pub repo: Repo,
    pub branch: String,
    review_branch: Option<ReviewBranch>,
    /// Page hint for reopening B without walking from HEAD to the chosen base.
    base_page: usize,
    branch_filter: BranchFilter,
    symbol_order: SymbolOrder,
    pub mode: Mode,
    /// Active header view among 1–5 (`None` for CLI `BASE TIP` comparisons).
    pub view: Option<Action>,
    pub files: Vec<File>,
    pub index: usize,
    /// Displayed file, independent of the sidebar (which lists changes only).
    loaded: Option<File>,
    /// The comparison `review` was loaded in.
    review_mode: Mode,
    /// Recently shown reviews, reused while their content is unchanged.
    parked: session::Parked,
    group: tabs::Group,
    suspended: Vec<session::Session>,
    history: history::History,
    /// Open-file names of the last commit pair.
    paths: Option<(Mode, Vec<String>)>,
    /// The list's highlighted path when the active tab was left for the list:
    /// Enter returns to the tab only while the list still highlights it.
    list_mark: Option<String>,
    /// Watch stamps taken before reading the review about to be shown.
    read_stamps: Option<watch::ReadStamps>,
    /// Language servers of recently left comparisons, oldest first.
    servers: VecDeque<session::Servers>,
    /// What the shown comparison's server snapshots were taken from.
    basis: session::Basis,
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
    /// Resized file list width in columns; `None` sizes it to the terminal.
    pub files_width: Option<u16>,
    /// Resized unified diff height in rows; `None` sizes it to the terminal.
    pub diff_height: Option<u16>,
    pub notice: String,
    pub modal: Option<Modal>,
    /// The quit prompt covers the active dialog until the user decides.
    pub confirming_quit: bool,
    pub semantic: Semantic,
    pub search: String,
    pub comments: Comments,
    /// A commit message closed with Esc, offered again on the next commit.
    commit_draft: Input,
    pending_commit: Option<PendingCommit>,
    /// The discarding key pressed just before, so pressing it again confirms.
    armed: Option<Discard>,
    /// A hunk disappeared and focus fell back to the list. Ignore repeated
    /// stage keys until the user has had a chance to choose a new target.
    stage_blocked: bool,
    /// Whether focusing a source pane has already offered the trust prompt.
    trust_prompted: bool,
    pub keys: Keymap,
    pub preferences: config::View,
    pub popup: config::PopupSize,
    /// Set while a resizable popup changed size; saved once when it closes.
    popup_dirty: bool,
    /// Optional override for where popup dimensions are saved (used by tests).
    popup_path: Option<std::path::PathBuf>,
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
            review_branch: None,
            base_page: 0,
            branch_filter: config.view.branch_filter,
            symbol_order: config.view.symbol_order,
            mode,
            view: None,
            files: vec![],
            index: 0,
            loaded: None,
            review_mode: Mode::Working,
            parked: Default::default(),
            group: Default::default(),
            suspended: Vec::new(),
            history: Default::default(),
            paths: None,
            list_mark: None,
            read_stamps: None,
            servers: VecDeque::new(),
            basis: Default::default(),
            load_due: None,
            cache: ComparisonCache::default(),
            watch: None,
            focus: Focus::Files,
            review: Review::default(),
            show_diff: show_diff && config.view.show_diff,
            show_files: config.view.show_files,
            split: config.view.split,
            files_width: config.view.files_width,
            diff_height: config.view.diff_height,
            notice: String::new(),
            modal: None,
            confirming_quit: false,
            semantic: Semantic::new(trust, config.lsp),
            search: String::new(),
            comments: Comments {
                clipboard: config.clipboard,
                ..Comments::default()
            },
            commit_draft: Input::default(),
            pending_commit: None,
            armed: None,
            stage_blocked: false,
            trust_prompted: false,
            keys: config.keys,
            preferences: config.view,
            popup: config.popup,
            popup_dirty: false,
            popup_path: None,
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
        if !a.show_files && a.review.docs.iter().any(|d| d.present) {
            a.enter_from_files()?;
        }
        Ok(a)
    }
    pub fn review_branch(&self) -> Option<&str> {
        self.review_branch
            .as_ref()
            .map(|branch| picker::branch_name(&branch.reference))
    }

    fn refresh(&mut self, mode: Mode, view: Option<Action>) -> Result<()> {
        // Refreshing from the file list (r, whole-file staging) stays there.
        let sidebar = self.focus == Focus::Files && mode == self.mode;
        let files = self.repo.files(&mode)?;
        self.set_comparison(mode, view, files)?;
        if sidebar {
            self.focus = Focus::Files;
        }
        Ok(())
    }
    /// Opens the previewed file in a tab, so that staging its last hunk leaves
    /// it shown: a repeated stage key must not reach the next file.
    fn pin_preview(&mut self) {
        if self.active_tab().is_none()
            && let Some(file) = &self.loaded
        {
            self.group.activate(file);
        }
    }
    /// Closes a modal; a peek reader's server goes back to the warm pool.
    fn drop_modal(&mut self, modal: Modal) {
        if let Modal::Peek(mut peek) = modal
            && let Some(reader) = peek.expanded.take()
        {
            self.semantic.release_reader(reader.client, peek.side);
        }
    }
    fn set_comparison(&mut self, mode: Mode, view: Option<Action>, files: Vec<File>) -> Result<()> {
        self.recorded(|app| {
            app.prepare_comparison(mode, view, files)?;
            app.restore_view();
            Ok(())
        })
    }
    fn prepare_comparison(
        &mut self,
        mode: Mode,
        view: Option<Action>,
        files: Vec<File>,
    ) -> Result<()> {
        let branch = self.repo.head_name()?;
        let interval = self.preferences.watch_interval;
        let watch = (!interval.is_zero() && matches!(mode, Mode::Working | Mode::Base(_)))
            .then(|| watch::Watch::new(&self.repo, mode.clone(), interval))
            .transpose()?;
        self.install_comparison(mode, view, files, branch, watch);
        Ok(())
    }
    fn selection_in(&self, files: &[File]) -> usize {
        if let Some(selected) = self.files.get(self.index) {
            // A deletion and an untracked replacement can share a path.
            if let Some(i) = files.iter().position(|f| f == selected) {
                return i;
            }
            if let Some(i) = files
                .iter()
                .position(|f| f.valid_path == selected.valid_path && f.path == selected.path)
            {
                return i;
            }
        }
        self.index.min(files.len().saturating_sub(1))
    }
    /// Path of the file currently loaded in `review`, if any.
    pub fn loaded_path(&self) -> Option<&str> {
        self.current_file().map(|f| f.path.as_str())
    }
    pub fn current_file(&self) -> Option<&File> {
        self.loaded.as_ref()
    }
    pub fn preview_pending(&self) -> bool {
        self.load_due.is_some()
    }
    /// Next poll duration so deferred file loads fire promptly without extra lag.
    pub fn poll_timeout(&self) -> Duration {
        let max = Duration::from_millis(50);
        match self.load_due.filter(|_| !self.confirming_quit) {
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
        self.load_due = (self.current_file() != self.files.get(i))
            .then(|| Instant::now() + self.preferences.preview_delay);
    }
    fn flush_load(&mut self) {
        if self.load_due.is_some() {
            self.load();
        }
    }
    fn clear_marks(&mut self) {
        self.comments.mark = None;
        self.review.mark = None;
    }
    fn choose(&mut self, choice: Choice) -> Result<()> {
        match choice {
            Choice::File(i) => self.open_file(i)?,
            Choice::Path(path) => self.open_path(&path)?,
            Choice::Tab(mode, index) => self.switch_tab(mode, index)?,
            Choice::Branch(reference) => {
                let tip = self.repo.resolve(&reference, "commit")?;
                let head = self.repo.resolve("HEAD", "commit")?;
                self.refresh(Mode::Between(tip.clone(), head), Some(Action::Branches))?;
                self.review_branch = Some(ReviewBranch { reference, tip });
            }
            Choice::Commit(commit) => {
                let base = if commit.parent.is_empty() {
                    self.repo.empty_tree()?
                } else {
                    commit.parent
                };
                self.refresh(Mode::Between(base, commit.id), Some(Action::Commits))?;
            }
            Choice::Base(commit) => {
                self.refresh(Mode::Base(commit.id), None)?;
            }
            Choice::Stash(id) => self.refresh(
                self.repo.between(&format!("{id}^1"), &id)?,
                Some(Action::Stashes),
            )?,
            Choice::Jump(s, line, col) => self.recorded(|app| {
                app.clear_marks();
                app.focus = Focus::source(s);
                app.review.docs[s].jump(line, col);
                app.review.sync(s);
                Ok(())
            })?,
        }
        Ok(())
    }
    fn picker(&mut self, key: Action) -> Result<Picker> {
        let (title, items) = match key {
            Action::OpenTabs => return Ok(self.tab_picker()),
            Action::OpenFile => (
                "Open repository file",
                self.repository_paths()?
                    .into_iter()
                    .map(|path| (path.clone(), Choice::Path(path)))
                    .collect(),
            ),
            Action::FindFile => (
                "Find changed file",
                self.files
                    .iter()
                    .enumerate()
                    .map(|(i, f)| (f.path.clone(), Choice::File(i)))
                    .collect(),
            ),
            Action::Branches => {
                return Ok(Picker::branches(self.repo.branches()?, self.branch_filter));
            }
            Action::Commits => {
                let tip = match &self.review_branch {
                    Some(branch) => branch.tip.clone(),
                    None => self.repo.resolve("HEAD", "commit")?,
                };
                return Picker::commits(&self.repo, "Review commit", tip, 0, Choice::Commit);
            }
            Action::WorktreeBase => {
                let head = self.repo.resolve("HEAD", "commit")?;
                let title = "Compare worktree to commit";
                if let Mode::Base(base) = &self.mode {
                    let mut picker = Picker::commits(
                        &self.repo,
                        title,
                        head.clone(),
                        self.base_page,
                        Choice::Base,
                    )?;
                    if let Some(i) = picker
                        .items
                        .iter()
                        .position(|(_, c)| c.commit().is_some_and(|c| &c.id == base))
                    {
                        picker.selected = i;
                        return Ok(picker);
                    }
                    if self.base_page == 0 {
                        return Ok(picker);
                    }
                }
                return Picker::commits(&self.repo, title, head, 0, Choice::Base);
            }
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
    /// Handles a key for the open modal after global quit handling.
    fn modal_key(&mut self, event: &KeyEvent) -> Result<()> {
        let key = event.code;
        let modal = self.modal.take().unwrap();
        // Comment panels handle Esc themselves.
        if key == Esc && !matches!(modal, Modal::Comments(_)) {
            match modal {
                Modal::Trust(_) => {
                    self.trust_prompted = true;
                    self.notice = "Language servers skipped · LSP actions will ask again".into();
                }
                Modal::Commit(msg) if !msg.text.trim().is_empty() => {
                    self.commit_draft = msg;
                    self.notice = "Commit message kept for the next commit".into();
                    return Ok(());
                }
                _ => {}
            }
            self.drop_modal(modal);
            return Ok(());
        }
        match modal {
            Modal::Comments(panel) => return self.comment_key(panel, event),
            Modal::Help(scroll) => {
                self.modal = Some(Modal::Help(scroll));
                let Some(action) = self.keys.action(config::Context::Normal, event) else {
                    return Ok(());
                };
                let (w, h) = crossterm::terminal::size()?;
                let area = ratatui::layout::Rect::new(0, 0, w, h);
                let page = area.height.saturating_sub(3).max(1) as isize;
                let step = Self::list_step(action, page);
                let max = crate::ui::help::max_scroll(area, &self.keys);
                self.modal = Some(Modal::Help(
                    scroll.min(max).saturating_add_signed(step).min(max),
                ));
            }
            Modal::Peek(mut peek) => {
                if (key == Enter && matches!(peek.action, Request::GotoDefinition))
                    || self.keys.action(config::Context::Peek, event) == Some(Action::OpenLocation)
                {
                    if let Err(error) = self.open_peek(&peek) {
                        self.modal = Some(Modal::Peek(peek));
                        return Err(error);
                    }
                    self.drop_modal(Modal::Peek(peek));
                    return Ok(());
                }
                let result = self.peek_key(&mut peek, event);
                self.modal = Some(Modal::Peek(peek));
                result?;
            }
            Modal::Search(mut query) => {
                if key == Enter {
                    let query = query.text;
                    let repeat = query.is_empty() || query == self.search;
                    if !query.is_empty() {
                        self.search = query;
                    }
                    return self.find(true, !repeat);
                }
                query.key(event);
                self.modal = Some(Modal::Search(query));
            }
            Modal::Line(mut number) => {
                match key {
                    Char(c) if !c.is_ascii_digit() => {}
                    Enter => {
                        let s = self.review.side(self.focus);
                        let doc = &self.review.docs[s];
                        let line = number.text.parse::<usize>().unwrap_or(0);
                        if (1..=doc.len()).contains(&line) {
                            return self.recorded(|app| {
                                app.review.docs[s].set(line - 1, 0);
                                app.finish_source_move(s);
                                Ok(())
                            });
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
                        // Hooks and signing can take a while: keep drawing.
                        let repo = self.repo.clone();
                        let text = msg.text.clone();
                        let job = thread::spawn(move || repo.commit(&text));
                        self.pending_commit = Some(PendingCommit { message: msg, job });
                        return Ok(());
                    }
                    Enter => self.notice = "Enter a commit message".into(),
                    _ if self.keys.action(config::Context::CommentEditor, event)
                        == Some(Action::CommentNewline) =>
                    {
                        msg.paste("\n")
                    }
                    _ => {
                        msg.key(event);
                    }
                }
                self.modal = Some(Modal::Commit(msg));
            }
            Modal::Pick(picker) if picker.is_open_files() => self.tab_picker_key(picker, event)?,
            Modal::Pick(mut picker) => {
                let picked = match picker.pick(&self.repo, event, &self.keys) {
                    Ok(picked) => picked,
                    Err(error) => {
                        self.modal = Some(Modal::Pick(picker));
                        return Err(error);
                    }
                };
                if let Some(index) = picked {
                    if matches!(picker.items[index].1, Choice::Base(_)) {
                        let (offset, _, _) = picker.commit_range().unwrap();
                        self.base_page = offset + index / COMMIT_PAGE * COMMIT_PAGE;
                    }
                    self.choose(picker.items.swap_remove(index).1)?;
                } else {
                    if let Some(filter) = picker.branch_filter {
                        self.branch_filter = filter;
                    }
                    if let Some(order) = picker.symbol_order() {
                        self.symbol_order = order;
                    }
                    self.modal = Some(Modal::Pick(picker));
                }
            }
            Modal::Trust(action) => match key {
                Char('y' | 'Y') => {
                    self.semantic.trust = Some(true);
                    if let Some(action) = action {
                        self.request(action)?;
                    }
                }
                Char('n' | 'N') => {
                    self.semantic.trust = Some(false);
                    self.notice =
                        "Language servers disabled · restart with --trust to enable".into();
                }
                _ => {
                    self.notice = "Press y to allow, n to disable, or Esc to skip for now".into();
                    self.modal = Some(Modal::Trust(action));
                }
            },
            m @ Modal::Waiting(..) => self.modal = Some(m),
        }
        Ok(())
    }
    fn stage(&mut self) -> Result<()> {
        ensure!(
            matches!(self.mode, Mode::Working | Mode::Staged),
            "Revision comparisons are read-only"
        );
        let reverse = matches!(self.mode, Mode::Staged);
        if self.focus == Focus::Files {
            let file = self.files.get(self.index).context("No file selected")?;
            self.repo.toggle(file)?;
        } else {
            let file = self.current_file().context("No file selected")?;
            ensure!(
                file.external_side().is_none() && file.status != '=',
                "No patch to stage"
            );
            let r = &self.review;
            if !self
                .repo
                .load(&self.mode, file)
                .is_ok_and(|c| r.matches(&c))
            {
                self.pin_preview();
                self.refresh(self.mode.clone(), self.view)?;
                anyhow::bail!("Source changed · review the refreshed patch before staging");
            }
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
            self.pin_preview();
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
    fn list_step(action: Action, page: isize) -> isize {
        match action {
            Action::LineStart => isize::MIN,
            Action::LineEnd => isize::MAX,
            _ => navigation::vertical_step(action, page, (page / 2).max(1)),
        }
    }

    fn peek_key(&mut self, peek: &mut Peek, event: &KeyEvent) -> Result<()> {
        if event.code == Enter {
            if let Some(reader) = peek.expanded.take() {
                peek.syntax = reader.syntax;
                self.semantic.release_reader(reader.client, peek.side);
                peek.select(peek.index);
            } else {
                let item = &peek.items[peek.index].path;
                let path = self.document_path(peek.side, &peek.root, item)?.to_owned();
                let file = self.loaded.as_ref().context("No file selected")?;
                self.semantic.expand(peek, file, &path, &mut self.notice)?;
            }
            return Ok(());
        }
        let action = self.keys.action(config::Context::Normal, event);
        if let Some(reader) = &mut peek.expanded {
            let Some(action) = action else { return Ok(()) };
            let doc = &mut peek.source;
            match action {
                Action::NextOccurrence | Action::PrevOccurrence => {
                    self.notice = reader
                        .highlights
                        .occurrence(doc, peek.side, action == Action::NextOccurrence)?
                        .notice();
                }
                Action::MatchBracket => navigation::match_bracket(doc, doc.col, &reader.brackets)?,
                _ => {
                    navigation::move_cursor(doc, action);
                }
            }
        } else {
            let step = action.map_or(0, |a| Self::list_step(a, 8));
            if step != 0 {
                peek.select(peek.index.saturating_add_signed(step));
            }
        }
        Ok(())
    }

    fn navigate(&mut self, action: Action) {
        if self.focus == Focus::Files {
            let step = navigation::vertical_step(action, 12, 0);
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
        if !navigation::move_cursor(doc, action) {
            return;
        }
        if diff {
            r.sync_patch();
        } else {
            r.sync(s);
        }
    }
    /// Project the diff cursor without leaving the diff. A prompt or lookup
    /// may be cancelled, fail or return no results.
    fn source_cursor(&self) -> Result<(usize, usize)> {
        let r = &self.review;
        let s = r.side(self.focus);
        let doc = &r.docs[s];
        ensure!(doc.present, "No source selected");
        let col = if self.focus == Focus::Diff
            && r.rows
                .get(r.patch.row)
                .is_some_and(|row| row.lines[s].is_some())
        {
            crate::text::cluster_start(doc.cursor_line(), r.patch.col.saturating_sub(1))
        } else {
            doc.col
        };
        Ok((s, col))
    }
    fn focus_source(&mut self) -> Result<usize> {
        let (s, col) = self.source_cursor()?;
        let doc = &mut self.review.docs[s];
        doc.set(doc.row, col);
        self.review.mark = None;
        self.focus = Focus::source(s);
        Ok(s)
    }
    fn finish_source_move(&mut self, s: usize) {
        self.review.mark = None;
        self.focus = Focus::source(s);
        self.review.sync(s);
    }
    fn find(&mut self, forward: bool, include_cursor: bool) -> Result<()> {
        ensure!(
            !self.search.is_empty(),
            "{} to search this file",
            self.keys.label(Action::Search)
        );
        let (s, col) = self.source_cursor()?;
        let doc = &mut self.review.docs[s];
        ensure!(
            navigation::find(doc, col, &self.search, forward, include_cursor),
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
        self.finish_source_move(s);
        Ok(())
    }
    fn request(&mut self, action: Request) -> Result<()> {
        let (side, col) = self.source_cursor()?;
        if self.semantic.trust == Some(false) {
            anyhow::bail!(if self.semantic.enabled() {
                "Language servers disabled · restart with --trust to enable"
            } else {
                "Language servers disabled in config (lsp.enabled = false)"
            });
        }
        if self.semantic.trust.is_none() {
            self.trust_prompted = true;
            self.modal = Some(Modal::Trust(Some(action)));
            return Ok(());
        }
        let file = self.loaded.as_ref().context("No file selected")?;
        let id = self
            .semantic
            .request(file, &self.review.docs[side], side, col, action)?;
        self.modal = Some(Modal::Waiting(id, action));
        Ok(())
    }
    pub fn tick(&mut self) -> bool {
        // Leave pending commit and lookup results queued for the covered dialog.
        if self.confirming_quit {
            return false;
        }
        let mut dirty = if self.pending_commit.is_some() {
            self.poll_commit()
        } else {
            self.poll_worktree()
        };
        if let Some(Modal::Peek(peek)) = &mut self.modal {
            dirty |= peek.syntax.poll();
        }
        if self.load_due.is_some_and(|due| Instant::now() >= due) {
            self.load();
            dirty = true;
        }
        if let Some(file) = self.loaded.as_ref() {
            dirty |= self.review.poll_colors();
            let (changed, definition) = self.semantic.tick(
                file,
                &self.review,
                self.focus,
                self.symbol_order,
                &mut self.modal,
                &mut self.notice,
            );
            dirty |= changed;
            if let Some(definition) = definition {
                let item = definition.location;
                if let Err(error) = self.open_location(
                    definition.side,
                    &definition.root,
                    &item.path,
                    item.line,
                    item.column,
                ) {
                    self.notice = format!("{error:#}");
                }
            }
        }
        // Highlights, lookups and readers may have started servers.
        self.cap_servers();
        dirty
    }
    /// What `discard` would lose, as the notice asking to press it again.
    fn discard_warning(&self, discard: Discard) -> Option<String> {
        let retained = discard != Discard::Close && !self.commit_draft.text.is_empty();
        let draft = match &self.modal {
            _ if discard == Discard::Quit && self.pending_commit.is_some() => {
                return Some("Commit still running · Ctrl+C again to quit anyway".into());
            }
            Some(Modal::Comments(Panel::Edit { index, input, .. })) => {
                let changed = match index {
                    Some(i) => self
                        .comments
                        .items
                        .get(*i)
                        .is_some_and(|c| c.text != input.text),
                    None => !input.text.trim().is_empty(),
                };
                match (changed, retained) {
                    (true, true) => "comment and commit message",
                    (true, false) => "comment",
                    (false, true) => "commit message",
                    (false, false) => return None,
                }
            }
            // Esc keeps a commit message for the next commit; quitting can't.
            Some(Modal::Commit(input))
                if discard == Discard::Quit && !input.text.trim().is_empty() =>
            {
                "commit message"
            }
            _ if retained => "commit message",
            _ => return None,
        };
        Some(match discard {
            Discard::Close => format!("Unsaved {draft} · Esc again to discard · Enter save"),
            Discard::Quit => format!("Unsaved {draft} · Ctrl+C again to discard and quit"),
            Discard::QuitKey => format!(
                "Unsaved {draft} · {} again to discard and quit",
                self.keys.label(Action::Quit)
            ),
        })
    }
    pub fn committing(&self) -> Option<&Input> {
        self.pending_commit.as_ref().map(|pending| &pending.message)
    }
    /// Don't replace a quit prompt or a comments panel with the result.
    /// The first tick after dismissal delivers it, including any hook error.
    fn poll_commit(&mut self) -> bool {
        if self.modal.is_some() {
            return false;
        }
        let Some(PendingCommit { message, job }) = self
            .pending_commit
            .take_if(|pending| pending.job.is_finished())
        else {
            return false;
        };
        self.armed = None;
        let result = job
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("git commit thread panicked")));
        match result {
            Err(error) => {
                self.modal = Some(Modal::Commit(message));
                self.notice = format!("{error:#}");
            }
            Ok(()) => {
                self.notice = match self.refresh(Mode::Working, None) {
                    Ok(()) => "Committed staged changes".into(),
                    Err(error) => format!("Committed, but refreshing failed: {error:#}"),
                };
            }
        }
        true
    }
    fn flush_popup_size(&mut self) {
        if !self.popup_dirty {
            return;
        }
        self.popup_dirty = false;
        match self.popup.save_config(self.popup_path.as_deref()) {
            Ok(path) => {
                if self.notice.is_empty() {
                    self.notice = format!(
                        "Saved popup size {}% × {}% to {}",
                        self.popup.width,
                        self.popup.height,
                        path.display()
                    );
                }
            }
            Err(error) => self.notice = format!("{error:#}"),
        }
    }
    pub fn key(&mut self, event: KeyEvent) -> Result<bool> {
        let from_list = self.focus == Focus::Files;
        let result = self.handle_key(event);
        // Search and bracket jumps can enter a previewed tab just like Enter.
        if from_list && self.focus != Focus::Files && self.active_tab().is_some() {
            self.commit_left();
        }
        if (self.modal.is_some() || self.confirming_quit)
            && let Some(watch) = &mut self.watch
        {
            watch.invalidate();
        }
        let resizable = matches!(
            self.modal,
            Some(Modal::Peek(_) | Modal::Comments(Panel::List(_)))
        );
        if self.popup_dirty && (!resizable || matches!(result, Ok(true))) {
            self.flush_popup_size();
        }
        result
    }
    fn handle_key(&mut self, event: KeyEvent) -> Result<bool> {
        let key = event.code;
        self.notice.clear();
        // Any other key disarms a pending discard.
        let armed = self.armed.take();
        if self.stage_blocked {
            ensure!(
                self.keys.action(config::Context::Normal, &event) != Some(Action::Stage),
                "File left the comparison · move or press Esc before staging another file"
            );
            self.stage_blocked = false;
        }
        let interrupt = key == Char('c') && event.modifiers == Mod::CONTROL;
        if self.confirming_quit {
            let action = self.keys.action(config::Context::Normal, &event);
            if interrupt || action == Some(Action::Quit) {
                return Ok(true);
            }
            if key == Esc {
                self.confirming_quit = false;
            } else if action == Some(Action::Comments) && !self.editing_draft() {
                self.confirming_quit = false;
                if let Some(modal) = self.modal.take() {
                    self.drop_modal(modal);
                }
                self.open_comments(false);
            }
            return Ok(false);
        }
        if matches!(
            self.modal,
            Some(Modal::Peek(_) | Modal::Comments(Panel::List(_)))
        ) && let Some(action) = self.keys.action(config::Context::Popup, &event)
        {
            if self.popup.step(action) {
                self.popup_dirty = true;
            }
            self.notice = format!(
                "Popup: {}% × {}% (saves on close)",
                self.popup.width, self.popup.height
            );
            return Ok(false);
        }
        // Esc, Enter and Ctrl+C are reserved, so they never resolve to an action.
        let action = self.keys.action(config::Context::Normal, &event);
        if !interrupt && self.pending_commit.is_some() && self.modal.is_none() {
            return Ok(false);
        }
        let quit_key = action == Some(Action::Quit) && self.modal.is_none();
        // Losing a draft or leaving a running commit takes a second press.
        let discard = match key {
            _ if interrupt => Some(Discard::Quit),
            _ if quit_key => Some(Discard::QuitKey),
            Esc => Some(Discard::Close),
            _ => None,
        };
        if let Some(discard) = discard
            && armed != Some(discard)
            && let Some(warning) = self.discard_warning(discard)
        {
            self.armed = Some(discard);
            self.notice = warning;
            return Ok(false);
        }
        if interrupt || quit_key {
            if self.comments.dirty {
                self.confirming_quit = true;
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
            self.modal_key(&event)?;
            return Ok(false);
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
        if !matches!(
            action,
            Some(
                Action::PrevTab
                    | Action::NextTab
                    | Action::CloseTab
                    | Action::HistoryBack
                    | Action::HistoryForward
            )
        ) {
            self.flush_load();
        }
        match key {
            Esc => {
                if self.comments.mark.take().is_none()
                    && self.review.mark.take().is_none()
                    && self.focus != Focus::Files
                {
                    self.save_tab();
                    self.focus = Focus::Files;
                    self.list_mark = self.files.get(self.index).map(|f| f.path.clone());
                }
                if self.active_tab().is_none() {
                    self.search.clear();
                }
            }
            Enter if self.focus == Focus::Files => self.enter_from_files()?,
            Enter if self.focus == Focus::Diff => {
                self.focus_source()?;
            }
            Enter => self.open_comments(true),
            _ => {
                if let Some(action) = action {
                    self.run(action)?;
                }
            }
        }
        if self.modal.is_none()
            && self.semantic.trust.is_none()
            && !self.trust_prompted
            && matches!(self.focus, Focus::Old | Focus::New)
        {
            self.trust_prompted = true;
            self.modal = Some(Modal::Trust(None));
        }
        Ok(false)
    }
    fn run(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Symbols => self.request(Request::Symbols)?,
            Action::Search => {
                self.source_cursor()?;
                self.modal = Some(Modal::Search(Input::new(self.search.clone())));
            }
            Action::GotoLine => {
                self.source_cursor()?;
                self.modal = Some(Modal::Line(Input::default()));
            }
            Action::NextOccurrence | Action::PrevOccurrence => {
                let forward = action == Action::NextOccurrence;
                self.notice = self
                    .semantic
                    .occurrence(&mut self.review, self.focus, forward)?
                    .notice();
            }
            Action::Comments => self.open_comments(false),
            Action::NextComment | Action::PrevComment => {
                self.step_comment(action == Action::NextComment)?
            }
            Action::Comment => {
                let location = self.comment_location()?;
                self.modal = Some(Modal::Comments(Panel::Edit {
                    index: None,
                    local: false,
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
            Action::GotoDefinition => self.request(Request::GotoDefinition)?,
            Action::PeekDefinition => self.request(Request::Lookup(Lookup::Definition))?,
            Action::References => self.request(Request::Lookup(Lookup::References))?,
            Action::NextTab | Action::PrevTab => self.cycle_tab(action == Action::NextTab)?,
            Action::CloseTab => self.close_current()?,
            Action::HistoryBack | Action::HistoryForward => {
                self.traverse(action == Action::HistoryForward)?
            }
            Action::Worktree | Action::Staged => {
                self.refresh(
                    if action == Action::Worktree {
                        Mode::Working
                    } else {
                        Mode::Staged
                    },
                    None,
                )?;
            }
            Action::OpenFile
            | Action::OpenTabs
            | Action::FindFile
            | Action::Branches
            | Action::Commits
            | Action::Stashes
            | Action::WorktreeBase => self.modal = Some(Modal::Pick(self.picker(action)?)),
            Action::Refresh => {
                self.cache.clear();
                self.refresh(self.mode.clone(), self.view)?;
                // An explicit refresh also restarts the language servers.
                let mode = self.mode.clone();
                self.restart_servers(&mode);
            }
            Action::Commit => {
                if !matches!(self.mode, Mode::Working | Mode::Staged) {
                    self.notice = "Revision comparisons are read-only".into();
                } else if self.repo.files(&Mode::Staged)?.is_empty() {
                    self.notice = format!(
                        "Nothing staged to commit · {} stages the selected change",
                        self.keys.label(Action::Stage)
                    );
                } else {
                    let draft = std::mem::take(&mut self.commit_draft);
                    self.modal = Some(Modal::Commit(draft));
                }
            }
            Action::Stage if self.comments.mark.is_some() => {
                self.notice = format!(
                    "{} comment · Esc clear selection",
                    self.keys.label(Action::Comment)
                )
            }
            Action::Stage => {
                let hunk = self.focus != Focus::Files;
                let result = self.stage();
                self.stage_blocked = hunk && self.focus == Focus::Files;
                result?;
            }
            Action::ToggleFolds => {
                let enabled = !self.preferences.fold_unchanged;
                self.preferences.fold_unchanged = enabled;
                self.review
                    .set_folding(enabled, self.preferences.fold_context);
                if !enabled {
                    self.parked.clear_folds();
                }
                self.notice = if enabled {
                    format!(
                        "Folding on · {} toggle nearest region in source",
                        self.keys.label(Action::ToggleFold)
                    )
                } else {
                    "Folding off".into()
                };
            }
            Action::ToggleFold => {
                if !self.preferences.fold_unchanged {
                    self.notice = format!(
                        "{} to fold unchanged lines",
                        self.keys.label(Action::ToggleFolds)
                    );
                } else if !matches!(self.focus, Focus::Old | Focus::New) {
                    self.notice = "Focus a source pane to toggle a region".into();
                } else {
                    let side = self.review.side(self.focus);
                    self.notice = match self.review.toggle_fold(side) {
                        Some((true, n)) => format!("Folded {n} unchanged lines"),
                        Some((false, n)) => format!("Expanded {n} unchanged lines"),
                        None => "No foldable unchanged lines".into(),
                    };
                }
            }
            Action::ToggleDiff => {
                if self.focus == Focus::Diff {
                    self.focus_source()?;
                }
                self.show_diff = !self.show_diff;
            }
            Action::NextPane | Action::PrevPane => {
                self.save_tab();
                self.comments.mark = None;
                self.cycle(action == Action::NextPane);
            }
            Action::MatchBracket => {
                let (s, col) = self.source_cursor()?;
                let r = &mut self.review;
                navigation::match_bracket(&mut r.docs[s], col, &r.brackets[s])?;
                self.finish_source_move(s);
            }
            Action::ToggleFiles => {
                self.show_files = !self.show_files;
                if !self.show_files
                    && self.focus == Focus::Files
                    && self.review.docs.iter().any(|d| d.present)
                {
                    match self.active_tab() {
                        Some(i) => self.restore_tab(i),
                        None => self.enter_from_files()?,
                    }
                }
            }
            Action::GrowPane | Action::ShrinkPane | Action::ResetPanes => {
                let (width, height) = crossterm::terminal::size().unwrap_or_default();
                self.resize_pane(action, width, height);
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

    /// Grows, shrinks or resets only the focused pane, in a `width` × `height`
    /// terminal: the file list wider, a source pane wider (taking from the
    /// other), or the unified diff taller.
    pub(crate) fn resize_pane(&mut self, action: Action, width: u16, height: u16) {
        use crate::ui;
        let body = ui::body(self, width, height);
        let step: i32 = match action {
            Action::GrowPane => 1,
            Action::ShrinkPane => -1,
            _ => 0,
        };
        match self.focus {
            Focus::Files => {
                self.files_width = if step == 0 {
                    self.preferences.files_width
                } else {
                    let columns = i32::from(ui::files_width(self, body.width)) + 4 * step;
                    Some(
                        columns
                            .min(i32::from(body.width / 2))
                            .max(i32::from(ui::FILES_MIN)) as u16,
                    )
                };
                let columns = ui::files_width(self, body.width);
                self.notice = format!("File list {columns} columns");
            }
            Focus::Old | Focus::New => {
                let left = (step > 0) == (self.focus == Focus::Old);
                self.split = match step {
                    0 => self.preferences.split,
                    _ if left => (self.split + 5).min(85),
                    _ => self.split.saturating_sub(5).max(15),
                };
                self.notice = format!("Previous {}% · Current {}%", self.split, 100 - self.split);
            }
            Focus::Diff => {
                self.diff_height = if step == 0 {
                    self.preferences.diff_height
                } else {
                    let rows = i32::from(ui::diff_height(self, body.height)) + 2 * step;
                    Some(
                        rows.min(i32::from(ui::diff_max(body.height)))
                            .max(i32::from(ui::DIFF_MIN)) as u16,
                    )
                };
                let rows = ui::diff_height(self, body.height);
                self.notice = format!("Diff {rows} rows");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_view_survives_pane_resets_and_refresh() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("test.rs"), "fn main() {}\n")?;
        let config = config::Config::parse(
            "[view]\nshow_files=false\nshow_diff=false\nsplit=65\nfiles_width=22\ndiff_height=9\nwatch_interval_ms=0\nbranch_filter='remote'\nsymbol_order='type'",
        )?;
        let mut app = App::new(repo, Mode::Working, true, None, config)?;
        assert!(!app.show_files && !app.show_diff && app.focus == Focus::New);
        assert!(app.branch_filter == BranchFilter::Remote && app.symbol_order == SymbolOrder::Type);
        app.run(Action::Refresh)?;
        assert!(app.watch.is_none());
        app.run(Action::ToggleDiff)?;
        for pane in [Focus::New, Focus::Diff, Focus::Files] {
            app.focus = pane;
            app.resize_pane(Action::GrowPane, 120, 40);
            app.resize_pane(Action::ResetPanes, 120, 40);
        }
        assert_eq!(
            (app.split, app.files_width, app.diff_height),
            (65, Some(22), Some(9))
        );
        Ok(())
    }

    #[test]
    fn expanded_lookup_navigates_without_replacing_the_result_or_review() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let path = dir.path().join("test.rs");
        std::fs::write(&path, "fn example() {\n    let next = 1;\n    next\n}\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let original = (app.review.docs[1].row, app.review.docs[1].col);
        for kind in [Lookup::Definition, Lookup::References] {
            let items = [0, 1].map(|line| crate::lsp::Location {
                path: path.clone(),
                line,
                column: 4,
                end: None,
            });
            let mut peek = Peek::new(
                Request::Lookup(kind),
                1,
                items.into(),
                dir.path().to_owned(),
            );
            peek.select(1);
            app.modal = Some(Modal::Peek(Box::new(peek)));
            app.key(Enter.into())?;
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24))?;
            let frame = terminal.draw(|f| crate::ui::draw(f, &app))?;
            let text: String = frame.buffer.content.iter().map(|c| c.symbol()).collect();
            assert!(text.contains("2/4 · test.rs") && text.contains("Enter results"));
            for key in [
                F(11),
                F(12),
                Char('?'),
                Char('s'),
                Char('a'),
                Char('C'),
                Char('3'),
            ] {
                app.key(key.into())?;
            }
            app.key(KeyEvent::new(F(12), Mod::SHIFT))?;
            for c in ['f', 'g', 'r'] {
                app.key(KeyEvent::new(Char(c), Mod::CONTROL))?;
            }
            for (key, pos) in [
                (Char('w'), (1, 8)),
                (Char('b'), (1, 4)),
                (Right, (1, 5)),
                (Left, (1, 4)),
                (Char('%'), (3, 0)),
                (Char('%'), (0, 13)),
                (Home, (0, 0)),
                (Char('G'), (3, 0)),
                (Char('g'), (0, 0)),
            ] {
                app.key(key.into())?;
                let Some(Modal::Peek(p)) = &app.modal else {
                    panic!("lookup replaced")
                };
                assert!(p.expanded.is_some());
                assert_eq!((p.source.row, p.source.col), pos);
            }
            app.key(Enter.into())?;
            let Some(Modal::Peek(p)) = &app.modal else {
                panic!("lost result list")
            };
            assert!(p.expanded.is_none());
            assert_eq!((p.index, p.source.row, p.source.col), (1, 1, 4));
            app.key(Esc.into())?;
            assert!(app.modal.is_none());
            assert_eq!((app.review.docs[1].row, app.review.docs[1].col), original);
        }
        Ok(())
    }

    #[test]
    fn worktree_base_defaults_to_head_and_compares_a_chosen_commit_to_disk() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text);
        let commit = |repo: &Repo| {
            repo.run(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--no-gpg-sign",
                "-qam",
                "test",
            ])
        };
        repo.run(&["init", "-q"])?;
        write("a", "one\n")?;
        write("gone", "old\n")?;
        repo.run(&["add", "a", "gone"])?;
        commit(&repo)?;
        let base = repo.resolve("HEAD", "commit")?;
        write("a", "two\n")?;
        write("b", "committed\n")?;
        repo.run(&["add", "b"])?;
        repo.run(&["rm", "-q", "gone"])?;
        commit(&repo)?;
        let head = repo.resolve("HEAD", "commit")?;
        write("a", "three\n")?;
        write("staged", "new\n")?;
        repo.run(&["add", "staged"])?;
        write("untracked", "fresh\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;

        let picked = |app: &App| match &app.modal {
            Some(Modal::Pick(p)) => p.commit().map(|c| c.id.clone()),
            _ => None,
        };
        app.key(Char('B').into())?;
        assert_eq!(
            picked(&app),
            Some(head.clone()),
            "parent commit is the default"
        );
        app.key(Down.into())?;
        app.key(Enter.into())?;
        assert_eq!(app.mode, Mode::Base(base.clone()));
        assert_eq!(app.view, Some(Action::Worktree));
        assert!(app.watch.is_some());
        let files: Vec<_> = app
            .files
            .iter()
            .map(|f| (f.status, f.path.as_str()))
            .collect();
        assert_eq!(
            files,
            [
                ('M', "a"),
                ('A', "b"),
                ('D', "gone"),
                ('A', "staged"),
                ('?', "untracked")
            ]
        );
        assert_eq!(app.review.docs[0].text.as_ref(), "one\n");
        assert_eq!(app.review.docs[1].text.as_ref(), "three\n");
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24))?;
        let frame = terminal.draw(|f| crate::ui::draw(f, &app))?;
        let text: String = frame.buffer.content.iter().map(|c| c.symbol()).collect();
        let previous = format!("Previous · {}", crate::git::short(&base));
        assert!(text.contains(&previous) && text.contains("Current · Worktree"));
        for path in ["gone", "untracked"] {
            let i = app.files.iter().position(|f| f.path == path).unwrap();
            app.open_file(i)?;
            assert!(app.notice.is_empty(), "{}", app.notice);
            assert!(!app.review.rows.is_empty(), "{path} has a patch");
        }
        assert!(app.stage().is_err(), "a commit base is read-only");

        app.key(Char('B').into())?;
        assert_eq!(picked(&app), Some(base), "reopening keeps the chosen base");
        Ok(())
    }

    #[test]
    fn lookup_results_follow_list_movement_keys() -> Result<()> {
        fn press(app: &mut App, key: crossterm::event::KeyCode) -> Result<usize> {
            app.key(key.into())?;
            let Some(Modal::Peek(p)) = &app.modal else {
                panic!("lookup closed")
            };
            assert!(p.expanded.is_none());
            assert_eq!(p.source.row, p.index, "preview follows the selection");
            Ok(p.index)
        }
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let path = dir.path().join("test.rs");
        std::fs::write(&path, "x\n".repeat(30))?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let items = (0..30)
            .map(|line| crate::lsp::Location {
                path: path.clone(),
                line,
                column: 0,
                end: None,
            })
            .collect();
        let peek = Peek::new(
            Request::Lookup(Lookup::References),
            1,
            items,
            dir.path().to_owned(),
        );
        app.modal = Some(Modal::Peek(Box::new(peek)));
        assert_eq!(press(&mut app, Char('j'))?, 1);
        assert_eq!(press(&mut app, Down)?, 2);
        assert_eq!(press(&mut app, Char('k'))?, 1);
        assert_eq!(press(&mut app, Up)?, 0);
        assert_eq!(press(&mut app, Up)?, 0);
        assert!(press(&mut app, PageDown)? > 1);
        assert_eq!(press(&mut app, PageUp)?, 0);
        assert_eq!(press(&mut app, Char('G'))?, 29);
        assert_eq!(press(&mut app, Down)?, 29);
        assert_eq!(press(&mut app, Char('g'))?, 0);
        assert_eq!(press(&mut app, End)?, 29);
        assert_eq!(press(&mut app, Home)?, 0);
        app.keys = config::Config::parse("[keys]\nline_end = 'z'\nup = 'i'\n")?.keys;
        assert_eq!(press(&mut app, End)?, 0);
        assert_eq!(press(&mut app, Char('z'))?, 29);
        assert_eq!(press(&mut app, Up)?, 29);
        assert_eq!(press(&mut app, Char('i'))?, 28);
        Ok(())
    }

    #[test]
    fn expanded_file_gets_syntax_colors_without_language_server_trust() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let path = dir.path().join("test.rs");
        std::fs::write(&path, "fn main() {}\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let item = crate::lsp::Location {
            path,
            line: 0,
            column: 3,
            end: None,
        };
        let peek = Peek::new(
            Request::Lookup(Lookup::Definition),
            1,
            vec![item],
            dir.path().to_owned(),
        );
        app.modal = Some(Modal::Peek(Box::new(peek)));
        app.key(Enter.into())?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            app.tick();
            let Some(Modal::Peek(p)) = &app.modal else {
                panic!("lookup closed")
            };
            if !p.expanded.as_ref().unwrap().syntax.tokens(0).is_empty() {
                return Ok(());
            }
            assert!(Instant::now() < deadline, "syntax colors never arrived");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn comparison_cache_lru_and_clear() {
        let mut cache = ComparisonCache::default();
        let c = Comparison {
            old: None,
            new: Some("body".into()),
            patch: "patch".into(),
        };
        let mode = Mode::Between("a".into(), "b".into());
        let file = |i: usize| File::resolve(&[], &i.to_string(), None).unwrap();
        for i in 0..=CACHE_MAX_ENTRIES {
            cache.insert(&mode, &file(i), &c);
        }
        assert!(cache.get(&mode, &file(0)).is_none());
        let hit = cache.get(&mode, &file(1)).unwrap();
        assert!(std::sync::Arc::ptr_eq(&hit.patch, &c.patch));
        cache.insert(&mode, &file(CACHE_MAX_ENTRIES + 1), &c);
        assert!(cache.get(&mode, &file(1)).is_some());
        assert!(cache.get(&mode, &file(2)).is_none());
        cache.clear();
        assert!(cache.get(&mode, &file(1)).is_none());
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn commit_pickers_page_both_ways_and_search_past_200_without_retaining_history() -> Result<()> {
        use std::{io::Write, process::Stdio};

        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q", "-b", "main"])?;
        // Put a merge across the first page boundary and a unique path at the root.
        let mut import = crate::git::command(&repo.root)
            .args(["fast-import", "--quiet"])
            .stdin(Stdio::piped())
            .spawn()?;
        {
            let mut input = import.stdin.take().unwrap();
            for i in 1..=257 {
                let branch = if i == 193 { "side" } else { "main" };
                let msg = format!("revision {i}");
                writeln!(input, "commit refs/heads/{branch}\nmark :{i}")?;
                writeln!(
                    input,
                    "committer Test <test@example.org> {} +0000",
                    1000000000 + i
                )?;
                writeln!(input, "data {}\n{msg}", msg.len())?;
                match i {
                    1 => writeln!(input, "M 100644 inline DeepFile\ndata 1\nx")?,
                    193 => writeln!(input, "from :1")?,
                    194 => writeln!(input, "merge :193")?,
                    _ => {}
                }
            }
        }
        assert!(import.wait()?.success());
        let log = repo.run(&["log", "--format=%H", "HEAD"])?;
        let ids: Vec<_> = log.lines().collect();
        assert_eq!(ids.len(), 257);
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        fn picker(app: &App) -> &Picker {
            let Some(Modal::Pick(p)) = &app.modal else {
                panic!("commit picker closed");
            };
            p
        }

        app.key(Char('4').into())?;
        assert_eq!(picker(&app).commit_range(), Some((0, COMMIT_PAGE, true)));
        // New pages must not follow a moving HEAD.
        app.repo.run(&["update-ref", "HEAD", ids[1]])?;
        for &id in &ids {
            let p = picker(&app);
            assert_eq!(p.commit().unwrap().id, id);
            assert!(p.items.len() <= 2 * COMMIT_PAGE);
            app.key(Down.into())?;
        }
        assert!(!picker(&app).commit_range().unwrap().2);
        for &id in ids.iter().rev() {
            assert_eq!(picker(&app).commit().unwrap().id, id);
            app.key(Up.into())?;
        }
        assert_eq!(picker(&app).commit().unwrap().id, ids[0]);
        app.key(Esc.into())?;

        app.repo.run(&["update-ref", "HEAD", ids[0]])?;
        app.key(Char('B').into())?;
        app.paste("deepfile");
        for _ in 0..(ids.len() - 1) / COMMIT_PAGE {
            assert!(picker(&app).commit().is_none());
            app.key(Down.into())?;
        }
        assert_eq!(picker(&app).commit().unwrap().id, ids[256]);
        app.key(Enter.into())?;
        assert_eq!(app.mode, Mode::Base(ids[256].into()));
        app.key(Char('B').into())?;
        assert_eq!(picker(&app).commit().unwrap().id, ids[256]);
        picker(&app).list_rows.set(20);
        app.key(PageUp.into())?;
        assert_eq!(picker(&app).commit().unwrap().id, ids[236]);
        app.key(PageDown.into())?;
        assert_eq!(picker(&app).commit().unwrap().id, ids[256]);
        Ok(())
    }

    #[test]
    fn reviewing_older_commits_keeps_branch_history_without_checkout() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q", "-b", "develop"])?;
        repo.run(&["config", "user.name", "Test"])?;
        repo.run(&["config", "user.email", "test@example.org"])?;
        let tree = repo.empty_tree()?;
        let head = repo.run(&["commit-tree", &tree, "-m", "base"])?;
        let head = head.trim();
        let tip = repo.run(&["commit-tree", &tree, "-p", head, "-m", "remote"])?;
        let tip = tip.trim();
        repo.run(&["update-ref", "HEAD", head])?;
        let remote = "refs/remotes/origin/topic";
        repo.run(&["update-ref", remote, tip])?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.choose(Choice::Branch(remote.into()))?;
        assert_eq!(app.review_branch(), Some("origin/topic"));
        assert_eq!(app.mode, Mode::Between(tip.into(), head.into()));
        app.repo.run(&["update-ref", remote, head])?;
        let history = app.picker(Action::Commits)?;
        assert_eq!(history.commit().unwrap().id, tip);
        app.choose(history.items.into_iter().nth(1).unwrap().1)?;
        assert_eq!(app.review_branch(), Some("origin/topic"));
        assert_eq!(app.picker(Action::Commits)?.commit().unwrap().id, tip);
        assert_eq!(app.repo.head_name()?, "develop");
        assert_eq!(app.repo.resolve("HEAD", "commit")?, head);
        app.run(Action::Worktree)?;
        assert_eq!(app.review_branch(), None);
        assert_eq!(app.picker(Action::Commits)?.commit().unwrap().id, head);
        Ok(())
    }

    #[test]
    fn a_commit_chosen_from_head_history_keeps_head_context_when_its_tabs_return() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q", "-b", "develop"])?;
        repo.run(&["config", "user.name", "Test"])?;
        repo.run(&["config", "user.email", "test@example.org"])?;
        let commit = |text: &str, parent: Option<&str>| -> Result<String> {
            std::fs::write(dir.path().join("f"), text)?;
            repo.run(&["add", "f"])?;
            let tree = repo.run(&["write-tree"])?;
            let mut args = vec!["commit-tree", tree.trim(), "-m", text];
            if let Some(parent) = parent {
                args.extend(["-p", parent]);
            }
            Ok(repo.run(&args)?.trim().to_owned())
        };
        let base = commit("base\n", None)?;
        let tip = commit("tip\n", Some(&base))?;
        repo.run(&["update-ref", "HEAD", &base])?;
        repo.run(&["reset", "-q", "--hard"])?;
        let remote = "refs/remotes/origin/topic";
        repo.run(&["update-ref", remote, &tip])?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.choose(Choice::Branch(remote.into()))?;
        // The base commit, reached through the branch's history, with a tab.
        let history = app.picker(Action::Commits)?;
        app.choose(history.items.into_iter().nth(1).unwrap().1)?;
        assert_eq!(app.review_branch(), Some("origin/topic"));
        app.open_file(0)?;
        app.run(Action::Worktree)?;
        // The same commit, now chosen from HEAD's history.
        let history = app.picker(Action::Commits)?;
        app.choose(history.items.into_iter().next().unwrap().1)?;
        assert_eq!(app.tabs().len(), 1, "the comparison's tab returns");
        assert_eq!(app.review_branch(), None);
        assert_eq!(app.picker(Action::Commits)?.commit().unwrap().id, base);
        Ok(())
    }

    #[test]
    fn back_to_a_closed_branch_review_restores_its_branch() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q", "-b", "develop"])?;
        let commit = |text: &str, parent: Option<&str>| -> Result<String> {
            std::fs::write(dir.path().join("f"), text)?;
            repo.run(&["add", "f"])?;
            let tree = repo.run(&["write-tree"])?;
            let mut args = vec!["commit-tree", tree.trim(), "-m", text];
            if let Some(parent) = parent {
                args.extend(["-p", parent]);
            }
            Ok(repo.run(&args)?.trim().to_owned())
        };
        let base = commit("base\n", None)?;
        let tip = commit("tip\n", Some(&base))?;
        repo.run(&["update-ref", "HEAD", &base])?;
        repo.run(&["reset", "-q", "--hard"])?;
        repo.run(&["update-ref", "refs/remotes/origin/topic", &tip])?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.choose(Choice::Branch("refs/remotes/origin/topic".into()))?;
        app.open_file(0)?;
        app.run(Action::Worktree)?;
        // Close the branch review's only tab from the open-files picker.
        app.key(KeyEvent::new(Char('e'), Mod::CONTROL))?;
        app.key(KeyEvent::new(Char('w'), Mod::CONTROL))?;
        assert!(app.suspended.is_empty());
        app.traverse(false)?;
        assert!(matches!(app.mode, Mode::Between(..)));
        assert_eq!(app.review_branch(), Some("origin/topic"));
        assert_eq!(app.view, Some(Action::Branches));
        Ok(())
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
        assert_eq!(app.loaded_path(), Some("a.txt"));
        assert!(app.load_due.is_none());

        // Moving twice in the file list only moves selection and defers loading.
        app.key(KeyEvent::new(Char('j'), Mod::NONE))?;
        app.key(KeyEvent::new(Char('j'), Mod::NONE))?;
        assert_eq!(app.index, 2);
        assert_eq!(app.loaded_path(), Some("a.txt"));
        assert!(app.load_due.is_some());

        // Returning to the already-loaded file cancels the pending load.
        app.key(KeyEvent::new(Char('k'), Mod::NONE))?;
        app.key(KeyEvent::new(Char('k'), Mod::NONE))?;
        assert_eq!(app.index, 0);
        assert_eq!(app.loaded_path(), Some("a.txt"));
        assert!(app.load_due.is_none());

        // Moving to c.txt then pressing Enter flushes the load before focusing.
        app.key(KeyEvent::new(Char('j'), Mod::NONE))?;
        app.key(KeyEvent::new(Char('j'), Mod::NONE))?;
        assert!(app.load_due.is_some());
        app.key(KeyEvent::new(Enter, Mod::NONE))?;
        assert_eq!(app.loaded_path(), Some("c.txt"));
        assert!(app.load_due.is_none());
        assert_eq!(app.focus, Focus::New);
        assert_eq!(app.review.docs[1].text.as_ref(), "ccc\n");

        // Returning must pick up external edits, even when status is unchanged.
        std::fs::write(app.repo.root.join("a.txt"), "AAA\n")?;
        app.key(KeyEvent::new(Esc, Mod::NONE))?;
        app.key(KeyEvent::new(Char('g'), Mod::NONE))?;
        assert_eq!(app.index, 0);
        assert_eq!(app.loaded_path(), Some("c.txt"));
        assert!(
            app.refresh(Mode::Between("invalid".into(), "HEAD".into()), None)
                .is_err()
        );
        assert!(app.load_due.is_some());
        app.key(KeyEvent::new(Enter, Mod::NONE))?;
        assert_eq!(app.loaded_path(), Some("a.txt"));
        assert!(app.load_due.is_none());
        assert_eq!(app.review.docs[1].text.as_ref(), "AAA\n");
        Ok(())
    }

    /// A repository with one untracked file, configured so `Repo::commit`
    /// ignores the user's identity, signing and hooks.
    fn commit_app() -> Result<(tempfile::TempDir, App)> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@example.org"),
            ("commit.gpgsign", "false"),
            ("core.hooksPath", "/dev/null"),
        ] {
            repo.run(&["config", key, value])?;
        }
        std::fs::write(dir.path().join("a.txt"), "one\n")?;
        let config = config::Config::parse("[view]\nwatch_interval_ms=0")?;
        let app = App::new(repo, Mode::Working, true, Some(false), config)?;
        Ok((dir, app))
    }

    fn type_text(app: &mut App, text: &str) -> Result<()> {
        for c in text.chars() {
            app.key(Char(c).into())?;
        }
        Ok(())
    }

    fn ctrl_c() -> KeyEvent {
        KeyEvent::new(Char('c'), Mod::CONTROL)
    }

    /// Ticks until the background commit finishes.
    fn finish_commit(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.committing().is_some() {
            assert!(Instant::now() < deadline, "commit never finished");
            app.tick();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn commit_explains_an_empty_index_instead_of_opening() -> Result<()> {
        let (_dir, mut app) = commit_app()?;
        app.key(Char('c').into())?;
        assert!(app.modal.is_none());
        assert!(app.notice.starts_with("Nothing staged"), "{}", app.notice);
        Ok(())
    }

    #[test]
    fn commit_keeps_its_message_and_runs_in_the_background() -> Result<()> {
        let (_dir, mut app) = commit_app()?;
        app.repo.run(&["add", "a.txt"])?;
        app.key(Char('c').into())?;
        type_text(&mut app, "first")?;
        app.key(Esc.into())?;
        assert!(app.modal.is_none() && app.notice.contains("kept"));
        app.key(Char('c').into())?;
        assert!(matches!(&app.modal, Some(Modal::Commit(m)) if m.text == "first"));

        app.key(Enter.into())?;
        assert_eq!(app.committing().unwrap().text, "first");
        // Keys typed while git runs neither close the editor nor quit.
        for key in [Char('q').into(), Esc.into(), Enter.into()] {
            assert!(!app.key(key)?);
            assert!(app.committing().is_some());
        }
        assert!(!app.key(ctrl_c())?);
        assert!(app.notice.contains("Ctrl+C again"), "{}", app.notice);
        finish_commit(&mut app);
        assert_eq!(app.notice, "Committed staged changes");
        assert!(app.modal.is_none() && app.commit_draft.text.is_empty());
        assert_eq!(app.repo.run(&["log", "-1", "--format=%s"])?.trim(), "first");
        Ok(())
    }

    #[test]
    fn retained_commit_messages_need_confirmation_before_quit() -> Result<()> {
        for quit in [Char('q').into(), ctrl_c()] {
            let (_dir, mut app) = commit_app()?;
            app.repo.run(&["add", "a.txt"])?;
            app.key(Char('c').into())?;
            app.paste("message");
            app.key(Esc.into())?;
            assert!(!app.key(quit)?);
            assert!(app.notice.contains("commit message"));
            app.key(Char('c').into())?;
            assert!(matches!(&app.modal, Some(Modal::Commit(m)) if m.text == "message"));
            app.key(Esc.into())?;
            assert!(!app.key(quit)?);
            assert!(app.key(quit)?);
        }
        Ok(())
    }

    #[test]
    fn cancelling_quit_with_uncopied_comments_preserves_the_commit_result() -> Result<()> {
        let (_dir, mut app) = commit_app()?;
        app.key(Enter.into())?;
        app.key(Char('a').into())?;
        app.paste("keep this comment");
        app.key(Enter.into())?;
        app.repo.run(&["add", "a.txt"])?;
        app.key(Char('c').into())?;
        app.paste("first");
        app.key(Enter.into())?;
        assert!(!app.key(ctrl_c())?);
        assert!(!app.key(ctrl_c())?);
        assert!(app.confirming_quit);
        app.tick();
        assert!(app.confirming_quit);
        app.key(Esc.into())?;
        finish_commit(&mut app);
        assert_eq!(app.notice, "Committed staged changes");
        assert_eq!(app.repo.run(&["log", "-1", "--format=%s"])?.trim(), "first");
        assert!(app.files.is_empty() && app.comments.dirty);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_commit_reopens_the_message_with_the_hook_output() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut app) = commit_app()?;
        let hooks = dir.path().join(".hooks");
        std::fs::create_dir(&hooks)?;
        let hook = hooks.join("pre-commit");
        // Like many hook runners, report the failure on stdout only.
        std::fs::write(&hook, "#!/bin/sh\necho 'lint failed'\nexit 1\n")?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        app.repo.run(&["config", "core.hooksPath", ".hooks"])?;
        app.repo.run(&["add", "a.txt"])?;
        app.key(Char('c').into())?;
        type_text(&mut app, "first")?;
        app.key(Enter.into())?;
        app.comments.dirty = true;
        assert!(!app.key(ctrl_c())?);
        assert!(!app.key(ctrl_c())?);
        app.key(Char('C').into())?;
        assert!(matches!(app.modal, Some(Modal::Comments(Panel::List(_)))));
        app.key(Esc.into())?;
        finish_commit(&mut app);
        assert!(matches!(&app.modal, Some(Modal::Commit(m)) if m.text == "first"));
        assert!(app.notice.contains("lint failed"), "{}", app.notice);
        Ok(())
    }

    #[test]
    fn comments_follow_their_lines_or_become_outdated() -> Result<()> {
        let (dir, mut app) = commit_app()?;
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "one\ntwo\nthree\n")?;
        app.refresh(Mode::Working, None)?;
        app.key(Enter.into())?;
        app.focus = Focus::New;
        app.review.docs[1].set(1, 0);
        app.key(Char('a').into())?;
        app.paste("note");
        app.key(Enter.into())?;
        let state = |app: &App| {
            let n = &app.comments.items[0];
            (n.start, n.end, n.outdated)
        };
        assert_eq!(state(&app), (1, 1, false));
        for (text, expected) in [
            // Lines added above, then a tie, no match, and the line back again.
            ("zero\nzero\none\ntwo\nthree\n", (3, 3, false)),
            ("two\none\ntwo\n", (3, 3, true)),
            ("one\nTWO\nthree\n", (3, 3, true)),
            ("one\ntwo\nthree\n", (1, 1, false)),
        ] {
            std::fs::write(&path, text)?;
            app.refresh(Mode::Working, None)?;
            assert_eq!(state(&app), expected, "{text:?}");
        }
        let note = &app.comments.items[0];
        assert!(note.location.contains("a.txt:2 "), "{}", note.location);
        assert_eq!(note.numbers, [Some(1)]);
        Ok(())
    }

    #[test]
    fn overlapping_comments_keep_their_origin_and_source_position() -> Result<()> {
        let (dir, mut app) = commit_app()?;
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n")?;
        app.refresh(Mode::Working, None)?;
        for key in [Enter, Char('v'), Down, Char('a')] {
            app.key(key.into())?;
        }
        app.paste("range");
        app.key(Enter.into())?;
        app.key(Char('a').into())?;
        app.paste("single");
        app.key(Enter.into())?;
        app.key(Enter.into())?;
        assert!(matches!(
            app.modal,
            Some(Modal::Comments(Panel::Here { index: 1, .. }))
        ));
        for key in [Up, Char('e'), Esc, Down, Char('e')] {
            app.key(key.into())?;
        }
        app.paste(" edited");
        app.key(Enter.into())?;
        assert_eq!(app.comments.items[1].text, "single edited");
        for key in [Char('x'), Esc, Char('x'), Char('y')] {
            app.key(key.into())?;
        }
        assert!(matches!(
            app.modal,
            Some(Modal::Comments(Panel::Here { index: 0, .. }))
        ));
        assert_eq!(app.comments.items[0].text, "range");
        app.key(Esc.into())?;
        assert_eq!(app.review.docs[1].row, 1);
        app.key(Down.into())?;
        app.key(Enter.into())?;
        assert!(app.modal.is_none());
        for key in [Up, Up, Enter, Char('x'), Char('y')] {
            app.key(key.into())?;
        }
        assert!(app.modal.is_none() && !app.comments.dirty && app.comments.items.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn copying_one_note_preserves_other_uncopied_feedback() -> Result<()> {
        use crate::clipboard::Clipboard;
        let (dir, mut app) = commit_app()?;
        app.key(Enter.into())?;
        for note in ["first", "second"] {
            app.key(Char('a').into())?;
            app.paste(note);
            app.key(Enter.into())?;
        }
        app.key(Enter.into())?;
        app.comments.clipboard = Clipboard::Command(vec!["false".into()]);
        assert!(app.key(Char('y').into()).is_err());
        assert!(app.comments.dirty);
        let output = dir.path().join("copied");
        app.comments.clipboard =
            Clipboard::Command(vec!["tee".into(), output.display().to_string()]);
        app.key(Char('y').into())?;
        let text = std::fs::read_to_string(&output)?;
        assert!(
            text.contains("second")
                && !text.contains("first")
                && text.contains("a.txt:1")
                && text.contains("    one"),
            "{text}"
        );
        assert!(app.comments.dirty);
        app.key(Char('C').into())?;
        assert!(matches!(app.modal, Some(Modal::Comments(Panel::List(1)))));
        app.key(Char('y').into())?;
        let text = std::fs::read_to_string(output)?;
        assert!(text.contains("first") && text.contains("second") && !app.comments.dirty);
        Ok(())
    }

    #[test]
    fn comment_jumps_wrap_in_file_order_and_visit_duplicate_locations() -> Result<()> {
        let (dir, mut app) = commit_app()?;
        std::fs::write(dir.path().join("b.txt"), "two\n")?;
        app.refresh(Mode::Working, None)?;
        for (path, note) in [("b.txt", "last"), ("a.txt", "one"), ("a.txt", "two")] {
            app.open_path(path)?;
            app.key(Char('a').into())?;
            app.paste(note);
            app.key(Enter.into())?;
        }
        for (key, path, index) in [
            (']', "b.txt", 0),
            ('j', "a.txt", 1),
            (']', "a.txt", 2),
            ('[', "a.txt", 1),
            ('k', "b.txt", 0),
        ] {
            app.key(KeyEvent::new(Char(key), Mod::ALT))?;
            assert_eq!(app.loaded_path(), Some(path));
            app.key(Char('C').into())?;
            assert!(matches!(app.modal, Some(Modal::Comments(Panel::List(i))) if i == index));
            app.key(Esc.into())?;
        }
        app.key(KeyEvent::new(Char('o'), Mod::CONTROL))?;
        assert_eq!(app.loaded_path(), Some("a.txt"));
        Ok(())
    }

    #[test]
    fn unsaved_drafts_take_a_second_press_to_discard() -> Result<()> {
        let (_dir, mut app) = commit_app()?;
        let editor = |text: &str| {
            Some(Modal::Comments(Panel::Edit {
                index: None,
                local: false,
                input: Input::new(text.into()),
                location: "a.txt:1".into(),
            }))
        };
        let editing = |app: &App| matches!(app.modal, Some(Modal::Comments(Panel::Edit { .. })));

        // An empty editor closes at once.
        app.modal = editor("");
        app.key(Esc.into())?;
        assert!(app.modal.is_none());

        // Esc, another key, then Esc again still asks: only a repeat confirms.
        app.modal = editor("note");
        app.key(Esc.into())?;
        assert!(
            editing(&app) && app.notice.contains("Esc again"),
            "{}",
            app.notice
        );
        app.key(Char('!').into())?;
        app.key(Esc.into())?;
        assert!(editing(&app));
        app.key(Esc.into())?;
        assert!(app.modal.is_none());

        // Ctrl+C asks before dropping a comment draft, even with no saved comments.
        app.modal = editor("note");
        assert!(!app.key(ctrl_c())?);
        assert!(
            editing(&app) && app.notice.contains("Ctrl+C again"),
            "{}",
            app.notice
        );
        assert!(app.key(ctrl_c())?);

        // And before dropping a typed commit message.
        app.modal = Some(Modal::Commit(Input::new("msg".into())));
        assert!(!app.key(ctrl_c())?);
        assert!(app.key(ctrl_c())?);

        // Editing a saved comment only asks once its text changed.
        app.focus = Focus::New;
        app.modal = editor("saved");
        app.key(Enter.into())?;
        assert_eq!(app.comments.items.len(), 1);
        app.modal = Some(Modal::Comments(Panel::Edit {
            index: Some(0),
            local: false,
            input: Input::new("saved".into()),
            location: "a.txt:1".into(),
        }));
        app.key(Esc.into())?;
        assert!(matches!(app.modal, Some(Modal::Comments(Panel::List(0)))));
        Ok(())
    }

    #[test]
    fn cancelling_quit_restores_comment_and_commit_drafts() -> Result<()> {
        let (_dir, mut app) = commit_app()?;
        app.key(Enter.into())?;
        app.key(Char('a').into())?;
        app.paste("saved");
        app.key(Enter.into())?;
        app.key(Char('C').into())?;
        app.key(Char('e').into())?;
        app.paste(" edit");
        app.key(Left.into())?;
        for commit in [false, true] {
            if commit {
                app.repo.run(&["add", "a.txt"])?;
                app.key(Char('c').into())?;
                app.paste("commit draft");
            }
            assert!(!app.key(ctrl_c())?);
            assert!(!app.key(ctrl_c())?);
            assert!(app.confirming_quit);
            app.paste("ignored");
            app.key(Char('C').into())?;
            app.key(Enter.into())?;
            assert!(app.confirming_quit);
            app.key(Esc.into())?;
            if commit {
                assert!(matches!(&app.modal, Some(Modal::Commit(m)) if m.text == "commit draft"));
            } else {
                app.key(Char('!').into())?;
                app.key(Enter.into())?;
                assert_eq!(app.comments.items[0].text, "saved edi!t");
                app.key(Esc.into())?;
            }
        }
        Ok(())
    }

    #[test]
    fn a_running_commit_still_warns_from_the_comments_list() -> Result<()> {
        let (_dir, mut app) = commit_app()?;
        app.repo.run(&["add", "a.txt"])?;
        app.key(Char('c').into())?;
        app.paste("first");
        app.key(Enter.into())?;
        app.modal = Some(Modal::Comments(Panel::List(0)));
        assert!(!app.key(ctrl_c())?);
        assert!(app.notice.contains("Commit still running"));
        app.key(Esc.into())?;
        finish_commit(&mut app);
        assert_eq!(app.notice, "Committed staged changes");
        Ok(())
    }

    #[test]
    fn pasting_after_a_discard_warning_requires_fresh_confirmation() -> Result<()> {
        let (_dir, mut app) = commit_app()?;
        app.key(Enter.into())?;
        app.key(Char('a').into())?;
        app.paste("draft");
        app.key(Esc.into())?;
        app.paste(" plus paste");
        assert!(app.notice.is_empty());
        app.key(Esc.into())?;
        assert!(app.notice.contains("Esc again"));
        app.key(Enter.into())?;
        assert_eq!(app.comments.items[0].text, "draft plus paste");
        Ok(())
    }

    #[test]
    fn pasted_queries_match_one_line_in_search_and_pickers() -> Result<()> {
        let (dir, mut app) = commit_app()?;
        std::fs::write(dir.path().join("two words"), "one\ntwo words\n")?;
        app.key(KeyEvent::new(Char('p'), Mod::CONTROL))?;
        app.paste("two\r\nwo\x1brds\n");
        app.key(Enter.into())?;
        assert_eq!(app.loaded_path(), Some("two words"));
        app.key(KeyEvent::new(Char('f'), Mod::CONTROL))?;
        app.paste("two\two\x00rds\r\n");
        app.key(Enter.into())?;
        assert_eq!(app.search, "two words");
        assert_eq!(app.review.docs[1].row, 1);
        Ok(())
    }

    #[test]
    fn commit_supports_newlines_and_explains_empty_or_readonly_state() -> Result<()> {
        let (_dir, mut app) = commit_app()?;
        app.repo.run(&["add", "a.txt"])?;
        app.key(Char('c').into())?;
        // Empty Enter explains what is missing.
        app.key(Enter.into())?;
        assert!(matches!(app.modal, Some(Modal::Commit(_))));
        assert_eq!(app.notice, "Enter a commit message");

        // The commit title advertises the newline binding and Ctrl+N inserts one.
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 20))?;
        let frame = terminal.draw(|f| crate::ui::draw(f, &app))?;
        let text: String = frame.buffer.content.iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Ctrl+N newline"), "{text}");

        type_text(&mut app, "subject")?;
        app.key(KeyEvent::new(Char('n'), Mod::CONTROL))?;
        app.key(KeyEvent::new(Char('n'), Mod::CONTROL))?;
        type_text(&mut app, "body line")?;
        app.key(Enter.into())?;
        finish_commit(&mut app);
        assert_eq!(
            app.repo.run(&["log", "-1", "--format=%B"])?.trim(),
            "subject\n\nbody line"
        );

        // `c` in a revision comparison explains that it is read-only.
        let head = app.repo.resolve("HEAD", "commit")?;
        app.refresh(Mode::Base(head), None)?;
        app.key(Char('c').into())?;
        assert!(app.modal.is_none());
        assert_eq!(app.notice, "Revision comparisons are read-only");
        Ok(())
    }

    #[test]
    fn trust_prompt_defers_on_esc_accepts_uppercase_and_mentions_flag() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("a.rs"), "fn main() {}\n")?;
        let config = config::Config::parse("[view]\nwatch_interval_ms=0")?;
        let mut app = App::new(repo, Mode::Working, true, None, config)?;

        // Focusing a source pane asks once.
        app.key(Enter.into())?;
        assert_eq!(app.focus, Focus::New);
        assert!(matches!(app.modal, Some(Modal::Trust(None))));

        // Unrecognized keys explain the valid options instead of silently ignoring.
        app.key(Char('x').into())?;
        assert!(matches!(app.modal, Some(Modal::Trust(None))));
        assert!(app.notice.contains("Esc"), "{}", app.notice);

        // Esc means "ask later" without yanking focus back to the file list.
        app.key(Esc.into())?;
        assert!(app.modal.is_none());
        assert_eq!(app.focus, Focus::New);
        assert_eq!(app.semantic.trust, None);

        // Moving around or re-entering a source pane does not nag again.
        app.key(Char('j').into())?;
        assert!(app.modal.is_none());
        app.key(Esc.into())?;
        assert_eq!(app.focus, Focus::Files);
        app.key(Enter.into())?;
        assert_eq!(app.focus, Focus::New);
        assert!(app.modal.is_none());

        // An explicit LSP action asks again, and uppercase N disables with a `--trust` hint.
        app.key(F(12).into())?;
        assert!(matches!(app.modal, Some(Modal::Trust(Some(_)))));
        app.key(Char('N').into())?;
        assert_eq!(app.semantic.trust, Some(false));
        assert!(app.notice.contains("--trust"), "{}", app.notice);
        let err = format!("{:#}", app.key(F(12).into()).unwrap_err());
        assert!(err.contains("--trust"), "{err}");

        // Uppercase Y grants trust.
        app.semantic.trust = None;
        app.modal = Some(Modal::Trust(None));
        app.key(Char('Y').into())?;
        assert_eq!(app.semantic.trust, Some(true));
        assert!(app.modal.is_none());
        Ok(())
    }

    #[test]
    fn diff_cursor_returns_to_preferred_column_after_a_blank_line() -> Result<()> {
        let (dir, mut app) = commit_app()?;
        std::fs::write(dir.path().join("a.txt"), "abcdef\n\nghijkl\n")?;
        for key in [Char('r'), BackTab, Char('$'), Down, Down] {
            app.key(key.into())?;
        }
        assert_eq!(app.review.patch.cursor_line(), "+ghijkl");
        assert_eq!(app.review.patch.col, 6);
        Ok(())
    }

    #[test]
    fn failed_or_cancelled_source_commands_keep_the_marked_diff_and_stage_only_it() -> Result<()> {
        let (dir, mut app) = commit_app()?;
        std::fs::write(dir.path().join("a.txt"), "one\ntwo\nthree\n")?;
        app.key(Char('r').into())?;
        app.key(BackTab.into())?;
        app.key(Char('v').into())?;
        app.key(Down.into())?;
        let selection = app.review.selected().unwrap();
        let check = |app: &App| {
            assert_eq!(app.focus, Focus::Diff);
            assert_eq!(app.review.selected().as_ref(), Some(&selection));
        };
        for key in [F(12), F(11), Char('s'), Char('%')] {
            assert!(app.key(key.into()).is_err());
            check(&app);
        }
        for key in ['f', 'g'] {
            app.key(KeyEvent::new(Char(key), Mod::CONTROL))?;
            app.key(Esc.into())?;
            check(&app);
        }
        app.key(KeyEvent::new(Char('f'), Mod::CONTROL))?;
        app.paste("missing");
        assert!(app.key(Enter.into()).is_err());
        check(&app);
        app.semantic.trust = None;
        app.key(F(12).into())?;
        app.key(Esc.into())?;
        check(&app);
        app.key(Char(' ').into())?;
        assert_eq!(app.repo.run(&["show", ":a.txt"])?, "one\ntwo\n");
        Ok(())
    }

    #[test]
    fn folded_sources_reveal_search_targets_and_keep_comment_and_staging_lines() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let file = dir.path().join("sample.txt");
        let old = (1..=45).map(|i| format!("line {i}\n")).collect::<String>();
        std::fs::write(&file, &old)?;
        repo.run(&["add", "sample.txt"])?;
        let first = old.replace("line 10", "first edit");
        std::fs::write(&file, first.replace("line 34", "second edit"))?;
        let config =
            config::Config::parse("[view]\nfold_unchanged=true\nfold_context=1\nshow_files=false")?;
        let mut app = App::new(repo, Mode::Working, false, Some(false), config)?;
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(106, 24))?;
        let mut screen = |a: &App| -> Result<String> {
            let frame = terminal.draw(|f| crate::ui::draw(f, a))?;
            let body = frame
                .buffer
                .content
                .chunks_exact(frame.area.width as usize)
                .take(frame.area.height as usize - 1);
            Ok(body.flatten().map(|c| c.symbol()).collect())
        };
        let text = screen(&app)?;
        assert_eq!(text.matches("21 unchanged · 12–32").count(), 2);
        assert!(!text.contains("line 20"));
        for key in [Down, Char('v'), Down] {
            app.key(key.into())?;
        }
        assert_eq!(app.comment_range(), (10, 32));
        app.key(Char('a').into())?;
        app.paste("review this range");
        app.key(Enter.into())?;
        assert!(app.comments.items[0].code.contains("line 20\n"));
        app.key(KeyEvent::new(Char('f'), Mod::CONTROL))?;
        app.paste("line 20");
        app.key(Enter.into())?;
        assert_eq!(app.review.docs[1].row, 19);
        assert_eq!(screen(&app)?.matches("line 20").count(), 2);
        app.key(Char('a').into())?;
        app.paste("inside fold");
        app.key(Enter.into())?;
        app.key(Char('Z').into())?;
        assert_eq!(screen(&app)?.matches("21 unchanged").count(), 2);
        app.key(KeyEvent::new(Char(']'), Mod::ALT))?;
        if app.review.docs[1].row == 10 {
            app.key(KeyEvent::new(Char(']'), Mod::ALT))?;
        }
        assert_eq!(app.review.docs[1].row, 19);
        assert_eq!(screen(&app)?.matches("line 20").count(), 2);
        app.key(Char('Z').into())?;
        app.key(Char('z').into())?;
        assert!(!screen(&app)?.contains("unchanged"));
        app.key(Char('z').into())?;
        app.key(KeyEvent::new(Char('g'), Mod::CONTROL))?;
        app.paste("34");
        app.key(Enter.into())?;
        app.key(Char(' ').into())?;
        assert_eq!(
            app.repo.run(&["show", ":sample.txt"])?,
            old.replace("line 34", "second edit")
        );
        Ok(())
    }

    #[test]
    fn reopening_search_prefills_last_query() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("a.txt"), "foo\nfor\nfoo\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.key(Enter.into())?;
        app.key(KeyEvent::new(Char('f'), Mod::CONTROL))?;
        type_text(&mut app, "foo")?;
        app.key(Enter.into())?;
        assert_eq!(app.review.docs[1].row, 0);

        // Reopen search: previous query is pre-filled so fixing a typo takes one Backspace.
        app.key(KeyEvent::new(Char('f'), Mod::CONTROL))?;
        assert!(matches!(&app.modal, Some(Modal::Search(q)) if q.text == "foo"));
        app.key(Backspace.into())?;
        app.key(Char('r').into())?;
        app.key(Enter.into())?;
        assert_eq!(app.review.docs[1].row, 1);
        assert_eq!(app.search, "for");
        Ok(())
    }

    #[test]
    fn popup_resize_saves_once_when_closed_and_reports_path() -> Result<()> {
        let (dir, mut app) = commit_app()?;
        let cfg = dir.path().join("config.toml");
        app.popup_path = Some(cfg.clone());
        app.modal = Some(Modal::Comments(Panel::List(0)));

        // Multiple resizes update memory and notice without touching disk yet.
        app.key(KeyEvent::new(Right, Mod::ALT))?;
        app.key(KeyEvent::new(Right, Mod::ALT))?;
        assert_eq!(app.popup.width, 80);
        assert!(!cfg.exists());
        assert!(app.notice.contains("saves on close"), "{}", app.notice);

        // Closing saves once and names the saved path.
        app.key(Esc.into())?;
        assert!(app.modal.is_none());
        assert!(cfg.exists());
        let saved = std::fs::read_to_string(&cfg)?;
        assert!(saved.contains("width = 80"), "{saved}");
        assert!(
            app.notice.contains("Saved popup size") && app.notice.contains("config.toml"),
            "{}",
            app.notice
        );
        Ok(())
    }
}
