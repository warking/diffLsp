use super::*;
use crate::{
    clipboard::Clipboard,
    review::{Review, SIDE_NAMES},
};
use std::fmt::Write as _;

#[derive(Default)]
pub struct Comments {
    pub items: Vec<Comment>,
    pub mark: Option<usize>,
    pub dirty: bool,
    pub clipboard: Clipboard,
    // Disambiguates several notes at the same source position.
    pub(super) current: Option<usize>,
}

pub struct Comment {
    pub mode: Mode,
    pub file: String,
    pub side: Focus,
    pub start: usize,
    pub end: usize,
    pub location: String,
    pub code: String,
    /// Source line of each `code` line; diff lines use the current side, else the previous.
    pub numbers: Vec<Option<usize>>,
    pub text: String,
    /// The commented lines are gone from where they were, or ambiguous.
    pub outdated: bool,
}

pub enum Panel {
    List(usize),
    Here {
        index: usize,
        scroll: std::cell::Cell<usize>,
        // The renderer knows the visible page and the commented line's screen rows.
        page: std::cell::Cell<usize>,
        anchor: std::cell::Cell<ratatui::layout::Rect>,
    },
    Delete {
        index: usize,
        local: bool,
    },
    Edit {
        index: Option<usize>,
        local: bool,
        input: Input,
        /// Where the comment applies, computed when the editor opens.
        location: String,
    },
}

impl Panel {
    fn browse(index: usize, local: bool) -> Self {
        if local {
            Self::Here {
                index,
                scroll: Default::default(),
                page: Default::default(),
                anchor: Default::default(),
            }
        } else {
            Self::List(index)
        }
    }
}

fn lines(start: usize, end: usize) -> String {
    if start == end {
        format!("{}", start + 1)
    } else {
        format!("{}-{}", start + 1, end + 1)
    }
}

/// Where rows `start..=end` of pane `focus` are, as shown and copied.
fn location(r: &Review, file: &File, focus: Focus, (start, end): (usize, usize)) -> Result<String> {
    if focus == Focus::Diff {
        let rows = r.rows.get(start..=end).context("No diff selected")?;
        let mut loc = String::new();
        for (s, name) in SIDE_NAMES.into_iter().enumerate() {
            let path = file.side_path(s);
            let mut numbers = rows.iter().filter_map(|row| row.lines[s]);
            if let Some(first) = numbers.next() {
                if !loc.is_empty() {
                    loc.push_str(" · ");
                }
                write!(
                    loc,
                    "{path}:{} {name}",
                    lines(first, numbers.next_back().unwrap_or(first))
                )
                .unwrap();
            }
        }
        ensure!(!loc.is_empty(), "Select code, not a diff header");
        return Ok(loc);
    }
    let s = r.side(focus);
    ensure!(
        focus != Focus::Files && end < r.docs[s].len(),
        "Focus a source or diff line first"
    );
    Ok(format!(
        "{}:{} {}",
        file.side_path(s),
        lines(start, end),
        SIDE_NAMES[s]
    ))
}

fn numbers(r: &Review, focus: Focus, start: usize, end: usize) -> Vec<Option<usize>> {
    (start..=end)
        .map(|row| r.source_row(focus, row).map(|(_, n)| n))
        .collect()
}

impl Comment {
    /// Follows the commented lines after `r` changed: where they were, else
    /// at their only other place. Otherwise the comment keeps its last
    /// position and is outdated, until the lines are back.
    fn follow(&mut self, r: &Review, file: &File) {
        let doc = match self.side {
            Focus::Old => &r.docs[0],
            Focus::New => &r.docs[1],
            _ => &r.patch,
        };
        let code: Vec<&str> = self.code.split('\n').collect();
        let found = |start: usize| {
            start + code.len() <= doc.len()
                && code
                    .iter()
                    .zip(start..)
                    .all(|(line, n)| *line == doc.line(n))
        };
        let start = if found(self.start) {
            Some(self.start)
        } else {
            // Blank lines or lone braces identify nothing, even if unique.
            let mut places = (0..doc.len()).filter(|&n| found(n));
            places
                .next()
                .filter(|_| places.next().is_none())
                .filter(|_| self.code.contains(char::is_alphanumeric))
        };
        self.outdated = start.is_none();
        let Some(start) = start else { return };
        let end = start + code.len() - 1;
        if let Ok(location) = location(r, file, self.side, (start, end)) {
            self.numbers = numbers(r, self.side, start, end);
            (self.start, self.end, self.location) = (start, end, location);
        }
    }
}

impl Comment {
    pub fn on_file(&self, mode: &Mode, file: &File) -> bool {
        self.mode == *mode
            && file.valid_path
            && match self.side {
                Focus::Old => !matches!(file.status, 'A' | '?') && self.file == file.old_path,
                Focus::New => file.status != 'D' && self.file == file.path,
                _ => self.file == file.path,
            }
    }

    pub fn covers(&self, row: usize) -> bool {
        (self.start..=self.end).contains(&row)
    }

    pub fn comparison(&self) -> String {
        self.mode.label()
    }
}

impl Comments {
    fn feedback(items: &[Comment]) -> String {
        let mut out = String::from(
            "Please address these code review comments. Check the current code against the quoted excerpts before editing.\n",
        );
        for (i, n) in items.iter().enumerate() {
            writeln!(
                out,
                "\n## {}. {} ({})\n\n{}\n",
                i + 1,
                n.location,
                if n.outdated {
                    format!("{}, outdated", n.comparison())
                } else {
                    n.comparison()
                },
                n.text
            )
            .unwrap();
            for line in n.code.split('\n') {
                writeln!(out, "    {line}").unwrap();
            }
        }
        out
    }
    /// Returns the route the text took, for the notice.
    fn copy(&mut self, single: Option<usize>) -> Result<String> {
        let items = single.map_or(self.items.as_slice(), |i| &self.items[i..=i]);
        let route = self.clipboard.copy(&Self::feedback(items))?;
        if items.len() == self.items.len() {
            self.dirty = false;
        }
        Ok(route)
    }
}

impl App {
    pub fn comments_here(&self) -> impl DoubleEndedIterator<Item = usize> + '_ {
        let file = self.current_file();
        let row = self.comment_row();
        self.comments
            .items
            .iter()
            .enumerate()
            .filter_map(move |(i, note)| {
                (note.side == self.focus
                    && note.covers(row)
                    && file.is_some_and(|f| note.on_file(&self.mode, f)))
                .then_some(i)
            })
    }

    fn comment_row(&self) -> usize {
        match self.focus {
            Focus::Files => 0,
            Focus::Diff => self.review.patch.row,
            focus => self.review.docs[self.review.side(focus)].row,
        }
    }

    pub fn comment_here(&self) -> Option<usize> {
        self.comments_here()
            .min_by_key(|&i| Some(i) != self.comments.current)
    }

    pub(super) fn open_comments(&mut self, local: bool) {
        let index = self.comment_here();
        if local && index.is_none() {
            self.notice = format!(
                "No comments here · {} add comment",
                self.keys.label(Action::Comment)
            );
            return;
        }
        let i = index
            .or_else(|| {
                let file = self.current_file()?;
                self.comments
                    .items
                    .iter()
                    .position(|n| n.on_file(&self.mode, file))
            })
            .unwrap_or(0);
        self.modal = Some(Modal::Comments(Panel::browse(i, local)));
    }

    pub(super) fn step_comment(&mut self, forward: bool) -> Result<()> {
        let items = &self.comments.items;
        ensure!(!items.is_empty(), "No comments yet");
        // Keep export order intact. Index breaks ties for multiple comments on one line.
        let side = |focus| match focus {
            Focus::Files => 0,
            Focus::Old => 1,
            Focus::New => 2,
            Focus::Diff => 3,
        };
        let key = |i: usize| {
            let n = &items[i];
            (&n.mode, n.file.as_str(), n.start, side(n.side), i)
        };
        let path = self.current_file().map_or("", |f| {
            if self.focus == Focus::Old {
                &f.old_path
            } else {
                &f.path
            }
        });
        let here = self
            .comment_here()
            .filter(|&i| items[i].start == self.comment_row());
        let from =
            here.map(key)
                .unwrap_or((&self.mode, path, self.comment_row(), side(self.focus), 0));
        let indices = 0..items.len();
        let i = if forward {
            indices.min_by_key(|&i| (key(i) <= from, key(i)))
        } else {
            indices.max_by_key(|&i| (key(i) < from, key(i)))
        }
        .unwrap();
        self.jump_comment(i)
    }

    pub fn comment_hints(&self, local: bool) -> String {
        let mut hints = self.keys.list_hint(true);
        if !local {
            hints.push_str("Enter jump  ");
        }
        for (action, text) in [
            (Action::CommentEdit, "edit"),
            (Action::CommentDelete, "delete"),
            (Action::CommentCopy, if local { "copy" } else { "copy all" }),
        ] {
            if let Some(key) = self.keys.labels(action).first() {
                write!(hints, "{key} {text}  ").unwrap();
            }
        }
        hints.push_str("Esc close");
        hints
    }
    pub(super) fn editing_draft(&self) -> bool {
        matches!(
            self.modal,
            Some(Modal::Commit(_) | Modal::Comments(Panel::Edit { .. }))
        )
    }
    pub fn quit_prompt(&self) -> String {
        let quit = self.keys.label(Action::Quit);
        if self.editing_draft() {
            return format!(
                "Your draft and uncopied comments will be lost.\nEsc resume editing · {quit} discard and quit"
            );
        }
        format!(
            "Comments only live in this session.\n{} review and copy · {quit} discard and quit · Esc cancel",
            self.keys.label(Action::Comments),
        )
    }
    pub fn comment_range(&self) -> (usize, usize) {
        let r = &self.review;
        if self.focus == Focus::Diff {
            let row = r.patch.row;
            return r.selected().map_or((row, row), |s| (*s.start(), *s.end()));
        }
        let row = r.docs[r.side(self.focus)].row;
        let anchor = self.comments.mark.unwrap_or(row);
        (anchor.min(row), anchor.max(row))
    }
    pub fn comment_location(&self) -> Result<String> {
        let file = self.current_file().context("No file selected")?;
        location(&self.review, file, self.focus, self.comment_range())
    }
    fn save_comment(&mut self, text: String, location: String) {
        let (start, end) = self.comment_range();
        let r = &self.review;
        let doc = if self.focus == Focus::Diff {
            &r.patch
        } else {
            &r.docs[r.side(self.focus)]
        };
        let mut code = String::new();
        for row in start..=end {
            if row != start {
                code.push('\n');
            }
            code.push_str(doc.line(row));
        }
        let numbers = numbers(r, self.focus, start, end);
        self.comments.items.push(Comment {
            mode: self.mode.clone(),
            // The path on the commented side: a later file at the old name of
            // a rename must not take the comment over.
            file: {
                let file = self.current_file().unwrap();
                match self.focus {
                    Focus::Old => file.side_path(0),
                    Focus::New => file.side_path(1),
                    _ => &file.path,
                }
                .to_owned()
            },
            side: self.focus,
            start,
            end,
            location,
            code,
            numbers,
            text,
            outdated: false,
        });
        self.comments.current = Some(self.comments.items.len() - 1);
        self.clear_marks();
        self.notice = format!(
            "Comment saved · {} review comments",
            self.keys.label(Action::Comments)
        );
    }
    /// Moves the shown file's comments along with their lines.
    pub(super) fn follow_comments(&mut self) {
        let Some(file) = &self.loaded else { return };
        for note in &mut self.comments.items {
            if note.on_file(&self.mode, file) {
                note.follow(&self.review, file);
            }
        }
    }
    fn jump_comment(&mut self, i: usize) -> Result<()> {
        self.recorded(|app| app.show_comment(i))?;
        self.comments.current = Some(i);
        Ok(())
    }
    fn show_comment(&mut self, i: usize) -> Result<()> {
        let n = &self.comments.items[i];
        // Source comments name the file as seen on their side.
        let side = match n.side {
            Focus::Old => Some(0),
            Focus::New => Some(1),
            _ => None,
        };
        let (mode, path) = (n.mode.clone(), n.file.clone());
        use super::tabs::Target;
        let mut opened = self.open_target(mode.clone(), Target::Path(&path, side), None);
        // The commented side may be gone (a file deleted from disk): the other
        // side of the same path still opens, and the check below reports it.
        if opened.is_err()
            && let Some(s) = side
        {
            opened = self.open_target(mode, Target::Path(&path, Some(1 - s)), None);
        }
        opened?;
        self.clear_marks();
        let n = &self.comments.items[i];
        let r = &mut self.review;
        if (n.side == Focus::Diff && r.rows.is_empty())
            || (n.side != Focus::Diff && !r.docs[r.side(n.side)].present)
        {
            self.notice = "Commented side no longer available · comment retained".into();
            self.modal = None;
            return Ok(());
        }
        self.focus = n.side;
        let doc = if self.focus == Focus::Diff {
            self.show_diff = true;
            r.goto_patch(n.start, 0);
            &r.patch
        } else {
            let s = r.side(n.side);
            r.docs[s].set(n.start, 0);
            r.sync(s);
            &r.docs[s]
        };
        if n.end >= doc.len()
            || !n
                .code
                .split('\n')
                .eq((n.start..=n.end).map(|row| doc.line(row)))
        {
            self.notice = "Source changed since review · showing original line number".into();
        }
        self.modal = None;
        Ok(())
    }
    /// Handles a key for the (taken) comment panel.
    pub(super) fn comment_key(&mut self, panel: Panel, event: &KeyEvent) -> Result<()> {
        let key = event.code;
        let count = self.comments.items.len();
        let normal = self.keys.action(config::Context::Normal, event);
        let next = match panel {
            Panel::Delete { index: i, local } => {
                if key != Char('y') {
                    Panel::browse(i, local)
                } else {
                    self.comments.items.remove(i);
                    self.comments.dirty = count > 1;
                    self.comments.current = None;
                    if local {
                        let Some(next) = self.comments_here().min_by_key(|&j| j.abs_diff(i)) else {
                            return Ok(());
                        };
                        Panel::browse(next, true)
                    } else {
                        Panel::List(i.min(self.comments.items.len().saturating_sub(1)))
                    }
                }
            }
            Panel::List(i) | Panel::Here { index: i, .. } => {
                let local = matches!(panel, Panel::Here { .. });
                let action = self.keys.action(config::Context::Comments, event);
                match (key, action, normal) {
                    (_, Some(_), _) if count == 0 => Panel::List(0),
                    (_, Some(Action::CommentDelete), _) => Panel::Delete { index: i, local },
                    (_, Some(Action::CommentEdit), _) => {
                        let n = &self.comments.items[i];
                        Panel::Edit {
                            index: Some(i),
                            local,
                            input: Input::new(n.text.clone()),
                            location: n.location.clone(),
                        }
                    }
                    (_, Some(Action::CommentCopy), _) => {
                        self.modal = Some(Modal::Comments(panel));
                        let route = self.comments.copy(local.then_some(i))?;
                        self.notice = if local {
                            format!("Copied comment via {route}")
                        } else {
                            format!("Copied {count} review comments for agent via {route}")
                        };
                        return Ok(());
                    }
                    (Esc, ..) | (_, _, Some(Action::Quit)) => return Ok(()),
                    (_, _, Some(Action::Comments)) if local => Panel::List(i),
                    (_, _, Some(Action::Comments)) => return Ok(()),
                    (_, _, Some(step @ (Action::Up | Action::Down))) => {
                        let down = step == Action::Down;
                        let next = if local {
                            if down {
                                self.comments_here().find(|&j| j > i)
                            } else {
                                self.comments_here().rev().find(|&j| j < i)
                            }
                            .unwrap_or(i)
                        } else if down {
                            (i + 1).min(count.saturating_sub(1))
                        } else {
                            i.saturating_sub(1)
                        };
                        if local {
                            self.comments.current = Some(next);
                        }
                        Panel::browse(next, local)
                    }
                    (Enter, ..) if !local && count > 0 => {
                        self.modal = Some(Modal::Comments(panel));
                        self.jump_comment(i)?;
                        return Ok(());
                    }
                    _ => {
                        if let Panel::Here { scroll, page, .. } = &panel
                            && let Some(action) = normal
                        {
                            scroll.set(scroll.get().saturating_add_signed(Self::list_step(
                                action,
                                page.get().max(1) as isize,
                            )));
                        }
                        panel
                    }
                }
            }
            Panel::Edit {
                index,
                local,
                mut input,
                location,
            } => {
                match key {
                    Esc => {
                        self.modal = index.map(|i| Modal::Comments(Panel::browse(i, local)));
                        return Ok(());
                    }
                    Enter if !input.text.trim().is_empty() => {
                        if let Some(i) = index {
                            self.comments.items[i].text = input.text;
                            self.modal = Some(Modal::Comments(Panel::browse(i, local)));
                        } else {
                            self.save_comment(input.text, location);
                        }
                        self.comments.dirty = true;
                        return Ok(());
                    }
                    Enter => self.notice = "Enter a comment before saving".into(),
                    _ if self.keys.action(config::Context::CommentEditor, event)
                        == Some(Action::CommentNewline) =>
                    {
                        input.paste("\n")
                    }
                    _ => {
                        input.key(event);
                    }
                }
                Panel::Edit {
                    index,
                    local,
                    input,
                    location,
                }
            }
        };
        self.modal = Some(Modal::Comments(next));
        Ok(())
    }
    pub fn paste(&mut self, text: &str) {
        if self.confirming_quit {
            return;
        }
        if self.armed.take().is_some() {
            self.notice.clear();
        }
        match &mut self.modal {
            Some(Modal::Comments(Panel::Edit { input, .. })) => input.paste(&editor_text(text)),
            Some(Modal::Commit(input)) => input.paste(&editor_text(text.trim_end())),
            Some(Modal::Search(input)) => input.paste_line(text),
            Some(Modal::Line(input)) => input.paste(&digits(text)),
            Some(Modal::Pick(p)) => p.paste(text),
            _ => {}
        }
    }
}

/// `text` for the multi-line editors: CR LF and CR line breaks as LF, and no
/// control chars but tabs, which the editors would hide yet save and copy.
fn editor_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                chars.next_if_eq(&'\n');
                out.push('\n');
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The ASCII digits of `text`, for the line-number field.
fn digits(text: &str) -> String {
    text.chars().filter(char::is_ascii_digit).collect()
}

#[cfg(test)]
mod tests {
    use super::{digits, editor_text};

    #[test]
    fn line_paste_keeps_only_digits() {
        assert_eq!(digits(" 12a3\n"), "123");
    }

    #[test]
    fn editor_paste_drops_the_control_chars_it_would_hide() {
        assert_eq!(editor_text("a\r\nb\rc\x1b[1m\td\u{85}"), "a\nb\nc[1m\td");
    }
}
