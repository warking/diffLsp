use super::*;

type Group = (&'static str, &'static [(&'static str, &'static str)]);

// Adjacent groups share a heading row in the two-column layout.
const GROUPS: &[Group] = &[
    (
        "Views & files",
        &[
            ("1", "Worktree changes"),
            ("2", "Staged changes"),
            ("3", "Compare branch to HEAD"),
            ("4", "Review a commit"),
            ("5", "Review a stash"),
            ("/", "Find changed file"),
            ("r R", "Refresh changes"),
        ],
    ),
    (
        "Search & jumps",
        &[
            ("Ctrl+F", "Find text in current file"),
            ("Enter", "Next search match"),
            ("Esc", "Close search"),
            ("n", "Next match after closing"),
            ("N", "Prior match after closing"),
            ("Ctrl+G", "Go to line"),
            ("[ ]", "Previous / next hunk"),
        ],
    ),
    (
        "Panes",
        &[
            ("Enter", "Focus source"),
            ("Tab", "Next pane"),
            ("Shift+Tab", "Previous pane"),
            ("D", "Toggle unified diff"),
            ("Esc", "Clear mark or focus files"),
        ],
    ),
    (
        "Code intelligence",
        &[
            ("s Ctrl+R Cmd+R", "Find a symbol"),
            ("Alt+G", "Next occurrence"),
            ("Alt+Shift+G", "Previous occurrence"),
            ("F11", "Peek definition"),
            ("F12", "List all references"),
        ],
    ),
    (
        "Movement",
        &[
            ("↓ j ↑ k", "Move down / up"),
            ("← h → l", "Move left / right"),
            ("d u", "Half page down / up"),
            ("PageUp PageDown", "Page up / down"),
            ("w b", "Next / previous word"),
            ("g G", "First / last line"),
            ("Home 0", "Start of line"),
            ("End $", "End of line"),
        ],
    ),
    (
        "Stage / unstage & commit",
        &[
            ("Space", "File in the sidebar"),
            ("Space", "Hunk in source or diff"),
            ("v", "Mark lines in the diff"),
            ("↑ ↓", "Extend the marked range"),
            ("Space", "Apply marked lines"),
            ("c", "Commit staged changes"),
            ("Enter", "Confirm commit message"),
        ],
    ),
    (
        "Review comments",
        &[
            ("v", "Select lines, then move"),
            ("a", "Comment on line or range"),
            ("Ctrl+N", "Insert newline"),
            ("Enter", "Save comment"),
            ("C", "All session comments"),
        ],
    ),
    (
        "In the comments list",
        &[
            ("↑ ↓", "Browse comments"),
            ("Enter", "Jump to source"),
            ("e", "Edit comment"),
            ("x", "Delete comment"),
            ("y", "Copy all for agent"),
        ],
    ),
    (
        "Session",
        &[
            ("y n", "Allow / deny LSP session"),
            ("?", "Toggle shortcuts"),
            ("q Ctrl+C", "Quit"),
        ],
    ),
    (
        "Pickers & results",
        &[
            ("↑ ↓", "Select a result"),
            ("Enter", "Open selected result"),
            ("Esc", "Close picker or results"),
        ],
    ),
];

fn bands(columns: usize) -> impl Iterator<Item = (&'static [Group], usize)> {
    GROUPS.chunks(columns).map(|groups| {
        let entries = groups.iter().map(|(_, keys)| keys.len()).max().unwrap();
        (groups, entries + 2) // Heading, shortcuts, then a blank row.
    })
}

struct Sheet {
    popup: Rect,
    columns: usize,
    rows: usize,
    visible: usize,
}

impl Sheet {
    fn new(area: Rect) -> Self {
        // Two 37-cell columns, a two-cell gutter, side padding and borders.
        let (columns, width) = if area.width >= 80 {
            (2, area.width.min(106))
        } else {
            (1, area.width.min(54))
        };
        let rows = bands(columns).map(|(_, height)| height).sum::<usize>() - 1;
        let height = area.height.min(rows as u16 + 3); // Borders and footer.
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        Self {
            popup,
            columns,
            rows,
            visible: height.saturating_sub(3) as usize,
        }
    }

    fn max_scroll(&self) -> usize {
        self.rows - self.visible
    }
}

pub(crate) fn max_scroll(area: Rect) -> usize {
    Sheet::new(area).max_scroll()
}

fn shortcut(f: &mut Frame, row: Rect, keys: &str, action: &str) {
    let mut x = row.x;
    for key in keys.split_ascii_whitespace() {
        let label = key.fg(ACCENT).bold();
        let width = label.width() as u16;
        let cap = Rect::new(x, row.y, width + 2, 1);
        f.buffer_mut().set_style(cap, Style::new().bg(BAR));
        f.render_widget(label, Rect::new(x + 1, row.y, width, 1));
        x += width + 3;
    }
    // Align actions, allowing extra room for longer shortcuts and aliases.
    let offset = row.width.saturating_sub(25).clamp(12, 16);
    x = x.max(row.x + offset);
    f.render_widget(action.fg(TEXT), Rect::new(x, row.y, row.right() - x, 1));
}

pub(super) fn draw(f: &mut Frame, scroll: usize) {
    let sheet = Sheet::new(f.area());
    let scroll = scroll.min(sheet.max_scroll());
    let end = scroll + sheet.visible;
    f.render_widget(Clear, sheet.popup);
    let inner = panel(f, sheet.popup, "Keyboard shortcuts", true);
    if sheet.max_scroll() > 0 {
        let progress = format!(" {}–{end} / {} ", scroll + 1, sheet.rows);
        let top = Rect::new(inner.x, sheet.popup.y, inner.width - 1, 1);
        f.render_widget(Line::from(progress).fg(TEXT).right_aligned(), top);
    }

    let stride = inner.width / sheet.columns as u16;
    let mut start = 0;
    for (groups, height) in bands(sheet.columns) {
        if start >= end {
            break;
        }
        for (i, &(title, entries)) in groups.iter().enumerate() {
            let x = inner.x + 1 + i as u16 * stride;
            for index in start.max(scroll)..end.min(start + entries.len() + 1) {
                let row = Rect::new(x, inner.y + (index - scroll) as u16, stride - 2, 1);
                if index == start {
                    f.render_widget(title.fg(GREEN).bold(), row);
                } else {
                    let (keys, action) = entries[index - start - 1];
                    shortcut(f, row, keys, action);
                }
            }
        }
        start += height;
    }

    let scroll_keys = if inner.width >= 52 {
        "↑↓  j/k  PageUp  PageDown"
    } else {
        "↑↓ j/k PgUp PgDn"
    };
    let hints = Line::from(vec![
        scroll_keys.fg(ACCENT).bold(),
        " Scroll   ".fg(TEXT),
        "? Esc q".fg(ACCENT).bold(),
        " Close".fg(TEXT),
    ]);
    let footer = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
    f.render_widget(Paragraph::new(hints).centered().bg(BAR), footer);
}

#[test]
fn shortcuts_fit_at_minimum_width_and_column_breakpoint() {
    use ratatui::backend::TestBackend;

    for width in [42, 80] {
        let mut terminal = Terminal::new(TestBackend::new(width, 11)).unwrap();
        let last = max_scroll(Rect::new(0, 0, width, 11));
        let mut pages = String::new();
        for offset in (0..last).step_by(8).chain([usize::MAX]) {
            let frame = terminal.draw(|f| draw(f, offset)).unwrap();
            for row in frame.buffer.content.chunks(width as usize) {
                for cell in row {
                    pages.push_str(cell.symbol());
                }
                pages.push('\n');
            }
        }
        for &(title, entries) in GROUPS {
            assert!(pages.contains(title), "{width}: {title}");
            for &(_, action) in entries {
                assert!(pages.contains(action), "{width}: {action}");
            }
        }
        assert!(pages.contains("? Esc q Close"));
    }
}
