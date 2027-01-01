use crate::text::{self, graphemes, width};
use crate::{
    app::{App, Input, Modal},
    config::Action,
    lsp::Range,
    review::{Document, Focus, Review, ScreenRow},
    theme::{CurrentLine, LineStyle, SymbolHighlight, active as active_theme, palette},
};
use ratatui::{
    prelude::*,
    widgets::{Block, Clear, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap},
};
mod connectors;
pub use connectors::Gutter;
mod feedback;
pub mod help;
mod tabs;

fn caret_style() -> Style {
    Style::new().bg(palette().accent).fg(palette().contrast)
}

/// Marks a cell holding, or hiding, an invisible char.
fn hidden_style() -> Style {
    Style::new().bg(palette().warning).fg(palette().contrast)
}

fn panel(f: &mut Frame, area: Rect, title: &str, active: bool) -> Rect {
    let block = Block::bordered()
        .border_type(ratatui::widgets::BorderType::Rounded)
        .border_style(if active {
            palette().accent
        } else {
            palette().border
        })
        .title(
            format!(" {title} ")
                .fg(if active {
                    palette().accent
                } else {
                    palette().text
                })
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

/// Keep enough space for a list and preview even at the minimum terminal size.
fn shared_bounds(area: Rect, size: crate::config::PopupSize) -> Rect {
    let axis = |cells: u16, percent: u16, min: u16| {
        let scale = |p: u16| (u32::from(cells) * u32::from(p) / 100) as u16;
        scale(percent)
            .max(min)
            .min(scale(crate::config::PopupSize::MAX))
    };
    centered(
        area,
        axis(area.width, size.width, 33),
        axis(area.height, size.height, 8),
    )
}

/// Keep the search field anchored while the list of matches changes.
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

/// The configured height is an upper bound. Clear only the fitted popup,
/// leaving the review visible above and below it.
fn fit_popup(f: &mut Frame, bounds: Rect, content_rows: usize) -> Rect {
    let height = (content_rows + 2).min(bounds.height as usize) as u16;
    let rect = centered(f.area(), bounds.width, height);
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
        Style::new()
            .bg(palette().active)
            .fg(palette().bright)
            .bold()
    } else {
        Style::new().fg(palette().text)
    }
}
fn files(f: &mut Frame, a: &App, area: Rect) {
    let mut title = format!("Files · {}", a.files.len());
    let count = a.comments.items.iter().filter(|n| n.mode == a.mode).count();
    if count > 0 {
        let badge = format!(" · ✎ {count}");
        if text::str_width(&title) + text::str_width(&badge) + 2 <= area.width as usize {
            title.push_str(&badge);
        }
    }
    let inner = panel(f, area, &title, a.focus == Focus::Files);
    // Git lists untracked files after all tracked changes; a heading row separates them.
    let heading = a.files.iter().position(|f| f.status == '?');
    let rows = a.files.len() + usize::from(heading.is_some());
    let row_of = |i: usize| i + usize::from(heading.is_some_and(|h| i >= h));
    let start = top(row_of(a.index), rows, inner.height as usize);
    for (r, row) in (start..rows).zip(inner.rows()) {
        if let Some(h) = heading.filter(|&h| r == h) {
            let label = format!(" Untracked · {} ", a.files.len() - h);
            let rule = "─".repeat((row.width as usize).saturating_sub(label.chars().count()));
            f.render_widget(
                Line::from(vec![label.fg(palette().dim), rule.fg(palette().guide)]),
                row,
            );
            continue;
        }
        let i = r - usize::from(heading.is_some_and(|h| r > h));
        let file = &a.files[i];
        let color = status_color(file.status);
        let opened = a.tabs().iter().any(|t| t.file.path == file.path);
        let count = a
            .comments
            .items
            .iter()
            .filter(|n| n.on_file(&a.mode, file))
            .count();
        let badge = (count > 0).then(|| format!(" ✎{count}"));
        let badge_width = badge
            .as_deref()
            .map_or(0, text::str_width)
            .min(row.width as usize);
        // Leave the open-tab marker, status and filename visible beside the count.
        let clean = text::sanitize(&file.path);
        let path =
            clip_left(&clean, (row.width as usize).saturating_sub(3 + badge_width)).into_owned();
        let line = Line::from(vec![
            if opened {
                "●".fg(palette().accent)
            } else {
                " ".into()
            },
            format!("{} ", file.status).fg(color),
            path.into(),
        ]);
        let selected_file = if a.focus == Focus::Files {
            i == a.index
        } else {
            a.current_file() == Some(file)
        };
        f.render_widget(Paragraph::new(line).style(selected(selected_file)), row);
        if let Some(badge) = badge {
            f.render_widget(
                badge.fg(palette().warning),
                Rect::new(
                    row.right() - badge_width as u16,
                    row.y,
                    badge_width as u16,
                    1,
                ),
            );
        }
    }
    scrollbar(
        f,
        Rect::new(area.x, inner.y, area.width, inner.height),
        start,
        rows.saturating_sub(inner.height as usize),
    );
}

impl SymbolHighlight {
    /// A filled cell with bold text in the border color, which terminals
    /// also draw the overline in, between lines above and below (a terminal
    /// cell has no room for sides). Writes get a double line below.
    fn style(self, current: bool, write: bool) -> Style {
        let mut style = Style::new()
            .bg(if current {
                self.current_background
            } else {
                self.background
            })
            .fg(self.border)
            .bold();
        if self.boxed || write {
            style = style.underlined().underline_color(self.border);
        }
        if self.boxed {
            style = style.add_modifier(crate::term::OVERLINE);
        }
        if write {
            style = style.add_modifier(crate::term::DOUBLE_UNDERLINE);
        }
        style
    }
}

/// The occurrence at the cursor of `doc`, from hits starting on its row or before.
fn current_hit(hits: &[Range], doc: &crate::review::Document) -> Option<Range> {
    if hits.first()?.start.0 > doc.row {
        return None;
    }
    let at = (doc.row, doc.utf16());
    hits.get(hits.partition_point(|hit| hit.end < at))
        .filter(|hit| hit.start <= at)
        .copied()
}

#[derive(Default)]
struct Paint<'a> {
    rows: &'a [ScreenRow],
    prefix: usize,
    tokens: &'a [crate::highlight::Token],
    spans: &'a [std::ops::Range<usize>],
    span_bg: Option<Color>,
    /// Occurrences from `row` on, in the coordinates of the side they were found on.
    ranges: &'a [Range],
    row: usize,
    current: Option<Range>,
    search: &'a str,
    /// The line starts a file, where a byte-order mark belongs.
    file_start: bool,
}

/// Bytes a cell's symbol may grow to by joining zero-width clusters.
const MAX_SYMBOL: usize = 64;

// Tokens use UTF-8 bytes, cursor Rust chars, LSP UTF-16 and scrolling terminal cells.
fn code(
    f: &mut Frame,
    mut area: Rect,
    line: &str,
    scroll: usize,
    cursor: Option<usize>,
    mut paint: Paint<'_>,
) {
    let right = scroll + area.width as usize;
    let buf = f.buffer_mut();
    let start = paint.rows.first().map(|r| r.start).unwrap_or_default();
    let end = paint.rows.last().map_or(line.len(), |r| r.end.byte);
    let mut breaks = paint.rows.iter().skip(1).peekable();
    let (mut x, mut unit, mut chars) = (0, start.units, start.chars);
    // The last drawn cell, which zero-width clusters (a lone ZWSP) join.
    let mut last = None;
    let mut orphan_caret = None;
    // A hidden char without a base cell marks the next glyph's.
    let mut pending_hidden = false;
    // The caret stays visible on a cell that hides a char.
    let mut caret_on_last = false;
    let mut ranges = paint.ranges;
    if start.byte > 0 {
        let byte = start.byte - paint.prefix;
        paint.tokens = &paint.tokens[paint.tokens.partition_point(|t| t.end <= byte)..];
        paint.spans = &paint.spans[paint.spans.partition_point(|s| s.end <= byte)..];
        let at = (paint.row, start.units - paint.prefix);
        ranges = &ranges[ranges.partition_point(|r| r.end <= at)..];
    }
    // Include matches crossing either edge, even when a wrap clips a word.
    let margin = paint.search.len().saturating_sub(1);
    let mut left = start.byte.saturating_sub(margin);
    let mut right_byte = (end + margin).min(line.len());
    while !line.is_char_boundary(left) {
        left += 1;
    }
    while !line.is_char_boundary(right_byte) {
        right_byte -= 1;
    }
    let mut matches = line[left..right_byte]
        .match_indices(paint.search)
        .map(|(at, text)| (left + at, text))
        .peekable();
    // One cell symbol per cluster, measured as ratatui's diff measures it.
    for (relative, g) in graphemes(&line[start.byte..end]) {
        let offset = start.byte + relative;
        if breaks.next_if(|r| r.start.byte == offset).is_some() {
            if pending_hidden && x < right {
                buf[(area.x + (x - scroll) as u16, area.y)].set_style(hidden_style());
                pending_hidden = false;
            }
            area.y += 1;
            x = 0;
            last = None;
        }
        let first = chars;
        let mut units = 0;
        for c in g.chars() {
            chars += 1;
            units += c.len_utf16();
        }
        let caret = cursor.is_some_and(|cursor| (first..chars).contains(&cursor));
        let w = width(g);
        // A byte-order mark may only start a file.
        let bom = paint.file_start && g == "\u{feff}" && offset == paint.prefix;
        let hidden = text::hides(g) && !bom;
        if w == 0 {
            if let Some(pos) = last {
                let cell: &mut ratatui::buffer::Cell = &mut buf[pos];
                if cell.symbol().len() < MAX_SYMBOL {
                    let symbol = format!("{}{g}", cell.symbol());
                    cell.set_symbol(&symbol);
                }
                if caret {
                    cell.set_style(caret_style());
                    caret_on_last = true;
                } else if hidden && !caret_on_last {
                    cell.set_style(hidden_style());
                }
            } else if (scroll..right).contains(&x) {
                pending_hidden |= hidden;
                // No base cell, e.g. a leading BOM. Paint after the next glyph.
                if caret {
                    orphan_caret = Some((area.x + (x - scroll) as u16, area.y));
                }
            }
            unit += units;
            continue;
        }
        if x >= right {
            break;
        }
        last = None;
        caret_on_last = caret;
        let hidden = hidden | std::mem::take(&mut pending_hidden);
        let tab = g == "\t";
        if (x >= scroll && x + w <= right) || (tab && x + w > scroll) {
            // Later layers win: syntax, changed spans, semantic ranges, search, caret.
            let mut style = Style::new();
            if let Some(byte) = offset.checked_sub(paint.prefix) {
                while paint.tokens.first().is_some_and(|token| token.end <= byte) {
                    paint.tokens = &paint.tokens[1..];
                }
                if let Some(token) = paint.tokens.first() {
                    style = style.fg(token.color).add_modifier(token.modifier);
                }
                while paint.spans.first().is_some_and(|span| span.end <= byte) {
                    paint.spans = &paint.spans[1..];
                }
                if let Some(bg) = paint.span_bg
                    && paint.spans.first().is_some_and(|span| span.start <= byte)
                {
                    style = style.bg(bg);
                }
            } else if g.starts_with('+') {
                style = style.fg(palette().added);
            } else if g.starts_with('-') {
                style = style.fg(palette().removed);
            }
            let mut hit = None;
            if let Some(unit) = unit.checked_sub(paint.prefix) {
                let at = (paint.row, unit);
                while ranges.first().is_some_and(|r| r.end <= at) {
                    ranges = &ranges[1..];
                }
                hit = ranges.first().filter(|r| r.start <= at).copied();
            }
            if let Some(range) = hit {
                let current = paint.current == Some(range);
                style = style.patch(active_theme().symbol_highlight.style(current, range.write));
            }
            let hit = hit.is_some();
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
                        style = style.bg(palette().search_match).fg(palette().bright);
                    }
                }
            }
            // A tab expands to blank cells, possibly clipped at either edge.
            if tab {
                for col in (x + 1).max(scroll)..(x + w).min(right) {
                    buf[(area.x + (col - scroll) as u16, area.y)].set_style(style);
                }
                if x < scroll {
                    x += w;
                    unit += units;
                    continue;
                }
            }
            let bidi = g.starts_with(text::is_bidi);
            if hidden || bidi {
                style = style.patch(hidden_style());
            }
            if caret {
                style = style.patch(caret_style());
            }
            let pos = (area.x + (x - scroll) as u16, area.y);
            let cell = &mut buf[pos];
            cell.set_style(style);
            if bidi {
                cell.set_char(text::REPLACEMENT);
            }
            if !text::is_control(g) {
                cell.set_symbol(g);
                last = Some(pos);
            } else if x + w >= right {
                // No following cell on this row for a zero-width caret.
                last = Some(pos);
            }
        }
        x += w;
        unit += units;
    }
    if pending_hidden && x < right {
        buf[(area.x + (x - scroll) as u16, area.y)].set_style(hidden_style());
    }
    if let Some(pos) = orphan_caret {
        buf[pos].set_style(caret_style());
    }
    // A caret past the last char (or on an empty line) takes the next free cell.
    if cursor.is_some_and(|cursor| cursor >= chars) && x >= scroll && x < right {
        buf[(area.x + (x - scroll) as u16, area.y)].set_style(caret_style());
    }
}

/// A single-line text field scrolled to keep the caret visible. The caller
/// sets the row's base style.
fn field(f: &mut Frame, area: Rect, input: &Input) {
    let cursor = input.text[..input.cursor].chars().count();
    let margin = graphemes(&input.text[input.cursor..])
        .next()
        .map_or(1, |(_, g)| width(g).max(1) as u16);
    let scroll = hscroll(text::cells(&input.text, cursor), area.width, margin);
    code(f, area, &input.text, scroll, Some(cursor), Paint::default());
}

/// Multi-line text wrapped at cell boundaries, scrolled to follow the caret
/// (including right after a newline).
struct EditorRows {
    rows: Vec<String>,
    caret: (usize, usize),
}

impl EditorRows {
    fn new(input: &Input, columns: u16) -> Self {
        let (mut x, mut y) = (0usize, 0usize);
        let mut caret = (0, 0);
        let mut rows = vec![String::new()];
        // The caret after the text takes a cell of its own.
        let end = (input.cursor == input.text.len()).then_some((input.cursor, " "));
        for (i, g) in graphemes(&input.text).chain(end) {
            let newline = g.ends_with('\n');
            // Other control chars are neither drawn nor given a cell.
            let bidi = g.starts_with(text::is_bidi);
            let cw = if text::is_control(g) && g != "\t" && !bidi {
                0
            } else {
                width(g)
            };
            // Even a newline needs a visible cell when the caret is on it.
            let here = (i..i + g.len()).contains(&input.cursor);
            if x > 0 && x + cw.max(usize::from(here)) > columns as usize {
                rows.push(String::new());
                x = 0;
                y += 1;
            }
            if here {
                caret = (x, y);
            }
            if newline {
                rows.push(String::new());
                x = 0;
                y += 1;
            } else {
                if g == "\t" {
                    rows[y].push_str(text::TAB);
                } else if bidi {
                    rows[y].push(text::REPLACEMENT);
                } else if cw > 0 {
                    rows[y].push_str(g);
                }
                x += cw;
            }
        }
        Self { rows, caret }
    }

    /// Returns the first drawn row and the largest scroll, for a scrollbar.
    fn draw(self, f: &mut Frame, area: Rect) -> (usize, usize) {
        let Self { rows, caret } = self;
        let first = caret
            .1
            .saturating_sub(area.height.saturating_sub(1) as usize);
        for (line, row) in rows.iter().skip(first).zip(area.rows()) {
            f.render_widget(line.as_str().fg(palette().text), row);
        }
        // Wrapping keeps the caret inside any pane with at least one cell.
        if area.height > 0 && caret.0 < area.width as usize {
            f.buffer_mut()[(area.x + caret.0 as u16, area.y + (caret.1 - first) as u16)]
                .set_style(caret_style());
        }
        (first, rows.len().saturating_sub(area.height as usize))
    }
}

// Use the existing right border. First and last lines map to the ends of
// the track, even when the document is shorter than the pane.
fn track(inner: Rect, len: usize) -> impl Fn(usize) -> u16 {
    let last = len.saturating_sub(1);
    move |line| inner.y + (line.min(last) * (inner.height - 1) as usize / last.max(1)) as u16
}

/// Draw under symbol hits and the caret, even when the other side has no matching caret.
fn change_marks(f: &mut Frame, inner: Rect, review: &Review, side: usize) {
    if inner.height == 0 {
        return;
    }
    let y = track(inner, review.docs[side].len());
    let color = [palette().removed, palette().added][side];
    let mut next = inner.y;
    let mut previous_end = None;
    for change in &review.changes {
        let lines = &change[side];
        if lines.is_empty() {
            continue;
        }
        // Alignment can split consecutive changes at a gap on the other side.
        let start = if previous_end == Some(lines.start) {
            next
        } else {
            next.max(y(lines.start))
        };
        previous_end = Some(lines.end);
        let end = y(lines.end - 1);
        for row in start..=end {
            f.buffer_mut()[(inner.right(), row)]
                .set_char('▐')
                .set_fg(color);
        }
        next = end + 1;
    }
}

fn minimap(f: &mut Frame, inner: Rect, doc: &Document, hits: &[Range], active: bool) {
    if inner.height == 0 {
        return;
    }
    let y = track(inner, doc.len());
    let cursor = y(doc.row);
    let mark = active_theme().symbol_highlight.mark;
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
            let cell = &mut f.buffer_mut()[(inner.right(), row)];
            // The symbol covers the left half. Keep the change on the right.
            if cell.symbol() == "▐" {
                cell.set_bg(cell.fg);
            }
            cell.set_char('▌').set_fg(mark);
        }
    }
    let cell = &mut f.buffer_mut()[(inner.right(), cursor)];
    // The arrow carries the position, leaving both colors free for markers.
    if cell.symbol() == "▐" {
        cell.set_bg(cell.fg)
            .set_fg(if overlap { mark } else { palette().contrast });
    } else if overlap {
        cell.set_bg(mark).set_fg(palette().contrast);
    } else {
        cell.set_fg(if active {
            palette().accent
        } else {
            palette().dim
        });
    }
    cell.set_char('◀');
}

fn highlight_line(style: Style, line: CurrentLine, active: bool) -> Style {
    match line.style {
        LineStyle::Underline => {
            style
                .underlined()
                .underline_color(line.color.unwrap_or(if active {
                    palette().accent
                } else {
                    palette().dim
                }))
        }
        LineStyle::WholeLine => style.bg(line.color.unwrap_or(if active {
            palette().active
        } else {
            palette().bar
        })),
    }
}

/// Both panes use the same patch metadata for line colors.
fn row_style(
    review: &Review,
    focus: Focus,
    patch: Option<usize>,
    line: &str,
    marked: bool,
) -> Style {
    let style = Style::new().fg(palette().text);
    let Some(n) = patch else {
        return style;
    };
    if focus == Focus::Diff {
        let mut style = if review.rows[n].change {
            if line.starts_with('+') {
                style.bg(palette().inserted_line)
            } else {
                style.bg(palette().removed_line)
            }
        } else if line.starts_with("@@") {
            style.fg(palette().accent)
        } else if review.rows[n].hunk.is_none() {
            style.fg(palette().dim)
        } else {
            style
        };
        if marked {
            style = style.bg(palette().selection);
        }
        style
    } else if !review.rows[n].change {
        style
    } else if focus == Focus::Old {
        style.bg(palette().removed_line)
    } else {
        style.bg(palette().inserted_line)
    }
}

/// Syntax colors, changed spans, symbol occurrences and search matches of row
/// `n`. `current` is the occurrence at the cursor.
fn row_paint(
    a: &App,
    focus: Focus,
    n: usize,
    patch: Option<usize>,
    marked: bool,
    current: Option<Range>,
) -> Paint<'_> {
    let review = &a.review;
    let diff = focus == Focus::Diff;
    let source = a.focus == focus && !diff;
    let mut paint = Paint {
        current,
        search: if source { &a.search } else { "" },
        ..Paint::default()
    };
    // Occurrences show wherever a line of the side they were found on
    // appears: that pane, the unified diff, and unchanged lines opposite.
    let hits = &a.semantic.highlights;
    if let Some(side) = hits.side() {
        let row = if diff {
            review.rows.get(n).and_then(|row| row.lines[side])
        } else if review.side(focus) == side {
            Some(n)
        } else {
            review.counterpart(review.side(focus), n)
        };
        if let Some(row) = row {
            paint.row = row;
            paint.ranges = hits.ranges(row);
        }
    }
    if let Some((side, row)) = review.source_row(focus, n) {
        paint.prefix = usize::from(diff);
        paint.file_start = row == 0;
        paint.tokens = review.syntax[side].tokens(row);
        if let Some(patch) = patch
            && !marked
        {
            paint.spans = review.changed_spans(side, patch);
            paint.span_bg = Some(if side == 0 {
                palette().removed_text
            } else {
                palette().inserted_text
            });
        }
    }
    paint
}

/// Bracket decorations shared by every row of a source pane.
struct Overlay<'a> {
    guides: Vec<&'a crate::brackets::Guide>,
    active_pair: Option<crate::brackets::Pair>,
    partner: Option<crate::brackets::Pos>,
}

impl<'a> Overlay<'a> {
    fn new(
        brackets: &'a crate::brackets::Brackets,
        doc: &crate::review::Document,
        rows: &[ScreenRow],
        active: bool,
    ) -> Self {
        let cursor = (doc.row, doc.col);
        // Skip guides entirely inside folds. A guide spanning two visible
        // ranges was already collected if it covers the previous range's end.
        let mut guides = Vec::new();
        let mut previous = None;
        for group in rows.split(|row| row.hidden > 0).filter(|g| !g.is_empty()) {
            let last = group.last().unwrap().line;
            guides.extend(
                brackets
                    .guides(group[0].line..last + 1)
                    .filter(|g| previous.is_none_or(|n| g.lines.start > n)),
            );
            previous = Some(last);
        }
        Self {
            guides,
            active_pair: active.then(|| brackets.enclosing(cursor, true)).flatten(),
            partner: active.then(|| brackets.partner(cursor)).flatten(),
        }
    }
}

/// Keep space for at least one tab when the pane is very narrow.
fn gutter(doc: &Document, width: u16) -> u16 {
    let digits = doc.len().max(1).ilog10() as u16 + 1;
    let room = width.saturating_sub(text::TAB.len() as u16);
    if room > digits {
        room.min(digits + 2)
    } else {
        0
    }
}

/// One group of screen rows per visible logical line. Paint each group in a
/// single pass so matches, tokens and LSP ranges can cross a wrap boundary.
struct Viewport<'a> {
    doc: &'a Document,
    rows: Vec<ScreenRow>,
    area: Rect,
    gutter: u16,
    overlay: Option<Overlay<'a>>,
}

impl<'a> Viewport<'a> {
    fn new(
        doc: &'a Document,
        area: Rect,
        brackets: Option<&'a crate::brackets::Brackets>,
        active: bool,
        numbered: bool,
    ) -> Self {
        let gutter = if numbered { gutter(doc, area.width) } else { 0 };
        let columns = (area.width - gutter) as usize;
        let height = area.height as usize;
        doc.view.set((columns, height));
        let (rows, _) = doc.screen_rows(columns, height, height / 2);
        let overlay = brackets.map(|b| Overlay::new(b, doc, &rows, active));
        Self {
            doc,
            rows,
            area,
            gutter,
            overlay,
        }
    }

    fn lines(&self) -> impl Iterator<Item = (&[ScreenRow], Rect)> {
        let mut area = self.area;
        self.rows
            .chunk_by(|a, b| a.line == b.line)
            .map(move |rows| {
                area.height = rows.len() as u16;
                let rect = area;
                area.y += area.height;
                (rows, rect)
            })
    }

    fn draw_line(
        &self,
        f: &mut Frame,
        mut rect: Rect,
        rows: &[ScreenRow],
        current: bool,
        active: bool,
        paint: Paint<'_>,
    ) {
        let n = rows[0].line;
        if self.gutter > 0 {
            if rows[0].start.byte == 0 {
                let number = format!("{:>w$} ", n + 1, w = self.gutter as usize - 1);
                f.render_widget(
                    number.fg(if current {
                        palette().line_number_active
                    } else {
                        palette().line_number
                    }),
                    Rect::new(rect.x, rect.y, self.gutter, 1),
                );
            }
            rect.x += self.gutter;
            rect.width -= self.gutter;
        }
        let line = self.doc.line(n);
        let cursor = (current && active).then_some(self.doc.col);
        code(f, rect, line, 0, cursor, Paint { rows, ..paint });
        if let Some(overlay) = &self.overlay {
            decorate(f, rect, line, rows, overlay, cursor);
        }
    }

    /// Shows a changed line ending in the cell after the text, if it is free.
    fn end_mark(&self, f: &mut Frame, rect: Rect, rows: &[ScreenRow], mark: char) {
        let last = rows.last().unwrap();
        let x = rect.x as usize + self.gutter as usize + last.end.cells - last.start.cells;
        if last.end.byte == self.doc.line(last.line).len() && x < rect.right() as usize {
            f.buffer_mut()[(x as u16, rect.bottom() - 1)]
                .set_char(mark)
                .set_fg(palette().warning);
        }
    }
}

fn pane(f: &mut Frame, a: &App, area: Rect, focus: Focus, title: &str) -> Vec<ScreenRow> {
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
            .fg(palette().dim),
            inner,
        );
        return Vec::new();
    }
    if !diff {
        change_marks(f, inner, review, s);
    }
    let occurrences = &a.semantic.highlights;
    if show_cursor {
        let hits = if active && !diff {
            occurrences.ranges(0)
        } else {
            &[]
        };
        minimap(f, inner, doc, hits, active);
    }
    let under_cursor = occurrences.side().and_then(|side| {
        let doc = &review.docs[side];
        current_hit(occurrences.ranges(doc.row), doc)
    });
    let viewport = Viewport::new(
        doc,
        inner,
        (!diff).then_some(&review.brackets[s]),
        active,
        !diff,
    );
    let selection = review.selected();
    let marked = (active && !diff && a.comments.mark.is_some()).then(|| {
        let (first, last) = a.comment_range();
        first..=last
    });
    for (rows, rect) in viewport.lines() {
        let n = rows[0].line;
        let hidden = rows[0].hidden;
        if hidden > 0 {
            let selected = marked
                .as_ref()
                .is_some_and(|r| *r.start() < n + hidden && *r.end() >= n);
            let label = format!("⋯ {hidden} unchanged · {}–{} ⋯", n + 1, n + hidden);
            let label = if text::str_width(&label) <= rect.width as usize {
                label
            } else {
                format!("⋯ {hidden} unchanged")
            };
            let bg = if selected {
                palette().selection
            } else {
                palette().bar
            };
            f.render_widget(
                Paragraph::new(label).centered().fg(palette().dim).bg(bg),
                rect,
            );
            continue;
        }
        let line = doc.line(n);
        let current = show_cursor && n == doc.row;
        let patch = if diff { Some(n) } else { review.patch_at(s, n) };
        let selected = diff && selection.as_ref().is_some_and(|r| r.contains(&n));
        let mut style = row_style(review, focus, patch, line, selected);
        if current {
            style = highlight_line(style, active_theme().current_line, active);
        }
        if marked.as_ref().is_some_and(|r| r.contains(&n)) {
            style = style.bg(palette().selection);
        }
        f.buffer_mut().set_style(rect, style);
        viewport.draw_line(
            f,
            rect,
            rows,
            current,
            active,
            row_paint(a, focus, n, patch, selected, under_cursor),
        );
        if let Some(mark) = patch.and_then(|p| review.ending_mark(p)) {
            viewport.end_mark(f, rect, rows, mark);
        }
    }
    if !a.comments.items.is_empty()
        && let Some(file) = a.current_file()
    {
        feedback::annotate(f, a, &viewport, file, focus);
    }
    viewport.rows
}

/// Draws bracket pair guides in the leading whitespace of a source row (and
/// across blank rows), the active guide last, then marks the matching bracket.
/// Guides skip `caret`, the cursor's cell, where the caret is drawn.
fn decorate(
    f: &mut Frame,
    rect: Rect,
    line: &str,
    rows: &[ScreenRow],
    overlay: &Overlay<'_>,
    cursor: Option<usize>,
) {
    let row = rows[0].line;
    let position = |col: usize| {
        // An empty line still owns one caret cell at column zero.
        let i = rows.partition_point(|r| r.end.chars != 0 && r.end.chars <= col);
        let part = rows.get(i)?;
        (col >= part.start.chars).then(|| {
            (
                rect.x + part.x(line, col, rect.width as usize) as u16,
                rect.y + i as u16,
            )
        })
    };
    if !overlay.guides.is_empty() {
        let caret = cursor.and_then(position);
        // A guide occupies a fixed screen column, never a wrapped text offset.
        // Continue it only through leading whitespace, never over source text.
        for (part, area) in rows.iter().zip(rect.rows()) {
            let fragment = &line[part.start.byte..part.end.byte];
            let indent = if fragment.trim().is_empty() {
                area.width as usize
            } else {
                text::indent(fragment.chars()).min(area.width as usize)
            };
            let mut draw = |column: usize, color: Color| {
                if column < indent {
                    let pos = (area.x + column as u16, area.y);
                    if Some(pos) != caret {
                        f.buffer_mut()[pos].set_char('│').set_fg(color);
                    }
                }
            };
            let mut active = None;
            for guide in overlay.guides.iter().filter(|g| g.lines.contains(&row)) {
                if Some(guide.pair) == overlay.active_pair {
                    active = Some(guide.column);
                } else {
                    draw(guide.column, palette().guide);
                }
            }
            if let Some(column) = active {
                draw(column, palette().guide_active);
            }
        }
    }
    if let Some((partner_row, partner_col)) = overlay.partner
        && partner_row == row
        && let Some(pos) = position(partner_col)
    {
        f.buffer_mut()[pos].set_style(
            Style::new()
                .bg(palette().partner)
                .fg(palette().contrast)
                .bold(),
        );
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
            // offsets, breaking between clusters so wide ones move down whole.
            // Code rows are indented by one cell, so each row holds width - 1 cells.
            let span = width.saturating_sub(1).max(1);
            for (k, line) in summary.code.lines().enumerate() {
                let tokens = colors.get(k).map_or(&[][..], Vec::as_slice);
                rows.push(SummaryRow::Code(line, tokens, 0));
                let (mut x, mut start) = (0, 0);
                for w in graphemes(line).map(|(_, g)| text::width(g)) {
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
            Paragraph::new(" Summary".fg(palette().warning).bold()).bg(palette().bar),
            header,
        );
    }
    for (summary_row, mut row) in rows.into_iter().zip(area) {
        match summary_row {
            SummaryRow::Code(line, tokens, offset) => {
                row.x += 1;
                row.width = row.width.saturating_sub(1);
                f.buffer_mut()
                    .set_style(row, Style::new().fg(palette().text));
                let paint = Paint {
                    tokens,
                    ..Paint::default()
                };
                code(f, row, line, offset, None, paint);
            }
            SummaryRow::Docs(text) => {
                f.render_widget(Paragraph::new(format!(" {text}")).fg(palette().text), row);
            }
        }
    }
}

fn expanded_file(
    f: &mut Frame,
    rect: Rect,
    p: &crate::navigation::Peek,
    reader: &crate::navigation::Expanded,
    keys: &crate::config::Keymap,
    revision: &str,
) {
    let doc = &p.source;
    let path = p.relative(&p.items[p.index].path);
    let title = format!(
        "{revision} · {}/{} · {}",
        doc.row + 1,
        doc.len(),
        path.display()
    );
    let columns = rect.width.saturating_sub(2);
    let height = doc.wrapped_height(
        (columns - gutter(doc, columns)) as usize,
        rect.height as usize,
    );
    let rect = fit_popup(f, rect, height + 1);
    let inner = panel(f, rect, &title, true);
    let [body, hints] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    f.render_widget(
        hint_bar(
            keys,
            &[
                (None, "Enter results"),
                (Some(Action::OpenLocation), "open"),
                (None, "Esc close"),
            ],
        )
        .fg(palette().accent)
        .bg(palette().bar),
        hints,
    );
    minimap(f, body, doc, reader.highlights.ranges(0), true);
    let under_cursor = current_hit(reader.highlights.ranges(doc.row), doc);
    let viewport = Viewport::new(doc, body, Some(&reader.brackets), true, true);
    for (rows, row) in viewport.lines() {
        let n = rows[0].line;
        let current = n == doc.row;
        let style = Style::new().fg(palette().text);
        f.buffer_mut().set_style(
            row,
            if current {
                highlight_line(style, active_theme().current_line, true)
            } else {
                style
            },
        );
        let paint = Paint {
            tokens: reader.syntax.tokens(n),
            ranges: reader.highlights.ranges(n),
            row: n,
            file_start: n == 0,
            current: under_cursor,
            ..Paint::default()
        };
        viewport.draw_line(f, row, rows, current, true, paint);
    }
}

/// A reference's line without its indentation, `symbol` (bytes) emphasized,
/// clipped to `width` terminal cells around the symbol: work per frame stays
/// proportional to the row, never to a minified line. The rest inherits the
/// row's (selection) colours.
fn reference_spans(line: &str, symbol: std::ops::Range<usize>, width: usize) -> [Span<'static>; 4] {
    let width = width.max(1);
    // The longest prefix of `text` within `cells`, and the cells it takes.
    let fit = |text: &str, cells: usize| -> (usize, usize) {
        let mut used = 0;
        for (n, g) in graphemes(text) {
            if used + text::width(g) > cells {
                return (n, used);
            }
            used += text::width(g);
        }
        (text.len(), used)
    };
    let indent = line.len() - line.trim_start().len();
    let start = symbol.start.clamp(indent, line.len());
    let end = symbol.end.clamp(start, line.len());
    let before = &line[indent..start];
    let (ellipsis, before) = if indent + fit(&line[indent..], width).0 < line.len() {
        // Keep the symbol in view: on overflow, at most a third of the row precedes it.
        let keep = (width / 3).max(8);
        let mut used = 0;
        let cut = graphemes(before)
            .rev()
            .find(|&(_, g)| {
                used += text::width(g);
                used > keep
            })
            .map(|(n, g)| n + g.len());
        match cut {
            Some(n) => ("…", &before[n..]),
            None => ("", before),
        }
    } else {
        ("", before)
    };
    let used = fit(before, width).1 + usize::from(!ellipsis.is_empty());
    let symbol = &line[start..end];
    let (symbol_end, symbol_cells) = fit(symbol, width.saturating_sub(used).max(1));
    let symbol = &symbol[..symbol_end];
    let after = &line[end..];
    let after = &after[..fit(after, width.saturating_sub(used + symbol_cells)).0];
    let expand = |s: &str| text::sanitize_code(s).into_owned();
    [
        ellipsis.fg(palette().dim),
        Span::raw(expand(before)),
        expand(symbol).fg(palette().warning).bold(),
        Span::raw(expand(after)),
    ]
}

/// `text` within `cells` columns, clipped from the left behind `…` so its
/// end (a file name, `:line`) stays visible.
fn clip_left(text: &str, cells: usize) -> std::borrow::Cow<'_, str> {
    if text::str_width(text) <= cells {
        return text.into();
    }
    let Some(mut free) = cells.checked_sub(1) else {
        return "".into();
    };
    let mut start = text.len();
    for (i, g) in graphemes(text).rev() {
        let Some(rest) = free.checked_sub(width(g)) else {
            break;
        };
        free = rest;
        start = i;
    }
    format!("…{}", &text[start..]).into()
}

/// `text` within `cells` columns, clipped from the right with `…`.
fn clip_right(text: &str, cells: usize) -> String {
    if text::str_width(text) <= cells {
        return text.to_owned();
    }
    let Some(mut free) = cells.checked_sub(1) else {
        return String::new();
    };
    let mut end = 0;
    for (i, g) in graphemes(text) {
        let Some(rest) = free.checked_sub(width(g)) else {
            break;
        };
        free = rest;
        end = i + g.len();
    }
    format!("{}…", &text[..end])
}

fn peek(
    f: &mut Frame,
    rect: Rect,
    p: &crate::navigation::Peek,
    keys: &crate::config::Keymap,
    revision: &str,
) {
    let title = format!("{} · {revision}", p.action.title());
    let inner = rect.inner(Margin::new(1, 1));
    let max_summary = (inner.height / 3).min(inner.height.saturating_sub(6));
    let summary = if max_summary == 0 {
        None
    } else {
        summary_rows(&p.hover, inner.width as usize, max_summary as usize)
    };
    // Header row plus content; zero rows when there is nothing to summarize.
    let summary_height = summary.as_ref().map_or(0, |rows| rows.len() as u16 + 1);
    let item = &p.items[p.index];
    let doc = &p.source;
    let available = (inner.height - 3 - summary_height) as usize;
    let preview_rows = if doc.present && item.line < doc.len() {
        doc.wrapped_height((inner.width - gutter(doc, inner.width)) as usize, available)
    } else {
        1
    };
    // Give space unused by a short preview back to the results list.
    let capacity = (available / 3)
        .max(1)
        .max(available.saturating_sub(preview_rows));
    let count = p.row_count().min(capacity);
    let rect = fit_popup(f, rect, summary_height as usize + 3 + count + preview_rows);
    let inner = panel(f, rect, &title, true);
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
    let file_count = p.groups.len();
    let files = if file_count == 1 { "file" } else { "files" };
    let progress = format!(" {}/{} · {file_count} {files} ", p.index + 1, p.items.len(),);
    f.render_widget(Paragraph::new("").bg(palette().bar), heading);
    f.render_widget(
        Line::from(progress).right_aligned().fg(palette().accent),
        heading,
    );
    let label = " Preview  ";
    let location = format!("{}:{}", p.relative(&item.path).display(), item.line + 1);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            label.fg(palette().added).bold(),
            clip_left(
                &location,
                (divider.width as usize).saturating_sub(label.len()),
            )
            .into_owned()
            .fg(palette().text),
        ]))
        .bg(palette().bar),
        divider,
    );
    use crate::navigation::ResultRow;
    let selected_row = p.row_of(p.index);
    let group = p.group_of(p.index);
    let mut start = top(selected_row, p.row_count(), count);
    // Pin the selected location's file heading to the first row once it would
    // scroll away, keeping the selection below it.
    let heading_row = p.groups[group].start + group;
    let pinned = count > 1 && heading_row < start;
    if pinned && selected_row == start {
        start -= 1;
    }
    let rows = pinned
        .then_some(ResultRow::File(group))
        .into_iter()
        .chain(p.rows().skip(start + usize::from(pinned)));
    // "   12345:1234 " precedes each line.
    let text_width = (list.width as usize).saturating_sub(14);
    for (result, row) in rows.zip(list.rows()) {
        match result {
            ResultRow::File(g) => {
                let range = &p.groups[g];
                let path = p.relative(&p.items[range.start].path).to_string_lossy();
                let count = format!("  {}", range.len());
                let room = (row.width as usize).saturating_sub(1 + count.len());
                f.render_widget(
                    Line::from(vec![
                        " ".into(),
                        clip_left(&path, room)
                            .into_owned()
                            .fg(palette().accent)
                            .bold(),
                        count.fg(palette().dim),
                    ]),
                    row,
                );
            }
            ResultRow::Item(i) => {
                let item = &p.items[i];
                let mut spans = vec![
                    format!("   {:>5}:{:<4} ", item.line + 1, item.column + 1)
                        .fg(palette().line_number),
                ];
                if let Some(reference) = p.reference(i) {
                    spans.extend(reference_spans(
                        reference.line(),
                        reference.symbol(),
                        text_width,
                    ));
                }
                f.render_widget(
                    Paragraph::new(Line::from(spans)).style(selected(i == p.index)),
                    row,
                );
            }
        }
    }
    scrollbar(
        f,
        Rect::new(rect.x, list.y, rect.width, list.height),
        start,
        p.row_count().saturating_sub(count),
    );
    let mut hint = if matches!(p.action, crate::navigation::Request::GotoDefinition) {
        hint_bar(keys, &[(None, "Enter open"), (None, "Esc close")])
    } else {
        hint_bar(
            keys,
            &[
                (None, "Enter peek"),
                (Some(Action::OpenLocation), "open"),
                (None, "Esc close"),
            ],
        )
    };
    hint.push_str(&keys.list_hint(false));
    f.render_widget(
        Paragraph::new(hint).fg(palette().accent).bg(palette().bar),
        hints,
    );
    if !doc.present || item.line >= doc.len() {
        f.render_widget(" Source preview unavailable".fg(palette().dim), preview);
        return;
    }
    let viewport = Viewport::new(doc, preview, None, true, true);
    for (rows, rect) in viewport.lines() {
        let n = rows[0].line;
        let target = n == item.line;
        let bg = if target { palette().bar } else { Color::Reset };
        f.buffer_mut()
            .set_style(rect, Style::new().fg(palette().text).bg(bg));
        let paint = Paint {
            tokens: p.syntax.tokens(n),
            file_start: n == 0,
            ..Paint::default()
        };
        viewport.draw_line(f, rect, rows, target, true, paint);
    }
    if let (Some(first), Some(last)) = (viewport.rows.first(), viewport.rows.last()) {
        // Count the clipped portions of the boundary lines without laying out
        // the rest of the file just to place a scrollbar thumb.
        let before = doc.line_start(first.line) + first.start.byte;
        let after = doc.text.len() - doc.line_start(last.line) - last.end.byte;
        let after = if last.line + 1 == doc.len() && last.end.byte == doc.line(last.line).len() {
            0
        } else {
            after
        };
        scrollbar(
            f,
            Rect::new(rect.x, preview.y, rect.width, preview.height),
            before,
            before + after,
        );
    }
}

/// Footer hints with the first configured key of each action; unbound actions are omitted.
fn format_hint(keys: &crate::config::Keymap, action: Option<Action>, text: &str) -> Option<String> {
    let label = match action {
        Some(action) => keys.labels(action).first()?.as_str(),
        None => "",
    };
    let mut out = String::from("  ");
    if !label.is_empty() {
        out.push_str(label);
        out.push(' ');
    }
    out.push_str(text);
    out.push(' ');
    Some(out)
}

fn hint_bar(keys: &crate::config::Keymap, items: &[(Option<Action>, &str)]) -> String {
    items
        .iter()
        .filter_map(|&(action, text)| format_hint(keys, action, text))
        .collect()
}

/// Joins whole hints that fit within `width` cells, ending with `…` instead of
/// cutting a hint mid-word.
fn fit_hint_bar(
    keys: &crate::config::Keymap,
    items: &[(Option<Action>, &str)],
    width: usize,
) -> String {
    let parts: Vec<String> = items
        .iter()
        .filter_map(|&(action, text)| format_hint(keys, action, text))
        .collect();
    let total: usize = parts.iter().map(|p| text::str_width(p)).sum();
    if total <= width {
        return parts.concat();
    }
    let suffix = " …";
    let budget = width.saturating_sub(text::str_width(suffix));
    let mut out = String::new();
    let mut used = 0;
    for part in &parts {
        let w = text::str_width(part);
        if used + w > budget {
            break;
        }
        out.push_str(part);
        used += w;
    }
    if out.is_empty() {
        if let Some(first) = parts.first() {
            return if text::str_width(first) <= width {
                first.clone()
            } else {
                clip_right(first.trim_start(), width)
            };
        }
        return String::new();
    }
    out.push_str(suffix);
    out
}

/// A one-line prompt: the input with its caret, then the confirm/cancel hint.
fn prompt(f: &mut Frame, title: &str, input: &Input, hint: &str) {
    let rect = popup(f, 74, 4);
    let inner = panel(f, rect, title, true);
    let mut rows = inner.rows();
    if let Some(mut row) = rows.next() {
        f.buffer_mut()
            .set_style(row, Style::new().fg(palette().text));
        row.x += 2.min(row.width);
        row.width = row.width.saturating_sub(2);
        field(f, row, input);
    }
    if let Some(row) = rows.next() {
        f.render_widget(hint.fg(palette().dim), row);
    }
}

/// Sidebar and preview colour of a git status letter: gitDecoration.*ResourceForeground.
fn status_color(status: char) -> Color {
    match status {
        'D' => palette().status_deleted,
        'A' => palette().status_added,
        '?' | 'R' | 'C' => palette().status_new,
        _ => palette().status_modified,
    }
}

/// Every row of a commit's details: message, author and date, then all files.
fn commit_lines(c: &crate::git::Commit, width: usize) -> Vec<Line<'_>> {
    let wrap_width = width.saturating_sub(2);
    let mut lines = Vec::with_capacity(c.files.len() + 8);
    for row in text::wrap(c.subject(), wrap_width, usize::MAX) {
        lines.push(Line::from(format!(" {row}")).style(Style::new().fg(palette().bright).bold()));
    }
    let body = c.message[c.subject().len()..].trim_start_matches(['\n', '\r']);
    if !body.is_empty() {
        lines.push(Line::default());
        for row in text::wrap(body, wrap_width, usize::MAX) {
            lines.push(Line::from(format!(" {row}")).fg(palette().text));
        }
    }
    lines.push(Line::default());
    lines.push(Line::from(vec![
        " ".into(),
        text::sanitize(&c.author).into_owned().fg(palette().added),
        format!("  {}", c.date).fg(palette().dim),
    ]));
    lines.push(Line::default());
    lines.push(
        Line::from(format!(" Files · {}", c.files.len()))
            .style(Style::new().fg(palette().warning).bold()),
    );
    if c.files.is_empty() {
        lines.push(Line::from(" No file changes").fg(palette().dim));
    }
    for change in &c.files {
        lines.push(Line::from(vec![
            format!(" {} ", change.status).fg(status_color(change.status)),
            text::sanitize(&change.path).into_owned().fg(palette().text),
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
    keys: &crate::config::Keymap,
) {
    let title = commit.map_or_else(|| "Commit".into(), |c| format!("Commit {}", c.short));
    let inner = panel(f, area, &title, details.focused);
    let [body, hint] = Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(inner);
    let mut hint_text = String::new();
    if details.focused {
        for action in [
            Action::PickerUp,
            Action::PickerDown,
            Action::PickerPageUp,
            Action::PickerPageDown,
            Action::PickerFirst,
            Action::PickerLast,
        ] {
            if let Some(label) = keys.labels(action).first() {
                hint_text.push_str(label);
                hint_text.push(' ');
            }
        }
        if !hint_text.is_empty() {
            hint_text.push_str("scroll   ");
        }
    }
    let focus = if details.focused {
        Action::PickerList
    } else {
        Action::PickerDetails
    };
    let mut separator = "";
    for action in [focus, Action::PickerNextTab, Action::PickerPrevTab] {
        if let Some(label) = keys.labels(action).first() {
            hint_text.push_str(separator);
            hint_text.push_str(label);
            separator = "/";
        }
    }
    if !separator.is_empty() {
        hint_text.push_str(if details.focused {
            " list   "
        } else {
            " scroll message and files   "
        });
    }
    hint_text.push_str("Enter open");
    f.render_widget(
        Paragraph::new(hint_text)
            .fg(palette().accent)
            .bg(palette().bar),
        hint,
    );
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
    scrollbar(f, area.inner(Margin::new(0, 1)), scroll, max);
}

/// Draws on the right column of `area`, normally a panel border, only when
/// there is something to scroll (`max > 0`).
fn scrollbar(f: &mut Frame, area: Rect, scroll: usize, max: usize) {
    if max == 0 {
        return;
    }
    let mut state = ScrollbarState::new(max + 1).position(scroll);
    f.render_stateful_widget(
        Scrollbar::new(ScrollbarOrientation::VerticalRight)
            .begin_symbol(None)
            .end_symbol(None)
            .track_symbol(Some("│"))
            .track_style(Style::new().fg(palette().guide))
            .thumb_style(Style::new().fg(palette().scroll_thumb)),
        area,
        &mut state,
    );
}

/// Width of the commit list beside the details: hash, two spaces, "12 months ago".
const COMMIT_LIST_WIDTH: u16 = 30;

fn picker(f: &mut Frame, p: &crate::app::Picker, keys: &crate::config::Keymap) {
    let commits = p.commit_range().is_some();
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
        commit_details(f, details, p.commit(), &p.details, keys);
        list
    } else {
        rect
    };
    let mut inner = panel(f, rect, p.title, !(side && p.details.focused));
    if let Some((labels, active)) = p.tabs() {
        let [tabs, rest] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        let mut spans = Vec::with_capacity(labels.len() + 1);
        for (i, label) in labels.into_iter().enumerate() {
            spans.push(if i == active {
                Span::styled(label, selected(true))
            } else {
                label.fg(palette().dim)
            });
        }
        let mut separator = "  ";
        for action in [Action::PickerNextTab, Action::PickerPrevTab] {
            if let Some(label) = keys.labels(action).first() {
                let hint = format!("{separator}{label}").fg(palette().accent);
                if spans.iter().map(Span::width).sum::<usize>() + hint.width()
                    <= inner.width as usize
                {
                    spans.push(hint);
                    separator = " / ";
                }
            }
        }
        f.render_widget(Line::from(spans).bg(palette().bar), tabs);
        inner = rest;
    }
    let list = if p.is_open_files() {
        tabs::picker(f, inner, keys, p.query())
    } else {
        let [mut row, list] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        f.render_widget(" / ".fg(palette().accent), row);
        f.buffer_mut()
            .set_style(row, Style::new().fg(palette().accent));
        row.x += 3.min(row.width);
        row.width = row.width.saturating_sub(3);
        field(f, row, p.query());
        list
    };
    let list = if let Some((offset, end, older)) = p.commit_range()
        && (offset > 0 || older)
        && list.height > 1
    {
        let [list, status] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(1)]).areas(list);
        let mut range = format!(" {}–{end}", offset + 1);
        for (available, action, label) in [
            (offset > 0, Action::PickerUp, " newer"),
            (older, Action::PickerDown, " older"),
        ] {
            if available && let Some(key) = keys.labels(action).first() {
                range.push(' ');
                range.push_str(key);
                range.push_str(label);
            }
        }
        f.render_widget(range.fg(palette().accent).bg(palette().bar), status);
        list
    } else {
        list
    };
    p.list_rows.set(list.height as usize);
    let mut rows = list.rows();
    let visible = list.height;
    let start = p
        .selected
        .saturating_sub(visible.saturating_sub(1) as usize);
    let total = p.matching().len();
    scrollbar(
        f,
        Rect::new(rect.x, list.y, rect.width, visible),
        start,
        total.saturating_sub(visible as usize),
    );
    let matches = p.matching().skip(start);
    if matches.len() == 0
        && let Some(row) = rows.next()
    {
        f.render_widget(" No matches".fg(palette().dim), row);
    }
    for (i, (item, row)) in matches.zip(rows).enumerate() {
        let (label, choice) = &p.items[item];
        let style = selected(start + i == p.selected);
        // Without room for the details panel, keep the subject in the row.
        let clean_label = text::sanitize(label);
        let line = if let Some(c) = choice.commit().filter(|_| !side) {
            Line::from(format!("{clean_label}  {}", text::sanitize(c.subject())))
        } else if p.branch_filter == Some(crate::app::BranchFilter::Both) {
            let kind = if choice.is_remote_branch() {
                " remote  ".fg(palette().accent)
            } else {
                " local   ".fg(palette().added)
            };
            Line::from(vec![kind, clean_label.into_owned().into()])
        } else {
            Line::from(clean_label.into_owned())
        };
        f.render_widget(Paragraph::new(line).style(style), row);
    }
}

fn message(f: &mut Frame, rect: Rect, title: &str, body: &str, color: Color) {
    let rows = text::wrap(body, (rect.width - 2) as usize, (rect.height - 2) as usize);
    let inner = panel(f, rect, title, true);
    for (line, row) in rows.into_iter().zip(inner.rows()) {
        f.render_widget(line.fg(color), row);
    }
}

fn commit_editor(f: &mut Frame, title: &str, input: &Input) {
    let rect = popup(f, 74, 6);
    let editor = EditorRows::new(input, rect.width.saturating_sub(2));
    let inner = panel(f, rect, title, true);
    let (first, max) = editor.draw(f, inner);
    scrollbar(f, rect.inner(Margin::new(0, 1)), first, max);
}

fn modal(f: &mut Frame, a: &App, m: &Modal) {
    match m {
        Modal::Help(scroll) => help::draw(f, f.area(), *scroll, &a.keys),
        Modal::Peek(p) => {
            let bounds = shared_bounds(f.area(), a.popup);
            let side = crate::review::SIDE_NAMES[p.side];
            let revision = format!("{side} · {}", a.mode.sides()[p.side]);
            if let Some(reader) = &p.expanded {
                expanded_file(f, bounds, p, reader, &a.keys, &revision);
            } else {
                peek(f, bounds, p, &a.keys, &revision);
            }
        }
        Modal::Comments(p) => feedback::draw(f, a, p),
        Modal::Pick(p) => picker(f, p, &a.keys),
        Modal::Search(input) => {
            let next = a.keys.label(Action::SearchNext);
            let prev = a.keys.label(Action::SearchPrev);
            let hint = if !next.is_empty() && !prev.is_empty() {
                format!("  Enter find · {next}/{prev} next/previous · Esc cancel")
            } else {
                "  Enter find · Esc cancel".into()
            };
            prompt(f, "Find in file", input, &hint);
        }
        Modal::Line(input) => prompt(f, "Go to line", input, "  Enter confirm    Esc cancel"),
        Modal::Commit(input) => {
            let title = if let Some(newline) = a.keys.labels(Action::CommentNewline).first() {
                format!("Commit staged · Enter confirm · {newline} newline · Esc cancel")
            } else {
                "Commit staged · Enter confirm · Esc cancel".into()
            };
            commit_editor(f, &title, input);
        }
        Modal::Trust(_) => {
            let rect = popup(f, 74, 6);
            message(
                f,
                rect,
                "Trust both revisions?",
                "Language servers may run code from this repository and its history. Allow them for this session?  y yes  /  n no  /  Esc later",
                palette().text,
            )
        }
        Modal::Waiting(_, request) => {
            let rect = popup(f, 74, 6);
            message(
                f,
                rect,
                request.title(),
                "Waiting for language server…  Esc cancel",
                palette().text,
            )
        }
    }
}

/// Narrowest file list and shortest unified diff.
pub const FILES_MIN: u16 = 16;
pub const DIFF_MIN: u16 = 4;

/// File list width beside a `body`-wide review: the resized width, else a
/// quarter of the body (16–36). The sources keep at least half.
pub fn files_width(a: &App, body: u16) -> u16 {
    a.files_width
        .unwrap_or((body / 4).clamp(FILES_MIN, 36))
        .min(body / 2)
}

/// Tallest resized diff under a `body`-tall review, leaving the path row and
/// the bordered sources at least three lines of code.
pub fn diff_max(body: u16) -> u16 {
    body.saturating_sub(6).max(DIFF_MIN)
}

/// Unified diff height under a `body`-tall review, below the tab strip when
/// tabs are open: the resized height, else a third.
pub fn diff_height(a: &App, body: u16) -> u16 {
    if !a.show_diff {
        return 0;
    }
    let body = body.saturating_sub(u16::from(!a.tabs().is_empty()));
    a.diff_height
        .map_or((body / 3).max(DIFF_MIN), |rows| rows.min(diff_max(body)))
        .min(body)
}

/// Wrap without losing spaces in filenames or splitting a cluster.
fn path_rows(mut path: &str, columns: u16) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        if path.is_empty() {
            return None;
        }
        if path.len() <= columns as usize && !path.contains('\t') {
            return Some(std::mem::take(&mut path));
        }
        let mut used = 0;
        for (i, g) in graphemes(path) {
            used += width(g);
            if used > columns as usize && i > 0 {
                let (row, rest) = path.split_at(i);
                path = rest;
                return Some(row);
            }
        }
        Some(std::mem::take(&mut path))
    })
}

/// The review area below the header and above the footer of a `width` × `height` terminal.
pub fn body(a: &App, width: u16, height: u16) -> Rect {
    page_areas(a, Rect::new(0, 0, width, height))[1]
}

fn page_areas(a: &App, area: Rect) -> [Rect; 3] {
    Layout::vertical([
        Constraint::Length(1 + u16::from(a.review_branch().is_some())),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(area)
}

fn review_areas(a: &App, body: Rect) -> [Rect; 4] {
    let sidebar = if (a.show_files && body.width >= 108) || a.focus == Focus::Files {
        files_width(a, body.width)
    } else {
        0
    };
    let [list, main] =
        Layout::horizontal([Constraint::Length(sidebar), Constraint::Min(1)]).areas(body);
    let extra = u16::from(!a.tabs().is_empty());
    let patch = if a.review.rows.is_empty() {
        0
    } else {
        diff_height(a, main.height)
    };
    // Leave room for the source borders and at least one line of code.
    let loaded = text::sanitize(a.loaded_path().unwrap_or_default());
    let header = path_rows(&loaded, main.width)
        .take(main.height.saturating_sub(patch + 3 + extra) as usize)
        .count();
    let [path, sources, patch] = Layout::vertical([
        Constraint::Length(header as u16 + extra),
        Constraint::Min(1),
        Constraint::Length(patch),
    ])
    .areas(main);
    [list, path, sources, patch]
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
            Span::styled(text, Style::new().fg(palette().dim))
        });
    }
    spans
}

#[cfg(test)]
pub fn draw(f: &mut Frame, a: &App) {
    render(f, a, &mut Gutter::default());
}

/// Draws the app on the editor background: cells left at the terminal's
/// default colors (including cleared popups) take the editor's.
pub fn render(f: &mut Frame, a: &App, gutter: &mut Gutter) {
    gutter.begin();
    draw_app(f, a, gutter);
    let colors = palette();
    for cell in &mut f.buffer_mut().content {
        if cell.bg == Color::Reset {
            cell.bg = colors.background;
        }
        if cell.fg == Color::Reset {
            cell.fg = colors.text;
        }
    }
}

fn draw_app(f: &mut Frame, a: &App, renderer: &mut Gutter) {
    let area = f.area();
    if area.width < 42 || area.height < 11 {
        for doc in [&a.review.docs[0], &a.review.docs[1], &a.review.patch] {
            doc.view.set((0, 0));
        }
        if let Some(Modal::Peek(p)) = &a.modal {
            p.source.view.set((0, 0));
        }
        let quit = a.keys.labels(Action::Quit).first();
        let quit = quit.map_or_else(String::new, |key| format!(" · {key} quit"));
        f.render_widget(format!("difflsp · enlarge terminal (42 × 11){quit}"), area);
        return;
    }
    let [header, body, footer] = page_areas(a, area);
    let [old, new] = a.mode.sides();
    let mut title = vec![
        " difflsp "
            .fg(palette().contrast)
            .bg(palette().accent)
            .bold(),
    ];
    let mut rows = header.rows();
    if let Some(branch) = a.review_branch() {
        let comparison = if a.view == Some(Action::Branches) {
            " → ".fg(palette().dim)
        } else {
            format!(" · commit {new}   ").fg(palette().text)
        };
        let context = Line::from(vec![
            " Review: ".fg(palette().dim),
            branch.fg(palette().accent).bold(),
            comparison,
            "HEAD: ".fg(palette().dim),
            a.branch.as_str().fg(palette().added),
        ]);
        f.render_widget(
            Paragraph::new(context).bg(palette().bar),
            rows.next().unwrap(),
        );
    } else {
        title.push(format!("  {}  ", a.branch).fg(palette().added));
    }
    title.extend(view_spans(&a.keys, a.view));
    f.render_widget(
        Paragraph::new(Line::from(title))
            .bg(palette().bar)
            .fg(palette().text),
        rows.next().unwrap(),
    );
    let [list, path, sources, patch] = review_areas(a, body);
    if list.width > 0 {
        files(f, a, list);
    }
    let path = if !a.tabs().is_empty() {
        let [row, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(path);
        // No row left for the path: the strip names the previewed file.
        let preview = a
            .loaded_path()
            .filter(|_| rest.height == 0 && a.active_tab().is_none());
        tabs::draw(f, row, a.tabs(), a.active_tab(), preview);
        rest
    } else {
        path
    };
    if a.current_file().is_none() {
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
        f.render_widget(Paragraph::new(text).centered().fg(palette().dim), sources);
    } else {
        if let Some(name) = a.loaded_path() {
            let clean = text::sanitize(name);
            f.buffer_mut()
                .set_style(path, Style::new().bg(palette().bar).fg(palette().text));
            let mut remaining = clean.as_ref();
            for (row, part) in path.rows().zip(path_rows(&clean, path.width)) {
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
        match a.review.docs.each_ref().map(|doc| doc.present) {
            [true, true] => {
                // Both panes must fit a wide glyph or tab inside the borders.
                let min = text::TAB.len() as u16 + 2;
                let split = |width: u16| ((width as u32 * a.split as u32 + 50) / 100) as u16;
                let available = sources.width - connectors::WIDTH;
                let previous_width = split(available);
                let gutter = if a.preferences.show_connectors
                    && !a.review.changes.is_empty()
                    && previous_width.min(available - previous_width) >= 24
                {
                    connectors::WIDTH
                } else {
                    0
                };
                let width = sources.width - gutter;
                let [left, middle, right] = Layout::horizontal([
                    Constraint::Length(split(width).clamp(min, width - min)),
                    Constraint::Length(gutter),
                    Constraint::Min(min),
                ])
                .areas(sources);
                let previous = pane(f, a, left, Focus::Old, &format!("Previous · {old}"));
                let current = pane(f, a, right, Focus::New, &format!("Current · {new}"));
                if gutter > 0 {
                    let inner = middle.inner(Margin::new(0, 1));
                    let covered = a.modal.is_some()
                        || a.confirming_quit
                        || a.committing().is_some()
                        || a.notice.contains('\n')
                        || text::str_width(&a.notice) > area.width as usize;
                    renderer.draw(f, inner, &a.review, [&previous, &current], covered);
                }
            }
            [false, false] => f.render_widget(
                Paragraph::new("Source unavailable")
                    .centered()
                    .fg(palette().warning),
                sources,
            ),
            [has_old, _] => {
                let side = usize::from(!has_old);
                let label = if a
                    .current_file()
                    .is_some_and(|f| f.external_side().is_some())
                {
                    "External · read-only"
                } else {
                    [old, new][side]
                };
                pane(
                    f,
                    a,
                    sources,
                    Focus::source(side),
                    &format!("{} · {label}", crate::review::SIDE_NAMES[side]),
                );
            }
        }
        if patch.height > 0 {
            pane(f, a, patch, Focus::Diff, "Diff");
        }
    }
    draw_footer(f, a, footer);
    if a.confirming_quit {
        let rect = popup(f, 100, 7);
        message(
            f,
            rect,
            "Uncopied comments",
            &a.quit_prompt(),
            palette().text,
        );
    } else if let Some(m) = &a.modal {
        modal(f, a, m);
    } else if let Some(input) = a.committing() {
        commit_editor(f, "Committing… · running git commit and its hooks", input);
    }
}

/// Notices share the shortcut row so they never resize the review panes.
fn draw_footer(f: &mut Frame, a: &App, mut area: Rect) {
    if a.preview_pending()
        && let Some(file) = a.files.get(a.index)
        && a.notice.is_empty()
    {
        f.render_widget(
            format!("Loading {}", text::sanitize(&file.path))
                .fg(palette().text)
                .bg(palette().bar),
            area,
        );
        return;
    }
    let review = &a.review;
    let total = review.hunks.len();
    if total > 0 {
        let position = match review.rows.get(review.patch.row).and_then(|row| row.hunk) {
            Some(i) => format!(" Hunk {} of {total} ", i + 1),
            None if total == 1 => " 1 hunk ".into(),
            None => format!(" {total} hunks "),
        };
        let width = position.len() as u16;
        // Give a long or multi-line notice the full width instead of cutting it off.
        if !a.notice.contains('\n')
            && text::str_width(&a.notice) + position.len() <= area.width as usize
        {
            let counter = Rect::new(area.right() - width, area.y, width, 1);
            f.render_widget(position.fg(palette().text).bg(palette().bar), counter);
            area.width -= width;
        }
    }
    if a.notice.is_empty() {
        f.render_widget(hints(a, area.width as usize).fg(palette().accent), area);
    } else if !a.notice.contains('\n') && text::str_width(&a.notice) <= area.width as usize {
        f.render_widget(
            Paragraph::new(text::sanitize(&a.notice).into_owned())
                .fg(palette().warning)
                .bg(palette().bar),
            area,
        );
    } else {
        let full = f.area();
        let width = full.width as usize;
        let max_rows = (full.height / 3).clamp(1, 6).min(full.height) as usize;
        let mut rows = text::wrap(&a.notice, width, max_rows + 1);
        let truncated = rows.len() > max_rows;
        rows.truncate(max_rows);
        if truncated && let Some(last) = rows.last_mut() {
            let base = clip_right(last, width.saturating_sub(1));
            *last = if base.ends_with('…') {
                base
            } else if width > 0 {
                format!("{base}…")
            } else {
                String::new()
            };
        }
        let height = rows.len().max(1) as u16;
        let banner = Rect::new(
            full.x,
            full.bottom().saturating_sub(height),
            full.width,
            height,
        );
        f.render_widget(Clear, banner);
        for (line, row) in rows.into_iter().zip(banner.rows()) {
            f.render_widget(
                Paragraph::new(line).fg(palette().warning).bg(palette().bar),
                row,
            );
        }
    }
}

/// The footer: shortcuts for the selection, the file list, or source panes.
fn hints(a: &App, width: usize) -> String {
    if a.comments.mark.is_some() || a.review.mark.is_some() {
        fit_hint_bar(
            &a.keys,
            &[
                (Some(Action::Help), "keys"),
                (Some(Action::Comment), "comment on selection"),
                (None, "Esc clear"),
                (Some(Action::Comments), "comments"),
            ],
            width,
        )
    } else if a.modal.is_none()
        && let Some(i) = a.comment_here()
    {
        let key = if a.focus == Focus::Diff {
            a.keys.label(Action::Comments)
        } else {
            "Enter"
        };
        let prefix = format!(" {key} read · ");
        let available = width.saturating_sub(text::str_width(&prefix));
        format!(
            "{prefix}{}",
            feedback::preview(&a.comments.items[i], a.comments_here().count(), available)
        )
    } else if a.focus == Focus::Files {
        fit_hint_bar(
            &a.keys,
            &[
                (Some(Action::Help), "keys"),
                (Some(Action::Comments), "comments"),
                (
                    None,
                    if a.return_tab().is_some() {
                        "Enter return"
                    } else {
                        "Enter open"
                    },
                ),
                (Some(Action::OpenFile), "files"),
                (Some(Action::OpenTabs), "tabs"),
                (Some(Action::FindFile), "find"),
                (Some(Action::Stage), "stage/unstage"),
                (Some(Action::ToggleDiff), "diff"),
                (Some(Action::Quit), "quit"),
            ],
            width,
        )
    } else {
        fit_hint_bar(
            &a.keys,
            &[
                (Some(Action::Help), "keys"),
                (Some(Action::Select), "select"),
                (Some(Action::Comment), "comment"),
                (Some(Action::Comments), "comments"),
                (Some(Action::Search), "find"),
                (Some(Action::GotoLine), "line"),
                (Some(Action::Symbols), "symbols"),
                (Some(Action::GotoDefinition), "definition"),
                (Some(Action::PeekDefinition), "peek"),
                (Some(Action::References), "refs"),
            ],
            width,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{Mode, Repo};
    use ratatui::{backend::TestBackend, buffer::Cell};

    #[test]
    fn reference_rows_group_by_file_and_show_each_line() -> anyhow::Result<()> {
        use crate::{
            lsp::{Location, Lookup},
            navigation::{Peek, Request},
        };
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("a.rs"), "fn 𐐀() {}\n\tlet x = 𐐀();\n")?;
        std::fs::write(dir.path().join("b.rs"), "use a::𐐀;\n")?;
        let at = |file: &str, line, column| Location {
            path: dir.path().join(file),
            line,
            column,
            end: None,
        };
        // UTF-16 columns: the surrogate pair counts twice.
        let items = vec![at("a.rs", 0, 3), at("a.rs", 1, 9), at("b.rs", 0, 7)];
        let mut p = Peek::new(
            Request::Lookup(Lookup::References),
            1,
            items,
            dir.path().to_owned(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while p.syntax.tokens(1).is_empty() && std::time::Instant::now() < deadline {
            p.syntax.poll();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let rows: Vec<_> = p.rows().collect();
        use crate::navigation::ResultRow::{File, Item};
        assert_eq!(rows, [File(0), Item(0), Item(1), File(1), Item(2)]);
        assert_eq!(p.row_of(2), 4);
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let rect = shared_bounds(Rect::new(0, 0, 80, 24), Default::default());
        let keys = crate::config::Keymap::default();
        let frame = terminal.draw(|f| peek(f, rect, &p, &keys, "Current · Worktree"))?;
        let lines: Vec<String> = (0..24)
            .map(|y| (0..80).map(|x| frame.buffer[(x, y)].symbol()).collect())
            .collect();
        let row = |needle: &str| lines.iter().filter(|l| l.contains(needle)).count();
        assert_eq!(row(" a.rs  2"), 1);
        assert_eq!(row(" b.rs  1"), 1);
        assert_eq!(row("1:4    fn 𐐀() {}"), 1);
        assert_eq!(row("2:10   let x = 𐐀();"), 1);
        assert_eq!(row("1:8    use a::𐐀;"), 1);
        // The preview below the list is syntax coloured: `let` differs from plain text.
        let (y, line) = (0..)
            .zip(&lines)
            .find(|(_, l)| l.contains("let x") && !l.contains("2:10"))
            .expect("preview row");
        let x = line[..line.find("let").unwrap()].chars().count() as u16;
        assert_ne!(frame.buffer[(x, y)].fg, palette().text);
        let reference = p.reference(1).unwrap();
        let [_, _, symbol, rest] = reference_spans(reference.line(), reference.symbol(), 40);
        assert_eq!(
            (symbol.content.as_ref(), rest.content.as_ref()),
            ("𐐀", "();")
        );
        Ok(())
    }

    #[test]
    fn long_groups_pin_their_heading_and_long_lines_stay_clipped() -> anyhow::Result<()> {
        use crate::{
            lsp::{Location, Lookup},
            navigation::{Peek, Request},
        };
        let dir = tempfile::tempdir()?;
        std::fs::create_dir_all(dir.path().join("src/client"))?;
        let file = dir.path().join("src/client/index.ts");
        std::fs::write(&file, "call();\n".repeat(60))?;
        let items = (0..60)
            .map(|line| Location {
                path: file.clone(),
                line,
                column: 0,
                end: Some((line, 4)),
            })
            .collect();
        let mut p = Peek::new(
            Request::Lookup(Lookup::References),
            1,
            items,
            dir.path().to_owned(),
        );
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let rect = shared_bounds(Rect::new(0, 0, 80, 24), Default::default());
        let keys = crate::config::Keymap::default();
        for selected in [0, 1, 30, 59] {
            p.select(selected);
            let frame = terminal.draw(|f| peek(f, rect, &p, &keys, "Current · Worktree"))?;
            let text: String = frame.buffer.content.iter().map(Cell::symbol).collect();
            assert!(
                text.contains(" src/client/index.ts  60"),
                "heading at {selected}"
            );
            assert!(
                text.contains(&format!("{}:1", selected + 1)),
                "selection at {selected}"
            );
            assert!(text.contains(&format!("src/client/index.ts:{}", selected + 1)));
        }

        // A megabyte-long line yields spans about the row's width, the symbol kept.
        let line = format!("{}target{}", "x".repeat(1 << 20), "y".repeat(1 << 20));
        let start = 1 << 20;
        let spans = reference_spans(&line, start..start + 6, 60);
        assert_eq!(spans[2].content, "target");
        assert_eq!(spans[0].content, "…");
        let chars: usize = spans.iter().map(|s| s.content.chars().count()).sum();
        assert!(chars <= 3 * 60, "{chars}");

        // Budgets are terminal cells: wide characters and tabs count fully.
        let line = format!("{}\t{}x{}", "界".repeat(9), "界".repeat(3), "y".repeat(40));
        let at = line.find('x').unwrap();
        let spans = reference_spans(&line, at..at + 1, 17);
        assert_eq!(spans[2].content, "x");
        let cells: usize = spans.iter().map(|s| text::str_width(&s.content)).sum();
        assert!(cells <= 17, "{cells}");
        Ok(())
    }

    #[test]
    fn long_path_wraps_without_losing_spaces_or_wide_characters() {
        let path = "src/  目录/a long name.rs";
        let rows: Vec<_> = path_rows(path, 7).collect();
        assert_eq!(rows.concat(), path);
        for row in rows {
            assert!(text::str_width(row) <= 7);
        }
    }

    #[test]
    fn current_line_preserves_diff_colors_unless_whole_line_is_requested() {
        let base = Style::new()
            .fg(palette().removed)
            .bg(Color::Rgb(52, 28, 38));
        for active in [false, true] {
            let style = highlight_line(base, CurrentLine::default(), active);
            assert!(style.add_modifier.contains(Modifier::UNDERLINED));
            assert_eq!((style.fg, style.bg), (base.fg, base.bg));
        }
        let parse = |text| crate::theme::Theme::parse(text).unwrap().current_line;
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
            .draw(|f| code(f, f.area(), line, 0, cursor, Paint::default()))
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
    fn unparsed_code_keeps_diff_colors_on_markers_only() {
        let review = Review::new(crate::git::Comparison {
            old: Some("-old".into()),
            new: Some("+new".into()),
            patch: "@@ -1 +1 @@\n--old\n++new\n".into(),
        });
        let mut terminal = Terminal::new(TestBackend::new(5, 1)).unwrap();
        for (n, marker) in [(1, palette().removed), (2, palette().added)] {
            let line = review.patch.line(n);
            let frame = terminal
                .draw(|f| {
                    let area = f.area();
                    f.buffer_mut()
                        .set_style(area, row_style(&review, Focus::Diff, Some(n), line, false));
                    code(
                        f,
                        area,
                        line,
                        0,
                        None,
                        Paint {
                            prefix: 1,
                            ..Paint::default()
                        },
                    );
                })
                .unwrap();
            assert_eq!(frame.buffer[(0, 0)].fg, marker);
            assert!(
                frame.buffer.content[1..]
                    .iter()
                    .all(|cell| cell.fg == palette().text)
            );
        }
    }

    #[test]
    fn occurrences_are_boxed_over_the_line_and_changed_text_styles() {
        use crate::term::{DOUBLE_UNDERLINE, OVERLINE};
        let hit = |start, end, write| Range {
            start: (7, start),
            end: (7, end),
            write,
        };
        // In the unified diff: `+` then source line 7, `count = count;`.
        let ranges = [hit(0, 5, true), hit(8, 13, false)];
        let mut terminal = Terminal::new(TestBackend::new(16, 1)).unwrap();
        let frame = terminal
            .draw(|f| {
                let area = f.area();
                // The cursor line's own underline, as `highlight_line` sets it.
                let line = Style::new().underlined().underline_color(palette().accent);
                f.buffer_mut().set_style(area, line);
                let paint = Paint {
                    prefix: 1,
                    spans: &[8..10, 10..13],
                    span_bg: Some(palette().inserted_text),
                    ranges: &ranges,
                    row: 7,
                    current: Some(ranges[1]),
                    ..Paint::default()
                };
                code(f, area, "+count = count;", 0, None, paint);
            })
            .unwrap();
        let cell = |x: u16| &frame.buffer[(x, 0)];
        let boxed = OVERLINE | Modifier::UNDERLINED | Modifier::BOLD;
        // The prefix and the text between occurrences keep the line's underline only.
        for x in [0, 6, 7, 8, 14] {
            assert!(!cell(x).modifier.contains(OVERLINE), "{x}");
            assert_eq!(cell(x).underline_color, palette().accent, "{x}");
        }
        // The write: ordinary fill, white box, double line below.
        for x in 1..6 {
            let c = cell(x);
            assert_eq!(
                (c.bg, c.fg, c.underline_color),
                (
                    active_theme().symbol_highlight.background,
                    active_theme().symbol_highlight.border,
                    active_theme().symbol_highlight.border
                )
            );
            assert!(c.modifier.contains(boxed | DOUBLE_UNDERLINE), "{x}");
        }
        // The read under the cursor, on changed text: the stronger fill wins.
        for x in 9..14 {
            let c = cell(x);
            assert_eq!(
                (c.bg, c.fg, c.underline_color),
                (
                    active_theme().symbol_highlight.current_background,
                    active_theme().symbol_highlight.border,
                    active_theme().symbol_highlight.border
                )
            );
            assert!(c.modifier.contains(boxed) && !c.modifier.contains(DOUBLE_UNDERLINE));
        }
    }

    #[test]
    fn unboxed_occurrences_keep_fills_and_underline_only_writes() {
        let occurrences = SymbolHighlight {
            background: Color::Blue,
            boxed: false,
            ..active_theme().symbol_highlight
        };
        let read = occurrences.style(false, false);
        assert_eq!(read.bg, Some(Color::Blue));
        assert!(!read.add_modifier.intersects(
            crate::term::OVERLINE | crate::term::DOUBLE_UNDERLINE | Modifier::UNDERLINED
        ));
        let write = occurrences.style(true, true);
        assert_eq!(
            write.bg,
            Some(active_theme().symbol_highlight.current_background)
        );
        assert!(
            write
                .add_modifier
                .contains(crate::term::DOUBLE_UNDERLINE | Modifier::UNDERLINED)
        );
        assert!(!write.add_modifier.contains(crate::term::OVERLINE));
    }

    /// WCAG contrast ratio of two opaque colors.
    fn contrast(a: Color, b: Color) -> f64 {
        let luminance = |color| {
            let Color::Rgb(r, g, b) = color else {
                panic!("{color:?} is not RGB")
            };
            let channel = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
        };
        let (a, b) = (luminance(a), luminance(b));
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }

    #[test]
    fn occurrence_boxes_and_the_current_fill_stand_out_on_every_background() {
        let lines = [
            palette().background,
            palette().inserted_line,
            palette().removed_line,
        ];
        let all = [
            lines.as_slice(),
            &[
                palette().inserted_text,
                palette().removed_text,
                active_theme().symbol_highlight.background,
                active_theme().symbol_highlight.current_background,
            ],
        ]
        .concat();
        for bg in all {
            assert!(
                contrast(active_theme().symbol_highlight.border, bg) >= 3.0,
                "border on {bg:?}"
            );
        }
        for bg in lines {
            assert!(
                contrast(active_theme().symbol_highlight.current_background, bg) >= 3.0,
                "current fill on {bg:?}"
            );
            assert!(
                contrast(active_theme().symbol_highlight.mark, bg) >= 3.0,
                "ruler mark on {bg:?}"
            );
        }
    }

    #[test]
    fn inline_highlighting_ignores_patch_prefix_and_fills_clipped_tabs() {
        let mut terminal = Terminal::new(TestBackend::new(6, 1)).unwrap();
        for (scroll, expected) in [(0, [2, 3, 4, 5]), (3, [0, 1, 2, 4])] {
            let frame = terminal
                .draw(|f| {
                    let paint = Paint {
                        prefix: 1,
                        spans: &[1..2, 3..4],
                        span_bg: Some(palette().added),
                        ..Paint::default()
                    };
                    code(f, f.area(), "+a\tbcd", scroll, None, paint);
                })
                .unwrap();
            let highlighted: Vec<_> = (0..6)
                .filter(|&x| frame.buffer[(x, 0)].bg == palette().added)
                .collect();
            assert_eq!(highlighted, expected);
        }
    }

    #[test]
    fn caret_shows_on_empty_lines_and_past_the_end() {
        assert_eq!(render("", Some(0))[0].1, Some(palette().accent));
        let cells = render("ab", Some(2));
        assert_eq!(cells[2].1, Some(palette().accent));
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
        assert_eq!(render("e\u{301}x", Some(1))[0].1, Some(palette().accent));
    }

    #[test]
    fn hidden_characters_are_marked() {
        let warning = hidden_style().bg;
        // A direction control takes a cell of its own, never the terminal's.
        let cells = render("a\u{202e}b", None);
        assert_eq!(cells[1], (text::REPLACEMENT.to_string(), warning));
        assert_eq!(cells[2].0, "b");
        // A zero-width char marks the glyph before it, else the one after.
        for (line, x) in [("a\u{200b}b", 0), ("a\u{200d}b", 0), ("\u{200b}b", 0)] {
            let cells = render(line, None);
            assert_eq!(cells[x].1, warning, "{line:?}");
            assert_ne!(cells[x + 1].1, warning, "{line:?}");
        }
        for line in ["e\u{301}x", "👨\u{200d}👩\u{200d}👧"] {
            assert_ne!(render(line, None)[0].1, warning, "{line:?}");
        }
        // Every one is marked, also with several on a line.
        let cells = render("\u{200b}a\u{200b}\u{202e}\u{200b}b", None);
        assert_eq!([0, 1, 2].map(|x| cells[x].1), [warning; 3]);
        let cells = render("\u{200b}ab\u{202e}\u{200b}c", None);
        assert_eq!(
            [0, 1, 2, 3].map(|x| cells[x].1 == warning),
            [true, false, true, true]
        );
        // The caret wins the cell they share.
        let caret = caret_style().bg;
        for (line, cursor) in [
            ("a\u{200b}b", 0),
            ("a\u{200b}b", 1),
            ("\u{200b}a", 0),
            ("\u{200b}a", 1),
        ] {
            assert_eq!(render(line, Some(cursor))[0].1, caret, "{line:?} {cursor}");
        }
    }

    #[test]
    fn a_byte_order_mark_is_marked_except_at_the_start_of_a_file() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("f"), "\u{feff}first\nnext\n\u{feff}third\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.focus = Focus::Files;
        let mut terminal = Terminal::new(TestBackend::new(120, 30))?;
        let frame = terminal.draw(|f| draw(f, &app))?;
        let marked = |word: &str| {
            let rows: Vec<_> = frame
                .buffer
                .content
                .chunks(120)
                .filter(|row| {
                    row.iter()
                        .map(|c| c.symbol())
                        .collect::<String>()
                        .contains(word)
                })
                .collect();
            assert!(rows.len() > 1, "{word}: both the source and the diff");
            let marks = |row: &[ratatui::buffer::Cell]| {
                row.iter()
                    .filter(|c| Some(c.bg) == hidden_style().bg)
                    .count()
            };
            rows.iter().map(|row| marks(row)).collect::<Vec<_>>()
        };
        assert_eq!(marked("first"), [0, 0]);
        // In the diff, the sign before it carries the mark.
        assert_eq!(marked("third"), [1, 1]);
        Ok(())
    }

    #[test]
    fn caret_without_a_base_cell_survives_the_following_glyph() {
        for (line, cursor, x) in [("\u{feff}a", 0, 0), ("\t\u{200b}a", 1, 4)] {
            let cells = render(line, Some(cursor));
            assert_eq!(cells[x].0, "a");
            assert_eq!(cells[x].1, Some(palette().accent));
        }
    }

    #[test]
    fn field_scrolls_to_fit_the_whole_caret_cluster() {
        let mut terminal = Terminal::new(TestBackend::new(4, 1)).unwrap();
        for glyph in ["中", "❤️"] {
            let input = Input {
                text: format!("abc{glyph}d"),
                cursor: 3,
            };
            let frame = terminal.draw(|f| field(f, f.area(), &input)).unwrap();
            assert_eq!(frame.buffer[(2, 0)].symbol(), glyph);
            assert_eq!(frame.buffer[(2, 0)].bg, palette().accent);
        }
    }

    #[test]
    fn zero_width_runs_are_bounded_and_never_hide_the_caret() {
        let cells = render(&format!("a{}b", "\u{200b}".repeat(1000)), None);
        assert!(cells[0].0.len() < MAX_SYMBOL + 4);
        assert_eq!(cells[1].0, "b");
        // A byte-order mark has no cell of its own.
        let caret = caret_style().bg;
        assert_eq!(render("\u{feff}ab", Some(0))[0].1, caret);
        assert_eq!(render("\u{feff}", Some(0))[0].1, caret);
        assert_ne!(render("\u{feff}ab", Some(2))[0].1, caret);
    }

    #[test]
    fn previous_side_comments_on_a_renamed_file_mark_the_gutter() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("old"), "1\n2\n3\n4\n5\n6\n")?;
        repo.run(&["add", "old"])?;
        let tree = repo.run(&["write-tree"])?.trim().to_owned();
        repo.run(&["mv", "old", "new"])?;
        let renamed = repo.run(&["write-tree"])?.trim().to_owned();
        let mode = Mode::Between(tree, renamed);
        let mut app = App::new(repo, mode, true, Some(false), Default::default())?;
        for (pane, dots) in [(Focus::Old, 1), (Focus::New, 2)] {
            app.focus = pane;
            app.key(crossterm::event::KeyCode::Char('a').into())?;
            app.paste("note");
            app.key(crossterm::event::KeyCode::Enter.into())?;
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24))?;
            let text = screen(&terminal.draw(|f| draw(f, &app))?);
            assert_eq!(text.matches('●').count(), dots);
        }
        Ok(())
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
        let frame = terminal
            .draw(|f| {
                EditorRows::new(&input, f.area().width).draw(f, f.area());
            })
            .unwrap();
        assert_eq!(frame.buffer[(0, 1)].bg, palette().accent);
        assert_eq!(frame.buffer[(2, 0)].bg, Color::Reset);
    }

    #[test]
    fn editor_shows_the_caret_on_a_newline_after_a_full_row() {
        let mut terminal = Terminal::new(TestBackend::new(4, 3)).unwrap();
        let mut input = Input {
            text: "ab中\nnext".into(),
            cursor: "ab中".len(),
        };
        let frame = terminal
            .draw(|f| {
                EditorRows::new(&input, 4).draw(f, f.area());
            })
            .unwrap();
        assert_eq!(frame.buffer[(0, 1)].bg, palette().accent);
        assert_eq!(frame.buffer[(0, 2)].symbol(), "n");
        input.cursor += 1;
        let rows = EditorRows::new(&input, 4);
        assert_eq!(rows.caret, (0, 1));
        assert_eq!(rows.rows, ["ab中", "next"]);
    }

    #[test]
    fn editor_keeps_marks_with_their_base_and_skips_control_chars() {
        let layout = |text: &str, cursor| {
            let editor = EditorRows::new(
                &Input {
                    text: text.into(),
                    cursor,
                },
                2,
            );
            (editor.rows, editor.caret)
        };
        // A caret on a mark after a full row stays on its base's cell.
        assert_eq!(layout("ab\u{301}", 2), (vec!["ab\u{301}".into()], (1, 0)));
        // The caret after the text keeps its blank cell.
        assert_eq!(layout("a\x1bb", 3), (vec!["ab".into(), " ".into()], (0, 1)));
        let mut terminal = Terminal::new(TestBackend::new(2, 1)).unwrap();
        let input = Input {
            text: "ab\u{301}".into(),
            cursor: 2,
        };
        let frame = terminal
            .draw(|f| {
                EditorRows::new(&input, f.area().width).draw(f, f.area());
            })
            .unwrap();
        assert_eq!(frame.buffer[(1, 0)].bg, palette().accent);
    }

    #[test]
    fn code_draws_emoji_sequences_as_one_wide_symbol() {
        let mut terminal = Terminal::new(TestBackend::new(4, 1)).unwrap();
        let frame = terminal
            .draw(|f| code(f, f.area(), "❤\u{fe0f}a", 0, Some(1), Paint::default()))
            .unwrap();
        assert_eq!(frame.buffer[(0, 0)].symbol(), "❤\u{fe0f}");
        assert_eq!(frame.buffer[(0, 0)].bg, palette().accent);
        assert_eq!(frame.buffer[(2, 0)].symbol(), "a");
    }

    fn red(color: Color) -> bool {
        matches!(color, Color::Rgb(r, g, _) if r > g)
    }

    fn green(color: Color) -> bool {
        matches!(color, Color::Rgb(r, g, _) if g > r)
    }

    #[test]
    fn ribbons_follow_wrapped_sources_and_give_space_back_on_narrow_splits() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let file = dir.path().join("test.txt");
        std::fs::write(&file, format!("head\n{}\ntail\n", "x".repeat(150)))?;
        repo.run(&["add", "test.txt"])?;
        std::fs::write(file, "head\ny\ntail\n")?;
        for (width, enabled) in [(53, true), (52, true), (53, false)] {
            let config = crate::config::Config::parse(if enabled {
                "[view]\nshow_files=false"
            } else {
                "[view]\nshow_files=false\nshow_connectors=false"
            })?;
            let mut app = App::new(repo.clone(), Mode::Working, false, Some(false), config)?;
            let mut terminal = Terminal::new(TestBackend::new(width, 16))?;
            let frame = terminal.draw(|f| draw(f, &app))?;
            let area = review_areas(&app, body(&app, width, 16))[2];
            let y = area.y + 2;
            let buffer = frame.buffer;
            if enabled && width == 53 {
                // The old line wraps to eight rows. The new line occupies just one.
                assert!(red(buffer[(24, y + 7)].fg));
                assert!(green(buffer[(28, y)].fg));
                assert_eq!(buffer[(28, y + 3)].symbol(), " ");
                assert_eq!(buffer[(24, y + 8)].symbol(), " ");
                assert_eq!(buffer[(33, y + 1)].symbol(), "t");
                app.review.docs[0].set(1, 149);
                app.review.sync(0);
                let mut small = Terminal::new(TestBackend::new(width, 11))?;
                let clipped = small.draw(|f| draw(f, &app))?;
                let top = review_areas(&app, body(&app, width, 11))[2].y;
                assert_eq!(clipped.buffer[(24, top)].symbol(), " ");
                assert!(red(clipped.buffer[(24, top + 1)].fg));
            } else {
                assert_eq!(buffer[(width.div_ceil(2), area.y)].symbol(), "╭");
            }
        }
        Ok(())
    }

    #[test]
    fn leading_insertion_and_shifted_replacement_share_a_connector_cell() -> anyhow::Result<()> {
        let review = Review::new(crate::git::Comparison {
            old: Some("load(1)\n".into()),
            new: Some("trace()\nload(2)\n".into()),
            patch: "@@ -1 +1,2 @@\n-load(1)\n+trace()\n+load(2)\n".into(),
        });
        let rows = review.docs.each_ref().map(|d| d.screen_rows(20, 2, 0).0);
        let mut terminal = Terminal::new(TestBackend::new(connectors::WIDTH, 2))?;
        let frame = terminal.draw(|f| {
            Gutter::default().draw(f, f.area(), &review, [&rows[0], &rows[1]], false);
        })?;
        let joint = &frame.buffer[(1, 0)];
        assert_eq!(joint.symbol(), "▀");
        let (Color::Rgb(r1, g1, _), Color::Rgb(r2, g2, _)) = (joint.fg, joint.bg) else {
            panic!("expected blended RGB colors");
        };
        assert!(g1 > g2 && r1 < r2, "the insertion tints the top half green");
        assert_ne!(joint.bg, palette().removed_text);
        Ok(())
    }

    #[test]
    fn adjacent_deletion_replacement_and_insertion_stay_distinct() -> anyhow::Result<()> {
        let review = Review::new(crate::git::Comparison {
            old: Some("a\nb\nc\nd\ne\nf\ng\n".into()),
            new: Some("d\nE\nf\nx\ny\ng\n".into()),
            patch: "@@ -1,7 +1,6 @@\n-a\n-b\n-c\n d\n-e\n+E\n f\n+x\n+y\n g\n".into(),
        });
        let rows = review.docs.each_ref().map(|d| d.screen_rows(20, 7, 0).0);
        let mut terminal = Terminal::new(TestBackend::new(connectors::WIDTH, 7))?;
        let frame = terminal.draw(|f| {
            Gutter::default().draw(f, f.area(), &review, [&rows[0], &rows[1]], false);
        })?;
        let left = |y| &frame.buffer[(0, y)];
        let right = |y| &frame.buffer[(connectors::WIDTH - 1, y)];
        assert_eq!(left(1).fg, palette().removed_text);
        // Context still separates the bands at each end of the slope.
        assert!(matches!(left(3).symbol(), " " | "▄"));
        assert!(green(right(1).fg));
        assert!(matches!(right(2).symbol(), " " | "▀"));
        assert_eq!(right(4).fg, palette().inserted_text);
        Ok(())
    }

    #[test]
    fn overview_combines_cursor_symbols_and_compressed_changes() -> anyhow::Result<()> {
        let review = Review::new(crate::git::Comparison {
            old: Some("a\nb\nc\nd\ne\nf\ng\nh\ni\n".into()),
            new: Some("A\nb\nC\nD\nE\nF\nG\nh\nI\n".into()),
            patch:
                "@@ -1,9 +1,9 @@\n-a\n+A\n b\n-c\n-d\n-e\n-f\n-g\n+C\n+D\n+E\n+F\n+G\n h\n-i\n+I\n"
                    .into(),
        });
        let mut terminal = Terminal::new(TestBackend::new(8, 5))?;
        let hit = |row| Range {
            start: (row, 0),
            end: (row, 1),
            write: false,
        };
        let frame = terminal.draw(|f| {
            for s in 0..2 {
                let area = Rect::new(s as u16 * 2, 0, 1, 5);
                change_marks(f, area, &review, s);
                minimap(f, area, &review.docs[s], &[hit(4)], s == 1);
            }
            let symbol = Rect::new(4, 0, 1, 5);
            let both = Rect::new(6, 0, 1, 5);
            change_marks(f, both, &review, 1);
            for area in [symbol, both] {
                minimap(f, area, &review.docs[1], &[hit(0)], true);
            }
        })?;
        let cell = |x, y| &frame.buffer[(x, y)];
        assert_eq!(cell(1, 0).symbol(), "◀");
        assert_eq!(cell(1, 0).bg, palette().removed);
        assert_eq!(cell(3, 0).symbol(), "◀");
        assert_eq!(cell(3, 0).bg, palette().added);
        assert_eq!(cell(3, 2).symbol(), "▌");
        assert_eq!(cell(3, 2).fg, active_theme().symbol_highlight.mark);
        assert_eq!(cell(3, 2).bg, palette().added);
        for y in [1, 3, 4] {
            assert_eq!(cell(3, y).fg, palette().added);
        }

        assert_eq!(cell(5, 0).symbol(), "◀");
        assert_eq!(cell(5, 0).bg, active_theme().symbol_highlight.mark);
        assert_eq!(cell(7, 0).symbol(), "◀");
        assert_eq!(cell(7, 0).fg, active_theme().symbol_highlight.mark);
        assert_eq!(cell(7, 0).bg, palette().added);
        Ok(())
    }

    #[test]
    fn hunk_notices_only_change_the_footer() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let path = repo.root.join("test.txt");
        let lines = "first\n1\n2\n3\n4\n5\n6\n7\n8\nlast\n";
        std::fs::write(&path, lines)?;
        repo.run(&["add", "test.txt"])?;
        std::fs::write(path, lines.to_uppercase())?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let mut render = |app: &App| -> anyhow::Result<_> {
            let frame = terminal.draw(|f| draw(f, app))?;
            let mut rows = frame.buffer.content.chunks_exact(80);
            let footer: String = rows.next_back().unwrap().iter().map(Cell::symbol).collect();
            Ok((rows.flatten().cloned().collect::<Vec<_>>(), footer))
        };
        let key = |c| crossterm::event::KeyCode::Char(c).into();
        let (first, footer) = render(&app)?;
        assert!(footer.contains("Hunk 1 of 2"));
        app.key(key('['))?;
        let (same, footer) = render(&app)?;
        assert!(first == same);
        assert!(footer.contains("First hunk") && footer.contains("Hunk 1 of 2"));
        app.key(key(']'))?;
        app.key(key('D'))?;
        let (last, footer) = render(&app)?;
        assert!(footer.contains("Hunk 2 of 2"));
        app.key(key(']'))?;
        let (same, footer) = render(&app)?;
        assert!(last == same);
        assert!(footer.contains("Last hunk") && footer.contains("Hunk 2 of 2"));
        Ok(())
    }

    #[test]
    fn untracked_files_follow_a_heading_below_tracked_changes() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        for name in ["a", "z"] {
            std::fs::write(dir.path().join(name), "one\n")?;
        }
        repo.run(&["add", "z"])?;
        std::fs::write(dir.path().join("z"), "two\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let mut terminal = Terminal::new(TestBackend::new(120, 24))?;
        let mut list = |app: &App| -> anyhow::Result<Vec<String>> {
            let frame = terminal.draw(|f| draw(f, app))?;
            let [_, body, _] = page_areas(app, frame.area);
            let [list, ..] = review_areas(app, body);
            Ok((list.y + 1..list.bottom() - 1)
                .map(|y| {
                    (list.x + 1..list.right() - 1)
                        .map(|x| frame.buffer[(x, y)].symbol())
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .filter(|row| !row.is_empty())
                .collect())
        };
        let rows = list(&app)?;
        assert_eq!(rows.len(), 3, "{rows:?}");
        assert_eq!(rows[0].trim(), "M z");
        assert!(rows[1].starts_with(" Untracked · 1 ─"), "{rows:?}");
        assert_eq!(rows[2].trim(), "? a");
        // Moving down skips the heading: the next file is the untracked one.
        app.key(crossterm::event::KeyCode::Char('j').into())?;
        assert_eq!(app.files[app.index].path, "a");
        Ok(())
    }

    #[test]
    fn picker_stays_anchored_when_filtering_and_ignores_peek_size() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.popup = crate::config::PopupSize {
            width: 80,
            height: 80,
        };
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let mut render = |app: &App| -> anyhow::Result<_> {
            let frame = terminal.draw(|f| draw(f, app))?;
            let border = (0..24)
                .filter(|&y| matches!(frame.buffer[(3, y)].symbol(), "╭" | "╰"))
                .collect::<Vec<_>>();
            let text: String = frame.buffer.content.iter().map(Cell::symbol).collect();
            Ok((border, text))
        };
        let mut branches: Vec<_> = (0..30).map(|i| format!("refs/heads/branch-{i}")).collect();
        branches.push("refs/heads/xyz".into());
        app.modal = Some(Modal::Pick(crate::app::Picker::branches(
            branches,
            crate::app::BranchFilter::Both,
        )));
        let (original, _) = render(&app)?;
        assert_eq!(original, [3, 20]);
        let key = |c| crossterm::event::KeyCode::Char(c).into();
        app.key(key('x'))?;
        let (filtered, text) = render(&app)?;
        assert_eq!(filtered, original);
        assert!(text.contains("xyz") && !text.contains("branch-0"));
        app.popup.width = 40;
        app.popup.height = 40;
        app.key(key('x'))?;
        let (empty, text) = render(&app)?;
        assert_eq!(empty, original);
        assert!(text.contains("No matches"));
        app.key(crossterm::event::KeyCode::Backspace.into())?;
        app.key(crossterm::event::KeyCode::Backspace.into())?;
        assert_eq!(render(&app)?.0, original);
        Ok(())
    }

    #[test]
    fn peek_bounds_scale_with_the_terminal() {
        let largest = crate::config::PopupSize {
            width: 80,
            height: 80,
        };
        for (w, h) in [(42, 11), (80, 24), (150, 60)] {
            let area = Rect::new(0, 0, w, h);
            let rect = shared_bounds(area, largest);
            assert_eq!((rect.width, rect.height), (w * 4 / 5, h * 4 / 5));
            assert_eq!(
                (rect.x, rect.y),
                ((w - rect.width) / 2, (h - rect.height) / 2)
            );
        }
    }

    #[test]
    fn picker_list_shows_its_scroll_position() -> anyhow::Result<()> {
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let items = (0..40)
            .map(|i| {
                (
                    format!("item-{i}"),
                    crate::app::Choice::Branch(format!("{i}")),
                )
            })
            .collect();
        let mut p = crate::app::Picker::new("Symbols", items);
        let rect = centered(Rect::new(0, 0, 80, 24), 74, 18);
        let keys = crate::config::Keymap::default();
        let mut thumb = |p: &crate::app::Picker| -> anyhow::Result<_> {
            let frame = terminal.draw(|f| picker(f, p, &keys))?;
            Ok((rect.y..rect.bottom())
                .find(|&y| frame.buffer[(rect.right() - 1, y)].symbol() == "█"))
        };
        let top = thumb(&p)?;
        p.selected = 39;
        let bottom = thumb(&p)?;
        assert!(top.is_some() && bottom > top);
        Ok(())
    }

    #[test]
    fn peek_counts_distinct_files_and_scrolls_through_locations() -> anyhow::Result<()> {
        use crate::{
            lsp::{Location, Lookup},
            navigation::{Peek, Request},
        };
        let dir = tempfile::tempdir()?;
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let rect = shared_bounds(Rect::new(0, 0, 80, 24), Default::default());
        for lookup in [Lookup::Definition, Lookup::References] {
            let items = (0..30)
                .map(|line| Location {
                    path: dir.path().join(format!("{}.rs", line / 10)),
                    line,
                    column: 0,
                    end: None,
                })
                .collect();
            let mut p = Peek::new(Request::Lookup(lookup), 1, items, dir.path().to_owned());
            let keys = crate::config::Keymap::default();
            let mut capture = |p: &Peek| -> anyhow::Result<_> {
                let frame = terminal.draw(|f| peek(f, rect, p, &keys, "Current · Worktree"))?;
                let text: String = frame.buffer.content.iter().map(Cell::symbol).collect();
                let thumb = (rect.y..rect.bottom())
                    .find(|&y| frame.buffer[(rect.right() - 1, y)].symbol() == "█");
                Ok((text, thumb))
            };
            let (first, top) = capture(&p)?;
            assert!(first.contains("1/30 · 3 files") && first.contains("0.rs"));
            p.select(29);
            let (last, bottom) = capture(&p)?;
            assert!(last.contains("30/30 · 3 files") && last.contains("2.rs"));
            assert!(top.is_some() && bottom > top);
        }
        Ok(())
    }

    #[test]
    fn wrapped_indent_guides_keep_their_column_without_covering_code() -> anyhow::Result<()> {
        let mut doc = Document::new(Some("\t{\n\t\tfoo();\n\t}".into()));
        doc.set(1, 2);
        let brackets = crate::brackets::Brackets::scan("test.rs", &doc.text);
        let mut terminal = Terminal::new(TestBackend::new(9, 5))?;
        let frame = terminal.draw(|f| {
            let viewport = Viewport::new(&doc, f.area(), Some(&brackets), true, true);
            for (rows, rect) in viewport.lines() {
                viewport.draw_line(f, rect, rows, rows[0].line == 1, true, Paint::default());
            }
        })?;
        assert_eq!(frame.buffer[(7, 1)].symbol(), "│");
        assert_eq!(frame.buffer[(3, 2)].symbol(), " ");
        assert_eq!(frame.buffer[(7, 2)].symbol(), "f");
        assert_eq!(frame.buffer[(7, 2)].bg, palette().accent);
        Ok(())
    }

    #[test]
    fn guide_skips_the_caret_on_an_empty_line() -> anyhow::Result<()> {
        let mut doc = Document::new(Some("{\n\n\n}".into()));
        doc.set(1, 0);
        let brackets = crate::brackets::Brackets::scan("test.rs", &doc.text);
        let mut terminal = Terminal::new(TestBackend::new(9, 4))?;
        let frame = terminal.draw(|f| {
            let viewport = Viewport::new(&doc, f.area(), Some(&brackets), true, true);
            for (rows, rect) in viewport.lines() {
                viewport.draw_line(f, rect, rows, rows[0].line == 1, true, Paint::default());
            }
        })?;
        assert_eq!(frame.buffer[(3, 1)].symbol(), " ");
        assert_eq!(frame.buffer[(3, 1)].bg, palette().accent);
        assert_eq!(frame.buffer[(3, 2)].symbol(), "│");
        Ok(())
    }

    #[test]
    fn zero_width_caret_stays_on_the_tab_at_a_wrap() -> anyhow::Result<()> {
        let mut doc = Document::new(Some("\t\u{200b}abcd".into()));
        doc.set(0, 1);
        for height in [1, 2] {
            let mut terminal = Terminal::new(TestBackend::new(4, height))?;
            let frame = terminal.draw(|f| {
                let viewport = Viewport::new(&doc, f.area(), None, true, false);
                for (rows, rect) in viewport.lines() {
                    viewport.draw_line(f, rect, rows, true, true, Paint::default());
                }
            })?;
            assert_eq!(frame.buffer[(0, 0)].bg, palette().accent);
        }
        crate::navigation::move_cursor(&mut doc, Action::Down);
        assert_eq!((doc.row, doc.col), (0, 2));
        Ok(())
    }

    #[test]
    fn wrapped_code_keeps_clusters_and_search_highlights_across_rows() -> anyhow::Result<()> {
        let mut doc = Document::new(Some("abc界e\u{301}x\tend\nnext".into()));
        doc.set(0, 4);
        let mut terminal = Terminal::new(TestBackend::new(7, 5))?;
        let frame = terminal.draw(|f| {
            let viewport = Viewport::new(&doc, f.area(), None, true, true);
            for (rows, rect) in viewport.lines() {
                let current = rows[0].line == doc.row;
                let paint = Paint {
                    search: "c界",
                    ..Paint::default()
                };
                viewport.draw_line(f, rect, rows, current, true, paint);
            }
        })?;
        let cell = |x, y| &frame.buffer[(x, y)];
        assert_eq!(cell(1, 0).symbol(), "1");
        assert_eq!(cell(1, 1).symbol(), " ");
        assert_eq!(cell(5, 0).bg, palette().search_match);
        assert_eq!(cell(3, 1).symbol(), "界");
        assert_eq!(cell(3, 1).bg, palette().search_match);
        assert_eq!(cell(5, 1).symbol(), "e\u{301}");
        assert_eq!(cell(5, 1).bg, palette().accent);
        assert_eq!(cell(6, 1).symbol(), "x");
        assert_eq!(cell(3, 3).symbol(), "e");
        assert_eq!(cell(1, 4).symbol(), "2");
        assert_eq!(cell(3, 4).symbol(), "n");
        Ok(())
    }

    #[test]
    fn wrapped_patch_tracks_the_caret_and_preserves_source_offsets() -> anyhow::Result<()> {
        let mut doc = Document::new(Some("+abc𠀀efghijklmnop".into()));
        doc.set(0, 12);
        let mut terminal = Terminal::new(TestBackend::new(4, 3))?;
        let frame = terminal.draw(|f| {
            let viewport = Viewport::new(&doc, f.area(), None, true, false);
            for (rows, rect) in viewport.lines() {
                let paint = Paint {
                    prefix: 1,
                    spans: std::slice::from_ref(&(9..11)),
                    span_bg: Some(palette().inserted_text),
                    ranges: &[Range {
                        start: (0, 10),
                        end: (0, 12),
                        write: false,
                    }],
                    ..Paint::default()
                };
                viewport.draw_line(f, rect, rows, true, true, paint);
            }
        })?;
        let cell = |x, y| &frame.buffer[(x, y)];
        assert_eq!(cell(0, 0).symbol(), "g");
        assert_eq!(cell(0, 0).bg, palette().inserted_text);
        assert_eq!(cell(1, 0).bg, palette().inserted_text);
        assert_eq!(cell(3, 0).bg, active_theme().symbol_highlight.background);
        assert_eq!(cell(0, 1).bg, active_theme().symbol_highlight.background);
        assert_eq!(cell(1, 1).symbol(), "l");
        assert_eq!(cell(1, 1).bg, palette().accent);
        assert_eq!(cell(1, 2).symbol(), "p");
        Ok(())
    }

    #[test]
    fn half_page_moves_half_the_rendered_source_rows() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("test.txt"), "x\n".repeat(100))?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
        let frame = terminal.draw(|f| draw(f, &app))?;
        let cell = |x: u16, y: u16| frame.buffer[(x, y)].symbol();
        let (x, top) = (0..24)
            .flat_map(|y| (0..76).map(move |x| (x, y)))
            .find(|&(x, y)| cell(x, y) == "╭" && cell(x + 2, y) == "C" && cell(x + 3, y) == "u")
            .expect("current source pane");
        let bottom = (top + 1..24)
            .find(|&y| cell(x, y) == "╰")
            .expect("pane bottom");
        let rows = (bottom - top - 1) as usize;
        let doc = &mut app.review.docs[1];
        doc.set(0, 0);
        crate::navigation::move_cursor(doc, Action::HalfPageDown);
        assert_eq!(doc.row, rows / 2);
        crate::navigation::move_cursor(doc, Action::HalfPageUp);
        assert_eq!(doc.row, 0);
        Ok(())
    }

    #[test]
    fn resizing_changes_only_the_focused_pane() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("test.txt"), "x\n")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let (width, height) = (120, 40);
        let body = body(&app, width, height);
        let sizes = |a: &App| {
            let [list, _, sources, patch] = review_areas(a, body);
            (list.width, a.split, sources.height, patch.height)
        };
        let start = sizes(&app);
        let (files, split, sources, diff) = start;

        app.focus = Focus::Files;
        app.resize_pane(Action::GrowPane, width, height);
        assert_eq!(sizes(&app), (files + 4, split, sources, diff));
        app.resize_pane(Action::ShrinkPane, width, height);
        app.resize_pane(Action::ShrinkPane, width, height);
        assert_eq!(sizes(&app), (files - 4, split, sources, diff));
        for _ in 0..30 {
            app.resize_pane(Action::ShrinkPane, width, height);
        }
        assert_eq!(sizes(&app).0, FILES_MIN);
        app.resize_pane(Action::ResetPanes, width, height);
        assert_eq!(sizes(&app), start);

        app.focus = Focus::Old;
        app.resize_pane(Action::GrowPane, width, height);
        assert_eq!(sizes(&app), (files, split + 5, sources, diff));
        app.focus = Focus::New;
        app.resize_pane(Action::GrowPane, width, height);
        app.resize_pane(Action::GrowPane, width, height);
        assert_eq!(sizes(&app), (files, split - 5, sources, diff));
        app.resize_pane(Action::ResetPanes, width, height);
        assert_eq!(sizes(&app), start);

        app.focus = Focus::Diff;
        app.resize_pane(Action::GrowPane, width, height);
        assert_eq!(sizes(&app), (files, split, sources - 2, diff + 2));
        for _ in 0..30 {
            app.resize_pane(Action::GrowPane, width, height);
        }
        assert_eq!(sizes(&app).3, diff_max(body.height));
        assert!(sizes(&app).2 >= 5, "sources keep borders and three lines");
        for _ in 0..30 {
            app.resize_pane(Action::ShrinkPane, width, height);
        }
        assert_eq!(
            sizes(&app),
            (files, split, sources + diff - DIFF_MIN, DIFF_MIN)
        );
        app.resize_pane(Action::ResetPanes, width, height);
        assert_eq!(sizes(&app), start);
        Ok(())
    }

    #[test]
    fn comment_previews_use_only_free_cells_and_keep_saved_excerpts() -> anyhow::Result<()> {
        use crossterm::event::KeyCode::{Char, Down, Enter, Esc, PageDown, PageUp};
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        let path = dir.path().join("wide.txt");
        std::fs::write(&path, "first\n中中中中中中中中中中中中中中中中end\nlast\n")?;
        let mut app = App::new(repo, Mode::Working, false, Some(false), Default::default())?;
        for key in [Enter, Char('v'), Down, Char('a')] {
            app.key(key.into())?;
        }
        let mut terminal = Terminal::new(TestBackend::new(110, 24))?;
        let editor = screen(&terminal.draw(|f| draw(f, &app))?);
        assert!(
            editor.contains("1 │ first") && editor.contains("2 │ 中"),
            "{editor}"
        );
        app.paste("check 中\nline two\nline three\nline four\nline five\nline six\nlast note line");
        app.key(Enter.into())?;
        let pane_screen = |width| -> anyhow::Result<String> {
            let mut term = Terminal::new(TestBackend::new(width, 8))?;
            Ok(screen(&term.draw(|f| {
                pane(f, &app, f.area(), Focus::New, "Current");
            })?))
        };
        let wide = pane_screen(37)?;
        assert!(
            // The test buffer includes the trailing cell of the two-cell glyph.
            wide.contains("end  ✎ check 中 …") && wide.matches('✎').count() == 1,
            "{wide}"
        );
        let narrow = pane_screen(43)?;
        assert!(narrow.contains("end") && !narrow.contains('✎'), "{narrow}");
        assert!(hints(&app, 42).contains("Enter read · ✎ check 中…"));
        let sidebar = screen(&terminal.draw(|f| files(f, &app, f.area()))?);
        assert!(
            sidebar
                .lines()
                .any(|row| row.contains("wide.txt") && row.contains("✎1")),
            "{sidebar}"
        );
        app.key(Enter.into())?;
        let mut tiny = Terminal::new(TestBackend::new(42, 11))?;
        let first = screen(&tiny.draw(|f| draw(f, &app))?);
        assert!(
            first.contains("1/1") && first.contains("line two"),
            "{first}"
        );
        for _ in 0..4 {
            app.key(PageDown.into())?;
            tiny.draw(|f| draw(f, &app))?;
        }
        assert!(screen(&tiny.draw(|f| draw(f, &app))?).contains("last note line"));
        app.key(PageUp.into())?;
        assert!(!screen(&tiny.draw(|f| draw(f, &app))?).contains("last note line"));
        app.key(Esc.into())?;
        std::fs::write(&path, "changed\nnew\n")?;
        app.key(Char('r').into())?;
        app.key(Char('C').into())?;
        assert!(screen(&terminal.draw(|f| draw(f, &app))?).contains("Uncopied"));
        app.key(Char('e').into())?;
        let saved = screen(&terminal.draw(|f| draw(f, &app))?);
        assert!(
            saved.contains("1 │ first") && saved.contains("2 │ 中"),
            "{saved}"
        );
        Ok(())
    }

    #[test]
    fn inline_and_footer_previews_follow_the_selected_comment() -> anyhow::Result<()> {
        use crossterm::event::KeyCode::{Char, Enter, Esc, Up};
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("code"), "example\n")?;
        let mut app = App::new(repo, Mode::Working, false, Some(false), Default::default())?;
        app.key(Enter.into())?;
        for note in ["first", "second"] {
            app.key(Char('a').into())?;
            app.paste(note);
            app.key(Enter.into())?;
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 18))?;
        for note in ["second", "first"] {
            app.key(Enter.into())?;
            if note == "first" {
                app.key(Up.into())?;
            }
            app.key(Esc.into())?;
            let frame = screen(&terminal.draw(|f| draw(f, &app))?);
            assert!(frame.contains(&format!("example  ✎2 {note}")), "{frame}");
            assert!(
                frame.contains(&format!("Enter read · ✎2 {note}")),
                "{frame}"
            );
        }
        Ok(())
    }

    #[test]
    fn diff_editor_quotes_both_sides_and_enter_still_opens_source() -> anyhow::Result<()> {
        use crossterm::event::KeyCode::{Char, Enter};
        let dir = tempfile::tempdir()?;
        let repo = Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        let path = dir.path().join("patch.txt");
        std::fs::write(&path, "old\n")?;
        repo.run(&["add", "patch.txt"])?;
        std::fs::write(&path, "new\n")?;
        let config =
            crate::config::Config::parse("[keys]\nnext_comment = 'J'\nprev_comment = 'K'")?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), config)?;
        app.key(Enter.into())?;
        app.focus = Focus::Diff;
        let row = app.review.rows.iter().position(|r| r.change).unwrap();
        app.review.goto_patch(row, 0);
        for key in [Char('v'), Char('j'), Char('a')] {
            app.key(key.into())?;
        }
        let mut terminal = Terminal::new(TestBackend::new(100, 22))?;
        let editor = screen(&terminal.draw(|f| draw(f, &app))?);
        assert!(
            editor.contains("1 │ -old") && editor.contains("1 │ +new"),
            "{editor}"
        );
        app.paste("patch note");
        app.key(Enter.into())?;
        for jump in ['J', 'K'] {
            app.key(Enter.into())?;
            assert!(app.modal.is_none() && matches!(app.focus, Focus::Old | Focus::New));
            app.key(Char(jump).into())?;
            assert_eq!(app.focus, Focus::Diff);
            assert_eq!(app.review.patch.row, row);
        }
        Ok(())
    }

    #[test]
    fn comments_list_draws_at_every_small_terminal_size() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().to_owned());
        repo.run(&["init", "-q"])?;
        let mut app = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        app.comments.items.push(crate::app::comments::Comment {
            mode: Mode::Working,
            file: "a.rs".into(),
            side: Focus::New,
            start: 0,
            end: 1,
            location: "a.rs:1-2 Current".into(),
            code: "\tcode\nmore".into(),
            numbers: vec![Some(0), Some(1)],
            text: "wrapped words ".repeat(30),
            outdated: false,
        });
        app.modal = Some(Modal::Comments(crate::app::comments::Panel::List(0)));
        // Sweeping up from one cell covers the narrowest size the app draws at.
        let mut drawn = false;
        for width in 1..=60 {
            for height in 1..=16 {
                let mut terminal = Terminal::new(TestBackend::new(width, height))?;
                let frame = terminal.draw(|f| draw(f, &app))?;
                let text: String = frame.buffer.content.iter().map(Cell::symbol).collect();
                drawn |= text.contains("Review comments") && text.contains("wrapped");
            }
        }
        assert!(drawn, "the comments list never drew");
        Ok(())
    }

    fn screen(frame: &ratatui::CompletedFrame) -> String {
        let width = frame.area.width as usize;
        frame
            .buffer
            .content
            .chunks_exact(width)
            .map(|row| row.iter().map(Cell::symbol).collect::<String>() + "\n")
            .collect()
    }

    #[test]
    fn long_result_paths_keep_the_file_name_and_line() -> anyhow::Result<()> {
        use crate::{
            lsp::{Location, Lookup},
            navigation::{Peek, Request},
        };
        let dir = tempfile::tempdir()?;
        let prefix = "src/application/modules/checkout/features/transactions/services";
        std::fs::create_dir_all(dir.path().join(prefix))?;
        let items = ["a.ts", "b.ts"]
            .into_iter()
            .map(|name| {
                let path = dir.path().join(prefix).join(name);
                std::fs::write(&path, "call();\n".repeat(40))?;
                Ok(Location {
                    path,
                    line: 12,
                    column: 0,
                    end: Some((12, 4)),
                })
            })
            .collect::<anyhow::Result<_>>()?;
        let mut p = Peek::new(
            Request::Lookup(Lookup::References),
            1,
            items,
            dir.path().to_owned(),
        );
        let keys = crate::config::Keymap::default();
        for (width, height) in [(42, 11), (80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height))?;
            let rect = shared_bounds(Rect::new(0, 0, width, height), Default::default());
            for (i, name) in ["a.ts", "b.ts"].into_iter().enumerate() {
                p.select(i);
                let frame = terminal.draw(|f| peek(f, rect, &p, &keys, "Current · Worktree"))?;
                let text = screen(&frame);
                let divider = text.lines().find(|l| l.contains(" Preview  ")).unwrap();
                assert!(divider.contains(&format!("/{name}:13")), "{divider}");
                // The tiny list has room for the selected location only.
                if height < 24 {
                    continue;
                }
                let heading = text.lines().find(|l| l.contains(&format!("{name}  1")));
                assert!(
                    heading.is_some_and(|l| l.contains('…')),
                    "{width}x{height}\n{text}"
                );
            }
        }
        assert_eq!(clip_left("目录/a.rs", 6), "…/a.rs");
        assert_eq!(clip_left("目录/a.rs", 7), "…/a.rs");
        assert_eq!(clip_left("目录/a.rs", 8), "…录/a.rs");
        assert_eq!(clip_left("a.rs", 4), "a.rs");
        Ok(())
    }

    #[test]
    fn tiny_terminals_name_the_previewed_file_in_the_tab_strip() -> anyhow::Result<()> {
        use crossterm::event::KeyCode::*;
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        std::fs::create_dir_all(dir.path().join("common/directory"))?;
        let commit = |text: &str| -> anyhow::Result<()> {
            for name in ["a.txt", "b.txt"] {
                std::fs::write(dir.path().join("common/directory").join(name), text)?;
            }
            repo.run(&["add", "-A"])?;
            repo.run(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.org",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--no-gpg-sign",
                "-qm",
                text,
            ])?;
            Ok(())
        };
        commit("old")?;
        repo.run(&["branch", "topic"])?;
        commit("new")?;
        let config = crate::config::Config::parse("[view]\npreview_delay_ms=0\n")?;
        let mut a = App::new(repo, Mode::Working, true, Some(false), config)?;
        a.key(Char('3').into())?;
        a.paste("topic");
        a.key(Enter.into())?;
        a.key(Enter.into())?;
        a.key(Esc.into())?;
        a.key(Down.into())?;
        a.tick();
        assert_eq!(a.loaded_path(), Some("common/directory/b.txt"));
        assert_eq!(a.active_tab(), None);
        let mut terminal = Terminal::new(TestBackend::new(42, 11))?;
        let frame = terminal.draw(|f| draw(f, &a))?;
        let text = screen(&frame);
        let strip = text.lines().nth(2).unwrap_or_default();
        assert!(strip.contains("b.txt"), "{text}");
        // The strip doesn't present the open tab as the loaded file.
        assert!(!strip.contains("a.txt"), "{text}");
        Ok(())
    }

    #[test]
    fn resizing_the_diff_with_tabs_grows_it_by_one_step() -> anyhow::Result<()> {
        use crossterm::event::KeyCode::*;
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("a"), "line\n".repeat(20))?;
        let mut a = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        a.key(Enter.into())?;
        a.key(Tab.into())?;
        assert_eq!(a.focus, Focus::Diff);
        assert!(!a.tabs().is_empty());
        let (width, height) = (120, 23);
        let rows = |a: &App| review_areas(a, body(a, width, height))[3].height;
        let before = rows(&a);
        a.resize_pane(Action::GrowPane, width, height);
        assert_eq!(rows(&a), before + 2);
        assert_eq!(a.notice, format!("Diff {} rows", before + 2));
        Ok(())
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

    #[test]
    fn file_list_clips_long_paths_from_the_left() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        let nested = dir.path().join("very/deeply/nested/directory/tree");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(nested.join("alpha.rs"), "fn alpha() {}\n")?;
        std::fs::write(nested.join("beta.rs"), "fn beta() {}\n")?;
        let a = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        let mut terminal = Terminal::new(TestBackend::new(80, 20))?;
        let frame = terminal.draw(|f| draw(f, &a))?;
        let text = screen(&frame);
        assert!(text.contains("…") && text.contains("alpha.rs"), "{text}");
        assert!(text.contains("beta.rs"), "{text}");
        Ok(())
    }

    #[test]
    fn footer_hints_fit_without_cutting_words_and_keep_help() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("a.rs"), "old\n")?;
        repo.run(&["add", "a.rs"])?;
        std::fs::write(dir.path().join("a.rs"), "new\n")?;
        let mut a = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        a.key(crossterm::event::KeyCode::Enter.into())?;
        let mut terminal = Terminal::new(TestBackend::new(80, 20))?;
        let frame = terminal.draw(|f| draw(f, &a))?;
        let text = screen(&frame);
        let footer = text.lines().last().unwrap();
        assert!(footer.contains("? keys"), "{footer:?}");
        assert!(footer.contains(" … "), "{footer:?}");
        assert!(footer.ends_with(" Hunk 1 of 1 "), "{footer:?}");
        // No truncated hint fragments next to the ellipsis.
        let before_ellipsis = footer.split('…').next().unwrap().trim_end();
        assert!(
            before_ellipsis.ends_with("find")
                || before_ellipsis.ends_with("line")
                || before_ellipsis.ends_with("comments"),
            "{footer:?}"
        );
        Ok(())
    }

    #[test]
    fn long_and_multiline_notices_wrap_across_bottom_rows() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("a.rs"), "line\n")?;
        let mut a = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        a.notice = "git: error: patch failed: a.rs:1\nerror: a.rs: patch does not apply".into();
        let mut terminal = Terminal::new(TestBackend::new(60, 20))?;
        let frame = terminal.draw(|f| draw(f, &a))?;
        let text = screen(&frame);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[18].contains("patch failed: a.rs:1"), "{text}");
        assert!(lines[19].contains("patch does not apply"), "{text}");

        // Overlong multi-line notices cap cleanly with an ellipsis.
        a.notice = (1..=20)
            .map(|i| format!("error line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let frame = terminal.draw(|f| draw(f, &a))?;
        let text = screen(&frame);
        assert!(
            text.lines().last().unwrap().trim_end().ends_with('…'),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn renamed_file_comments_mark_only_the_commented_side() -> anyhow::Result<()> {
        use crossterm::event::KeyCode::{Char, Enter};
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        std::fs::write(dir.path().join("old"), "first\nsecond\n")?;
        repo.run(&["add", "old"])?;
        repo.run(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.org",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--no-gpg-sign",
            "-qm",
            "base",
        ])?;
        repo.run(&["mv", "old", "new"])?;
        let mut app = App::new(repo, Mode::Staged, true, Some(false), Default::default())?;
        app.focus = Focus::Old;
        app.key(Char('a').into())?;
        app.paste("note");
        app.key(Enter.into())?;
        let mut terminal = Terminal::new(TestBackend::new(30, 5))?;
        for (focus, marked) in [(Focus::Old, true), (Focus::New, false)] {
            let frame = terminal.draw(|f| {
                pane(f, &app, f.area(), focus, "source");
            })?;
            assert_eq!(frame.buffer[(0, 1)].symbol() == "●", marked);
        }
        Ok(())
    }

    #[test]
    fn comment_cards_and_file_paths_never_emit_raw_control_characters() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = crate::git::Repo::from_root(dir.path().into());
        repo.run(&["init", "-q"])?;
        // Include ESC and form feed in file content; tab in filename (on unix).
        let name = if cfg!(unix) { "a\tb.txt" } else { "ab.txt" };
        std::fs::write(dir.path().join(name), "hello\x1b[31m\x0cworld\n")?;
        let mut a = App::new(repo, Mode::Working, true, Some(false), Default::default())?;
        a.key(crossterm::event::KeyCode::Enter.into())?;
        a.key(crossterm::event::KeyCode::Char('a').into())?;
        a.paste("note");
        a.key(crossterm::event::KeyCode::Enter.into())?;
        a.key(crossterm::event::KeyCode::Char('C').into())?;
        let mut terminal = Terminal::new(TestBackend::new(80, 20))?;
        let frame = terminal.draw(|f| draw(f, &a))?;
        for cell in &frame.buffer.content {
            assert!(
                !cell.symbol().chars().any(char::is_control),
                "raw control char in cell: {:?}",
                cell.symbol()
            );
        }
        let text = screen(&frame);
        assert!(text.contains('\u{FFFD}'), "{text}");
        Ok(())
    }
}
