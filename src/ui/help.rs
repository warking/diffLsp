use super::*;

use crate::config::{Action, Keymap};

/// A keycap source: a fixed key, or every binding of a configurable action.
enum Cap {
    Fixed(&'static str),
    Bound(Action),
    CommentList(Action),
    Results(Action),
}
use Cap::{Bound, CommentList, Fixed, Results};

type Entry = (&'static [Cap], &'static str);

// Adjacent groups share a heading row in the two-column layout.
const GROUPS: &[(&str, &[Entry])] = &[
    (
        "Views & files",
        &[
            (&[Bound(Action::Worktree)], "Worktree changes"),
            (&[Bound(Action::WorktreeBase)], "Worktree against a commit"),
            (&[Bound(Action::Staged)], "Staged changes"),
            (&[Bound(Action::Branches)], "Compare branch to HEAD"),
            (&[Bound(Action::Commits)], "Review a commit"),
            (&[Bound(Action::Stashes)], "Review a stash"),
            (&[Bound(Action::FindFile)], "Find changed file"),
            (&[Bound(Action::Refresh)], "Refresh changes"),
        ],
    ),
    (
        "Search & jumps",
        &[
            (&[Bound(Action::Search)], "Find text in current file"),
            (&[Fixed("Enter")], "Find match and close"),
            (&[Fixed("Esc")], "Cancel search"),
            (&[Bound(Action::SearchNext)], "Next match"),
            (&[Bound(Action::SearchPrev)], "Previous match"),
            (&[Bound(Action::GotoLine)], "Go to line"),
            (
                &[Bound(Action::PrevHunk), Bound(Action::NextHunk)],
                "Previous / next hunk",
            ),
        ],
    ),
    (
        "File tabs & history",
        &[
            (&[Fixed("Enter")], "Open file / back to tab"),
            (&[Bound(Action::OpenFile)], "Open repository file"),
            (&[Bound(Action::OpenTabs)], "All open files"),
            (&[Bound(Action::CloseTab)], "Close active tab"),
            (
                &[Bound(Action::PrevTab), Bound(Action::NextTab)],
                "Previous / next tab",
            ),
            (&[Bound(Action::HistoryBack)], "Go back"),
            (&[Bound(Action::HistoryForward)], "Go forward"),
        ],
    ),
    (
        "In open files",
        &[
            (&[Fixed("Type")], "Filter tabs"),
            (&[Fixed("Enter")], "Switch to selected tab"),
            (&[Bound(Action::TabHere)], "Open in this comparison"),
            (&[Bound(Action::TabClose)], "Close selected tab"),
            (&[Bound(Action::TabCloseOthers)], "Close other tabs"),
            (&[Bound(Action::TabCloseGroup)], "Close comparison's tabs"),
        ],
    ),
    (
        "Panes",
        &[
            (&[Bound(Action::NextPane)], "Next pane"),
            (&[Bound(Action::PrevPane)], "Previous pane"),
            (&[Bound(Action::ToggleDiff)], "Toggle unified diff"),
            (&[Bound(Action::ToggleFolds)], "Fold unchanged lines"),
            (&[Bound(Action::ToggleFold)], "Toggle nearest fold"),
            (&[Bound(Action::ToggleFiles)], "Show / hide file list"),
            (
                &[Bound(Action::GrowPane), Bound(Action::ShrinkPane)],
                "Resize focused pane",
            ),
            (&[Bound(Action::ResetPanes)], "Reset focused pane"),
            (&[Fixed("Esc")], "Clear mark or focus files"),
        ],
    ),
    (
        "Code intelligence",
        &[
            (&[Bound(Action::Symbols)], "Find a symbol"),
            (&[Bound(Action::NextOccurrence)], "Next occurrence"),
            (&[Bound(Action::PrevOccurrence)], "Previous occurrence"),
            (&[Bound(Action::GotoDefinition)], "Go to definition"),
            (&[Bound(Action::PeekDefinition)], "Peek definition"),
            (&[Bound(Action::References)], "Peek references"),
        ],
    ),
    (
        "Movement",
        &[
            (&[Bound(Action::Down), Bound(Action::Up)], "Move down / up"),
            (
                &[Bound(Action::Left), Bound(Action::Right)],
                "Move left / right",
            ),
            (
                &[Bound(Action::HalfPageDown), Bound(Action::HalfPageUp)],
                "Half page down / up",
            ),
            (
                &[Bound(Action::PageUp), Bound(Action::PageDown)],
                "Page up / down",
            ),
            (
                &[Bound(Action::NextWord), Bound(Action::PrevWord)],
                "Next / previous word",
            ),
            (
                &[Bound(Action::FirstLine), Bound(Action::LastLine)],
                "First / last line",
            ),
            (&[Bound(Action::LineStart)], "Start of line"),
            (&[Bound(Action::LineEnd)], "End of line"),
            (&[Bound(Action::MatchBracket)], "Matching bracket"),
        ],
    ),
    (
        "Stage / unstage & commit",
        &[
            (&[Bound(Action::Stage)], "File in the sidebar"),
            (&[Bound(Action::Stage)], "Hunk in source or diff"),
            (&[Bound(Action::Select)], "Mark lines in the diff"),
            (
                &[Bound(Action::Down), Bound(Action::Up)],
                "Extend the marked range",
            ),
            (&[Bound(Action::Stage)], "Apply marked lines"),
            (&[Bound(Action::Commit)], "Commit staged changes"),
            (&[Bound(Action::CommentNewline)], "Insert newline"),
            (&[Fixed("Enter")], "Confirm commit message"),
        ],
    ),
    (
        "Review comments",
        &[
            (&[Bound(Action::Select)], "Select lines, then move"),
            (&[Bound(Action::Comment)], "Comment on line or range"),
            (&[Bound(Action::CommentNewline)], "Insert newline"),
            (&[Fixed("Enter")], "Save comment"),
            (&[Bound(Action::Comments)], "All session comments"),
            (&[Fixed("Enter")], "Read at source line"),
            (&[Bound(Action::NextComment)], "Next comment"),
            (&[Bound(Action::PrevComment)], "Previous comment"),
        ],
    ),
    (
        "Reading comments",
        &[
            (
                &[CommentList(Action::Up), CommentList(Action::Down)],
                "Browse comments",
            ),
            (&[Fixed("Enter")], "Jump from list to source"),
            (
                &[Bound(Action::PageUp), Bound(Action::PageDown)],
                "Scroll source note",
            ),
            (&[Bound(Action::CommentEdit)], "Edit comment"),
            (&[Bound(Action::CommentDelete)], "Delete comment"),
            (&[Bound(Action::CommentCopy)], "Copy all in list"),
            (&[Bound(Action::CommentCopy)], "Copy one in source popup"),
        ],
    ),
    (
        "Session",
        &[
            (&[Fixed("y n")], "Allow / deny LSP session"),
            (&[Bound(Action::Help)], "Toggle shortcuts"),
            (&[Bound(Action::Quit), Fixed("Ctrl+C")], "Quit"),
        ],
    ),
    (
        "Pickers & results",
        &[
            (
                &[Bound(Action::PickerUp), Bound(Action::PickerDown)],
                "Select picker item",
            ),
            (&[Bound(Action::PickerNextTab)], "Next filter / order"),
            (&[Bound(Action::PickerPrevTab)], "Prior filter / order"),
            (
                &[Bound(Action::PickerDetails), Bound(Action::PickerList)],
                "Commit details / list",
            ),
            (
                &[Bound(Action::PickerNextTab), Bound(Action::PickerPrevTab)],
                "Toggle commit details",
            ),
            (
                &[Bound(Action::PickerPageUp), Bound(Action::PickerPageDown)],
                "Page commits / details",
            ),
            (
                &[Bound(Action::PickerFirst), Bound(Action::PickerLast)],
                "Details start / end",
            ),
            (&[Fixed("Enter")], "Choose / peek / return"),
            (&[Fixed("Esc")], "Close picker or results"),
        ],
    ),
    (
        "Results & comments",
        &[
            (
                &[Results(Action::Up), Results(Action::Down)],
                "Select a result",
            ),
            (&[Bound(Action::OpenLocation)], "Open peek target in tab"),
            (&[Bound(Action::PopupWider)], "Wider popup"),
            (&[Bound(Action::PopupNarrower)], "Narrower popup"),
            (&[Bound(Action::PopupTaller)], "Taller popup"),
            (&[Bound(Action::PopupShorter)], "Shorter popup"),
        ],
    ),
    (
        "In shortcuts",
        &[
            (&[Bound(Action::Up), Bound(Action::Down)], "Scroll"),
            (
                &[Bound(Action::PageUp), Bound(Action::PageDown)],
                "Page up / down",
            ),
            (&[Bound(Action::FirstLine), Bound(Action::LineStart)], "Top"),
            (&[Bound(Action::LastLine), Bound(Action::LineEnd)], "Bottom"),
            (
                &[Fixed("Esc"), Bound(Action::Help), Bound(Action::Quit)],
                "Close shortcuts",
            ),
        ],
    ),
];

/// A help group resolved against the keymap; rows whose actions are all unbound
/// are dropped, and so are groups left without rows.
struct Group<'k> {
    title: &'static str,
    rows: Vec<(Vec<&'k str>, &'static str)>,
}

fn groups(keys: &Keymap) -> Vec<Group<'_>> {
    GROUPS
        .iter()
        .map(|&(title, entries)| Group {
            title,
            rows: entries
                .iter()
                .filter_map(|&(caps, action)| {
                    let mut labels = Vec::new();
                    for cap in caps {
                        match cap {
                            Fixed(caps) => labels.extend(caps.split_ascii_whitespace()),
                            CommentList(action) => labels.extend(keys.list_labels(*action, true)),
                            Results(action) => labels.extend(keys.list_labels(*action, false)),
                            Bound(action) => {
                                labels.extend(keys.labels(*action).iter().map(String::as_str));
                            }
                        }
                    }
                    (!labels.is_empty()).then_some((labels, action))
                })
                .collect(),
        })
        .filter(|group| !group.rows.is_empty())
        .collect()
}

fn bands<'g, 'k>(
    groups: &'g [Group<'k>],
    columns: usize,
    lines: usize,
) -> impl Iterator<Item = (&'g [Group<'k>], usize)> {
    groups.chunks(columns).map(move |groups| {
        let entries = groups.iter().map(|group| group.rows.len()).max().unwrap();
        (groups, entries * lines + 2) // Heading, shortcuts, then a blank row.
    })
}

struct Sheet {
    columns: usize,
    lines: usize,
    rows: usize,
    visible: usize,
}

impl Sheet {
    fn new(area: Rect, groups: &[Group]) -> Self {
        let columns = if area.width >= 80 { 2 } else { 1 };
        let lines = if area.width < 42 { 2 } else { 1 };
        let rows = bands(groups, columns, lines)
            .map(|(_, height)| height)
            .sum::<usize>()
            - 1;
        Self {
            columns,
            lines,
            rows,
            visible: (area.height.saturating_sub(3) as usize).min(rows),
        }
    }

    fn max_scroll(&self) -> usize {
        self.rows - self.visible
    }
}

pub fn max_scroll(area: Rect, keys: &Keymap) -> usize {
    Sheet::new(area, &groups(keys)).max_scroll()
}

fn shortcut(f: &mut Frame, row: Rect, keys: &[&str], action: &str) {
    // Align actions, allowing extra room for longer shortcuts and aliases.
    let offset = row.width.saturating_sub(25).clamp(12, 16);
    let action_width = Span::raw(action).width() as u16;
    let mut x = row.x;
    for (i, &key) in keys.iter().enumerate() {
        let label = key.fg(palette().accent).bold();
        let width = label.width() as u16;
        // Extra aliases yield to the action text; nothing spills past the row.
        let action_x = (x + width + 3).max(row.x + offset);
        if x + width + 2 > row.right() || (i > 0 && action_x + action_width > row.right()) {
            break;
        }
        let cap = Rect::new(x, row.y, width + 2, 1);
        f.buffer_mut()
            .set_style(cap, Style::new().bg(palette().bar));
        f.render_widget(label, Rect::new(x + 1, row.y, width, 1));
        x += width + 3;
    }
    x = x.max(row.x + offset);
    if x < row.right() {
        f.render_widget(
            action.fg(palette().text),
            Rect::new(x, row.y, row.right() - x, 1),
        );
    }
}

pub(super) fn draw(f: &mut Frame, rect: Rect, scroll: usize, keys: &Keymap) {
    let groups = groups(keys);
    let sheet = Sheet::new(rect, &groups);
    let width = if sheet.columns == 2 { 106 } else { 54 };
    let rect = centered(rect, width, sheet.visible as u16 + 3);
    f.render_widget(Clear, rect);
    let scroll = scroll.min(sheet.max_scroll());
    let end = scroll + sheet.visible;
    let title = if rect.width < 42 {
        "Shortcuts"
    } else {
        "Keyboard shortcuts"
    };
    let inner = panel(f, rect, title, true);
    if sheet.max_scroll() > 0 {
        let progress = format!(" {}–{end} / {} ", scroll + 1, sheet.rows);
        let top = Rect::new(inner.x, rect.y, inner.width - 1, 1);
        f.render_widget(Line::from(progress).fg(palette().text).right_aligned(), top);
    }
    scrollbar(
        f,
        Rect::new(rect.x, inner.y, rect.width, sheet.visible as u16),
        scroll,
        sheet.max_scroll(),
    );

    let stride = inner.width / sheet.columns as u16;
    let mut start = 0;
    for (band, height) in bands(&groups, sheet.columns, sheet.lines) {
        if start >= end {
            break;
        }
        for (i, group) in band.iter().enumerate() {
            let x = inner.x + 1 + i as u16 * stride;
            for index in start.max(scroll)..end.min(start + group.rows.len() * sheet.lines + 1) {
                let row = Rect::new(x, inner.y + (index - scroll) as u16, stride - 2, 1);
                if index == start {
                    f.render_widget(group.title.fg(palette().added).bold(), row);
                } else {
                    let i = index - start - 1;
                    let (keys, action) = &group.rows[i / sheet.lines];
                    if sheet.lines == 1 {
                        shortcut(f, row, keys, action);
                    } else if i % 2 == 0 {
                        shortcut(f, row, keys, "");
                    } else {
                        f.render_widget(action.fg(palette().text), row);
                    }
                }
            }
        }
        start += height;
    }

    let first = |action| keys.labels(action).first().map(String::as_str);
    let mut close = String::new();
    if let Some(help) = first(Action::Help) {
        close.push_str(help);
        close.push(' ');
    }
    close.push_str("Esc");
    if let Some(quit) = first(Action::Quit) {
        close.push(' ');
        close.push_str(quit);
    }
    let mut spans = Vec::with_capacity(4);
    let mut remaining =
        (inner.width as usize).saturating_sub(Span::raw(close.as_str()).width() + 16);
    let mut scroll_keys = String::new();
    for action in [Action::Up, Action::Down, Action::PageUp, Action::PageDown] {
        if let Some(key) = first(action) {
            let width = Span::raw(key).width() + usize::from(!scroll_keys.is_empty());
            if width > remaining {
                break;
            }
            remaining -= width;
            if !scroll_keys.is_empty() {
                scroll_keys.push(' ');
            }
            scroll_keys.push_str(key);
        }
    }
    if !scroll_keys.is_empty() {
        spans.extend([
            scroll_keys.fg(palette().accent).bold(),
            " Scroll   ".fg(palette().text),
        ]);
    }
    spans.extend([
        close.fg(palette().accent).bold(),
        " Close".fg(palette().text),
    ]);
    let hints = Line::from(spans);
    let footer = Rect::new(inner.x, inner.bottom() - 1, inner.width, 1);
    f.render_widget(Paragraph::new(hints).centered().bg(palette().bar), footer);
}

#[cfg(test)]
fn pages(width: u16, keys: &Keymap) -> String {
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, 11)).unwrap();
    let last = max_scroll(Rect::new(0, 0, width, 11), keys);
    let mut pages = String::new();
    for offset in (0..last).step_by(8).chain([usize::MAX]) {
        let frame = terminal.draw(|f| draw(f, f.area(), offset, keys)).unwrap();
        for row in frame.buffer.content.chunks(width as usize) {
            for cell in row {
                pages.push_str(cell.symbol());
            }
            pages.push('\n');
        }
    }
    pages
}

#[test]
fn shortcuts_fit_at_minimum_width_and_column_breakpoint() {
    let keys = Keymap::default();
    for width in [42, 80] {
        let pages = pages(width, &keys);
        for &(title, entries) in GROUPS {
            assert!(pages.contains(title), "{width}: {title}");
            for &(_, action) in entries {
                assert!(pages.contains(action), "{width}: {action}");
            }
        }
        assert!(pages.contains("? Esc q Close"));
    }
}

#[test]
fn scrollbar_marks_the_scroll_position() {
    let keys = Keymap::default();
    let (width, height) = (42, 11);
    let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    let mut thumb = |offset| {
        let frame = terminal.draw(|f| draw(f, f.area(), offset, &keys)).unwrap();
        (0..height).find(|&y| frame.buffer[(width - 1, y)].symbol() == "█")
    };
    let (top, bottom) = (thumb(0), thumb(usize::MAX));
    assert!(top.is_some() && bottom > top);
}

#[test]
fn shortcuts_follow_the_keymap() {
    let config = "[keys]\n\
        peek_definition = \"ctrl+k\"\n\
        references = []\n\
        comment_newline = 'ctrl+t'\n\
        popup_wider = 'F8'\n\
        picker_up = 'ctrl+p'\n\
        help = 'H'\n\
        quit = []\n\
        symbols = [\"alt+shift+f1\", \"alt+shift+f2\", \"alt+shift+f3\", \"alt+shift+f4\", \"alt+shift+f5\"]\n";
    let keys = crate::config::Config::parse(config).unwrap().keys;
    for width in [42, 80, 120] {
        let pages = pages(width, &keys);
        assert!(pages.contains("Ctrl+K"), "{width}");
        assert!(pages.contains("H Esc Close"));
        assert!(pages.contains("Ctrl+T") && !pages.contains("Ctrl+N"));
        assert!(pages.contains("Ctrl+P") && pages.contains("F8"));
        assert!(!pages.contains("Shift+F12"), "{width}");
        assert!(!pages.contains("Peek references"), "{width}");
        assert!(pages.contains("Alt+Shift+F1"), "{width}");
    }
}

#[test]
fn groups_without_bound_shortcuts_are_hidden() {
    let config = "[keys]\n\
        symbols = []\n\
        next_occurrence = []\n\
        prev_occurrence = []\n\
        goto_definition = []\n\
        peek_definition = []\n\
        references = []\n";
    let keys = crate::config::Config::parse(config).unwrap().keys;
    for width in [42, 80] {
        let pages = pages(width, &keys);
        assert!(!pages.contains("Code intelligence"), "{width}");
        assert!(pages.contains("Movement"), "{width}");
    }
}
