use std::{
    path::Path,
    sync::{Arc, LazyLock, mpsc},
    thread,
};

use ratatui::style::{Color, Modifier};
use serde_json::Value;
use syntect::{
    easy::HighlightLines,
    highlighting::{Color as SyntaxColor, FontStyle, StyleModifier, Theme, ThemeItem},
    parsing::SyntaxSet,
};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// `#RRGGBB` (any alpha suffix is ignored).
fn hex(text: &str) -> SyntaxColor {
    let rgb = text
        .strip_prefix('#')
        .and_then(|digits| u32::from_str_radix(digits.get(..6)?, 16).ok())
        .expect("theme colors are #RRGGBB");
    let [_, r, g, b] = rgb.to_be_bytes();
    SyntaxColor { r, g, b, a: 255 }
}

/// Cursor's "Default Dark Modern" token colors: the rules of `dark_vs.json`
/// then `dark_plus.json` from Cursor's theme-defaults extension, in include
/// order so later rules win ties as they do in the editor.
static THEME: LazyLock<Theme> = LazyLock::new(|| {
    let json: Value = serde_json::from_str(include_str!("../themes/cursor-dark-modern.json"))
        .expect("valid theme JSON");
    let mut theme = Theme::default();
    theme.settings.foreground = json["foreground"].as_str().map(hex);
    theme.scopes = json["tokenColors"]
        .as_array()
        .expect("theme has tokenColors")
        .iter()
        .map(|rule| {
            let scope = match &rule["scope"] {
                Value::Array(scopes) => scopes
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", "),
                scope => scope.as_str().expect("scope is a string").to_owned(),
            };
            let settings = &rule["settings"];
            let font_style = settings["fontStyle"].as_str().map(|styles| {
                styles
                    .split_whitespace()
                    .fold(FontStyle::empty(), |font, style| match style {
                        "bold" => font | FontStyle::BOLD,
                        "italic" => font | FontStyle::ITALIC,
                        "underline" => font | FontStyle::UNDERLINE,
                        _ => font,
                    })
            });
            ThemeItem {
                scope: scope.parse().expect("valid syntax selector"),
                style: StyleModifier {
                    foreground: settings["foreground"].as_str().map(hex),
                    font_style,
                    ..StyleModifier::default()
                },
            }
        })
        .collect();
    theme
});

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
    HighlightLines::new(syntax, &THEME)
}

fn line_tokens(parser: &mut HighlightLines<'_>, line: &str) -> Vec<Token> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut end = 0;
    if let Ok(parts) = parser.highlight_line(line, &SYNTAXES) {
        for (style, part) in parts {
            end += part.len();
            let fg = style.foreground;
            let color = Color::Rgb(fg.r, fg.g, fg.b);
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
    fn rust_tokens_use_cursor_dark_modern_colors() {
        let line = &snippet("a.rs", "// note\nfn main() {}\n");
        let rgb = |hex: u32| {
            let [_, r, g, b] = hex.to_be_bytes();
            Color::Rgb(r, g, b)
        };
        assert_eq!(line[0][0].color, rgb(0x6A9955), "comment");
        assert_eq!(line[1][0].color, rgb(0x569CD6), "`fn` storage");
        let main = line[1].iter().find(|t| t.end > 3).unwrap();
        assert_eq!(main.color, rgb(0xDCDCAA), "function name");
    }
}
