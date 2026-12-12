use super::*;
use crate::app::comments::Panel;

pub(super) fn draw(f: &mut Frame, a: &App, p: &Panel) {
    let rect = popup(
        f,
        100,
        match p {
            Panel::Quit | Panel::Delete(_) => 7,
            Panel::Edit { .. } => 12,
            Panel::List(_) => 26,
        },
    );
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
            input,
            location,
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
            f.render_widget(Paragraph::new(location.as_str()).fg(GREEN).bg(BAR), loc);
            editor(f, body, input);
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
                let text = format!(
                    "No comments yet.\nFocus code, select with {}, then press {}.\nEsc close",
                    a.keys.label(Action::Select),
                    a.keys.label(Action::Comment),
                );
                f.render_widget(Paragraph::new(text).fg(TEXT), inner);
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
    let tab = " ".repeat(crate::text::TAB_WIDTH);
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
            text.replace('\t', &tab).fg(color),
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
    for (k, row) in crate::text::wrap(&note.text, width.saturating_sub(indent + 1), usize::MAX)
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
