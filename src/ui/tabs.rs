use super::*;
use crate::{app::Tab, config::Keymap};

/// Consider whole path components: `app.rs` and `myapp.rs` don't collide.
fn label(tabs: &[Tab], index: usize) -> &str {
    let path = &tabs[index].file.path;
    for (separator, _) in path.rmatch_indices('/') {
        let suffix = &path[separator + 1..];
        if !tabs.iter().enumerate().any(|(i, other)| {
            i != index
                && other
                    .file
                    .path
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
        }) {
            return suffix;
        }
    }
    path
}

/// The strip for `tabs`. A `preview` (a file outside the tabs, when no other
/// row shows its path) replaces the tab names, which would read as current.
pub(super) fn draw(
    f: &mut Frame,
    mut row: Rect,
    tabs: &[Tab],
    active: Option<usize>,
    preview: Option<&str>,
) {
    let anchor = active.unwrap_or(0);
    let position = match active {
        Some(i) => format!(" {}/{} ", i + 1, tabs.len()),
        None => format!(" Preview · {} ", tabs.len()),
    };
    let counter = Line::from(position).right_aligned().fg(palette().dim);
    let width = (counter.width() as u16).min(row.width);
    row.width -= width;
    f.render_widget(counter, Rect::new(row.right(), row.y, width, 1));
    if let Some(path) = preview {
        let clean = text::sanitize(path);
        let name = clip_left(&clean, row.width as usize).into_owned();
        f.render_widget(name.fg(palette().accent).bold(), row);
        return;
    }

    // Only measure neighbours as far as the viewport can reach. Grow the
    // window backwards first, so stepping past the right edge scrolls by one tab.
    let tab = |i| Span::styled(text::sanitize(label(tabs, i)), selected(active == Some(i)));
    let current = tab(anchor);
    if current.width() > row.width as usize {
        f.render_widget(Line::from(current).right_aligned(), row);
        return;
    }
    let mut free = row.width as usize - current.width();
    let mut spans = vec![current];
    if row.width >= 40 {
        let mut extend = |i| {
            let next = tab(i);
            let used = next.width() + 3;
            if used > free {
                return false;
            }
            free -= used;
            spans.push(" │ ".fg(palette().guide));
            spans.push(next);
            true
        };
        (0..anchor).rev().all(&mut extend);
        spans.reverse();
        for i in anchor + 1..tabs.len() {
            let next = tab(i);
            let used = next.width() + 3;
            if used > free {
                break;
            }
            free -= used;
            spans.push(" │ ".fg(palette().guide));
            spans.push(next);
        }
    }
    f.render_widget(Line::from(spans), row);
}

/// Typing always filters; commands use modified keys and are listed below.
pub(super) fn picker(f: &mut Frame, area: Rect, keys: &Keymap, query: &Input) -> Rect {
    let [mut header, list, hints] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(area);
    f.render_widget(" / ".fg(palette().accent), header);
    f.buffer_mut()
        .set_style(header, Style::new().fg(palette().accent));
    header.x += 3.min(header.width);
    header.width = header.width.saturating_sub(3);
    field(f, header, query);
    let hint = hint_bar(
        keys,
        &[
            (None, "Enter switch"),
            (Some(Action::TabHere), "here"),
            (Some(Action::TabClose), "close"),
            (Some(Action::TabCloseOthers), "others"),
            (Some(Action::TabCloseGroup), "group"),
        ],
    );
    f.render_widget(
        Paragraph::new(hint).fg(palette().accent).bg(palette().bar),
        hints,
    );
    list
}
