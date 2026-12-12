//! Bracket pair matching for `()`, `[]` and `{}` that skips strings and
//! comments, plus the data needed to render VS Code-style bracket pair guides.

use std::ops::Range;

/// Zero-based (line, column) with column counted in Rust chars of the line (the editor cursor's unit).
pub type Pos = (usize, usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pair {
    pub open: Pos,
    pub close: Pos,
}

/// A vertical guide for a multi-line pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guide {
    pub pair: Pair,
    /// Terminal cell column (tab = 4 cells): the indentation width of the
    /// opening bracket's line.
    pub column: usize,
    /// Lines on which the guide is drawn.
    pub lines: Range<usize>,
}

#[derive(Default)]
pub struct Brackets {
    /// All pairs sorted by `open`.
    by_open: Vec<Pair>,
    /// Index (into `by_open`) of the innermost pair enclosing each pair.
    parent: Vec<u32>,
    /// All pairs sorted by `close`.
    by_close: Vec<Pair>,
    /// Guides sorted by `pair.open` (so by `lines.start`, parents first).
    guides: Vec<Guide>,
    /// `guide_max_end[i]` = max `lines.end` over `guides[..=i]`.
    guide_max_end: Vec<usize>,
}

const NO_PARENT: u32 = u32::MAX;
const TAB_WIDTH: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineComment {
    Slash,
    Hash,
    /// `#` only at a word start (shell).
    HashWord,
    DashDash,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SingleQuote {
    Ordinary,
    Str,
    CharLit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Backtick {
    Ordinary,
    /// Template string with escapes (JS/TS).
    Template,
    /// Raw string without escapes (Go).
    Raw,
    /// Command substitution (shell).
    Shell,
}

#[derive(Clone, Copy)]
struct Lang {
    line_comment: LineComment,
    block_c: bool,
    nested_block: bool,
    single_quote: SingleQuote,
    backtick: Backtick,
    /// `"` strings may span lines without a trailing backslash.
    multiline_dquote: bool,
    triple_quotes: bool,
    rust_raw: bool,
    lua_long: bool,
    hs_block: bool,
}

impl Lang {
    const C: Lang = Lang {
        line_comment: LineComment::Slash,
        block_c: true,
        nested_block: false,
        single_quote: SingleQuote::CharLit,
        backtick: Backtick::Ordinary,
        multiline_dquote: false,
        triple_quotes: false,
        rust_raw: false,
        lua_long: false,
        hs_block: false,
    };

    fn hash(single_quote: SingleQuote) -> Lang {
        Lang {
            line_comment: LineComment::Hash,
            block_c: false,
            single_quote,
            ..Lang::C
        }
    }

    fn dash(single_quote: SingleQuote) -> Lang {
        Lang {
            line_comment: LineComment::DashDash,
            block_c: false,
            single_quote,
            ..Lang::C
        }
    }

    fn for_path(path: &str) -> Lang {
        let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
        let starts = |prefix: &str| {
            name.len() >= prefix.len() && name[..prefix.len()].eq_ignore_ascii_case(prefix)
        };
        if starts("makefile") || starts("gnumakefile") || starts("dockerfile") {
            return Lang::hash(SingleQuote::Ordinary);
        }
        let ext = match name.rfind('.') {
            Some(dot) => name[dot + 1..].to_ascii_lowercase(),
            None => String::new(),
        };
        match ext.as_str() {
            "rs" => Lang {
                nested_block: true,
                multiline_dquote: true,
                rust_raw: true,
                ..Lang::C
            },
            "swift" | "kt" | "kts" | "scala" | "dart" => Lang {
                nested_block: true,
                ..Lang::C
            },
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "mts" | "cts" | "tsx" => Lang {
                single_quote: SingleQuote::Str,
                backtick: Backtick::Template,
                ..Lang::C
            },
            "php" => Lang {
                single_quote: SingleQuote::Str,
                ..Lang::C
            },
            "go" => Lang {
                backtick: Backtick::Raw,
                ..Lang::C
            },
            "py" | "pyi" | "toml" => Lang {
                triple_quotes: true,
                ..Lang::hash(SingleQuote::Str)
            },
            "rb" | "yaml" | "yml" | "r" | "pl" => Lang::hash(SingleQuote::Str),
            "sh" | "bash" | "zsh" => Lang {
                line_comment: LineComment::HashWord,
                backtick: Backtick::Shell,
                multiline_dquote: true,
                ..Lang::hash(SingleQuote::Str)
            },
            "cmake" | "mk" => Lang::hash(SingleQuote::Ordinary),
            "lua" => Lang {
                lua_long: true,
                ..Lang::dash(SingleQuote::Str)
            },
            "sql" => Lang::dash(SingleQuote::Str),
            "hs" => Lang {
                hs_block: true,
                ..Lang::dash(SingleQuote::CharLit)
            },
            _ => Lang::C,
        }
    }
}

/// Lexer state carried across line boundaries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Code,
    Str {
        close: char,
        escapes: bool,
        multiline: bool,
    },
    Triple(char),
    RustRaw(usize),
    Block(usize),
    HsBlock(usize),
    LuaLong(usize),
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Length of a Lua long bracket opener `[=*[` at `i`, with its level.
fn lua_long_open(chars: &[char], i: usize) -> Option<(usize, usize)> {
    if chars.get(i) != Some(&'[') {
        return None;
    }
    let mut j = i + 1;
    while chars.get(j) == Some(&'=') {
        j += 1;
    }
    (chars.get(j) == Some(&'[')).then_some((j + 1 - i, j - i - 1))
}

fn matches_at(chars: &[char], i: usize, pat: &[char]) -> bool {
    chars.get(i..i + pat.len()) == Some(pat)
}

struct Matcher {
    stack: Vec<(u8, Pos)>,
    open_counts: [usize; 3],
    pairs: Vec<Pair>,
}

impl Matcher {
    fn bracket(&mut self, c: char, pos: Pos) {
        let (kind, open) = match c {
            '(' => (0, true),
            '[' => (1, true),
            '{' => (2, true),
            ')' => (0, false),
            ']' => (1, false),
            '}' => (2, false),
            _ => return,
        };
        if open {
            self.stack.push((kind, pos));
            self.open_counts[kind as usize] += 1;
            return;
        }
        // The count check keeps stray closers O(1); a successful search pops
        // every element it inspects, so matching is amortized linear.
        if self.open_counts[kind as usize] == 0 {
            return;
        }
        while let Some((k, open)) = self.stack.pop() {
            self.open_counts[k as usize] -= 1;
            if k == kind {
                self.pairs.push(Pair { open, close: pos });
                return;
            }
        }
    }
}

fn indent_width(chars: &[char]) -> usize {
    chars
        .iter()
        .map_while(|&c| match c {
            ' ' => Some(1),
            '\t' => Some(TAB_WIDTH),
            _ => None,
        })
        .sum()
}

impl Brackets {
    /// `path` selects lexing rules by file name/extension. Linear time; the
    /// only allocations are one reused line buffer and the result vectors.
    pub fn scan(path: &str, text: &str) -> Self {
        let lang = Lang::for_path(path);
        let mut matcher = Matcher {
            stack: Vec::new(),
            open_counts: [0; 3],
            pairs: Vec::new(),
        };
        let mut indents = Vec::new();
        let mut chars: Vec<char> = Vec::new();
        let mut state = State::Code;

        for (line_no, line) in text.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            chars.clear();
            chars.extend(line.chars());
            indents.push(indent_width(&chars));
            let len = chars.len();
            let mut continued = false;
            let mut i = 0;
            while i < len {
                let c = chars[i];
                match state {
                    State::Code => {}
                    State::Str { close, escapes, .. } => {
                        if escapes && c == '\\' {
                            if i + 1 >= len {
                                continued = true;
                            }
                            i += 2;
                        } else {
                            if c == close {
                                state = State::Code;
                            }
                            i += 1;
                        }
                        continue;
                    }
                    State::Triple(q) => {
                        if c == '\\' {
                            i += 2;
                        } else if matches_at(&chars, i, &[q, q, q]) {
                            state = State::Code;
                            i += 3;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    State::RustRaw(hashes) => {
                        i += 1;
                        if c == '"'
                            && chars.len() >= i + hashes
                            && chars[i..i + hashes].iter().all(|&h| h == '#')
                        {
                            state = State::Code;
                            i += hashes;
                        }
                        continue;
                    }
                    State::Block(depth) => {
                        if matches_at(&chars, i, &['*', '/']) {
                            state = if depth == 1 {
                                State::Code
                            } else {
                                State::Block(depth - 1)
                            };
                            i += 2;
                        } else if lang.nested_block && matches_at(&chars, i, &['/', '*']) {
                            state = State::Block(depth + 1);
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    State::HsBlock(depth) => {
                        if matches_at(&chars, i, &['-', '}']) {
                            state = if depth == 1 {
                                State::Code
                            } else {
                                State::HsBlock(depth - 1)
                            };
                            i += 2;
                        } else if matches_at(&chars, i, &['{', '-']) {
                            state = State::HsBlock(depth + 1);
                            i += 2;
                        } else {
                            i += 1;
                        }
                        continue;
                    }
                    State::LuaLong(level) => {
                        i += 1;
                        if c == ']' {
                            let mut j = i;
                            while j < len && chars[j] == '=' {
                                j += 1;
                            }
                            if j - i == level && j < len && chars[j] == ']' {
                                state = State::Code;
                                i = j + 1;
                            }
                        }
                        continue;
                    }
                }

                // Code state.
                let next = chars.get(i + 1).copied();
                match lang.line_comment {
                    LineComment::Slash if c == '/' && next == Some('/') => break,
                    LineComment::Hash if c == '#' => break,
                    LineComment::HashWord
                        if c == '#'
                            && (i == 0
                                || chars[i - 1].is_whitespace()
                                || matches!(chars[i - 1], ';' | '&' | '|' | '(')) =>
                    {
                        break;
                    }
                    LineComment::DashDash if c == '-' && next == Some('-') => {
                        if lang.lua_long
                            && let Some((n, level)) = lua_long_open(&chars, i + 2)
                        {
                            state = State::LuaLong(level);
                            i += 2 + n;
                            continue;
                        }
                        break;
                    }
                    _ => {}
                }
                if lang.block_c && c == '/' && next == Some('*') {
                    state = State::Block(1);
                    i += 2;
                    continue;
                }
                if lang.hs_block && c == '{' && next == Some('-') {
                    state = State::HsBlock(1);
                    i += 2;
                    continue;
                }
                if lang.lua_long
                    && let Some((n, level)) = lua_long_open(&chars, i)
                {
                    state = State::LuaLong(level);
                    i += n;
                    continue;
                }
                match c {
                    '"' | '\'' if lang.triple_quotes && matches_at(&chars, i, &[c, c, c]) => {
                        state = State::Triple(c);
                        i += 3;
                        continue;
                    }
                    '"' => {
                        state = State::Str {
                            close: '"',
                            escapes: true,
                            multiline: lang.multiline_dquote,
                        };
                        i += 1;
                        continue;
                    }
                    '\'' => match lang.single_quote {
                        SingleQuote::Str => {
                            state = State::Str {
                                close: '\'',
                                escapes: lang.backtick != Backtick::Shell,
                                multiline: false,
                            };
                            i += 1;
                            continue;
                        }
                        SingleQuote::CharLit => {
                            if next == Some('\\') {
                                let end = len.min(i + 12);
                                if let Some(j) = (i + 3..end).find(|&j| chars[j] == '\'') {
                                    i = j + 1;
                                    continue;
                                }
                            } else if next.is_some_and(|n| n != '\'')
                                && chars.get(i + 2) == Some(&'\'')
                            {
                                i += 3;
                                continue;
                            }
                        }
                        SingleQuote::Ordinary => {}
                    },
                    '`' if lang.backtick != Backtick::Ordinary => {
                        state = State::Str {
                            close: '`',
                            escapes: lang.backtick != Backtick::Raw,
                            multiline: true,
                        };
                        i += 1;
                        continue;
                    }
                    'r' if lang.rust_raw => {
                        let word_start = |k: usize| k == 0 || !is_ident(chars[k - 1]);
                        if word_start(i) || (chars[i - 1] == 'b' && word_start(i - 1)) {
                            let mut j = i + 1;
                            while j < len && chars[j] == '#' {
                                j += 1;
                            }
                            if j < len && chars[j] == '"' {
                                state = State::RustRaw(j - i - 1);
                                i = j + 1;
                                continue;
                            }
                        }
                    }
                    _ => matcher.bracket(c, (line_no, i)),
                }
                i += 1;
            }
            if let State::Str {
                multiline: false, ..
            } = state
                && !continued
            {
                state = State::Code;
            }
        }

        Self::build(matcher.pairs, &indents)
    }

    fn build(by_close: Vec<Pair>, indents: &[usize]) -> Self {
        let mut by_open = by_close.clone();
        by_open.sort_unstable_by_key(|p| p.open);

        // Pairs never cross, so a stack over open order yields each parent.
        let mut parent = Vec::with_capacity(by_open.len());
        let mut stack: Vec<u32> = Vec::new();
        for pair in &by_open {
            while let Some(&top) = stack.last() {
                if by_open[top as usize].close < pair.open {
                    stack.pop();
                } else {
                    break;
                }
            }
            parent.push(stack.last().copied().unwrap_or(NO_PARENT));
            stack.push(parent.len() as u32 - 1);
        }

        let mut guides = Vec::new();
        let mut guide_max_end = Vec::new();
        for &pair in &by_open {
            let (open_line, close_line) = (pair.open.0, pair.close.0);
            if open_line >= close_line {
                continue;
            }
            let column = indents[open_line];
            let end = if indents[close_line] > column {
                close_line + 1
            } else {
                close_line
            };
            let lines = open_line + 1..end;
            if lines.is_empty() {
                continue;
            }
            let max_end = guide_max_end.last().copied().unwrap_or(0).max(end);
            guide_max_end.push(max_end);
            guides.push(Guide {
                pair,
                column,
                lines,
            });
        }

        Brackets {
            by_open,
            parent,
            by_close,
            guides,
            guide_max_end,
        }
    }

    /// When `at` is exactly on a matched bracket character, the position of its partner.
    pub fn partner(&self, at: Pos) -> Option<Pos> {
        if let Ok(i) = self.by_open.binary_search_by_key(&at, |p| p.open) {
            return Some(self.by_open[i].close);
        }
        self.by_close
            .binary_search_by_key(&at, |p| p.close)
            .ok()
            .map(|i| self.by_close[i].open)
    }

    /// The innermost pair with open <= at <= close (inclusive, lexicographic by (line, column)).
    /// With `multiline`, only pairs where open.0 < close.0.
    ///
    /// O(log n + nesting depth).
    pub fn enclosing(&self, at: Pos, multiline: bool) -> Option<Pair> {
        let count = self.by_open.partition_point(|p| p.open <= at);
        // Every enclosing pair contains the last pair opening at or before
        // `at`, so the answer is on that pair's ancestor chain.
        let mut i = count.checked_sub(1)? as u32;
        loop {
            let pair = self.by_open[i as usize];
            if pair.close >= at && (!multiline || pair.open.0 < pair.close.0) {
                return Some(pair);
            }
            i = self.parent[i as usize];
            if i == NO_PARENT {
                return None;
            }
        }
    }

    /// Guides intersecting `rows`, outermost first (so a renderer can draw inner ones on top).
    ///
    /// Guides are sorted by start line; two binary searches bound the scan to
    /// the guides starting before `rows.end` after the first one whose
    /// running max end passes `rows.start`. Long early guides (e.g. a
    /// file-wide `impl` block) widen that window, so the worst case is linear
    /// in the number of guides starting before `rows.end`.
    pub fn guides(&self, rows: Range<usize>) -> impl Iterator<Item = &Guide> {
        let from = self.guide_max_end.partition_point(|&end| end <= rows.start);
        let to = self.guides.partition_point(|g| g.lines.start < rows.end);
        self.guides
            .get(from..to)
            .unwrap_or_default()
            .iter()
            .filter(move |g| g.lines.end > rows.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(open: Pos, close: Pos) -> Pair {
        Pair { open, close }
    }

    fn pairs(path: &str, text: &str) -> Vec<Pair> {
        Brackets::scan(path, text).by_open
    }

    #[test]
    fn nested_pairs_and_partner_from_both_ends() {
        let b = Brackets::scan("a.rs", "f(a[b{c}])\n");
        assert_eq!(
            b.by_open,
            vec![
                pair((0, 1), (0, 9)),
                pair((0, 3), (0, 8)),
                pair((0, 5), (0, 7))
            ]
        );
        assert_eq!(b.partner((0, 1)), Some((0, 9)));
        assert_eq!(b.partner((0, 9)), Some((0, 1)));
        assert_eq!(b.partner((0, 7)), Some((0, 5)));
        assert_eq!(b.partner((0, 0)), None);
        assert_eq!(b.partner((0, 4)), None);
    }

    #[test]
    fn ignores_brackets_in_c_family_strings_and_comments() {
        let text = "f(\"(\\\"(\", // (\n /* ( \n ) */ x)";
        assert_eq!(pairs("a.c", text), vec![pair((0, 1), (2, 7))]);
    }

    #[test]
    fn unterminated_string_ends_at_line_end_unless_continued() {
        assert_eq!(pairs("a.c", "\"(\n()"), vec![pair((1, 0), (1, 1))]);
        assert_eq!(pairs("a.c", "\"(\\\n)\"()"), vec![pair((1, 2), (1, 3))]);
    }

    #[test]
    fn js_single_quotes_and_templates_are_strings() {
        let text = "f('(', `\n(`, \"[\")";
        assert_eq!(pairs("a.ts", text), vec![pair((0, 1), (1, 7))]);
    }

    #[test]
    fn python_hash_comments_and_triple_quotes() {
        let text = "f(  # (\n\"\"\"(\n)\"\"\", '(')";
        assert_eq!(pairs("x.py", text), vec![pair((0, 1), (2, 9))]);
        // `//` is not a comment in Python.
        assert_eq!(pairs("x.py", "a // (b)"), vec![pair((0, 5), (0, 7))]);
    }

    #[test]
    fn rust_lifetimes_char_literals_and_raw_strings() {
        let text = "fn f<'a>(x: &'a str) -> char { '(' }";
        assert_eq!(
            pairs("a.rs", text),
            vec![pair((0, 8), (0, 19)), pair((0, 29), (0, 35))]
        );
        let text = "g(r#\"(\"# \"# ,\n )\"#, '\\'', '\\u{1F600}', br\"[\")";
        assert_eq!(pairs("a.rs", text), vec![pair((0, 1), (1, 30))]);
    }

    #[test]
    fn other_languages() {
        assert_eq!(
            pairs("a.lua", "f(--[[ ( ]] [[(]] x) -- (\n"),
            vec![pair((0, 1), (0, 19))]
        );
        assert_eq!(
            pairs("a.hs", "f ({- ( {- ( -} -} x) -- ("),
            vec![pair((0, 2), (0, 20))]
        );
        assert_eq!(pairs("Makefile", "$(a) # ("), vec![pair((0, 1), (0, 3))]);
        assert_eq!(
            pairs("a.sh", "${#a[@]} `(` # ("),
            vec![pair((0, 1), (0, 7)), pair((0, 4), (0, 6))]
        );
        assert_eq!(pairs("a.go", "f(`\n(`)"), vec![pair((0, 1), (1, 2))]);
    }

    #[test]
    fn mismatch_recovery() {
        assert_eq!(pairs("a.rs", "( [ )"), vec![pair((0, 0), (0, 4))]);
        assert_eq!(pairs("a.rs", ") (x) ]"), vec![pair((0, 2), (0, 4))]);
        assert_eq!(pairs("a.rs", "{ ( }"), vec![pair((0, 0), (0, 4))]);
        assert!(pairs("a.rs", "((").is_empty());
    }

    #[test]
    fn crlf_and_multibyte_columns() {
        let b = Brackets::scan("a.rs", "é(\r\n  ñ)\r\n");
        assert_eq!(b.by_open, vec![pair((0, 1), (1, 3))]);
        assert_eq!(b.partner((1, 3)), Some((0, 1)));
    }

    #[test]
    fn enclosing_innermost_inclusive_and_multiline() {
        let b = Brackets::scan("a.rs", "f(a, {\n  g(x)\n}, h(y))");
        let outer = pair((0, 1), (2, 7));
        let block = pair((0, 5), (2, 0));
        let g = pair((1, 3), (1, 5));
        assert_eq!(b.enclosing((1, 4), false), Some(g));
        assert_eq!(b.enclosing((1, 3), false), Some(g));
        assert_eq!(b.enclosing((1, 5), false), Some(g));
        assert_eq!(b.enclosing((1, 4), true), Some(block));
        assert_eq!(b.enclosing((1, 6), false), Some(block));
        // After a closed sibling, the parent is found.
        assert_eq!(b.enclosing((2, 2), false), Some(outer));
        assert_eq!(b.enclosing((2, 4), false), Some(pair((2, 4), (2, 6))));
        assert_eq!(b.enclosing((2, 4), true), Some(outer));
        assert_eq!(b.enclosing((0, 0), false), None);
        assert_eq!(b.enclosing((2, 7), false), Some(outer));
        assert_eq!(b.enclosing((2, 8), false), None);
    }

    #[test]
    fn guide_columns_and_lines() {
        let text = "\tfn f() {\n\t\tx\n\t}\n    g(\n        a,\n        b })\nh {\n}\n";
        let b = Brackets::scan("a.rs", text);
        let guides: Vec<_> = b.guides(0..100).cloned().collect();
        assert_eq!(
            guides,
            vec![
                Guide {
                    pair: pair((0, 8), (2, 1)),
                    column: 4,
                    lines: 1..2,
                },
                Guide {
                    pair: pair((3, 5), (5, 11)),
                    column: 4,
                    lines: 4..6,
                },
            ]
        );
    }

    #[test]
    fn guides_filter_by_rows_outermost_first() {
        let text = "a {\n  b {\n    c\n  }\n}\nd {\n  e\n}\n";
        let b = Brackets::scan("a.rs", text);
        let starts =
            |rows: Range<usize>| -> Vec<Pos> { b.guides(rows).map(|g| g.pair.open).collect() };
        assert_eq!(starts(0..8), vec![(0, 2), (1, 4), (5, 2)]);
        assert_eq!(starts(2..3), vec![(0, 2), (1, 4)]);
        assert_eq!(starts(3..4), vec![(0, 2)]);
        assert_eq!(starts(4..6), Vec::<Pos>::new());
        assert_eq!(starts(6..7), vec![(5, 2)]);
        assert_eq!(starts(0..1), Vec::<Pos>::new());
    }
}
