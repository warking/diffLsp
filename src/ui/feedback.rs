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
            f.render_widget(Paragraph::new("Comments only live in this session.\nC review and copy · q discard and quit · Esc cancel").fg(TEXT).wrap(Wrap{trim:false}),inner);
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
            let count = items.len().min((inner.height as usize / 3).max(1));
            let [list, meta, body, hints] = Layout::vertical([
                Constraint::Length(count as u16),
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(if inner.width < 62 { 2 } else { 1 }),
            ])
            .areas(inner);
            for ((j, n), row) in items
                .iter()
                .enumerate()
                .skip(top(*i, items.len(), count))
                .zip(list.rows())
            {
                let label = format!(
                    " {:>2}  {}   {}",
                    j + 1,
                    n.location,
                    n.text.lines().next().unwrap_or_default()
                );
                f.render_widget(Paragraph::new(label).style(selected(j == *i)), row);
            }
            let note = &items[*i];
            f.render_widget(
                Paragraph::new(format!(" {} · {}", note.comparison(), note.location))
                    .bg(BAR)
                    .fg(GREEN),
                meta,
            );
            f.render_widget(
                Paragraph::new(note.text.as_str())
                    .fg(TEXT)
                    .wrap(Wrap { trim: false }),
                body,
            );
            f.render_widget(
                Paragraph::new("↑↓ select  Enter jump  e edit  x delete  y copy all  Esc close")
                    .fg(ACCENT)
                    .wrap(Wrap { trim: true }),
                hints,
            );
        }
    }
}
