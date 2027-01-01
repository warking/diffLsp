use super::*;
use crate::app::comments::{Comment, Panel};

pub(super) fn preview(note: &Comment, count: usize, cells: usize) -> String {
    let mut label = if count > 1 {
        format!("✎{count} ")
    } else {
        "✎ ".into()
    };
    let mut used = text::str_width(&label);
    if used >= cells {
        return clip_right(&label, cells);
    }
    if note.outdated {
        label = clip_right(&format!("{label}outdated · "), cells);
        used = text::str_width(&label);
    }
    // Stop at the first wrap, even for very long pasted comments.
    let body = note.text.trim_start();
    for (offset, g) in graphemes(body) {
        used += width(g);
        if g.ends_with('\n') || used > cells || (used == cells && offset + g.len() < body.len()) {
            label.push('…');
            break;
        }
        label.push_str(&text::sanitize_code(g));
    }
    label
}

/// Paint after code and guides, using only spare cells on the last wrap.
pub(super) fn annotate(
    f: &mut Frame,
    a: &App,
    viewport: &Viewport<'_>,
    file: &crate::git::File,
    focus: Focus,
) {
    let active = if a.focus == focus {
        a.comment_here()
    } else {
        None
    };
    for (rows, rect) in viewport.lines() {
        let first = rows[0];
        let end = first.line + first.hidden.max(1);
        let mut marked = false;
        let mut outdated = true;
        let mut note = None;
        let mut count = 0;
        for (i, n) in a.comments.items.iter().enumerate() {
            if n.side != focus || n.end < first.line || n.start >= end || !n.on_file(&a.mode, file)
            {
                continue;
            }
            marked = true;
            outdated &= n.outdated;
            if n.end < end {
                if note.is_none() || active == Some(i) {
                    note = Some(n);
                }
                count += 1;
            }
        }
        if marked {
            f.buffer_mut()[(rect.x - 1, rect.y)]
                .set_char('●')
                .set_fg(if outdated {
                    palette().dim
                } else {
                    palette().added
                });
            if focus == a.focus
                && first.line == viewport.doc.row
                && let Some(Modal::Comments(Panel::Here { anchor, .. })) = &a.modal
            {
                anchor.set(rect);
            }
        }
        let Some(note) = note else { continue };
        let last = rows.last().unwrap();
        if first.hidden > 0 || last.end.byte != viewport.doc.line(first.line).len() {
            continue;
        }
        let used = viewport.gutter as usize + (last.end.cells - last.start.cells) + 2;
        let free = (rect.width as usize).saturating_sub(used);
        if free >= 10 {
            let area = Rect::new(rect.x + used as u16, rect.bottom() - 1, free as u16, 1);
            f.render_widget(preview(note, count, free).fg(palette().warning), area);
        }
    }
}

pub(super) fn draw(f: &mut Frame, a: &App, p: &Panel) {
    let rect = match p {
        Panel::Delete { .. } => popup(f, 100, 7),
        Panel::Edit { .. } => popup(f, 100, 16),
        Panel::List(_) | Panel::Here { .. } => shared_bounds(f.area(), a.popup),
    };
    let items = &a.comments.items;
    match p {
        Panel::Here {
            index,
            scroll,
            page,
            anchor,
        } => {
            let note = &items[*index];
            let mut position = 0;
            let mut count = 0;
            for i in a.comments_here() {
                count += 1;
                if i == *index {
                    position = count;
                }
            }
            let mut title = format!("Comment · {position}/{count}");
            let mut rect = centered(f.area(), rect.width.min(80), rect.height);
            let width = (rect.width - 2) as usize;
            let body = text::wrap(&note.text, width, usize::MAX);
            let hint = a.comment_hints(true);
            let hints = text::wrap(&hint, width, 2);
            let height = (body.len() + hints.len() + 3).min(rect.height as usize) as u16;
            rect = centered(f.area(), rect.width, height);
            let line = anchor.get();
            if line.bottom().saturating_add(height) < f.area().bottom() {
                rect.y = line.bottom();
            } else if line.y > height {
                rect.y = line.y - height;
            }
            if body.len() + hints.len() + 3 > height as usize {
                let up = a.keys.label(Action::PageUp);
                let down = a.keys.label(Action::PageDown);
                title.push_str(&format!(" · {up}/{down}"));
            }
            f.render_widget(Clear, rect);
            let inner = panel(f, rect, &title, true);
            let [loc, content, help] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(hints.len() as u16),
            ])
            .areas(inner);
            let location = text::sanitize(&note.location);
            f.render_widget(
                Line::from(clip_left(&location, width))
                    .fg(palette().added)
                    .bg(palette().bar),
                loc,
            );
            let max = body.len().saturating_sub(content.height as usize);
            page.set(content.height as usize);
            scroll.set(scroll.get().min(max));
            let scroll = scroll.get();
            for (line, row) in body.iter().skip(scroll).zip(content.rows()) {
                f.render_widget(line.as_str().fg(palette().bright), row);
            }
            scrollbar(
                f,
                Rect::new(rect.x, content.y, rect.width, content.height),
                scroll,
                max,
            );
            for (line, row) in hints.iter().zip(help.rows()) {
                f.render_widget(line.as_str().fg(palette().accent), row);
            }
        }
        Panel::Delete { index: i, .. } => message(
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
            ..
        } => {
            let title = if index.is_some() {
                "Edit comment"
            } else {
                "Add comment"
            };
            let editor = EditorRows::new(input, rect.width.saturating_sub(2));
            let inner = panel(f, rect, title, true);
            // Editing always quotes the saved snapshot, even after the file changes.
            let saved = index.map(|i| &items[i]);
            let (start, end) = a.comment_range();
            let total = saved.map_or_else(|| end - start + 1, |n| n.numbers.len());
            let limit = usize::from(inner.height.saturating_sub(5)).min(5);
            let height = total.min(limit);
            let [loc, excerpt, body, help] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Length(height as u16),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .areas(inner);
            let location = text::sanitize(location);
            f.render_widget(
                Line::from(clip_left(&location, loc.width as usize))
                    .fg(palette().added)
                    .bg(palette().bar),
                loc,
            );
            let shown = height - usize::from(total > height);
            let diff = saved.map_or(a.focus, |n| n.side) == Focus::Diff;
            if let Some(note) = saved {
                for ((line, &number), row) in note
                    .code
                    .split('\n')
                    .zip(&note.numbers)
                    .take(shown)
                    .zip(excerpt.rows())
                {
                    f.render_widget(quoted_line(Span::default(), line, number, diff), row);
                }
            } else {
                let r = &a.review;
                let doc = if diff {
                    &r.patch
                } else {
                    &r.docs[r.side(a.focus)]
                };
                for (i, row) in (start..=end).take(shown).zip(excerpt.rows()) {
                    let number = r.source_row(a.focus, i).map(|(_, n)| n);
                    f.render_widget(quoted_line(Span::default(), doc.line(i), number, diff), row);
                }
            }
            if shown < total {
                f.render_widget(
                    format!("        … {} more lines", total - shown).fg(palette().dim),
                    excerpt.rows().last().unwrap(),
                );
            }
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
            let status = if items.is_empty() {
                "session only"
            } else if a.comments.dirty {
                "Uncopied"
            } else {
                "Copied"
            };
            let mut title = format!("Review comments · {} · {status}", items.len());
            if !items.is_empty() && text::str_width(&title) + 18 <= rect.width as usize {
                title.push_str(" · session only");
            }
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
            let hint = a.comment_hints(false);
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

fn quoted_line<'a>(bar: Span<'a>, text: &'a str, number: Option<usize>, diff: bool) -> Line<'a> {
    let number = number.map_or_else(|| "     ".into(), |n| format!("{:>5}", n + 1));
    let color = match text.as_bytes().first() {
        Some(b'+') if diff => palette().added,
        Some(b'-') if diff => palette().removed,
        _ => palette().text,
    };
    Line::from(vec![
        bar,
        format!("{number} │ ").fg(palette().dim),
        Span::raw(text::sanitize_code(text)).fg(color),
    ])
}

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
            text::sanitize(&note.location).into_owned().bold(),
            format!("  {}", text::sanitize(&note.comparison())).fg(palette().dim),
            if note.outdated { "  outdated" } else { "" }.fg(palette().warning),
        ])
        .style(if active {
            Style::new().bg(palette().active).fg(palette().bright)
        } else {
            Style::new().bg(palette().bar).fg(palette().added)
        }),
    );
    let diff = note.side == Focus::Diff;
    let code = note.code.split('\n').zip(&note.numbers);
    for (text, &number) in code.take(MAX_CODE_LINES) {
        out.push(quoted_line(bar(), text, number, diff));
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
