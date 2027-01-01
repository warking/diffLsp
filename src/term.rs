//! The terminal, with two cell styles ratatui lacks: an overline (SGR 53) and a
//! double underline (SGR 21). Cells carry them as modifiers the app never uses
//! otherwise; the backend swaps those for the real sequences. Being part of the
//! cell style, they take part in ratatui's diffing, so a cell redraws when one
//! appears or goes.
//!
//! The backend is also where repository text meets the terminal: control chars
//! in a cell are replaced here, whichever widget drew them.

use crossterm::{
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{EnterAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use ratatui::{
    backend::{ClearType, CrosstermBackend, WindowSize},
    buffer::Cell,
    layout::{Position, Size},
    style::Modifier,
};
use std::{
    borrow::Cow,
    io::{self, Stdout, Write},
    panic,
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU8, Ordering},
    },
    thread,
};

/// A line along the top of the cell.
pub const OVERLINE: Modifier = Modifier::RAPID_BLINK;
/// Two lines along the bottom of the cell; implies an underline.
pub const DOUBLE_UNDERLINE: Modifier = Modifier::SLOW_BLINK;
const EXTRA: Modifier = OVERLINE.union(DOUBLE_UNDERLINE);

pub type Terminal = ratatui::Terminal<Backend<Stdout>>;

/// Only undo modes that were successfully enabled, even on partial startup.
static ACTIVE: AtomicU8 = AtomicU8::new(0);
const RAW: u8 = 1;
const ALTERNATE: u8 = 2;
const KEYBOARD: u8 = 4;
const PASTE: u8 = 8;
/// Panics of worker threads, reported once the screen is the shell's again.
static WORKER_PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Gives the terminal back to the shell when dropped (normal exit or error).
pub struct Session;

impl Drop for Session {
    fn drop(&mut self) {
        restore();
        let mut panics = WORKER_PANICS.lock().unwrap_or_else(PoisonError::into_inner);
        for panic in panics.drain(..) {
            eprintln!("{panic}");
        }
    }
}

/// Leaves the app's modes, once. The keyboard flags belong to the alternate
/// screen, so they go before it does.
fn restore() {
    let modes = ACTIVE.swap(0, Ordering::Relaxed);
    if modes & PASTE != 0 {
        let _ = execute!(io::stdout(), DisableBracketedPaste);
    }
    if modes & KEYBOARD != 0 {
        let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
    }
    if modes & ALTERNATE != 0 {
        ratatui::restore();
    } else if modes & RAW != 0 {
        let _ = disable_raw_mode();
    }
}

/// Enters raw mode, the alternate screen and the app's input modes, until the
/// session drops or the calling thread panics. The app survives a panic in
/// another thread, so that must not touch the screen.
pub fn init() -> io::Result<(Terminal, Session)> {
    let ui = thread::current().id();
    let hook = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        if thread::current().id() == ui {
            restore();
            hook(info);
        } else {
            WORKER_PANICS
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(info.to_string());
        }
    }));
    let session = Session;
    enable_raw_mode()?;
    ACTIVE.store(RAW, Ordering::Relaxed);
    execute!(io::stdout(), EnterAlternateScreen)?;
    ACTIVE.fetch_or(ALTERNATE, Ordering::Relaxed);
    // Kitty disambiguation makes Super+R distinguishable from plain 'r'.
    if execute!(
        io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok()
    {
        ACTIVE.fetch_or(KEYBOARD, Ordering::Relaxed);
    }
    if execute!(io::stdout(), EnableBracketedPaste).is_ok() {
        ACTIVE.fetch_or(PASTE, Ordering::Relaxed);
    }
    let terminal = ratatui::Terminal::new(Backend(CrosstermBackend::new(io::stdout())))?;
    Ok((terminal, session))
}

/// `cell` with a visible one-cell symbol instead of a control char: names,
/// messages and sources must not send the terminal commands.
fn visible(cell: &Cell) -> Cow<'_, Cell> {
    let Some(control) = cell.symbol().chars().find(|&c| crate::text::is_unsafe(c)) else {
        return Cow::Borrowed(cell);
    };
    let mut cell = cell.clone();
    cell.set_char(match control {
        '\0'..='\x1f' => char::from_u32(0x2400 + control as u32).unwrap(),
        '\x7f' => '␡',
        _ => char::REPLACEMENT_CHARACTER,
    });
    Cow::Owned(cell)
}

pub struct Backend<W: Write>(CrosstermBackend<W>);

impl<W: Write> ratatui::backend::Backend for Backend<W> {
    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let cells: Vec<_> = content.map(|(x, y, cell)| (x, y, visible(cell))).collect();
        // Crossterm's draw assumes no attributes on entry and resets them on
        // exit, so an extra style set before a run lasts exactly that run.
        for run in cells.chunk_by(|a, b| a.2.modifier & EXTRA == b.2.modifier & EXTRA) {
            let extra = run[0].2.modifier & EXTRA;
            if extra.is_empty() {
                self.0
                    .draw(run.iter().map(|(x, y, cell)| (*x, *y, &**cell)))?;
                continue;
            }
            if extra.contains(OVERLINE) {
                self.0.write_all(b"\x1b[53m")?;
            }
            let mut strip = EXTRA;
            if extra.contains(DOUBLE_UNDERLINE) {
                // A single underline first, for terminals without double ones.
                self.0.write_all(b"\x1b[4m\x1b[21m")?;
                strip |= Modifier::UNDERLINED;
            }
            let plain: Vec<Cell> = run
                .iter()
                .map(|(_, _, cell)| {
                    let mut cell = Cell::clone(cell);
                    cell.modifier.remove(strip);
                    cell
                })
                .collect();
            self.0.draw(
                run.iter()
                    .zip(&plain)
                    .map(|((x, y, _), cell)| (*x, *y, cell)),
            )?;
        }
        Ok(())
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.0.append_lines(n)
    }
    fn hide_cursor(&mut self) -> io::Result<()> {
        self.0.hide_cursor()
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        self.0.show_cursor()
    }
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.0.get_cursor_position()
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.0.set_cursor_position(position)
    }
    fn clear(&mut self) -> io::Result<()> {
        self.0.clear()
    }
    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.0.clear_region(clear_type)
    }
    fn size(&self) -> io::Result<Size> {
        self.0.size()
    }
    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.0.window_size()
    }
    fn flush(&mut self) -> io::Result<()> {
        ratatui::backend::Backend::flush(&mut self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::Backend as _;

    use std::{cell::RefCell, rc::Rc};

    #[derive(Clone, Default)]
    struct Shared(Rc<RefCell<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn output(cells: &[(u16, Cell)]) -> String {
        let written = Shared::default();
        let mut backend = Backend(CrosstermBackend::new(written.clone()));
        backend
            .draw(cells.iter().map(|(x, cell)| (*x, 0, cell)))
            .unwrap();
        String::from_utf8(written.0.take()).unwrap()
    }

    fn cell(symbol: &'static str, modifier: Modifier) -> Cell {
        let mut cell = Cell::new(symbol);
        cell.modifier = modifier;
        cell
    }

    #[test]
    fn control_chars_never_reach_the_terminal() {
        for modifier in [Modifier::empty(), OVERLINE] {
            let out = output(&[
                (0, cell("\x1b", modifier)),
                (1, cell("]", modifier)),
                (2, cell("\x07", modifier)),
                (3, cell("\u{9b}", modifier)),
                (4, cell("\t", modifier)),
                (5, cell("\x7f", modifier)),
            ]);
            assert!(out.contains("␛]␇\u{fffd}␉␡"), "{out:?}");
            assert!(!out.contains("\x1b]"), "{out:?}");
        }
    }

    #[test]
    fn extra_styles_become_their_own_sequences_and_end_with_their_run() {
        let out = output(&[
            (0, cell("a", Modifier::empty())),
            (1, cell("b", OVERLINE | Modifier::UNDERLINED)),
            (
                2,
                cell("c", OVERLINE | DOUBLE_UNDERLINE | Modifier::UNDERLINED),
            ),
            (3, cell("d", Modifier::empty())),
        ]);
        // No blink reaches the terminal (SGR 5 or 6).
        assert!(
            !out.contains("\x1b[5m") && !out.contains("\x1b[6m"),
            "{out:?}"
        );
        let a = out.find('a').unwrap();
        let b = out.find('b').unwrap();
        let c = out.find('c').unwrap();
        let d = out.find('d').unwrap();
        assert!(!out[..a].contains("\x1b[53m"));
        // b: overline and crossterm's own single underline.
        let before_b = &out[a..b];
        assert!(before_b.contains("\x1b[53m") && before_b.contains("\x1b[4m"));
        assert!(!before_b.contains("\x1b[21m"));
        // c: overline, then the double underline replacing the single one.
        let before_c = &out[b..c];
        assert!(before_c.contains("\x1b[53m") && before_c.contains("\x1b[4m\x1b[21m"));
        // d: drawn after a reset, without either.
        let before_d = &out[c..d];
        assert!(before_d.contains("\x1b[0m") && !before_d.contains("\x1b[53m"));
    }
}
