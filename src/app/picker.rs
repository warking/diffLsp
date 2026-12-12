//! Shared filtering and keyboard handling for file, revision and symbol pickers.
use super::Input;
use crate::git::Commit;
use crossterm::event::{KeyCode, KeyCode::*, KeyEvent};
use std::cell::Cell;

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
    pub commits: Vec<Commit>,
    pub details: Details,
    query: Input,
    pub selected: usize,
    lower: Vec<String>,
    /// Original indices, only populated when the query is nonempty.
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
            commits: Vec::new(),
            details: Details::default(),
            query: Input::default(),
            selected: 0,
            filtered: Vec::new(),
        }
    }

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

    pub fn query(&self) -> &Input {
        &self.query
    }

    fn refilter(&mut self) {
        self.selected = 0;
        self.details.focused = false;
        self.details.scroll = 0;
        self.filtered.clear();
        if !self.query.text.is_empty() {
            let query = self.query.text.to_lowercase();
            self.filtered.extend(
                self.lower
                    .iter()
                    .enumerate()
                    .filter(|(_, text)| text.contains(&query))
                    .map(|(i, _)| i),
            );
        }
    }

    pub fn matching(&self) -> impl ExactSizeIterator<Item = usize> {
        let all = self.query.text.is_empty();
        let len = if all {
            self.items.len()
        } else {
            self.filtered.len()
        };
        (0..len).map(move |i| if all { i } else { self.filtered[i] })
    }

    pub fn commit(&self) -> Option<&Commit> {
        self.commits.get(self.matching().nth(self.selected)?)
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.query.paste(text.trim_end());
        self.refilter();
    }

    /// Returns the original item index on confirmation, not its filtered position.
    pub(super) fn key(&mut self, event: &KeyEvent) -> Option<usize> {
        let before = self.selected;
        let shown = self.details.shown.get();
        match event.code {
            Tab | BackTab if shown => self.details.focused = !self.details.focused,
            Right if shown && self.query.cursor == self.query.text.len() => {
                self.details.focused = true;
            }
            Left if self.details.focused => self.details.focused = false,
            Up | Down | PageUp | PageDown | Home | End if shown && self.details.focused => {
                self.details.scroll(event.code);
            }
            Up => self.selected = self.selected.saturating_sub(1),
            Down if self.selected + 1 < self.matching().len() => self.selected += 1,
            Enter => return self.matching().nth(self.selected),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtering_resets_scrolled_details_even_at_the_same_list_position() {
        let mut picker = Picker::new(
            "Files",
            vec![
                ("a".into(), Choice::File(0)),
                ("Beta".into(), Choice::File(1)),
            ],
        );
        let key = |code| KeyEvent::new(code, crossterm::event::KeyModifiers::NONE);
        picker.details.shown.set(true);
        picker.details.extent.set((10, 4));
        picker.key(&key(Tab));
        picker.key(&key(End));
        picker.paste("b\n");
        assert!(!picker.details.focused);
        assert_eq!(picker.details.scroll, 0);
        assert_eq!(picker.key(&key(Enter)), Some(1));
        picker.key(&key(Char('x')));
        assert_eq!(picker.key(&key(Enter)), None);
        picker.key(&key(Backspace));
        picker.key(&key(Backspace));
        assert_eq!(picker.key(&key(Enter)), Some(0));
    }

    #[test]
    fn details_scroll_stays_within_the_drawn_range() {
        let mut details = Details::default();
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
