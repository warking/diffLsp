use crate::text::{self, width};
use crate::{
    app::{App, Input, Modal},
    config::{Action, CurrentLine, LineStyle},
    git::Mode,
    lsp::Range,
    review::{Focus, Review},
};
use ratatui::{
    prelude::*,
    widgets::{Block, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap},
};
mod feedback;
pub mod help;

const ACCENT: Color = Color::Rgb(114, 211, 235);
const DIM: Color = Color::Rgb(126, 143, 165);
const TEXT: Color = Color::Rgb(216, 225, 238);
const RED: Color = Color::Rgb(255, 144, 150);
const GREEN: Color = Color::Rgb(126, 222, 165);
const BAR: Color = Color::Rgb(31, 41, 56);
const ACTIVE: Color = Color::Rgb(52, 76, 107);
const HIT: Color = Color::Rgb(122, 85, 30);
/// Search matches outside semantic ranges.
const MATCH: Color = Color::Rgb(34, 103, 99);
/// Bracket pair guides: unobtrusive by default, highlighted for the block holding the cursor.
const GUIDE: Color = Color::Rgb(52, 62, 78);
const GUIDE_ACTIVE: Color = Color::Rgb(229, 192, 123);
/// Background for the bracket matching the one under the cursor.
const PARTNER: Color = Color::Rgb(70, 84, 108);
const CARET: Style = Style::new().bg(ACCENT).fg(Color::Black);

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

/// A `width` × `height` rect centered in `area`, clamped to it.
fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let (width, height) = (width.min(area.width), height.min(area.height));
    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

/// Clears and returns a popup of at most `max_w` × `max_h` centered in the
/// frame, keeping a one-cell margin around it.
fn popup(f: &mut Frame, max_w: u16, max_h: u16) -> Rect {
    let area = f.area();
    let rect = centered(
        area,
        area.width.saturating_sub(2).min(max_w),
        area.height.saturating_sub(2).min(max_h),
    );
    f.render_widget(Clear, rect);
    rect
}

fn top(row: usize, len: usize, height: usize) -> usize {
    row.saturating_sub(height / 2)
        .min(len.saturating_sub(height))
}

/// Horizontal scroll keeping the caret cell `margin` cells inside the right
/// edge of a `visible`-cell row.
fn hscroll(caret: usize, visible: u16, margin: u16) -> usize {
    caret.saturating_sub(visible.saturating_sub(margin) as usize)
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
        let color = status_color(file.status);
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
    let right = scroll + area.width as usize;
    let buf = f.buffer_mut();
    let (mut x, mut unit, mut chars) = (0, 0, 0);
    // The last drawn cell, which zero-width chars (combining marks, ZWJ) join.
    let mut last = None;
    let mut ranges = paint.ranges;
    let mut matches = line.match_indices(paint.search).peekable();
    for (i, (offset, c)) in line.char_indices().enumerate() {
        chars = i + 1;
        let w = width(c);
        if w == 0 {
            if let Some(pos) = last {
                let cell: &mut ratatui::buffer::Cell = &mut buf[pos];
                if !c.is_control() {
                    let symbol = format!("{}{c}", cell.symbol());
                    cell.set_symbol(&symbol);
                }
                if Some(i) == cursor {
                    cell.set_style(CARET);
                }
            }
            unit += c.len_utf16();
            continue;
        }
        if x >= right {
            break;
        }
        last = None;
        if x >= scroll && x + w <= right {
            // Later layers win: syntax, changed words, semantic ranges, search, caret.
            let mut style = Style::new();
            if let Some(byte) = offset.checked_sub(paint.prefix) {
                while paint.tokens.first().is_some_and(|token| token.end <= byte) {
                    paint.tokens = &paint.tokens[1..];
                }
                if let Some(token) = paint.tokens.first() {
                    style = style.fg(token.color);
                }
                while paint.words.first().is_some_and(|word| word.end <= byte) {
                    paint.words = &paint.words[1..];
                }
                if let Some(bg) = paint.word_bg
                    && paint.words.first().is_some_and(|word| word.start <= byte)
                {
                    style = style.bg(bg);
                }
            }
            while ranges.first().is_some_and(|r| r.end <= (row, unit)) {
                ranges = &ranges[1..];
            }
            let hit = ranges.first().is_some_and(|r| r.start <= (row, unit));
            if hit {
                style = style.bg(HIT).fg(Color::White).bold();
            }
            if !paint.search.is_empty() {
                while matches
                    .peek()
                    .is_some_and(|(at, _)| at + paint.search.len() <= offset)
                {
                    matches.next();
                }
                if matches.peek().is_some_and(|(at, _)| *at <= offset) {
                    style = style.underlined();
                    if !hit {
                        style = style.bg(MATCH).fg(Color::White);
                    }
                }
            }
            if Some(i) == cursor {
                style = style.patch(CARET);
            }
            let pos = (area.x + (x - scroll) as u16, area.y);
            let cell = &mut buf[pos];
            cell.set_style(style);
            if !c.is_control() {
                cell.set_char(c);
                last = Some(pos);
            }
        }
        x += w;
        unit += c.len_utf16();
    }
    // A caret past the last char (or on an empty line) takes the next free cell.
    if cursor.is_some_and(|cursor| cursor >= chars) && x >= scroll && x < right {
        buf[(area.x + (x - scroll) as u16, area.y)].set_style(CARET);
    }
}

/// A single-line text field scrolled to keep the caret visible. The caller
/// sets the row's base style.
fn field(f: &mut Frame, area: Rect, input: &Input) {
    let before = &input.text[..input.cursor];
    let scroll = hscroll(before.chars().map(width).sum(), area.width, 1);
    let cursor = before.chars().count();
    code(
        f,
        area,
        &input.text,
        scroll,
        Some(cursor),
        0,
        Paint::default(),
    );
}

/// Multi-line text wrapped at cell boundaries, scrolled to follow the caret
/// (including right after a newline).
fn editor(f: &mut Frame, area: Rect, input: &Input) {
    if area.is_empty() {
        return;
    }
    let (mut x, mut y) = (0usize, 0usize);
    let mut caret = (0, 0);
    let mut rows = vec![String::new()];
    let end = std::iter::once((input.text.len(), ' '));
    for (i, c) in input.text.char_indices().chain(end) {
        let cw = width(c);
        if x > 0 && x + cw > area.width as usize && c != '\n' {
            rows.push(String::new());
            x = 0;
            y += 1;
        }
        if i == input.cursor {
            caret = (x, y);
        }
        if c == '\n' {
            rows.push(String::new());
            x = 0;
            y += 1;
        } else {
            if c == '\t' {
                rows[y].extend(std::iter::repeat_n(' ', text::TAB_WIDTH));
            } else if !c.is_control() {
                rows[y].push(c);
            }
            x += cw;
        }
    }
    let first = caret
        .1
        .saturating_sub(area.height.saturating_sub(1) as usize);
    for (line, row) in rows.iter().skip(first).zip(area.rows()) {
        f.render_widget(line.as_str().fg(TEXT), row);
    }
    f.buffer_mut()[(area.x + caret.0 as u16, area.y + (caret.1 - first) as u16)].set_style(CARET);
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

fn highlight_line(style: Style, line: CurrentLine, active: bool) -> Style {
    match line.style {
        LineStyle::Underline => style
            .underlined()
            .underline_color(line.color.unwrap_or(if active { ACCENT } else { DIM })),
        LineStyle::WholeLine => style.bg(line.color.unwrap_or(if active { ACTIVE } else { BAR })),
    }
}

/// Both panes use the same patch metadata for line and word colors.
fn row_style(
    review: &Review,
    focus: Focus,
    patch: Option<usize>,
    line: &str,
    marked: bool,
) -> Style {
    let style = Style::new().fg(TEXT);
    let Some(n) = patch else {
        return style;
    };
    if focus == Focus::Diff {
        let mut style = if review.rows[n].change {
            if line.starts_with('+') {
                style.fg(GREEN).bg(Color::Rgb(21, 51, 43))
            } else {
                style.fg(RED).bg(Color::Rgb(61, 32, 42))
            }
        } else if line.starts_with("@@") {
            style.fg(ACCENT)
        } else if review.rows[n].hunk.is_none() {
            style.fg(DIM)
        } else {
            style
        };
        if marked {
            style = style.bg(HIT);
        }
        style
    } else if !review.rows[n].change {
        style
    } else if focus == Focus::Old {
        style.fg(RED).bg(Color::Rgb(52, 28, 38))
    } else {
        style.fg(GREEN).bg(Color::Rgb(20, 44, 38))
    }
}

/// Syntax colors, changed words, semantic ranges and search matches of row `n`.
fn row_paint(a: &App, focus: Focus, n: usize, patch: Option<usize>, marked: bool) -> Paint<'_> {
    let review = &a.review;
    let diff = focus == Focus::Diff;
    let source = a.focus == focus && !diff;
    let mut paint = Paint {
        ranges: if source { a.semantic.ranges(n) } else { &[] },
        prefix: usize::from(diff),
        search: if source { &a.search } else { "" },
        ..Paint::default()
    };
    if let Some((side, row)) = review.source_row(focus, n) {
        paint.tokens = review.syntax[side].tokens(row);
        if let Some(patch) = patch
            && !marked
        {
            paint.words = review.changed_words(side, patch);
            paint.word_bg = Some(if side == 0 {
                Color::Rgb(106, 40, 54)
            } else {
                Color::Rgb(24, 83, 58)
            });
        }
    }
    paint
}

/// Bracket decorations shared by every row of a source pane.
struct Overlay<'a> {
    scroll: usize,
    guides: Vec<&'a crate::brackets::Guide>,
    active_pair: Option<crate::brackets::Pair>,
    partner: Option<crate::brackets::Pos>,
}

fn pane(f: &mut Frame, a: &App, area: Rect, focus: Focus, title: &str) {
    let active = a.focus == focus;
    let review = &a.review;
    let s = review.side(focus);
    let diff = focus == Focus::Diff;
    let doc = if diff { &review.patch } else { &review.docs[s] };
    let show_cursor = diff || review.show_source_cursor(s, a.focus);
    let label = if show_cursor && doc.len() > 0 {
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
    if show_cursor {
        let hits = if active && !diff {
            a.semantic.ranges(0)
        } else {
            &[]
        };
        minimap(f, inner, doc, hits, active);
    }
    let start = top(doc.row, doc.len(), inner.height as usize);
    let end = (start + inner.height as usize).min(doc.len());
    let gutter = if diff {
        0
    } else {
        doc.len().ilog10() as u16 + 3
    };
    let caret = text::cells(doc.cursor_line(), doc.col);
    let scroll = hscroll(caret, inner.width, gutter + 4);
    let overlay = (!diff).then(|| {
        let brackets = &review.brackets[s];
        let cursor = (doc.row, doc.col);
        Overlay {
            scroll,
            guides: brackets.guides(start..end).collect(),
            active_pair: active.then(|| brackets.enclosing(cursor, true)).flatten(),
            partner: active.then(|| brackets.partner(cursor)).flatten(),
        }
    });
    let selection = review.selected();
    let marked = (active && !diff && a.comments.mark.is_some()).then(|| {
        let (first, last) = a.comment_range();
        first..=last
    });
    if let Some(path) = a.loaded_path() {
        for note in &a.comments.items {
            if note.side != focus || note.mode != a.mode || note.file != path {
                continue;
            }
            for n in note.start.max(start)..note.end.saturating_add(1).min(end) {
                let y = inner.y + (n - start) as u16;
                f.buffer_mut()[(inner.x - 1, y)].set_char('●').set_fg(GREEN);
            }
        }
    }
    for (n, mut rect) in (start..end).zip(inner.rows()) {
        let line = doc.line(n);
        let current = show_cursor && n == doc.row;
        let patch = if diff { Some(n) } else { review.patch_at(s, n) };
        let selected = diff && selection.as_ref().is_some_and(|r| r.contains(&n));
        let mut style = row_style(review, focus, patch, line, selected);
        if current {
            style = highlight_line(style, a.current_line, active);
        }
        if marked.as_ref().is_some_and(|r| r.contains(&n)) {
            style = style.bg(HIT);
        }
        f.buffer_mut().set_style(rect, style);
        if !diff {
            let number = format!("{:>w$} ", n + 1, w = gutter as usize - 1);
            f.render_widget(number.fg(if current { ACCENT } else { DIM }), rect);
            rect.x += gutter.min(rect.width);
            rect.width = rect.width.saturating_sub(gutter);
        }
        let paint = row_paint(a, focus, n, patch, selected);
        let cursor = (current && active).then_some(doc.col);
        code(f, rect, line, scroll, cursor, n, paint);
        if let Some(overlay) = &overlay {
            decorate(f, rect, line, n, overlay, cursor.map(|_| caret));
        }
    }
}

/// Draws bracket pair guides in the leading whitespace of a source row (and
/// across blank rows), the active guide last, then marks the matching bracket.
/// Guides skip `caret`, the cursor's cell, where the caret is drawn.
fn decorate(
    f: &mut Frame,
    rect: Rect,
    line: &str,
    row: usize,
    overlay: &Overlay<'_>,
    caret: Option<usize>,
) {
    let scroll = overlay.scroll;
    let blank = line.trim().is_empty();
    // Same rule the guide columns were computed with, so they always line up.
    let indent = text::indent(line.chars());
    let mut draw = |column: usize, color: Color| {
        if (column < indent || blank)
            && column >= scroll
            && column - scroll < rect.width as usize
            && Some(column) != caret
        {
            f.buffer_mut()[(rect.x + (column - scroll) as u16, rect.y)]
                .set_char('│')
                .set_fg(color);
        }
    };
    let mut active = None;
    for guide in overlay.guides.iter().filter(|g| g.lines.contains(&row)) {
        if Some(guide.pair) == overlay.active_pair {
            active = Some(guide.column);
        } else {
            draw(guide.column, GUIDE);
        }
    }
    if let Some(column) = active {
        draw(column, GUIDE_ACTIVE);
    }
    if let Some((partner_row, partner_col)) = overlay.partner
        && partner_row == row
        && let Some(x) = text::cells(line, partner_col).checked_sub(scroll)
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
            // Wrap long signatures by rendering the same line at successive
            // offsets, breaking between chars so wide chars move down whole.
            // Code rows are indented by one cell, so each row holds width - 1 cells.
            let span = width.saturating_sub(1).max(1);
            for (k, line) in summary.code.lines().enumerate() {
                let tokens = colors.get(k).map_or(&[][..], Vec::as_slice);
                rows.push(SummaryRow::Code(line, tokens, 0));
                let (mut x, mut start) = (0, 0);
                for w in line.chars().map(self::width) {
                    if x > start && x + w > start + span {
                        rows.push(SummaryRow::Code(line, tokens, x));
                        start = x;
                    }
                    x += w;
                }
            }
            if !summary.docs.is_empty() {
                if !rows.is_empty() {
                    rows.push(SummaryRow::Docs(String::new()));
                }
                rows.extend(
                    text::wrap(&summary.docs, width.saturating_sub(2), max + 1)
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

fn draw_summary(f: &mut Frame, area: Rect, rows: Vec<SummaryRow<'_>>) {
    let mut area = area.rows();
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
                f.render_widget(Paragraph::new(format!(" {text}")).fg(TEXT), row);
            }
        }
    }
}

fn peek(f: &mut Frame, p: &crate::navigation::Peek) {
    let rect = popup(f, 110, 34);
    let revision = crate::review::SIDE_NAMES[p.side];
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
        draw_summary(f, about, rows);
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
    let scroll = hscroll(text::cells(doc.cursor_line(), doc.col), preview.width, 16);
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
fn hint_bar(keys: &crate::config::Keymap, items: &[(Option<Action>, &str)]) -> String {
    let mut out = String::new();
    for &(action, text) in items {
        let label = match action {
            Some(action) => match keys.labels(action).first() {
                Some(label) => label.as_str(),
                None => continue,
            },
            None => "",
        };
        out.push_str("  ");
        if !label.is_empty() {
            out.push_str(label);
            out.push(' ');
        }
        out.push_str(text);
        out.push(' ');
    }
    out
}

/// A one-line prompt: the input with its caret, then the confirm/cancel hint.
fn prompt(f: &mut Frame, title: &str, input: &Input) {
    let rect = popup(f, 74, 4);
    let inner = panel(f, rect, title, true);
    let mut rows = inner.rows();
    if let Some(mut row) = rows.next() {
        f.buffer_mut().set_style(row, Style::new().fg(TEXT));
        row.x += 2.min(row.width);
        row.width = row.width.saturating_sub(2);
        field(f, row, input);
    }
    if let Some(row) = rows.next() {
        f.render_widget("  Enter confirm    Esc cancel".fg(DIM), row);
    }
}

/// Sidebar and preview colour of a git status letter.
fn status_color(status: char) -> Color {
    match status {
        'D' => RED,
        'A' | '?' => GREEN,
        'R' | 'C' => ACCENT,
        _ => Color::Yellow,
    }
}

/// Every row of a commit's details: message, author and date, then all files.
fn commit_lines(c: &crate::git::Commit, width: usize) -> Vec<Line<'_>> {
    let wrap_width = width.saturating_sub(2);
    let mut lines = Vec::with_capacity(c.files.len() + 8);
    for row in text::wrap(c.subject(), wrap_width, usize::MAX) {
        lines.push(Line::from(format!(" {row}")).style(Style::new().fg(Color::White).bold()));
    }
    let body = c.message[c.subject().len()..].trim_start_matches(['\n', '\r']);
    if !body.is_empty() {
        lines.push(Line::default());
        for row in text::wrap(body, wrap_width, usize::MAX) {
            lines.push(Line::from(format!(" {row}")).fg(TEXT));
        }
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![
        " ".into(),
        c.author.as_str().fg(GREEN),
        format!("  {}", c.date).fg(DIM),
    ]));
    lines.push(Line::default());
    lines.push(
        Line::from(format!(" Files · {}", c.files.len()))
            .style(Style::new().fg(Color::Yellow).bold()),
    );
    if c.files.is_empty() {
        lines.push(Line::from(" No file changes").fg(DIM));
    }
    for change in &c.files {
        lines.push(Line::from(vec![
            format!(" {} ", change.status).fg(status_color(change.status)),
            change.path.as_str().fg(TEXT),
        ]));
    }
    lines
}

/// The selected commit beside the commit list, scrollable when focused. Records
/// the scroll range in `details.extent` for the key handler.
fn commit_details(
    f: &mut Frame,
    area: Rect,
    commit: Option<&crate::git::Commit>,
    details: &crate::app::Details,
) {
    let title = commit.map_or_else(|| "Commit".into(), |c| format!("Commit {}", c.short));
    let inner = panel(f, area, &title, details.focused);
    let [body, hint] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    let hint_text = if details.focused {
        " ↑↓ PgUp PgDn Home End scroll   ←/Tab list   Enter open"
    } else {
        " →/Tab scroll message and files   Enter open"
    };
    f.render_widget(Paragraph::new(hint_text).fg(ACCENT).bg(BAR), hint);
    let Some(c) = commit else {
        details.extent.set((0, 0));
        return;
    };
    let lines = commit_lines(c, body.width as usize);
    let visible = body.height as usize;
    let max = lines.len().saturating_sub(visible);
    details.extent.set((max, visible));
    let scroll = details.scroll.min(max);
    for (line, row) in lines.into_iter().skip(scroll).zip(body.rows()) {
        f.render_widget(Paragraph::new(line), row);
    }
    if max > 0 {
        let mut state = ScrollbarState::new(max).position(scroll);
        f.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .begin_symbol(None)
                .end_symbol(None)
                .track_symbol(Some("│"))
                .track_style(Style::new().fg(Color::Rgb(66, 82, 103)))
                .thumb_style(Style::new().fg(ACCENT)),
            area.inner(Margin::new(0, 1)),
            &mut state,
        );
    }
}

/// Width of the commit list beside the details: hash, two spaces, "12 months ago".
const COMMIT_LIST_WIDTH: u16 = 30;

fn picker(f: &mut Frame, p: &crate::app::Picker) {
    // The commit picker gets a wide popup: hash and age on the left, details on the right.
    let commits = !p.commits.is_empty();
    let rect = if commits {
        popup(f, 140, 28)
    } else {
        popup(f, 74, 18)
    };
    let side = commits && rect.width >= COMMIT_LIST_WIDTH + 40;
    p.details.shown.set(side);
    let rect = if side {
        let [list, details] =
            Layout::horizontal([Constraint::Length(COMMIT_LIST_WIDTH), Constraint::Min(1)])
                .areas(rect);
        commit_details(f, details, p.commit(), &p.details);
        list
    } else {
        rect
    };
    let inner = panel(f, rect, p.title, !(side && p.details.focused));
    let mut rows = inner.rows();
    if let Some(mut row) = rows.next() {
        f.render_widget(" / ".fg(ACCENT), row);
        f.buffer_mut().set_style(row, Style::new().fg(ACCENT));
        row.x += 3.min(row.width);
        row.width = row.width.saturating_sub(3);
        field(f, row, p.query());
    }
    let start = p
        .selected
        .saturating_sub(inner.height.saturating_sub(2) as usize);
    let matches = p.matching().skip(start);
    if matches.len() == 0
        && let Some(row) = rows.next()
    {
        f.render_widget(" No matches".fg(DIM), row);
    }
    for (i, (item, row)) in matches.zip(rows).enumerate() {
        let label = &p.items[item].0;
        let style = selected(start + i == p.selected);
        // Without room for the details panel, keep the subject in the row.
        let line = match p.commits.get(item) {
            Some(c) if !side => Line::from(format!("{label}  {}", c.subject())),
            _ => Line::from(label.as_str()),
        };
        f.render_widget(Paragraph::new(line).style(style), row);
    }
}

fn message(f: &mut Frame, title: &str, body: &str) {
    let rect = popup(f, 74, 6);
    let inner = panel(f, rect, title, true);
    f.render_widget(
        Paragraph::new(body).wrap(Wrap { trim: false }).fg(TEXT),
        inner,
    );
}

fn modal(f: &mut Frame, a: &App, m: &Modal) {
    match m {
        Modal::Help(scroll) => help::draw(f, *scroll, &a.keys),
        Modal::Peek(p) => peek(f, p),
        Modal::Comments(p) => feedback::draw(f, a, p),
        Modal::Pick(p) => picker(f, p),
        Modal::Search(input) => prompt(f, "Find in file", input),
        Modal::Line(input) => prompt(f, "Go to line", input),
        Modal::Commit(input) => {
            let title = "Commit staged · Enter confirm · Esc cancel";
            let rect = popup(f, 74, 6);
            let inner = panel(f, rect, title, true);
            editor(f, inner, input);
        }
        Modal::Trust(_) => message(
            f,
            "Trust both revisions?",
            "Language servers may run code from this repository and its history. Allow them for this session?  y yes  /  n no",
        ),
        Modal::Waiting(_, request) => message(
            f,
            request.title(),
            "Waiting for language server…  Esc cancel",
        ),
    }
}

fn diff_height(body: u16, show: bool) -> u16 {
    if show { (body / 3).max(4).min(body) } else { 0 }
}

/// Wrap without losing spaces in filenames or splitting a wide character.
fn path_rows(mut path: &str, columns: u16) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if path.is_empty() {
            return None;
        }
        if path.len() <= columns as usize && !path.contains('\t') {
            return Some(std::mem::take(&mut path));
        }
        let mut used = 0;
        for (i, ch) in path.char_indices() {
            used += width(ch);
            if used > columns as usize && i > 0 {
                let (row, rest) = path.split_at(i);
                path = rest;
                return Some(row);
            }
        }
        Some(std::mem::take(&mut path))
    })
}

fn page_areas(a: &App, area: Rect) -> [Rect; 4] {
    let status = !a.notice.is_empty();
    Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(u16::from(status)),
        Constraint::Length(1),
    ])
    .areas(area)
}

/// Shared by drawing and half-page motion, including wrapped path rows.
fn review_areas(a: &App, body: Rect) -> [Rect; 4] {
    let sidebar = if (a.show_files && body.width >= 108) || a.focus == Focus::Files {
        (body.width / 4).clamp(16, 36)
    } else {
        0
    };
    let [list, main] =
        Layout::horizontal([Constraint::Length(sidebar), Constraint::Min(1)]).areas(body);
    if a.files.is_empty() {
        return [list, Rect::default(), main, Rect::default()];
    }
    let patch = diff_height(main.height, a.show_diff);
    // Leave room for the source borders and at least one line of code.
    let header = path_rows(a.loaded_path().unwrap_or_default(), main.width)
        .take(main.height.saturating_sub(patch + 3) as usize)
        .count();
    let [path, sources, patch] = Layout::vertical([
        Constraint::Length(header as u16),
        Constraint::Min(1),
        Constraint::Length(patch),
    ])
    .areas(main);
    [list, path, sources, patch]
}

pub fn half_page(a: &App, width: u16, height: u16) -> isize {
    let [_, body, _, _] = page_areas(a, Rect::new(0, 0, width, height));
    let [_, _, sources, patch] = review_areas(a, body);
    let pane = if a.focus == Focus::Diff {
        patch
    } else {
        sources
    };
    (pane.height.saturating_sub(2) / 2).max(1) as isize
}

const VIEWS: [(Action, &str); 5] = [
    (Action::Worktree, "Worktree"),
    (Action::Staged, "Staged"),
    (Action::Branches, "Branches"),
    (Action::Commits, "Commits"),
    (Action::Stashes, "Stashes"),
];

fn view_spans(keys: &crate::config::Keymap, active: Option<Action>) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (action, name) in VIEWS {
        let is_active = active == Some(action);
        let key = keys.labels(action).first();
        let text = match key {
            Some(label) => format!(" {label} {name} "),
            None if is_active => format!(" {name} "),
            None => continue,
        };
        if !spans.is_empty() {
            spans.push(" ".into());
        }
        spans.push(if is_active {
            Span::styled(text, selected(true))
        } else {
            Span::styled(text, Style::new().fg(DIM))
        });
    }
    spans
}

pub fn draw(f: &mut Frame, a: &App) {
    let area = f.area();
    if area.width < 42 || area.height < 11 {
        let quit = a.keys.labels(Action::Quit).first();
        let quit = quit.map_or_else(String::new, |key| format!(" · {key} quit"));
        f.render_widget(format!("difflsp · enlarge terminal (42 × 11){quit}"), area);
        return;
    }
    let [header, body, status, keys] = page_areas(a, area);
    let (old, new) = match &a.mode {
        Mode::Working => ("Index", "Disk"),
        Mode::Staged => ("HEAD", "Index"),
        Mode::Between(x, y) => (crate::git::short(x), crate::git::short(y)),
    };
    let mut title = vec![
        " difflsp ".black().bg(ACCENT).bold(),
        format!("  {}  ", a.branch).fg(GREEN),
    ];
    title.extend(view_spans(&a.keys, a.view));
    f.render_widget(Paragraph::new(Line::from(title)).bg(BAR).fg(TEXT), header);
    let [list, path, sources, patch] = review_areas(a, body);
    if list.width > 0 {
        files(f, a, list);
    }
    if a.files.is_empty() {
        let keys: Vec<&str> = VIEWS
            .iter()
            .filter_map(|&(action, _)| a.keys.labels(action).first().map(String::as_str))
            .collect();
        let mut text = String::from("\nNo changes in this comparison.");
        if !keys.is_empty() {
            text += "\nChoose another view with ";
            text += &keys.join(" ");
            text.push('.');
        }
        f.render_widget(Paragraph::new(text).centered().fg(DIM), sources);
    } else {
        if let Some(name) = a.loaded_path() {
            f.buffer_mut()
                .set_style(path, Style::new().bg(BAR).fg(TEXT));
            let mut remaining = name;
            for (row, part) in path.rows().zip(path_rows(name, path.width)) {
                if row.bottom() == path.bottom() && remaining.len() > part.len() {
                    // Too tall even when wrapped: preserve the filename at the end.
                    f.buffer_mut()[(row.x, row.y)].set_char('…');
                    let tail = Rect::new(row.x + 1, row.y, row.width - 1, 1);
                    f.render_widget(Line::from(remaining).right_aligned(), tail);
                    break;
                }
                f.buffer_mut().set_string(row.x, row.y, part, Style::new());
                remaining = &remaining[part.len()..];
            }
        }
        let [left, right] = Layout::horizontal([
            Constraint::Ratio(a.split.into(), 100),
            Constraint::Ratio((100 - a.split).into(), 100),
        ])
        .areas(sources);
        let [previous, current] = crate::review::SIDE_NAMES;
        pane(f, a, left, Focus::Old, &format!("{previous} · {old}"));
        pane(f, a, right, Focus::New, &format!("{current} · {new}"));
        if a.show_diff {
            pane(f, a, patch, Focus::Diff, "Diff");
        }
    }
    if !a.notice.is_empty() {
        f.render_widget(Paragraph::new(a.notice.as_str()).yellow().bg(BAR), status);
    }
    if let Some((path, file)) = a.loaded_path().zip(a.files.get(a.index))
        && path != file.path
    {
        f.render_widget(format!("Loading {}", file.path).fg(TEXT).bg(BAR), keys);
    } else {
        f.render_widget(hints(a).fg(ACCENT), keys);
    }
    if let Some(m) = &a.modal {
        modal(f, a, m);
    }
}

/// The footer: shortcuts for the selection, the file list, or source panes.
fn hints(a: &App) -> String {
    if a.comments.mark.is_some() || a.review.mark.is_some() {
        hint_bar(
            &a.keys,
            &[
                (Some(Action::Comment), "comment on selection"),
                (None, "Esc clear"),
                (Some(Action::Comments), "comments"),
                (Some(Action::Help), "keys"),
            ],
        )
    } else if a.focus == Focus::Files {
        hint_bar(
            &a.keys,
            &[
                (Some(Action::Help), "keys"),
                (Some(Action::Comments), "comments"),
                (None, "Enter read"),
                (Some(Action::FindFile), "find"),
                (Some(Action::Stage), "stage/unstage"),
                (Some(Action::ToggleDiff), "diff"),
                (Some(Action::Quit), "quit"),
            ],
        )
    } else {
        hint_bar(
            &a.keys,
            &[
                (Some(Action::Help), "keys"),
                (Some(Action::Select), "select"),
                (Some(Action::Comment), "comment"),
                (Some(Action::Comments), "comments"),
                (Some(Action::Search), "find"),
                (Some(Action::GotoLine), "line"),
                (Some(Action::Symbols), "symbols"),
                (Some(Action::PeekDefinition), "peek"),
                (Some(Action::References), "refs"),
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn long_path_wraps_without_losing_spaces_or_wide_characters() {
        let path = "src/  目录/a long name.rs";
        let rows: Vec<_> = path_rows(path, 7).collect();
        assert_eq!(rows.concat(), path);
        for row in rows {
            assert!(row.chars().map(width).sum::<usize>() <= 7);
        }
    }

    #[test]
    fn current_line_preserves_diff_colors_unless_whole_line_is_requested() {
        let base = Style::new().fg(RED).bg(Color::Rgb(52, 28, 38));
        for active in [false, true] {
            let style = highlight_line(base, CurrentLine::default(), active);
            assert!(style.add_modifier.contains(Modifier::UNDERLINED));
            assert_eq!((style.fg, style.bg), (base.fg, base.bg));
        }
        let parse = |text| crate::config::Config::parse(text).unwrap().current_line;
        let line = parse("[current_line]\ncolor = '#abcdef'");
        let style = highlight_line(base, line, true);
        assert_eq!(style.underline_color, Some(Color::Rgb(171, 205, 239)));
        assert_eq!(style.bg, base.bg);
        let line = parse("[current_line]\nstyle = 'whole_line'\ncolor = 'blue'");
        assert_eq!(highlight_line(base, line, false), base.bg(Color::Blue));
    }

    /// Renders `line` into a 6-cell row and returns each cell's symbol and background.
    fn render(line: &str, cursor: Option<usize>) -> Vec<(String, Option<Color>)> {
        let mut terminal = Terminal::new(TestBackend::new(6, 1)).unwrap();
        let frame = terminal
            .draw(|f| code(f, f.area(), line, 0, cursor, 0, Paint::default()))
            .unwrap();
        frame
            .buffer
            .content
            .iter()
            .map(|cell| {
                (
                    cell.symbol().to_string(),
                    Some(cell.bg).filter(|bg| *bg != Color::Reset),
                )
            })
            .collect()
    }

    #[test]
    fn caret_shows_on_empty_lines_and_past_the_end() {
        assert_eq!(render("", Some(0))[0].1, Some(ACCENT));
        let cells = render("ab", Some(2));
        assert_eq!(cells[2].1, Some(ACCENT));
        assert_eq!(cells[1].1, None);
        // Scrolled-off or out-of-row carets draw nothing.
        assert!(
            render("abcdef", Some(6))
                .iter()
                .all(|cell| cell.1.is_none())
        );
    }

    #[test]
    fn zero_width_chars_join_the_previous_cell() {
        let cells = render("e\u{301}x", None);
        assert_eq!(cells[0].0, "e\u{301}");
        assert_eq!(cells[1].0, "x");
        // A caret on the combining mark lands on the char it modifies.
        assert_eq!(render("e\u{301}x", Some(1))[0].1, Some(ACCENT));
    }

    #[test]
    fn signature_rows_break_between_chars() {
        let summary = crate::lsp::Summary {
            code: "ab中cd".into(),
            docs: String::new(),
        };
        let hover = crate::navigation::Hover::Ready(summary, Vec::new());
        // Width 4 holds 3 cells per code row: "ab" then "中c" then "d".
        let offsets: Vec<usize> = summary_rows(&hover, 4, 10)
            .unwrap()
            .into_iter()
            .map(|row| match row {
                SummaryRow::Code(_, _, offset) => offset,
                SummaryRow::Docs(_) => unreachable!(),
            })
            .collect();
        assert_eq!(offsets, [0, 2, 5]);
    }

    #[test]
    fn editor_caret_follows_newlines() {
        let mut terminal = Terminal::new(TestBackend::new(4, 2)).unwrap();
        let input = Input {
            text: "ab\n".into(),
            cursor: 3,
        };
        let frame = terminal.draw(|f| editor(f, f.area(), &input)).unwrap();
        assert_eq!(frame.buffer[(0, 1)].bg, ACCENT);
        assert_eq!(frame.buffer[(2, 0)].bg, Color::Reset);
    }

    #[test]
    fn header_views_highlight_only_the_active_item() {
        let keys = crate::config::Keymap::default();
        let spans = view_spans(&keys, Some(Action::Commits));
        let highlighted: Vec<_> = spans
            .iter()
            .filter(|s| s.style == selected(true))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(highlighted, [" 4 Commits "]);
        // CLI revision comparisons highlight none of 1–5.
        assert!(
            view_spans(&keys, None)
                .iter()
                .all(|s| s.style != selected(true))
        );
    }
}
