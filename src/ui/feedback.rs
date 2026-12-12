use super::*;
use crate::app::comments::Panel;

pub(super) fn draw(f: &mut Frame, a: &App, p: &Panel) {
    let area = f.area();
    let w = area.width.saturating_sub(2).min(100);
    let h = area.height.saturating_sub(2).min(match p {
        Panel::Quit | Panel::Delete(_) => 7,
        Panel::Edit { .. } => 12,
        _ => 26,
    });
    let rect = Rect::new((area.width - w) / 2, (area.height - h) / 2, w, h);
    f.render_widget(Clear, rect);
    let items = &a.comments.items;
    match p {
        Panel::Quit => {
            let inner = panel(f, rect, "Uncopied comments", true);
            f.render_widget(
                Paragraph::new(a.quit_prompt())
                    .fg(TEXT)
                    .wrap(Wrap { trim: false }),
                inner,
            );
        }
        Panel::Delete(i) => {
            let inner = panel(f, rect, "Delete this comment?", true);
            f.render_widget(
                Paragraph::new(format!("{}\n\ny delete · Esc cancel", items[*i].location))
                    .fg(RED)
                    .wrap(Wrap { trim: false }),
                inner,
            );
        }
        Panel::Edit {
            index,
            text,
            cursor,
        } => {
            let title = if index.is_some() {
                "Edit comment"
            } else {
                "Add comment"
            };
            let inner = panel(f, rect, title, true);
            let [loc, body, help] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .areas(inner);
            let location = index.map_or_else(
                || a.comment_location().unwrap_or_default(),
                |i| items[i].location.clone(),
            );
            f.render_widget(Paragraph::new(location).fg(GREEN).bg(BAR), loc);
            // Wrap at cell boundaries and follow the insertion point, including after a newline.
            let (mut x, mut y) = (0usize, 0usize);
            let mut caret = (0, 0);
            let mut rows = vec![String::new()];
            for (i, c) in text
                .char_indices()
                .chain(std::iter::once((text.len(), ' ')))
            {
                let cw = width(c);
                if x + cw > body.width as usize && c != '\n' {
                    rows.push(String::new());
                    x = 0;
                    y += 1;
                }
                if i == *cursor {
                    caret = (x, y);
                }
                if c == '\n' {
                    rows.push(String::new());
                    x = 0;
                    y += 1;
                } else {
                    if c == '\t' {
                        rows[y].push_str("    ");
                    } else if !c.is_control() {
                        rows[y].push(c);
                    }
                    x += cw;
                }
            }
            let first = caret
                .1
                .saturating_sub(body.height.saturating_sub(1) as usize);
            for (line, row) in rows.iter().skip(first).zip(body.rows()) {
                f.render_widget(line.as_str().fg(TEXT), row);
            }
            f.buffer_mut()[(body.x + caret.0 as u16, body.y + (caret.1 - first) as u16)]
                .set_bg(ACCENT)
                .set_fg(Color::Black);
            f.render_widget("Enter save · ^N newline · Esc cancel".fg(ACCENT), help);
        }
        Panel::List(i) => {
            let inner = panel(
                f,
                rect,
                &format!("Review comments · {} · session only", items.len()),
                true,
            );
            if items.is_empty() {
                f.render_widget(
                    Paragraph::new(
                        "No comments yet.\nFocus code, select with v, then press a.\nEsc close",
                    )
                    .fg(TEXT),
                    inner,
                );
                return;
            }
            let [feed, hints] = Layout::vertical([
                Constraint::Min(1),
                Constraint::Length(if inner.width < 62 { 2 } else { 1 }),
            ])
            .areas(inner);
            // Cards are rebuilt per frame: comment counts are small, and widths change on resize.
            let mut lines = Vec::new();
            let mut start = 0;
            for (j, note) in items.iter().enumerate() {
                if j == *i {
                    start = lines.len();
                }
                card(&mut lines, note, j, j == *i, feed.width as usize);
            }
            // Top-align the selected card, but never scroll past the end of the feed.
            let scroll = start.min(lines.len().saturating_sub(feed.height as usize));
            for (line, row) in lines.into_iter().skip(scroll).zip(feed.rows()) {
                f.render_widget(Paragraph::new(line), row);
            }
            f.render_widget(
                Paragraph::new(a.comment_hints())
                    .fg(ACCENT)
                    .wrap(Wrap { trim: true }),
                hints,
            );
        }
    }
}

const MAX_CODE_LINES: usize = 8;

fn card(
    out: &mut Vec<Line<'static>>,
    note: &crate::app::comments::Comment,
    index: usize,
    active: bool,
    width: usize,
) {
    let bar = || -> Span<'static> { if active { "▌".fg(ACCENT) } else { " ".into() } };
    out.push(
        Line::from(vec![
            bar(),
            format!("{:>2}  ", index + 1).fg(DIM),
            note.location.clone().bold(),
            format!("  {}", note.comparison()).fg(DIM),
        ])
        .style(if active {
            Style::new().bg(ACTIVE).fg(Color::White)
        } else {
            Style::new().bg(BAR).fg(GREEN)
        }),
    );
    let diff = note.side == Focus::Diff;
    let code: Vec<&str> = note.code.split('\n').collect();
    for (k, text) in code.iter().take(MAX_CODE_LINES).enumerate() {
        let number = note
            .numbers
            .get(k)
            .copied()
            .flatten()
            .map_or_else(|| "     ".into(), |n| format!("{:>5}", n + 1));
        let color = match text.as_bytes().first() {
            Some(b'+') if diff => GREEN,
            Some(b'-') if diff => RED,
            _ => TEXT,
        };
        out.push(Line::from(vec![
            bar(),
            format!("{number} │ ").fg(DIM),
            text.replace('\t', "    ").fg(color),
        ]));
    }
    if code.len() > MAX_CODE_LINES {
        out.push(Line::from(vec![
            bar(),
            format!("        … {} more lines", code.len() - MAX_CODE_LINES).fg(DIM),
        ]));
    }
    // Comment body: word-wrapped beneath a marker, so it reads apart from the quoted code.
    let indent = 4;
    for (k, row) in wrap(&note.text, width.saturating_sub(indent + 1))
        .into_iter()
        .enumerate()
    {
        out.push(Line::from(vec![
            bar(),
            if k == 0 {
                " ✎  ".fg(Color::Yellow)
            } else {
                "    ".into()
            },
            row.fg(Color::White),
        ]));
    }
    out.push(Line::default());
}

/// Word-wrap to terminal cells, breaking words that are wider than a row.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for paragraph in text.split('\n') {
        let mut row = String::new();
        let mut used = 0;
        for word in paragraph.split(' ') {
            let w: usize = word.chars().map(super::width).sum();
            if used > 0 && used + 1 + w > width {
                rows.push(std::mem::take(&mut row));
                used = 0;
            }
            if used > 0 {
                row.push(' ');
                used += 1;
            }
            for c in word.chars() {
                let cw = super::width(c);
                if used + cw > width && used > 0 {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                }
                if c == '\t' {
                    row.push_str("    ");
                } else {
                    row.push(c);
                }
                used += cw;
            }
        }
        rows.push(row);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::wrap;

    #[test]
    fn wrap_breaks_on_words_and_splits_long_words() {
        assert_eq!(wrap("ab cd ef", 5), ["ab cd", "ef"]);
        assert_eq!(wrap("abcdefg", 3), ["abc", "def", "g"]);
        assert_eq!(wrap("a\n\nb", 4), ["a", "", "b"]);
        assert_eq!(wrap("中文字", 4), ["中文", "字"]);
    }
}
