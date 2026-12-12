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
mod feedback;
pub(crate) mod help;

const ACCENT: Color = Color::Rgb(114, 211, 235);
const DIM: Color = Color::Rgb(126, 143, 165);
const TEXT: Color = Color::Rgb(216, 225, 238);
const RED: Color = Color::Rgb(255, 144, 150);
const GREEN: Color = Color::Rgb(126, 222, 165);
const BAR: Color = Color::Rgb(31, 41, 56);
const ACTIVE: Color = Color::Rgb(52, 76, 107);
const HIT: Color = Color::Rgb(122, 85, 30);
/// Bracket pair guides: unobtrusive by default, highlighted for the block holding the cursor.
const GUIDE: Color = Color::Rgb(52, 62, 78);
const GUIDE_ACTIVE: Color = Color::Rgb(229, 192, 123);
/// Background for the bracket matching the one under the cursor.
const PARTNER: Color = Color::Rgb(70, 84, 108);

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
    search: &'a str,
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
    let mut matches = line.match_indices(paint.search).peekable();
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
            if !paint.search.is_empty() {
                while matches
                    .peek()
                    .is_some_and(|(at, _)| at + paint.search.len() <= offset)
                {
                    matches.next();
                }
                if matches.peek().is_some_and(|(at, _)| *at <= offset) {
                    let mut style = Style::new().underlined();
                    if !ranges.first().is_some_and(|r| r.start <= (row, unit)) {
                        style = style.bg(Color::Rgb(34, 103, 99)).fg(Color::White);
                    }
                    f.buffer_mut().set_style(cell, style);
                }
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

// Use the existing right border. First and last lines map to the ends of
// the track, even when the document is shorter than the pane.
fn minimap(
    f: &mut Frame,
    inner: Rect,
    doc: &crate::review::Document,
    hits: &[Range],
    active: bool,
) {
    if inner.height == 0 {
        return;
    }
    let last = doc.len().saturating_sub(1);
    let y =
        |line: usize| inner.y + (line.min(last) * (inner.height - 1) as usize / last.max(1)) as u16;
    let cursor = y(doc.row);
    let mut overlap = false;
    let mut previous = None;
    for hit in hits {
        let row = y(hit.start.0);
        if previous == Some(row) {
            continue;
        }
        previous = Some(row);
        if row == cursor {
            overlap = true;
        } else {
            f.buffer_mut()[(inner.right(), row)]
                .set_char('┃')
                .set_fg(Color::Rgb(255, 191, 89));
        }
    }
    let cell = &mut f.buffer_mut()[(inner.right(), cursor)];
    cell.set_char('◀').set_fg(if active { ACCENT } else { DIM });
    if overlap {
        cell.set_bg(HIT);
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
    if !diff {
        let hits = if active { a.semantic.ranges(0) } else { &[] };
        minimap(f, inner, doc, hits, active);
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
    let end = (start + inner.height as usize).min(doc.len());
    let brackets = &review.brackets[s];
    let guides: Vec<_> = if diff {
        Vec::new()
    } else {
        brackets.guides(start..end).collect()
    };
    let cursor = (doc.row, doc.col);
    let (active_pair, partner) = if active && !diff {
        (brackets.enclosing(cursor, true), brackets.partner(cursor))
    } else {
        (None, None)
    };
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
        if active && !diff && a.comments.mark.is_some() {
            let (first, last) = a.comment_range();
            if (first..=last).contains(&n) {
                style = style.bg(HIT);
            }
        }
        f.buffer_mut().set_style(rect, style);
        if a.comments.items.iter().any(|note| {
            note.side == focus
                && (note.start..=note.end).contains(&n)
                && note.mode == a.mode
                && note.file == a.files[a.index].path
        }) {
            f.buffer_mut()[(inner.x - 1, rect.y)]
                .set_char('●')
                .set_fg(GREEN);
        }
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
            search: if active && !diff { &a.search } else { "" },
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
        if !diff {
            decorate(
                f,
                rect,
                line,
                n,
                scroll,
                &guides,
                active_pair,
                partner,
                (current && active).then_some(doc.col),
            );
        }
    }
}

/// Draws bracket pair guides in the leading whitespace of a source row (and
/// across blank rows), the active guide last, then marks the matching bracket.
#[allow(clippy::too_many_arguments)]
fn decorate(
    f: &mut Frame,
    rect: Rect,
    line: &str,
    row: usize,
    scroll: usize,
    guides: &[&crate::brackets::Guide],
    active_pair: Option<crate::brackets::Pair>,
    partner: Option<crate::brackets::Pos>,
    cursor: Option<usize>,
) {
    let cell_of = |chars: usize| line.chars().take(chars).map(width).sum::<usize>();
    let blank = line.trim().is_empty();
    let indent: usize = line
        .chars()
        .take_while(|c| c.is_whitespace())
        .map(width)
        .sum();
    let cursor_cell = cursor.map(cell_of);
    let mut draw = |column: usize, color: Color| {
        if (column < indent || blank)
            && column >= scroll
            && column - scroll < rect.width as usize
            && Some(column) != cursor_cell
        {
            f.buffer_mut()[(rect.x + (column - scroll) as u16, rect.y)]
                .set_char('│')
                .set_fg(color);
        }
    };
    let mut active = None;
    for guide in guides.iter().filter(|g| g.lines.contains(&row)) {
        if Some(guide.pair) == active_pair {
            active = Some(guide.column);
        } else {
            draw(guide.column, GUIDE);
        }
    }
    if let Some(column) = active {
        draw(column, GUIDE_ACTIVE);
    }
    if let Some((partner_row, partner_col)) = partner
        && partner_row == row
        && let Some(x) = cell_of(partner_col).checked_sub(scroll)
        && x < rect.width as usize
    {
        f.buffer_mut()[(rect.x + x as u16, rect.y)]
            .set_style(Style::new().bg(PARTNER).fg(Color::White).bold());
    }
}

/// Signature (syntax-colored) then docs, like VS Code's hover; `None` when the
/// peek has no summary. Truncated to `max` rows with an ellipsis row.
fn summary_rows(
    hover: &crate::navigation::Hover,
    width: usize,
    max: usize,
) -> Option<Vec<SummaryRow<'_>>> {
    use crate::navigation::Hover;
    let mut rows = Vec::new();
    match hover {
        Hover::Unavailable => return None,
        Hover::Loading => rows.push(SummaryRow::Docs("Loading symbol summary…".into())),
        Hover::Ready(summary, colors) => {
            // Wrap long signatures by rendering the same line at successive offsets.
            // Code rows are indented by one cell, so each row holds width - 1 cells.
            let span = width.saturating_sub(1).max(1);
            for (k, line) in summary.code.lines().enumerate() {
                let tokens = colors.get(k).map_or(&[][..], Vec::as_slice);
                let cells: usize = line.chars().map(self::width).sum();
                for part in 0..cells.div_ceil(span).max(1) {
                    rows.push(SummaryRow::Code(line, tokens, part * span));
                }
            }
            if !summary.docs.is_empty() {
                if !rows.is_empty() {
                    rows.push(SummaryRow::Docs(String::new()));
                }
                rows.extend(
                    feedback::wrap(&summary.docs, width.saturating_sub(2))
                        .into_iter()
                        .map(SummaryRow::Docs),
                );
            }
            if rows.is_empty() {
                return None;
            }
        }
    }
    if rows.len() > max {
        rows.truncate(max.saturating_sub(1));
        rows.push(SummaryRow::Docs("…".into()));
    }
    Some(rows)
}

enum SummaryRow<'a> {
    /// A signature line, its colors, and the cell offset where this row starts.
    Code(&'a str, &'a [crate::highlight::Token], usize),
    Docs(String),
}

fn peek(f: &mut Frame, p: &crate::navigation::Peek) {
    let full = f.area();
    let w = full.width.saturating_sub(2).min(110);
    let h = full.height.saturating_sub(2).min(34);
    let rect = Rect::new((full.width - w) / 2, (full.height - h) / 2, w, h);
    f.render_widget(Clear, rect);
    let revision = if p.side == 0 { "Previous" } else { "Current" };
    let title = format!(
        "{} · {revision} · {}/{}",
        p.action.title(),
        p.index + 1,
        p.items.len()
    );
    let inner = panel(f, rect, &title, true);
    let summary = summary_rows(
        &p.hover,
        inner.width as usize,
        (inner.height as usize / 3).max(3),
    );
    // Header row plus content; zero rows when there is nothing to summarize.
    let summary_height = summary.as_ref().map_or(0, |rows| rows.len() as u16 + 1);
    let count = if p.expanded {
        1
    } else {
        p.items
            .len()
            .min((inner.height.saturating_sub(3 + summary_height) as usize / 3).clamp(1, 9))
    };
    let [about, heading, list, divider, preview, hints] = Layout::vertical([
        Constraint::Length(summary_height),
        Constraint::Length(1),
        Constraint::Length(count as u16),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(inner);
    if let Some(rows) = summary {
        let mut area = about.rows();
        if let Some(header) = area.next() {
            f.render_widget(
                Paragraph::new(" Summary".fg(Color::Yellow).bold()).bg(BAR),
                header,
            );
        }
        for (summary_row, mut row) in rows.into_iter().zip(area) {
            match summary_row {
                SummaryRow::Code(line, tokens, offset) => {
                    row.x += 1;
                    row.width = row.width.saturating_sub(1);
                    f.buffer_mut().set_style(row, Style::new().fg(TEXT));
                    let paint = Paint {
                        tokens,
                        ..Paint::default()
                    };
                    code(f, row, line, offset, None, 0, paint);
                }
                SummaryRow::Docs(text) => {
                    f.render_widget(Paragraph::new(format!(" {text}")).fg(TEXT), row)
                }
            }
        }
    }
    f.render_widget(
        Paragraph::new(" LINE :COL   FILE").bg(BAR).fg(DIM).bold(),
        heading,
    );
    let item = &p.items[p.index];
    let name = item.path.file_name().unwrap_or_default().to_string_lossy();
    f.render_widget(
        Paragraph::new(Line::from(vec![
            " Preview  ".fg(GREEN).bold(),
            format!("{name}:{}", item.line + 1).fg(TEXT),
        ]))
        .bg(BAR),
        divider,
    );
    let start = top(p.index, p.items.len(), count);
    for ((i, item), row) in p.items.iter().enumerate().skip(start).zip(list.rows()) {
        let label = format!(
            " {:>5}:{:<4}  {}",
            item.line + 1,
            item.column + 1,
            p.relative(&item.path).display()
        );
        f.render_widget(Paragraph::new(label).style(selected(i == p.index)), row);
    }
    let hint = if p.expanded {
        " ↑↓ scroll   Enter results   Esc close"
    } else {
        " ↑↓ select   Enter open   Esc close"
    };
    f.render_widget(Paragraph::new(hint).fg(ACCENT).bg(BAR), hints);
    let doc = &p.source;
    if !doc.present || item.line >= doc.len() {
        f.render_widget(" Source preview unavailable".fg(DIM), preview);
        return;
    }
    let first = top(doc.row, doc.len(), preview.height as usize);
    let scroll = doc
        .cursor_line()
        .chars()
        .take(doc.col)
        .map(width)
        .sum::<usize>()
        .saturating_sub(preview.width.saturating_sub(16) as usize);
    for (n, mut row) in (first..doc.len()).zip(preview.rows()) {
        let target = n == item.line;
        let bg = if target { BAR } else { Color::Reset };
        f.buffer_mut().set_style(row, Style::new().fg(TEXT).bg(bg));
        f.render_widget(
            format!(" {:>5}  ", n + 1).fg(if target { GREEN } else { DIM }),
            row,
        );
        row.x += 8.min(row.width);
        row.width = row.width.saturating_sub(8);
        code(
            f,
            row,
            doc.line(n),
            scroll,
            (n == doc.row).then_some(doc.col),
            n,
            Paint::default(),
        );
    }
}
/// Footer hints with the first configured key of each action; unbound actions are omitted.
fn hint_bar(
    keys: &crate::config::Keymap,
    items: &[(Option<crate::config::Action>, &str)],
) -> String {
    let mut out = String::new();
    for &(action, text) in items {
        let label = match action {
            Some(action) => match keys.labels(action).into_iter().next() {
                Some(label) => label,
                None => continue,
            },
            None => String::new(),
        };
        out.push_str("  ");
        if !label.is_empty() {
            out.push_str(&label);
            out.push(' ');
        }
        out.push_str(text);
        out.push(' ');
    }
    out
}

fn modal(f: &mut Frame, a: &App, m: &Modal) {
    let full = f.area();
    let w = full.width.saturating_sub(2).min(74);
    let h = full.height.saturating_sub(2).min(match m {
        Modal::Pick(_) => 18,
        Modal::Help(scroll) => return help::draw(f, *scroll, &a.keys),
        Modal::Peek(p) => return peek(f, p),
        Modal::Comments(p) => return feedback::draw(f, a, p),
        Modal::Search(_) | Modal::Line(_) => 4,
        _ => 6,
    });
    let rect = Rect::new((full.width - w) / 2, (full.height - h) / 2, w, h);
    f.render_widget(Clear, rect);
    let (title, body) = match m {
        Modal::Help(_) | Modal::Peek(_) | Modal::Comments(_) => unreachable!(),
        Modal::Search(text) | Modal::Line(text) => {
            let title = if matches!(m, Modal::Search(_)) {
                "Find in file"
            } else {
                "Go to line"
            };
            let inner = panel(f, rect, title, true);
            let mut rows = inner.rows();
            if let Some(row) = rows.next() {
                let input = Line::from(vec!["  ".into(), text.as_str().fg(TEXT), " ".bg(ACCENT)]);
                let scroll = input.width().saturating_sub(row.width as usize) as u16;
                f.render_widget(Paragraph::new(input).scroll((0, scroll)), row);
            }
            if let Some(row) = rows.next() {
                f.render_widget("  Enter confirm    Esc cancel".fg(DIM), row);
            }
            return;
        }
        Modal::Trust(_) => (
            "Trust both revisions?",
            "Language servers may run code from this repository and its history. Allow them for this session?  y yes  /  n no",
        ),
        Modal::Waiting(_, action) => (action.title(), "Waiting for language server…  Esc cancel"),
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

fn diff_height(body: u16, show: bool) -> u16 {
    if show { (body / 3).max(4).min(body) } else { 0 }
}

pub(crate) fn half_page(height: u16, show_diff: bool, focus: Focus) -> isize {
    let body = height.saturating_sub(3); // header, status, shortcuts
    let patch = diff_height(body, show_diff);
    let pane = if focus == Focus::Diff {
        patch
    } else {
        body - patch
    };
    (pane.saturating_sub(2) / 2).max(1) as isize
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
    let sidebar = if (a.show_files && body.width >= 108) || a.focus == Focus::Files {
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
        let diff_height = diff_height(main.height, a.show_diff);
        let [sources, patch] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(diff_height)]).areas(main);
        let [left, right] = Layout::horizontal([
            Constraint::Ratio(a.split.into(), 100),
            Constraint::Ratio((100 - a.split).into(), 100),
        ])
        .areas(sources);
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
    use crate::config::Action as K;
    let hints = if a.comments.mark.is_some() || a.review.mark.is_some() {
        hint_bar(
            &a.keys,
            &[
                (Some(K::Comment), "comment on selection"),
                (None, "Esc clear"),
                (Some(K::Comments), "comments"),
                (Some(K::Help), "keys"),
            ],
        )
    } else if a.focus == Focus::Files {
        hint_bar(
            &a.keys,
            &[
                (Some(K::Help), "keys"),
                (Some(K::Comments), "comments"),
                (None, "Enter read"),
                (Some(K::FindFile), "find"),
                (Some(K::Stage), "stage/unstage"),
                (Some(K::ToggleDiff), "diff"),
                (Some(K::Quit), "quit"),
            ],
        )
    } else {
        hint_bar(
            &a.keys,
            &[
                (Some(K::Help), "keys"),
                (Some(K::Select), "select"),
                (Some(K::Comment), "comment"),
                (Some(K::Comments), "comments"),
                (Some(K::Search), "find"),
                (Some(K::GotoLine), "line"),
                (Some(K::Symbols), "symbols"),
                (Some(K::PeekDefinition), "peek"),
                (Some(K::References), "refs"),
            ],
        )
    };
    f.render_widget(hints.fg(ACCENT), keys);
    if let Some(m) = &a.modal {
        modal(f, a, m);
    }
}
