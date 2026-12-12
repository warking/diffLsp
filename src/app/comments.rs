use super::*;
use std::{
    fmt::Write as _,
    io::Write as _,
    process::{Command, Stdio},
};

#[derive(Default)]
pub struct Comments {
    pub items: Vec<Comment>,
    pub mark: Option<usize>,
    pub dirty: bool,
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
        text: String,
        cursor: usize,
    },
    Quit,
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
        match &self.mode {
            Mode::Working => "Index → Worktree".into(),
            Mode::Staged => "HEAD → Index".into(),
            Mode::Between(a, b) => format!("{} → {}", &a[..8], &b[..8]),
        }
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
    fn copy(&mut self) -> Result<()> {
        let text = self.feedback();
        let programs: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
            &[("/usr/bin/pbcopy", &[])]
        } else if cfg!(windows) {
            &[("clip.exe", &[])]
        } else {
            &[
                ("wl-copy", &[]),
                ("xclip", &["-selection", "clipboard"]),
                ("xsel", &["--clipboard", "--input"]),
            ]
        };
        for (program, args) in programs {
            let Ok(mut child) = Command::new(program)
                .args(*args)
                .stdin(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            let sent = child.stdin.take().unwrap().write_all(text.as_bytes());
            if child.wait()?.success() && sent.is_ok() {
                self.dirty = false;
                return Ok(());
            }
        }
        anyhow::bail!("Clipboard unavailable. Check pbcopy, wl-copy or xclip. Comments retained.")
    }
}

impl App {
    pub fn comment_hints(&self) -> String {
        let label = |action| self.keys.label(action);
        format!(
            "↑↓ select  Enter jump  {} edit  {} delete  {} copy all  Esc close",
            label(Key::CommentEdit),
            label(Key::CommentDelete),
            label(Key::CommentCopy),
        )
    }
    pub fn quit_prompt(&self) -> String {
        format!(
            "Comments only live in this session.\n{} review and copy · {} discard and quit · Esc cancel",
            self.keys.label(Key::Comments),
            self.keys.label(Key::Quit),
        )
    }
}

impl App {
    pub fn comment_range(&self) -> (usize, usize) {
        let r = &self.review;
        let (row, mark) = if self.focus == Focus::Diff {
            (r.patch.row, r.mark)
        } else {
            (r.docs[r.side(self.focus)].row, self.comments.mark)
        };
        let anchor = mark.unwrap_or(row);
        (anchor.min(row), anchor.max(row))
    }
    pub fn comment_location(&self) -> Result<String> {
        let file = self.files.get(self.index).context("No file selected")?;
        let (start, end) = self.comment_range();
        let r = &self.review;
        if self.focus == Focus::Diff {
            let rows = r.rows.get(start..=end).context("No diff selected")?;
            let mut loc = String::new();
            for (s, name, path) in [(0, "Previous", &file.old_path), (1, "Current", &file.path)] {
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
        let (name, path) = if self.focus == Focus::Old {
            ("Previous", &file.old_path)
        } else {
            ("Current", &file.path)
        };
        Ok(format!("{path}:{} {name}", lines(start, end)))
    }
    fn save_comment(&mut self, text: String) -> Result<()> {
        let location = self.comment_location()?;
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
            file: self.files[self.index].path.clone(),
            side: self.focus,
            start,
            end,
            location,
            code,
            numbers,
            text,
        });
        self.review.mark = None;
        self.comments.mark = None;
        self.notice = "Comment saved · C review comments".into();
        Ok(())
    }
    fn jump_comment(&mut self, i: usize) -> Result<()> {
        if self.mode != self.comments.items[i].mode {
            self.refresh(self.comments.items[i].mode.clone())?;
        }
        let n = &self.comments.items[i];
        let index = self
            .files
            .iter()
            .position(|f| f.path == n.file)
            .context("File no longer in comparison; comment retained")?;
        if index != self.index {
            self.index = index;
            self.load();
        }
        let n = &self.comments.items[i];
        self.focus = n.side;
        self.comments.mark = None;
        self.review.mark = None;
        let r = &mut self.review;
        let doc = if self.focus == Focus::Diff {
            self.show_diff = true;
            r.from_patch_row(n.start);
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
    pub(super) fn comment_key(&mut self, event: KeyEvent) -> Result<bool> {
        let Some(Modal::Comments(panel)) = self.modal.take() else {
            unreachable!()
        };
        let key = event.code;
        let count = self.comments.items.len();
        let normal = self.keys.action(config::Context::Normal, &event);
        let list = self.keys.action(config::Context::Comments, &event);
        let next = match panel {
            Panel::Quit => match normal {
                Some(Key::Quit) => return Ok(true),
                Some(Key::Comments) => Panel::List(0),
                _ => return Ok(false),
            },
            Panel::Delete(i) => {
                if key == Char('y') {
                    self.comments.items.remove(i);
                    self.comments.dirty = count > 1;
                }
                Panel::List(i.min(self.comments.items.len().saturating_sub(1)))
            }
            // List actions win over the normal-mode keys used for browsing and closing.
            Panel::List(i) => match (key, list, normal) {
                (_, Some(_), _) if count == 0 => Panel::List(0),
                (_, Some(Key::CommentDelete), _) => Panel::Delete(i),
                (_, Some(Key::CommentEdit), _) => {
                    let text = self.comments.items[i].text.clone();
                    Panel::Edit {
                        index: Some(i),
                        cursor: text.len(),
                        text,
                    }
                }
                (_, Some(Key::CommentCopy), _) => {
                    self.modal = Some(Modal::Comments(Panel::List(i)));
                    self.comments.copy()?;
                    self.notice = format!("Copied {count} review comments for agent");
                    return Ok(false);
                }
                (Esc, ..) | (_, _, Some(Key::Comments | Key::Quit)) => return Ok(false),
                (Up, ..) | (_, _, Some(Key::Up)) => Panel::List(i.saturating_sub(1)),
                (Down, ..) | (_, _, Some(Key::Down)) => {
                    Panel::List((i + 1).min(count.saturating_sub(1)))
                }
                (Enter, ..) if count > 0 => {
                    self.modal = Some(Modal::Comments(Panel::List(i)));
                    self.jump_comment(i)?;
                    return Ok(false);
                }
                _ => Panel::List(i),
            },
            Panel::Edit {
                index,
                mut text,
                mut cursor,
            } => {
                let prev = || {
                    text[..cursor]
                        .char_indices()
                        .next_back()
                        .map_or(0, |(i, _)| i)
                };
                match key {
                    Esc => {
                        self.modal = index.map(|i| Modal::Comments(Panel::List(i)));
                        return Ok(false);
                    }
                    Enter if !text.trim().is_empty() => {
                        if let Some(i) = index {
                            self.comments.items[i].text = text;
                            self.modal = Some(Modal::Comments(Panel::List(i)));
                        } else {
                            self.save_comment(text)?;
                        }
                        self.comments.dirty = true;
                        return Ok(false);
                    }
                    Enter => self.notice = "Enter a comment before saving".into(),
                    Left => cursor = prev(),
                    Right => cursor += text[cursor..].chars().next().map_or(0, char::len_utf8),
                    Home => cursor = 0,
                    End => cursor = text.len(),
                    Backspace if cursor > 0 => {
                        cursor = prev();
                        text.remove(cursor);
                    }
                    Delete if cursor < text.len() => {
                        text.remove(cursor);
                    }
                    Char('n') if event.modifiers.contains(Mod::CONTROL) => {
                        text.insert(cursor, '\n');
                        cursor += 1;
                    }
                    Char(c) if !event.modifiers.contains(Mod::CONTROL) => {
                        text.insert(cursor, c);
                        cursor += c.len_utf8();
                    }
                    _ => {}
                }
                Panel::Edit {
                    index,
                    text,
                    cursor,
                }
            }
        };
        self.modal = Some(Modal::Comments(next));
        Ok(false)
    }
    pub fn paste(&mut self, text: &str) {
        if let Some(Modal::Comments(Panel::Edit {
            text: body, cursor, ..
        })) = &mut self.modal
        {
            let clean = text.replace("\r\n", "\n").replace('\r', "\n");
            body.insert_str(*cursor, &clean);
            *cursor += clean.len();
        } else if let Some(Modal::Search(s) | Modal::Commit(s) | Modal::Line(s)) = &mut self.modal {
            s.push_str(text.trim_end());
        } else if let Some(Modal::Pick(p)) = &mut self.modal {
            p.query.push_str(text.trim_end());
            p.selected = 0;
        }
    }
}
