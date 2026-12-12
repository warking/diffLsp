use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// A single text field with a caret.
#[derive(Default, Clone, Debug)]
pub struct Input {
    pub text: String,
    /// Caret, a byte offset on a char boundary.
    pub cursor: usize,
}

impl Input {
    /// Caret at the end.
    pub fn new(text: String) -> Self {
        Self {
            cursor: text.len(),
            text,
        }
    }

    fn prev(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .chars()
                .next()
                .map_or(0, char::len_utf8)
    }

    /// Applies an editing key. Chars typed with CONTROL, ALT or SUPER are not
    /// inserted. Returns whether the key was handled.
    pub fn key(&mut self, event: &KeyEvent) -> bool {
        match event.code {
            KeyCode::Char(c)
                if !event.modifiers.intersects(
                    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER,
                ) =>
            {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            KeyCode::Backspace => {
                let at = self.prev();
                self.text.drain(at..self.cursor);
                self.cursor = at;
            }
            KeyCode::Delete => {
                let end = self.next();
                self.text.drain(self.cursor..end);
            }
            KeyCode::Left => self.cursor = self.prev(),
            KeyCode::Right => self.cursor = self.next(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            _ => return false,
        }
        true
    }

    /// Inserts at the caret.
    pub fn paste(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn modified_chars_are_not_inserted() {
        let mut input = Input::default();
        for m in [
            KeyModifiers::CONTROL,
            KeyModifiers::ALT,
            KeyModifiers::SUPER,
        ] {
            assert!(!input.key(&key(KeyCode::Char('f'), m)));
        }
        assert!(input.key(&key(KeyCode::Char('F'), KeyModifiers::SHIFT)));
        assert_eq!(input.text, "F");
    }

    #[test]
    fn caret_editing_mid_text() {
        let mut input = Input::new("aé".into());
        let none = KeyModifiers::NONE;
        input.key(&key(KeyCode::Left, none));
        input.key(&key(KeyCode::Char('x'), none));
        assert_eq!((input.text.as_str(), input.cursor), ("axé", 2));
        input.key(&key(KeyCode::Delete, none));
        assert_eq!(input.text, "ax");
        input.key(&key(KeyCode::Home, none));
        input.key(&key(KeyCode::Backspace, none));
        input.key(&key(KeyCode::Delete, none));
        assert_eq!((input.text.as_str(), input.cursor), ("x", 0));
        input.paste("é");
        input.key(&key(KeyCode::End, none));
        input.key(&key(KeyCode::Backspace, none));
        assert_eq!((input.text.as_str(), input.cursor), ("é", 2));
    }
}
