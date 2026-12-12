use crate::{
    app::{App, Modal},
    git::Mode,
    lsp::Range,
    review::Focus,
};
use ratatui::{
    prelude::*,
    widgets::{Block, Clear, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthChar;

const ACCENT: Color = Color::Rgb(114, 211, 235);
const DIM: Color = Color::Rgb(126, 143, 165);
const TEXT: Color = Color::Rgb(216, 225, 238);
const RED: Color = Color::Rgb(255, 144, 150);
const GREEN: Color = Color::Rgb(126, 222, 165);
const BAR: Color = Color::Rgb(31, 41, 56);
const ACTIVE: Color = Color::Rgb(52, 76, 107);
const HIT: Color = Color::Rgb(122, 85, 30);

fn panel(f: &mut Frame, area: Rect, title: &str, active: bool) -> Rect {
    let block = Block::bordered()
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(if active {
            ACCENT
        } else {
            Color::Rgb(66, 82, 103)
        })
        .title(
            format!(" {title} ")
                .fg(if active { ACCENT } else { TEXT })
                .bold(),
        );
    let inner = block.inner(area);
    f.render_widget(block, area);
    inner
}
fn top(row: usize, len: usize, height: usize) -> usize {
    row.saturating_sub(height / 2)
        .min(len.saturating_sub(height))
}
fn selected(on: bool) -> Style {
    if on {
        Style::new().bg(ACTIVE).fg(Color::White).bold()
    } else {
        Style::new().fg(TEXT)
    }
}
fn files(f: &mut Frame, a: &App, area: Rect) {
    let inner = panel(
        f,
        area,
        &format!("Files · {}", a.files.len()),
        a.focus == Focus::Files,
    );
    let start = top(a.index, a.files.len(), inner.height as usize);
    for (i, row) in inner.rows().enumerate() {
        let Some(file) = a.files.get(start + i) else {
            break;
        };
        let color = match file.status {
            'D' => RED,
            'A' | '?' => GREEN,
            _ => Color::Yellow,
        };
        let line = Line::from(vec![
            format!(" {} ", file.status).fg(color),
            file.path.as_str().into(),
        ]);
        f.render_widget(
            Paragraph::new(line).style(selected(start + i == a.index)),
            row,
        );
    }
}

fn width(c: char) -> usize {
    if c == '\t' { 4 } else { c.width().unwrap_or(1) }
}

#[derive(Default)]
struct Paint<'a> {
    prefix: usize,
    tokens: &'a [crate::highlight::Token],
    words: &'a [std::ops::Range<usize>],
    word_bg: Option<Color>,
    ranges: &'a [Range],
}

// Tokens use UTF-8 bytes, cursor Rust chars, LSP UTF-16 and scrolling terminal cells.
fn code(
    f: &mut Frame,
    area: Rect,
    line: &str,
    scroll: usize,
    cursor: Option<usize>,
    row: usize,
    mut paint: Paint<'_>,
) {
    let mut x = 0;
    let mut unit = 0;
    let mut ranges = paint.ranges;
    for (i, (offset, c)) in line.char_indices().enumerate() {
        let w = width(c);
        if x >= scroll + area.width as usize {
            break;
        }
        if x >= scroll && x + w <= scroll + area.width as usize && w > 0 {
            let cell = Rect::new(area.x + (x - scroll) as u16, area.y, w as u16, 1);
            if let Some(byte) = offset.checked_sub(paint.prefix) {
                while paint.tokens.first().is_some_and(|token| token.end <= byte) {
                    paint.tokens = &paint.tokens[1..];
                }
                if let Some(token) = paint.tokens.first() {
                    f.buffer_mut().set_style(cell, Style::new().fg(token.color));
                }
                while paint.words.first().is_some_and(|word| word.end <= byte) {
                    paint.words = &paint.words[1..];
                }
                if let Some(bg) = paint.word_bg
                    && paint.words.first().is_some_and(|word| word.start <= byte)
                {
                    f.buffer_mut().set_style(cell, Style::new().bg(bg));
                }
            }
            while ranges.first().is_some_and(|r| r.end <= (row, unit)) {
                ranges = &ranges[1..];
            }
            if ranges.first().is_some_and(|r| r.start <= (row, unit)) {
                f.buffer_mut()
                    .set_style(cell, Style::new().bg(HIT).fg(Color::White).bold());
            }
            if Some(i) == cursor {
                f.buffer_mut()
                    .set_style(cell, Style::new().bg(ACCENT).fg(Color::Black));
            }
            if !c.is_control() {
                f.buffer_mut()[(cell.x, cell.y)].set_char(c);
            }
        }
        x += w;
        unit += c.len_utf16();
    }
}

fn pane(f: &mut Frame, a: &App, area: Rect, focus: Focus, title: &str) {
    let active = a.focus == focus;
    let review = &a.review;
    let s = review.side(focus);
    let diff = focus == Focus::Diff;
    let doc = if diff { &review.patch } else { &review.docs[s] };
    let label = if doc.len() > 0 {
        format!("{title} · {}/{}", doc.row + 1, doc.len())
    } else {
        title.into()
    };
    let inner = panel(f, area, &label, active);
    if doc.len() == 0 {
        f.render_widget(
            if !doc.present {
                " Not present"
            } else if diff {
                " No patch"
            } else {
                " Empty file"
            }
            .fg(DIM),
            inner,
        );
        return;
    }
    let start = top(doc.row, doc.len(), inner.height as usize);
    let gutter = if diff {
        0
    } else {
        doc.len().ilog10() as u16 + 3
    };
    let scroll = (doc
        .cursor_line()
        .chars()
        .take(doc.col)
        .map(width)
        .sum::<usize>())
    .saturating_sub(inner.width.saturating_sub(gutter + 4) as usize);
    for (i, mut rect) in inner.rows().enumerate() {
        let n = start + i;
        if n >= doc.len() {
            break;
        }
        let line = doc.line(n);
        let current = n == doc.row;
        let mut style = Style::new().fg(TEXT);
        if diff {
            if review.rows[n].change {
                style = if line.starts_with('+') {
                    style.fg(GREEN).bg(Color::Rgb(21, 51, 43))
                } else {
                    style.fg(RED).bg(Color::Rgb(61, 32, 42))
                };
            } else if line.starts_with("@@") {
                style = style.fg(ACCENT);
            } else if review.rows[n].hunk.is_none() {
                style = style.fg(DIM);
            }
            if review.selected().is_some_and(|r| r.contains(&n)) {
                style = style.bg(HIT);
            }
        } else if review.patch_at(s, n).is_some_and(|p| review.rows[p].change) {
            style = if s == 0 {
                style.fg(RED).bg(Color::Rgb(52, 28, 38))
            } else {
                style.fg(GREEN).bg(Color::Rgb(20, 44, 38))
            };
        }
        if current {
            style = style.bg(if active { ACTIVE } else { BAR });
        }
        f.buffer_mut().set_style(rect, style);
        if !diff {
            let number = format!("{:>w$} ", n + 1, w = gutter as usize - 1);
            f.render_widget(number.fg(if current { ACCENT } else { DIM }), rect);
            rect.x += gutter.min(rect.width);
            rect.width = rect.width.saturating_sub(gutter);
        }
        let ranges = if active && !diff {
            a.semantic.ranges(n)
        } else {
            &[]
        };
        let mut paint = Paint {
            ranges,
            prefix: usize::from(diff),
            ..Paint::default()
        };
        if let Some((side, row)) = review.source_row(focus, n) {
            paint.tokens = review.syntax[side].tokens(row);
            if !diff || !review.selected().is_some_and(|r| r.contains(&n)) {
                paint.words = review.changed_words(side, row);
                paint.word_bg = Some(if side == 0 {
                    Color::Rgb(106, 40, 54)
                } else {
                    Color::Rgb(24, 83, 58)
                });
            }
        }
        code(
            f,
            rect,
            line,
            scroll,
            (current && active).then_some(doc.col),
            n,
            paint,
        );
    }
}

const HELP: &str = "1  Worktree    2  Staged    3  Branches    4  Commits    5  Stashes\n/  Find changed file          R  Refresh          c  Commit staged\nEnter  Focus file             Tab / Shift+Tab  Cycle panes\nEsc  Back to files            d  Toggle unified diff\nh j k l / arrows  Move        w / b  Next / previous word\ng / G  First / last line      [ / ]  Previous / next hunk\nSpace  Stage or unstage file (sidebar) or hunk (code / diff)\nv  Mark diff lines, move to extend, Space to apply\nCmd+R / Ctrl+R / s  Find class or function on focused side\nLanguage servers run on first use after session trust.\nq  Quit                       ?  Toggle this help";
fn modal(f: &mut Frame, m: &Modal) {
    let full = f.area();
    let w = full.width.saturating_sub(2).min(74);
    let h = full.height.saturating_sub(2).min(match m {
        Modal::Pick(_) => 18,
        Modal::Help => 16,
        _ => 6,
    });
    let rect = Rect::new((full.width - w) / 2, (full.height - h) / 2, w, h);
    f.render_widget(Clear, rect);
    let (title, body) = match m {
        Modal::Help => ("Keys", HELP),
        Modal::Trust(_) => (
            "Trust both revisions?",
            "Language servers may run code from this repository and its history. Allow them for this session?  y yes  /  n no",
        ),
        Modal::Waiting(_) => ("Symbols", "Waiting for language server…  Esc cancel"),
        Modal::Commit(msg) => ("Commit staged · Enter confirm · Esc cancel", msg.as_str()),
        Modal::Pick(p) => {
            let inner = panel(f, rect, p.title, true);
            let mut rows = inner.rows();
            if let Some(row) = rows.next() {
                f.render_widget(format!(" / {}_", p.query).fg(ACCENT), row);
            }
            let start = p
                .selected
                .saturating_sub(inner.height.saturating_sub(2) as usize);
            let mut matches = p.matches().skip(start).peekable();
            if matches.peek().is_none()
                && let Some(row) = rows.next()
            {
                f.render_widget(" No matches".fg(DIM), row);
            }
            for (i, ((label, _), row)) in matches.zip(rows).enumerate() {
                f.render_widget(
                    Paragraph::new(label.as_str()).style(selected(start + i == p.selected)),
                    row,
                );
            }
            return;
        }
    };
    let inner = panel(f, rect, title, true);
    f.render_widget(
        Paragraph::new(body).wrap(Wrap { trim: false }).fg(TEXT),
        inner,
    );
}

pub fn draw(f: &mut Frame, a: &App) {
    let area = f.area();
    if area.width < 42 || area.height < 11 {
        f.render_widget("difflsp · enlarge terminal (42 × 11) · q quit", area);
        return;
    }
    let [header, body, status, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let (mode, old, new) = match &a.mode {
        Mode::Working => ("Worktree", "Index", "Disk"),
        Mode::Staged => ("Staged", "HEAD", "Index"),
        Mode::Between(x, y) => ("Review", &x[..8], &y[..8]),
    };
    let title = Line::from(vec![
        " difflsp ".black().bg(ACCENT).bold(),
        format!("  {}  ", a.branch).fg(GREEN),
        mode.bold(),
        "   1 Worktree   2 Staged   3 Branches   4 Commits   5 Stashes".fg(DIM),
    ]);
    f.render_widget(Paragraph::new(title).bg(BAR).fg(TEXT), header);
    let sidebar = if body.width >= 108 || a.focus == Focus::Files {
        (body.width / 4).clamp(16, 36)
    } else {
        0
    };
    let [list, main] =
        Layout::horizontal([Constraint::Length(sidebar), Constraint::Min(1)]).areas(body);
    if sidebar > 0 {
        files(f, a, list);
    }
    if a.files.is_empty() {
        f.render_widget(
            Paragraph::new("\nNo changes in this comparison.\nChoose another view with 1–5.")
                .centered()
                .fg(DIM),
            main,
        );
    } else {
        let diff_height = if a.show_diff {
            (main.height / 3).max(4)
        } else {
            0
        };
        let [sources, patch] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(diff_height)]).areas(main);
        let [left, right] = Layout::horizontal([Constraint::Ratio(1, 2); 2]).areas(sources);
        pane(f, a, left, Focus::Old, &format!("Previous · {old}"));
        pane(f, a, right, Focus::New, &format!("Current · {new}"));
        if a.show_diff {
            pane(f, a, patch, Focus::Diff, "Diff");
        }
    }
    let message = if !a.notice.is_empty() {
        a.notice.as_str()
    } else if let Some(file) = a.files.get(a.index) {
        &file.path
    } else {
        ""
    };
    f.render_widget(
        Paragraph::new(message)
            .fg(if a.notice.is_empty() {
                TEXT
            } else {
                Color::Yellow
            })
            .bg(BAR),
        status,
    );
    let hints = if a.focus == Focus::Files {
        " ? keys   Enter read   / find   Space stage/unstage   d diff   Tab focus   q quit"
    } else {
        " ? keys   Tab focus   d diff   [ ] hunks   Cmd+R / ^R symbols   Esc files   q quit"
    };
    f.render_widget(hints.fg(ACCENT), keys);
    if let Some(m) = &a.modal {
        modal(f, m);
    }
}
