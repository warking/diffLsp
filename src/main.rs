mod app;
mod brackets;
mod clipboard;
mod config;
mod git;
mod highlight;
mod lsp;
mod navigation;
mod review;
mod semantic;
mod term;
mod text;
mod theme;
mod ui;
mod workspace;

use anyhow::{Context, Result, bail};
use crossterm::{
    event::{
        self, Event, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
};
use git::{Mode, Repo};
use std::{env, io, path::PathBuf};

const USAGE: &str = "difflsp [-C DIR] [--staged | BASE TIP] [--no-diff] [--no-lsp | --trust]
difflsp --version

Review working changes (index to disk), staged changes (HEAD to index),
or two Git revisions. Git uses PATH. Trusted language servers also search
repository bin directories and can use the local TypeScript SDK.
--trust permits language servers, which may run project code, for this session.
Press ? for keys. Cmd+R requires terminal Super-key forwarding; Ctrl+R also works.";

fn main() -> Result<()> {
    let mut args = env::args().skip(1);
    let mut root = PathBuf::from(".");
    let mut revisions = vec![];
    let mut staged = false;
    let mut show_diff = true;
    let mut trust = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            "-V" | "--version" => {
                // Set by build.rs: the Git tag on HEAD, else the commit hash.
                println!("difflsp {}", env!("DIFFLSP_VERSION"));
                return Ok(());
            }
            "-C" => root = args.next().context("-C requires a directory")?.into(),
            "--staged" | "--cached" => staged = true,
            "--no-diff" => show_diff = false,
            "--trust" => trust = trust.or(Some(true)),
            "--no-lsp" => trust = Some(false),
            _ if arg.starts_with('-') => bail!("Unknown option: {arg}\n{USAGE}"),
            _ => revisions.push(arg),
        }
    }
    let repo = Repo::open(&root)?;
    let mode = match (staged, revisions.as_slice()) {
        (true, []) => Mode::Staged,
        (false, []) => Mode::Working,
        (false, [base, tip]) => repo.between(base, tip)?,
        _ => bail!(USAGE),
    };
    // Load before entering the alternate screen so a config error prints normally.
    let mut config = config::Config::load()?;
    if let Some(theme) = config.theme.take() {
        theme.install();
    }
    workspace::cleanup_abandoned(&env::temp_dir());
    // Dropped after `app`, whose language servers release the snapshots.
    let _deletions = workspace::Deletions;
    let mut app = app::App::new(repo, mode, show_diff, trust, config)?;
    // try_init's panic hook restores the screen; this guard's Drop also runs
    // while unwinding, so the shell gets its keyboard and paste modes back.
    let mut terminal = term::init()?;
    let _modes = Modes::enable();
    run(&mut terminal, &mut app)
}

/// Terminal input modes, disabled again on drop (normal exit or panic).
struct Modes {
    enhanced: bool,
    paste: bool,
}

impl Modes {
    fn enable() -> Self {
        // Kitty disambiguation makes Super+R distinguishable from plain 'r'.
        let enhanced = execute!(
            io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )
        .is_ok();
        let paste = execute!(io::stdout(), event::EnableBracketedPaste).is_ok();
        Self { enhanced, paste }
    }
}

impl Drop for Modes {
    fn drop(&mut self) {
        if self.paste {
            let _ = execute!(io::stdout(), event::DisableBracketedPaste);
        }
        if self.enhanced {
            let _ = execute!(io::stdout(), PopKeyboardEnhancementFlags);
        }
        ratatui::restore();
    }
}

fn handle_event(event: Event, app: &mut app::App, dirty: &mut bool) -> bool {
    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            match app.key(key) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(e) => app.notice = format!("{e:#}"),
            }
            *dirty = true;
        }
        Event::Paste(text) => {
            app.paste(&text);
            *dirty = true;
        }
        Event::Resize(..) => *dirty = true,
        _ => {}
    }
    false
}

fn run(terminal: &mut term::Terminal, app: &mut app::App) -> Result<()> {
    let mut dirty = true;
    loop {
        if app.tick() || dirty {
            terminal.draw(|f| ui::draw(f, app))?;
            dirty = false;
        }
        if event::poll(app.poll_timeout())? && handle_event(event::read()?, app, &mut dirty) {
            return Ok(());
        }
    }
}
