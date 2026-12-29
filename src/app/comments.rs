use super::*;
use crate::{clipboard::Clipboard, review::SIDE_NAMES};
use std::fmt::Write as _;

#[derive(Default)]
pub struct Comments {
    pub items: Vec<Comment>,
    pub mark: Option<usize>,
    pub dirty: bool,
    pub clipboard: Clipboard,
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
}

pub enum Panel {
    List(usize),
    Delete(usize),
    Edit {
        index: Option<usize>,
        input: Input,
        /// Where the comment applies, computed when the editor opens.
        location: String,
    },
}

fn lines(start: usize, end: usize) -> String {
    if start == end {
        format!("{}", start + 1)
    } else {
        format!("{}-{}", start + 1, end + 1)
    }
}

impl Comment {
    pub fn comparison(&self) -> String {
        self.mode.label()
    }
}

impl Comments {
    fn feedback(&self) -> String {
        let mut out = String::from(
            "Please address these code review comments. Check the current code against the quoted excerpts before editing.\n",
        );
        for (i, n) in self.items.iter().enumerate() {
            writeln!(
                out,
                "\n## {}. {} ({})\n\n{}\n",
                i + 1,
                n.location,
                n.comparison(),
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
    fn copy(&mut self) -> Result<String> {
        let route = self.clipboard.copy(&self.feedback())?;
        self.dirty = false;
        Ok(route)
    }
}

impl App {
    pub fn comment_hints(&self) -> String {
        let mut hints = self.keys.list_hint(true);
        hints.push_str("Enter jump  ");
        for (action, text) in [
            (Action::CommentEdit, "edit"),
            (Action::CommentDelete, "delete"),
            (Action::CommentCopy, "copy all"),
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
        let (start, end) = self.comment_range();
        let r = &self.review;
        if self.focus == Focus::Diff {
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
        ensure!(
            self.focus != Focus::Files && end < r.docs[r.side(self.focus)].len(),
            "Focus a source or diff line first"
        );
        let s = r.side(self.focus);
        Ok(format!(
            "{}:{} {}",
            file.side_path(s),
            lines(start, end),
            SIDE_NAMES[s]
        ))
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
        let mut numbers = Vec::with_capacity(end - start + 1);
        for row in start..=end {
            if row != start {
                code.push('\n');
            }
            code.push_str(doc.line(row));
            numbers.push(if self.focus == Focus::Diff {
                r.rows.get(row).and_then(|r| r.lines[1].or(r.lines[0]))
            } else {
                Some(row)
            });
        }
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
        });
        self.clear_marks();
        self.notice = format!(
            "Comment saved · {} review comments",
            self.keys.label(Action::Comments)
        );
    }
    fn jump_comment(&mut self, i: usize) -> Result<()> {
        self.recorded(|app| app.show_comment(i))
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
            Panel::Delete(i) => {
                if key == Char('y') {
                    self.comments.items.remove(i);
                    self.comments.dirty = count > 1;
                }
                Panel::List(i.min(self.comments.items.len().saturating_sub(1)))
            }
            // List actions win over the normal-mode keys used for browsing and closing.
            Panel::List(i) => match (
                key,
                self.keys.action(config::Context::Comments, event),
                normal,
            ) {
                (_, Some(_), _) if count == 0 => Panel::List(0),
                (_, Some(Action::CommentDelete), _) => Panel::Delete(i),
                (_, Some(Action::CommentEdit), _) => {
                    let n = &self.comments.items[i];
                    Panel::Edit {
                        index: Some(i),
                        input: Input::new(n.text.clone()),
                        location: n.location.clone(),
                    }
                }
                (_, Some(Action::CommentCopy), _) => {
                    self.modal = Some(Modal::Comments(Panel::List(i)));
                    let route = self.comments.copy()?;
                    self.notice = format!("Copied {count} review comments for agent via {route}");
                    return Ok(());
                }
                (Esc, ..) | (_, _, Some(Action::Comments | Action::Quit)) => return Ok(()),
                (_, _, Some(Action::Up)) => Panel::List(i.saturating_sub(1)),
                (_, _, Some(Action::Down)) => Panel::List((i + 1).min(count.saturating_sub(1))),
                (Enter, ..) if count > 0 => {
                    self.modal = Some(Modal::Comments(Panel::List(i)));
                    self.jump_comment(i)?;
                    return Ok(());
                }
                _ => Panel::List(i),
            },
            Panel::Edit {
                index,
                mut input,
                location,
            } => {
                match key {
                    Esc => {
                        self.modal = index.map(|i| Modal::Comments(Panel::List(i)));
                        return Ok(());
                    }
                    Enter if !input.text.trim().is_empty() => {
                        if let Some(i) = index {
                            self.comments.items[i].text = input.text;
                            self.modal = Some(Modal::Comments(Panel::List(i)));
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
