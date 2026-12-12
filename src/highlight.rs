use std::{
    path::Path,
    sync::{Arc, LazyLock, mpsc},
    thread,
};

use ratatui::style::Color;
use syntect::{easy::HighlightLines, highlighting::ThemeSet, parsing::SyntaxSet};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);
static THEMES: LazyLock<ThemeSet> = LazyLock::new(ThemeSet::load_defaults);

pub type Words = [Vec<std::ops::Range<usize>>; 2];

// Return source byte ranges, not terminal columns or patch offsets.
pub fn changed_words(old: &str, new: &str) -> Words {
    use similar::{ChangeTag, TextDiff};
    let mut words: Words = Default::default();
    let mut offsets = [0; 2];
    let diff = TextDiff::configure()
        .timeout(std::time::Duration::from_millis(10))
        .diff_unicode_words(old, new);
    for change in diff.iter_all_changes() {
        let len = change.value().len();
        let side = match change.tag() {
            ChangeTag::Equal => {
                offsets[0] += len;
                offsets[1] += len;
                continue;
            }
            ChangeTag::Delete => 0,
            ChangeTag::Insert => 1,
        };
        let start = offsets[side];
        offsets[side] += len;
        if let Some(last) = words[side].last_mut()
            && last.end == start
        {
            last.end += len;
        } else {
            words[side].push(start..start + len);
        }
    }
    words
}

pub struct Token {
    pub end: usize,
    pub color: Color,
}

type Batch = Vec<Vec<Token>>;

fn find_syntax(path: &Path, text: &str) -> Option<&'static syntect::parsing::SyntaxReference> {
    [path.file_name(), path.extension()]
        .into_iter()
        .flatten()
        .filter_map(|s| s.to_str())
        .find_map(|s| SYNTAXES.find_syntax_by_extension(s))
        .or_else(|| SYNTAXES.find_syntax_by_first_line(text.lines().next()?))
}

fn parser(syntax: &syntect::parsing::SyntaxReference) -> HighlightLines<'static> {
    HighlightLines::new(syntax, &THEMES.themes["base16-ocean.dark"])
}

fn line_tokens(parser: &mut HighlightLines<'_>, line: &str) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut end = 0;
    if let Ok(parts) = parser.highlight_line(line, &SYNTAXES) {
        for (style, part) in parts {
            end += part.len();
            let fg = style.foreground;
            let color = Color::Rgb(fg.r, fg.g, fg.b);
            if let Some(last) = tokens.last_mut()
                && last.color == color
            {
                last.end = end;
            } else {
                tokens.push(Token { end, color });
            }
        }
    }
    tokens
}

/// Highlights a short snippet (e.g. a hover signature) on the calling thread,
/// using the grammar for `path`. Empty when no grammar matches.
pub fn snippet(path: &str, text: &str) -> Batch {
    let Some(syntax) = find_syntax(Path::new(path), text) else {
        return Batch::new();
    };
    let mut parser = parser(syntax);
    text.split_inclusive('\n')
        .map(|line| line_tokens(&mut parser, line))
        .collect()
}

#[derive(Default)]
pub struct Syntax {
    lines: Batch,
    pending: Option<mpsc::Receiver<Batch>>,
}

impl Syntax {
    pub fn start(path: &str, text: Arc<str>) -> Self {
        if text.is_empty() {
            return Self::default();
        }
        let path = path.to_owned();
        let (send, pending) = mpsc::sync_channel(4);
        // Each immutable revision owns its receiver. Switching files drops it,
        // cancelling the old worker at the next batch and excluding stale colors.
        thread::spawn(move || {
            let Some(syntax) = find_syntax(Path::new(&path), &text) else {
                return;
            };
            let mut parser = parser(syntax);
            let mut batch = Vec::new();
            for line in text.split_inclusive('\n') {
                batch.push(line_tokens(&mut parser, line));
                if batch.len() == 128 && send.send(std::mem::take(&mut batch)).is_err() {
                    return;
                }
            }
            if !batch.is_empty() {
                let _ = send.send(batch);
            }
        });
        Self {
            pending: Some(pending),
            ..Self::default()
        }
    }
    pub fn poll(&mut self) -> bool {
        let before = self.lines.len();
        while let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(lines) => self.lines.extend(lines),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => self.pending = None,
            }
        }
        self.lines.len() != before
    }
    pub fn tokens(&self, row: usize) -> &[Token] {
        self.lines.get(row).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn punctuation_and_unicode_offsets() {
        let old = "café.call(foo, 1);";
        let new = "café.call(bar, 2);";
        let [removed, added] = changed_words(old, new);
        assert_eq!(
            removed.into_iter().map(|r| &old[r]).collect::<Vec<_>>(),
            ["foo", "1"]
        );
        assert_eq!(
            added.into_iter().map(|r| &new[r]).collect::<Vec<_>>(),
            ["bar", "2"]
        );
    }
    #[test]
    fn multiline_comment_retains_grammar_state() {
        let mut syntax = Syntax::start("test.rs", "/*\nlet a = 2;\n*/\nlet a = 2;\n".into());
        syntax.lines = syntax
            .pending
            .take()
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        assert_ne!(syntax.tokens(1)[0].color, syntax.tokens(3)[0].color);
    }
}
