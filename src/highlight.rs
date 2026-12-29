use std::{
    path::Path,
    sync::{Arc, LazyLock, mpsc},
    thread,
};

use ratatui::style::{Color, Modifier};
use syntect::{easy::HighlightLines, highlighting::FontStyle, parsing::SyntaxSet};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// Longer lines (minified bundles) stay uncoloured: highlighting one can't be
/// interrupted, and would keep a thread busy long after its file was left.
const MAX_LINE: usize = 16 * 1024;

pub struct Token {
    pub end: usize,
    pub color: Color,
    pub modifier: Modifier,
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
    HighlightLines::new(syntax, &crate::theme::active().syntax)
}

fn line_tokens(parser: &mut HighlightLines<'_>, line: &str) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    if line.len() > MAX_LINE {
        return tokens;
    }
    let mut end = 0;
    if let Ok(parts) = parser.highlight_line(line, &SYNTAXES) {
        for (style, part) in parts {
            end += part.len();
            let fg = style.foreground;
            let color = if fg.a == 0 {
                crate::theme::palette().text
            } else {
                Color::Rgb(fg.r, fg.g, fg.b)
            };
            let modifier = [
                (FontStyle::BOLD, Modifier::BOLD),
                (FontStyle::ITALIC, Modifier::ITALIC),
                (FontStyle::UNDERLINE, Modifier::UNDERLINED),
            ]
            .into_iter()
            .filter(|(font, _)| style.font_style.contains(*font))
            .fold(Modifier::empty(), |all, (_, modifier)| all | modifier);
            if let Some(last) = tokens.last_mut()
                && last.color == color
                && last.modifier == modifier
            {
                last.end = end;
            } else {
                tokens.push(Token {
                    end,
                    color,
                    modifier,
                });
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
    /// The worker stops once this is gone.
    _alive: Arc<()>,
}

impl Syntax {
    pub fn start(path: &str, text: Arc<str>) -> Self {
        if text.is_empty() {
            return Self::default();
        }
        let path = path.to_owned();
        let (send, pending) = mpsc::sync_channel(4);
        let alive = Arc::new(());
        let wanted = Arc::downgrade(&alive);
        // Each immutable revision owns its receiver. Switching files drops both,
        // cancelling the old worker at the next line and excluding stale colors.
        thread::spawn(move || {
            let Some(syntax) = find_syntax(Path::new(&path), &text) else {
                return;
            };
            let mut parser = parser(syntax);
            let mut batch = Vec::new();
            for line in text.split_inclusive('\n') {
                if wanted.strong_count() == 0 {
                    return;
                }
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
            _alive: alive,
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

    #[test]
    fn custom_syntax_can_override_or_replace_the_bundled_rules() {
        let syntax = find_syntax(Path::new("main.rs"), "").unwrap();
        for inherit in [true, false] {
            let theme = crate::theme::Theme::parse(&format!("[syntax]\ninherit = {inherit}\nrules = [{{ scope = 'comment', foreground = '#123456', style = 'bold italic' }}]")).unwrap();
            let mut parser = HighlightLines::new(syntax, &theme.syntax);
            let tokens = line_tokens(&mut parser, "// comment\n");
            assert_eq!(tokens[0].color, Color::Rgb(18, 52, 86));
            assert_eq!(tokens[0].modifier, Modifier::BOLD | Modifier::ITALIC);
            let tokens = line_tokens(&mut parser, "fn main() {}\n");
            assert_eq!(
                tokens[0].color,
                if inherit {
                    Color::Rgb(86, 156, 214)
                } else {
                    crate::theme::palette().text
                }
            );
        }
    }

    #[test]
    fn rust_tokens_use_cursor_dark_modern_colors() {
        let line = &snippet("a.rs", "// note\nfn main() {}\nreturn\n");
        let rgb = |hex: u32| {
            let [_, r, g, b] = hex.to_be_bytes();
            Color::Rgb(r, g, b)
        };
        assert_eq!(line[0][0].color, rgb(0x6A9955), "comment");
        assert_eq!(line[1][0].color, rgb(0x569CD6), "`fn` storage");
        let main = line[1].iter().find(|t| t.end > 3).unwrap();
        assert_eq!(main.color, rgb(0xDCDCAA), "function name");
        assert_eq!(line[2][0].color, rgb(0xC586C0), "control keyword");
    }

    #[test]
    fn overlong_lines_stay_plain_without_affecting_the_rest() {
        let long = format!("let a = \"{}\";\n", "x".repeat(MAX_LINE));
        let lines = snippet("a.rs", &format!("{long}// note\n"));
        assert!(lines[0].is_empty());
        assert!(!lines[1].is_empty());
    }
}
