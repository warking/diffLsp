use crate::{
    git::{File, Mode, Repo},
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
pub enum Modal {
    Help,
    Commit(String),
    Pick(Picker),
    Trust(bool),
    Waiting(u64),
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
    pub notice: String,
    pub modal: Option<Modal>,
    pub semantic: Semantic,
}

impl App {
    pub fn new(repo: Repo, mode: Mode, show_diff: bool, trust: Option<bool>) -> Result<Self> {
        let mut a = Self {
            repo,
            branch: String::new(),
            mode,
            files: vec![],
            index: 0,
            focus: Focus::Files,
            review: Review::default(),
            show_diff,
            notice: String::new(),
            modal: None,
            semantic: Semantic::new(trust),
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
                self.focus = Focus::source(s);
                self.review.docs[s].jump(line, col);
                self.review.sync(s);
            }
        }
        Ok(())
    }
    fn picker(&self, key: char) -> Result<Picker> {
        let (title, items) = match key {
            '/' => (
                "Find changed file",
                self.files
                    .iter()
                    .enumerate()
                    .map(|(i, f)| (f.path.clone(), Choice::File(i)))
                    .collect(),
            ),
            '3' => (
                "Compare local branch to HEAD",
                self.repo
                    .run(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])?
                    .lines()
                    .map(|s| (s.into(), Choice::Branch(s.into())))
                    .collect(),
            ),
            '4' => (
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
            Modal::Help => {}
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
            Modal::Trust(symbols) => match key {
                Char('y') => {
                    self.semantic.trust = Some(true);
                    if symbols {
                        self.symbols()?;
                    }
                }
                Char('n') => self.semantic.trust = Some(false),
                _ => self.modal = Some(Modal::Trust(symbols)),
            },
            m @ Modal::Waiting(_) => self.modal = Some(m),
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
    fn navigate(&mut self, key: KeyCode) {
        let step = match key {
            Char('j') | Down => 1,
            Char('k') | Up => -1,
            PageUp => -12,
            PageDown => 12,
            Char('G') => isize::MAX,
            Char('g') => isize::MIN,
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
        match key {
            Char('h') | Left => doc.set(doc.row, doc.col.saturating_sub(1)),
            Char('l') | Right => doc.set(doc.row, doc.col + 1),
            Home | Char('0') => doc.set(doc.row, 0),
            End | Char('$') => doc.set(doc.row, usize::MAX),
            Char('w' | 'b') => doc.word(key == Char('w')),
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
    fn symbols(&mut self) -> Result<()> {
        ensure!(!self.files.is_empty(), "No file selected");
        if self.focus == Focus::Files {
            self.focus = self.review.preferred();
        }
        ensure!(
            self.semantic.trust != Some(false),
            "Language servers disabled"
        );
        if self.semantic.trust.is_none() {
            self.modal = Some(Modal::Trust(true));
            return Ok(());
        }
        let file = self.files.get(self.index).context("No file selected")?;
        let id = self.semantic.symbols(file, &self.review, self.focus)?;
        self.modal = Some(Modal::Waiting(id));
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
        if key == Char('c') && event.modifiers.contains(Mod::CONTROL) {
            return Ok(true);
        }
        self.notice.clear();
        if self.modal.is_some() {
            self.modal_key(key)?;
            return Ok(false);
        }
        let command = event
            .modifiers
            .intersects(Mod::CONTROL | Mod::SUPER | Mod::META);
        match key {
            Char('r' | 'R') if command => self.symbols()?,
            _ if command => {}
            Char('q') => return Ok(true),
            Char('?') => self.modal = Some(Modal::Help),
            Char('1' | '2') => {
                self.refresh(if key == Char('1') {
                    Mode::Working
                } else {
                    Mode::Staged
                })?;
                self.focus = Focus::Files;
            }
            Char(k @ ('3' | '4' | '5' | '/')) => self.modal = Some(Modal::Pick(self.picker(k)?)),
            Char('r' | 'R') => self.refresh(self.mode.clone())?,
            Char('c') if !matches!(self.mode, Mode::Between(..)) => {
                self.modal = Some(Modal::Commit(String::new()))
            }
            Char(' ') => self.stage()?,
            Char('d') => {
                self.show_diff = !self.show_diff;
                if self.focus == Focus::Diff {
                    self.focus = Focus::source(self.review.side(self.focus));
                    self.review.mark = None;
                }
            }
            Char('v') if self.focus == Focus::Diff => {
                self.review.mark = if self.review.mark.is_none() {
                    Some(self.review.patch.row)
                } else {
                    None
                }
            }
            Char('s') => self.symbols()?,
            Esc => {
                if self.review.mark.take().is_none() {
                    self.focus = Focus::Files;
                }
            }
            Tab | BackTab => self.cycle(key == Tab && !event.modifiers.contains(Mod::SHIFT)),
            Enter if self.focus == Focus::Files && self.review.docs.iter().any(|d| d.present) => {
                self.focus = self.review.preferred()
            }
            Enter if self.focus == Focus::Diff => {
                self.focus = Focus::source(self.review.side(self.focus));
                self.review.mark = None;
            }
            Char('[' | ']') => self.review.hunk(key == Char(']')),
            _ => self.navigate(key),
        }
        if self.modal.is_none()
            && self.semantic.trust.is_none()
            && matches!(self.focus, Focus::Old | Focus::New)
        {
            self.modal = Some(Modal::Trust(false));
        }
        Ok(false)
    }
}
