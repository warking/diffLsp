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

pub(super) fn draw(f: &mut Frame, mut row: Rect, tabs: &[Tab], active: Option<usize>) {
    let anchor = active.unwrap_or(0);
    let position = match active {
        Some(i) => format!(" {}/{} ", i + 1, tabs.len()),
        None => format!(" Preview · {} ", tabs.len()),
    };
    let counter = Line::from(position).right_aligned().fg(palette().dim);
    let width = (counter.width() as u16).min(row.width);
    row.width -= width;
    f.render_widget(counter, Rect::new(row.right(), row.y, width, 1));

    // Only measure neighbours as far as the viewport can reach. Grow the
    // window backwards first, so stepping past the right edge scrolls by one tab.
    let tab = |i| Span::styled(label(tabs, i), selected(active == Some(i)));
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

/// Commands and text entry share a picker. Keep its list stationary when `/`
/// starts editing and when Esc returns to commands with the filter intact.
pub(super) fn picker(
    f: &mut Frame,
    area: Rect,
    keys: &Keymap,
    typing: bool,
    query: &Input,
) -> Rect {
    let [header, list, first, second] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(area);
    let prefix = if !typing && let Some(key) = keys.labels(Action::TabFilter).first() {
        format!(" {key} Filter: ")
    } else {
        " Filter: ".into()
    };
    let prefix = Span::raw(prefix).fg(palette().accent);
    let [label, input] = Layout::horizontal([
        Constraint::Length(prefix.width() as u16),
        Constraint::Min(1),
    ])
    .areas(header);
    f.render_widget(prefix, label);
    let (primary, secondary) = if typing {
        field(f, input, query);
        (
            hint_bar(keys, &[(None, "Enter switch"), (None, "Esc end filter")]),
            hint_bar(
                keys,
                &[
                    (Some(Action::PickerUp), "up"),
                    (Some(Action::PickerDown), "down"),
                ],
            ),
        )
    } else {
        f.render_widget(query.text.as_str().fg(palette().text), input);
        (
            hint_bar(
                keys,
                &[
                    (None, "Enter switch"),
                    (Some(Action::TabHere), "here"),
                    (Some(Action::TabClose), "close"),
                ],
            ),
            hint_bar(
                keys,
                &[
                    (Some(Action::TabCloseOthers), "others"),
                    (Some(Action::TabCloseGroup), "group"),
                    (None, "Esc cancel"),
                ],
            ),
        )
    };
    for (hint, row) in [(primary, first), (secondary, second)] {
        f.render_widget(
            Paragraph::new(hint).fg(palette().accent).bg(palette().bar),
            row,
        );
    }
    list
}
