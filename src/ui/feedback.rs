use super::*;
use crate::app::comments::Panel;

pub(super) fn draw(f: &mut Frame, a: &App, p: &Panel) {
    let rect = match p {
        Panel::Quit | Panel::Delete(_) => popup(f, 100, 7),
        Panel::Edit { .. } => popup(f, 100, 12),
        Panel::List(_) => shared_bounds(f.area(), a.popup),
    };
    let items = &a.comments.items;
    match p {
        Panel::Quit => message(
            f,
            rect,
            "Uncopied comments",
            &a.quit_prompt(),
            palette().text,
        ),
        Panel::Delete(i) => message(
            f,
            rect,
            "Delete this comment?",
            &format!("{}\n\ny delete · Esc cancel", items[*i].location),
            palette().removed,
        ),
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
            let editor = EditorRows::new(input, rect.width.saturating_sub(2));
            let inner = panel(f, rect, title, true);
            let [loc, body, help] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .areas(inner);
            f.render_widget(
                Paragraph::new(location.as_str())
                    .fg(palette().added)
                    .bg(palette().bar),
                loc,
            );
            let (first, max) = editor.draw(f, body);
            scrollbar(
                f,
                Rect::new(rect.x, body.y, rect.width, body.height),
                first,
                max,
            );
            let hint = hint_bar(
                &a.keys,
                &[
                    (None, "Enter save"),
                    (Some(Action::CommentNewline), "newline"),
                    (None, "Esc cancel"),
                ],
            );
            f.render_widget(hint.fg(palette().accent), help);
        }
        Panel::List(i) => {
            let title = format!("Review comments · {} · session only", items.len());
            if items.is_empty() {
                let text = format!(
                    "No comments yet.\nFocus code, select with {}, then press {}.\nEsc close",
                    a.keys.label(Action::Select),
                    a.keys.label(Action::Comment),
                );
                let rect = fit_popup(f, rect, 3);
                return message(f, rect, &title, &text, palette().text);
            }
            let width = rect.width - 2;
            let mut height = 0;
            let mut cards = Vec::with_capacity(items.len());
            for note in items {
                let body = text::wrap(&note.text, width as usize - 5, usize::MAX);
                let quoted = note.numbers.len().min(MAX_CODE_LINES + 1);
                let start = height;
                height += 1 + quoted + body.len() + 1; // Header, excerpt, text, separator.
                cards.push((start..height, body));
            }
            height -= 1; // No separator after the last comment.
            let hint = a.comment_hints();
            let hint_rows = if Span::raw(hint.as_str()).width() > width as usize {
                2
            } else {
                1
            };
            let rect = fit_popup(f, rect, height + hint_rows as usize);
            let inner = panel(f, rect, &title, true);
            let [feed, hints] =
                Layout::vertical([Constraint::Min(1), Constraint::Length(hint_rows)]).areas(inner);
            // Top-align the selected card, but never scroll past the end of the feed.
            let max = height.saturating_sub(feed.height as usize);
            let scroll = cards[*i].0.start.min(max);
            scrollbar(
                f,
                Rect::new(rect.x, feed.y, rect.width, feed.height),
                scroll,
                max,
            );
            let end = scroll + feed.height as usize;
            let mut lines = Vec::with_capacity(feed.height as usize);
            for (j, (range, body)) in cards.into_iter().enumerate() {
                if range.start >= end {
                    break;
                }
                if range.end <= scroll {
                    continue;
                }
                card(&mut lines, &items[j], j, j == *i, body);
                let skip = scroll.saturating_sub(range.start);
                let offset = range.start.saturating_sub(scroll);
                for (line, row) in lines.drain(..).skip(skip).zip(feed.rows().skip(offset)) {
                    f.render_widget(Paragraph::new(line), row);
                }
            }
            f.render_widget(
                Paragraph::new(hint)
                    .fg(palette().accent)
                    .wrap(Wrap { trim: true }),
                hints,
            );
        }
    }
}

const MAX_CODE_LINES: usize = 8;

fn card<'a>(
    out: &mut Vec<Line<'a>>,
    note: &'a crate::app::comments::Comment,
    index: usize,
    active: bool,
    body: Vec<String>,
) {
    let bar = || -> Span<'static> {
        if active {
            "▌".fg(palette().accent)
        } else {
            " ".into()
        }
    };
    out.push(
        Line::from(vec![
            bar(),
            format!("{:>2}  ", index + 1).fg(palette().dim),
            note.location.as_str().bold(),
            format!("  {}", note.comparison()).fg(palette().dim),
        ])
        .style(if active {
            Style::new().bg(palette().active).fg(palette().bright)
        } else {
            Style::new().bg(palette().bar).fg(palette().added)
        }),
    );
    let diff = note.side == Focus::Diff;
    let code = note.code.split('\n').zip(&note.numbers);
    for (text, number) in code.take(MAX_CODE_LINES) {
        let number = number.map_or_else(|| "     ".into(), |n| format!("{:>5}", n + 1));
        let color = match text.as_bytes().first() {
            Some(b'+') if diff => palette().added,
            Some(b'-') if diff => palette().removed,
            _ => palette().text,
        };
        out.push(Line::from(vec![
            bar(),
            format!("{number} │ ").fg(palette().dim),
            if text.contains('\t') {
                text.replace('\t', text::TAB).fg(color)
            } else {
                text.fg(color)
            },
        ]));
    }
    if note.numbers.len() > MAX_CODE_LINES {
        out.push(Line::from(vec![
            bar(),
            format!(
                "        … {} more lines",
                note.numbers.len() - MAX_CODE_LINES
            )
            .fg(palette().dim),
        ]));
    }
    // Comment body: word-wrapped beneath a marker, so it reads apart from the quoted code.
    for (k, row) in body.into_iter().enumerate() {
        out.push(Line::from(vec![
            bar(),
            if k == 0 {
                " ✎  ".fg(palette().warning)
            } else {
                "    ".into()
            },
            row.fg(palette().bright),
        ]));
    }
    out.push(Line::default());
}
