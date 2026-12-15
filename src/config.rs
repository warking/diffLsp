//! User configuration: key bindings, current-line and symbol highlighting and popup size.

use anyhow::{Context as _, anyhow, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;
use std::fmt::Write as _;
use std::path::PathBuf;

#[derive(Default)]
pub struct Config {
    pub keys: Keymap,
    pub current_line: CurrentLine,
    pub symbol_highlight: SymbolHighlight,
    pub popup: PopupSize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PopupSize {
    pub width: u16,
    pub height: u16,
}

impl Default for PopupSize {
    fn default() -> Self {
        Self {
            width: 70,
            height: 70,
        }
    }
}

impl PopupSize {
    const MIN: u16 = 40;
    pub const MAX: u16 = 80;

    fn configure(&mut self, table: &toml::Table) -> anyhow::Result<()> {
        for (key, value) in table {
            let axis = match key.as_str() {
                "width" => &mut self.width,
                "height" => &mut self.height,
                _ => bail!("unknown setting `popup.{key}`"),
            };
            *axis = value
                .as_integer()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| (Self::MIN..=Self::MAX).contains(n))
                .with_context(|| {
                    format!(
                        "popup.{key} must be an integer from {} to {}",
                        Self::MIN,
                        Self::MAX
                    )
                })?;
        }
        Ok(())
    }

    pub fn resize(&mut self, key: KeyCode) -> anyhow::Result<()> {
        let axis = match key {
            KeyCode::Left | KeyCode::Right => &mut self.width,
            KeyCode::Up | KeyCode::Down => &mut self.height,
            _ => unreachable!(),
        };
        let delta = if matches!(key, KeyCode::Right | KeyCode::Up) {
            5
        } else {
            -5
        };
        let next = axis
            .saturating_add_signed(delta)
            .clamp(Self::MIN, Self::MAX);
        if next == *axis {
            return Ok(());
        }
        *axis = next;
        let path = Config::path().context("Cannot save popup size: no config directory")?;
        self.save(&path)
            .with_context(|| format!("Saving popup size to {}", path.display()))
    }

    fn save(self, path: &std::path::Path) -> anyhow::Result<()> {
        use std::{fs, io::Write};
        use toml_edit::{DocumentMut, Value};
        // Follow a dotfiles symlink without replacing the link on atomic rename.
        let target = if path.is_symlink() {
            path.canonicalize()?
        } else {
            path.to_owned()
        };
        let dir = target.parent().context("Missing config directory")?;
        fs::create_dir_all(dir)?;
        let mut doc = match fs::read_to_string(&target) {
            Ok(text) => text.parse::<DocumentMut>()?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => DocumentMut::new(),
            Err(e) => return Err(e.into()),
        };
        let table = doc
            .entry("popup")
            .or_insert(toml_edit::table())
            .as_table_like_mut()
            .context("popup must be a table")?;
        for (key, n) in [("width", self.width), ("height", self.height)] {
            let mut value = Value::from(i64::from(n));
            if let Some(old) = table.get_mut(key).and_then(toml_edit::Item::as_value_mut) {
                *value.decor_mut() = old.decor().clone();
                *old = value;
            } else {
                table.insert(key, toml_edit::Item::Value(value));
            }
        }
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        write!(file, "{doc}")?;
        file.persist(target)?;
        Ok(())
    }
}

#[derive(Default, Clone, Copy)]
pub enum LineStyle {
    #[default]
    Underline,
    WholeLine,
}

#[derive(Default, Clone, Copy)]
pub struct CurrentLine {
    pub style: LineStyle,
    pub color: Option<Color>,
}

/// `#RRGGBB` or a color name, for the setting `name`.
fn color(value: &toml::Value, name: &str) -> anyhow::Result<Color> {
    value
        .as_str()
        .filter(|s| s.is_ascii())
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("`{name}` must be a color like \"#72D3EB\" or \"cyan\""))
}

impl CurrentLine {
    fn configure(&mut self, table: &toml::Table) -> anyhow::Result<()> {
        for (key, value) in table {
            match key.as_str() {
                "style" => {
                    self.style = match value.as_str() {
                        Some("underline") => LineStyle::Underline,
                        Some("whole_line") => LineStyle::WholeLine,
                        _ => bail!("`current_line.style` must be `underline` or `whole_line`"),
                    };
                }
                "color" => self.color = Some(color(value, "current_line.color")?),
                _ => bail!("unknown setting `current_line.{key}`"),
            }
        }
        Ok(())
    }
}

/// Occurrences of the symbol under the cursor. Unset colors use the theme's.
#[derive(Clone, Copy)]
pub struct SymbolHighlight {
    pub background: Option<Color>,
    /// Background of the occurrence under the cursor.
    pub current_background: Option<Color>,
    /// The box edges and the text inside them.
    pub border: Option<Color>,
    /// Lines above and below each occurrence.
    pub boxed: bool,
}

impl Default for SymbolHighlight {
    fn default() -> Self {
        Self {
            background: None,
            current_background: None,
            border: None,
            boxed: true,
        }
    }
}

impl SymbolHighlight {
    fn configure(&mut self, table: &toml::Table) -> anyhow::Result<()> {
        for (key, value) in table {
            let name = format!("symbol_highlight.{key}");
            match key.as_str() {
                "background" => self.background = Some(color(value, &name)?),
                "current_background" => self.current_background = Some(color(value, &name)?),
                "border" => self.border = Some(color(value, &name)?),
                "box" => {
                    self.boxed = value
                        .as_bool()
                        .with_context(|| format!("`{name}` must be true or false"))?;
                }
                _ => bail!("unknown setting `{name}`"),
            }
        }
        Ok(())
    }
}

impl Config {
    /// `$XDG_CONFIG_HOME/diffLsp/config.toml`, else `~/.config/diffLsp/config.toml`.
    /// `None` if neither `HOME` nor `XDG_CONFIG_HOME` is set.
    fn path() -> Option<PathBuf> {
        let nonempty = |name| std::env::var_os(name).filter(|value| !value.is_empty());
        let base = nonempty("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| nonempty("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(base.join("diffLsp").join("config.toml"))
    }

    /// Loads the config file; a missing file yields the defaults.
    pub fn load() -> anyhow::Result<Config> {
        let Some(path) = Self::path() else {
            return Ok(Config::default());
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Config::default());
            }
            Err(e) => return Err(anyhow!("{}: {e}", path.display())),
        };
        // One flat message so `{}` and `{:#}` both show the path and the cause.
        Self::parse(&text).map_err(|e| anyhow!("{}: {e:#}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Config> {
        let table: toml::Table = text.parse().context("invalid TOML")?;
        let mut config = Config::default();
        for (section, value) in &table {
            let toml::Value::Table(settings) = value else {
                bail!("`{section}` must be a table");
            };
            match section.as_str() {
                "keys" => config.keys.configure(settings)?,
                "current_line" => config.current_line.configure(settings)?,
                "symbol_highlight" => config.symbol_highlight.configure(settings)?,
                "popup" => config.popup.configure(settings)?,
                _ => bail!("unknown section `{section}`"),
            }
        }
        Ok(config)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Context {
    Normal,
    Comments,
}

macro_rules! actions {
    ($($variant:ident $name:literal $context:ident [$($key:literal),*];)*) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum Action { $($variant),* }

        impl Action {
            const ALL: &'static [Action] = &[$(Action::$variant),*];

            /// The snake_case name used in the config file.
            fn name(self) -> &'static str {
                match self { $(Action::$variant => $name),* }
            }

            fn context(self) -> Context {
                match self { $(Action::$variant => Context::$context),* }
            }

            fn defaults(self) -> &'static [&'static str] {
                match self { $(Action::$variant => &[$($key),*]),* }
            }
        }
    };
}

actions! {
    Worktree "worktree" Normal ["1"];
    Staged "staged" Normal ["2"];
    Branches "branches" Normal ["3"];
    Commits "commits" Normal ["4"];
    Stashes "stashes" Normal ["5"];
    WorktreeBase "worktree_base" Normal ["B"];
    FindFile "find_file" Normal ["/"];
    Refresh "refresh" Normal ["r", "R"];
    Commit "commit" Normal ["c"];
    Help "help" Normal ["?"];
    Quit "quit" Normal ["q"];
    NextPane "next_pane" Normal ["tab"];
    PrevPane "prev_pane" Normal ["shift+tab"];
    ToggleDiff "toggle_diff" Normal ["D"];
    ToggleFiles "toggle_files" Normal ["cmd+b"];
    GrowPane "grow_pane" Normal ["ctrl+cmd+=", "ctrl+cmd++"];
    ShrinkPane "shrink_pane" Normal ["ctrl+cmd+-"];
    ResetPanes "reset_panes" Normal ["ctrl+cmd+0"];
    Down "down" Normal ["j", "down"];
    Up "up" Normal ["k", "up"];
    Left "left" Normal ["h", "left"];
    Right "right" Normal ["l", "right"];
    HalfPageDown "half_page_down" Normal ["d"];
    HalfPageUp "half_page_up" Normal ["u"];
    PageDown "page_down" Normal ["pagedown"];
    PageUp "page_up" Normal ["pageup"];
    NextWord "next_word" Normal ["w"];
    PrevWord "prev_word" Normal ["b"];
    FirstLine "first_line" Normal ["g"];
    LastLine "last_line" Normal ["G"];
    LineStart "line_start" Normal ["0", "home"];
    LineEnd "line_end" Normal ["$", "end"];
    MatchBracket "match_bracket" Normal ["ctrl+m", "%"];
    NextHunk "next_hunk" Normal ["]"];
    PrevHunk "prev_hunk" Normal ["["];
    Search "search" Normal ["ctrl+f", "cmd+f"];
    SearchNext "search_next" Normal ["n"];
    SearchPrev "search_prev" Normal ["N"];
    GotoLine "goto_line" Normal ["ctrl+g", "cmd+g"];
    Symbols "symbols" Normal ["s", "ctrl+r", "cmd+r"];
    NextOccurrence "next_occurrence" Normal ["alt+g"];
    PrevOccurrence "prev_occurrence" Normal ["alt+shift+g"];
    PeekDefinition "peek_definition" Normal ["F11"];
    References "references" Normal ["F12"];
    Stage "stage" Normal ["space"];
    Select "select" Normal ["v"];
    Comment "comment" Normal ["a"];
    Comments "comments" Normal ["C"];
    CommentEdit "comment_edit" Comments ["e"];
    CommentDelete "comment_delete" Comments ["x", "delete"];
    CommentCopy "comment_copy" Comments ["y"];
}

/// A normalized key: `Char` never carries SHIFT (it is folded into the
/// character), `BackTab` never carries SHIFT, and META is stored as SUPER.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Key {
    code: KeyCode,
    mods: KeyModifiers,
}

impl Key {
    fn new(code: KeyCode, mods: KeyModifiers) -> Self {
        let mut mods = mods
            & (KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SHIFT
                | KeyModifiers::SUPER);
        let code = match code {
            KeyCode::Char(c) => {
                let c = if mods.contains(KeyModifiers::SHIFT) && c.is_lowercase() {
                    c.to_uppercase().next().unwrap_or(c)
                } else {
                    c
                };
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::Char(c)
            }
            KeyCode::Tab | KeyCode::BackTab
                if code == KeyCode::BackTab || mods.contains(KeyModifiers::SHIFT) =>
            {
                mods.remove(KeyModifiers::SHIFT);
                KeyCode::BackTab
            }
            code => code,
        };
        Self { code, mods }
    }

    fn from_event(event: &KeyEvent) -> Self {
        let mut mods = event.modifiers;
        if mods.contains(KeyModifiers::META) {
            mods.insert(KeyModifiers::SUPER);
        }
        Self::new(event.code, mods)
    }

    fn parse(spec: &str) -> anyhow::Result<Self> {
        let (prefix, key) = match spec.rsplit_once('+') {
            // "ctrl++" and "+" name the plus key itself.
            Some((prefix, "")) if prefix.is_empty() || prefix.ends_with('+') => {
                (prefix.strip_suffix('+').unwrap_or(prefix), "+")
            }
            Some((prefix, key)) => (prefix, key),
            None => ("", spec),
        };
        let bad = || anyhow!("invalid key `{spec}`");
        let mut mods = KeyModifiers::NONE;
        if !prefix.is_empty() {
            for word in prefix.split('+') {
                mods |= match word.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => KeyModifiers::CONTROL,
                    "alt" | "option" | "opt" => KeyModifiers::ALT,
                    "shift" => KeyModifiers::SHIFT,
                    "cmd" | "super" | "command" => KeyModifiers::SUPER,
                    _ => return Err(bad()),
                };
            }
        }
        let mut chars = key.chars();
        let code = match (chars.next(), chars.next()) {
            (None, _) => return Err(bad()),
            (Some(c), None) => KeyCode::Char(c),
            _ => match key.to_ascii_lowercase().as_str() {
                "tab" => KeyCode::Tab,
                "space" => KeyCode::Char(' '),
                "enter" => KeyCode::Enter,
                "esc" => KeyCode::Esc,
                "backspace" => KeyCode::Backspace,
                "delete" | "del" => KeyCode::Delete,
                "insert" => KeyCode::Insert,
                "home" => KeyCode::Home,
                "end" => KeyCode::End,
                "pageup" => KeyCode::PageUp,
                "pagedown" => KeyCode::PageDown,
                "up" => KeyCode::Up,
                "down" => KeyCode::Down,
                "left" => KeyCode::Left,
                "right" => KeyCode::Right,
                name => match name.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()) {
                    Some(n @ 1..=24) => KeyCode::F(n),
                    _ => return Err(bad()),
                },
            },
        };
        // Shift only changes letters; elsewhere event normalization drops it, so
        // `shift+1` would silently mean `1`.
        if let KeyCode::Char(c) = code
            && mods.contains(KeyModifiers::SHIFT)
            && !(c.is_lowercase() || c.is_uppercase())
        {
            bail!(
                "invalid key `{spec}`: shift only combines with letters and named keys; \
                 write the shifted character instead, e.g. `!`"
            );
        }
        let key = Self::new(code, mods);
        let reserved = match key.code {
            KeyCode::Esc | KeyCode::Enter => key.mods.is_empty(),
            KeyCode::Char('c') => key.mods == KeyModifiers::CONTROL,
            _ => false,
        };
        if reserved {
            bail!("key `{spec}` is reserved");
        }
        Ok(key)
    }

    fn label(self) -> String {
        let mut label = String::new();
        let mut mods = self.mods;
        if let KeyCode::Char(c) = self.code
            && !mods.is_empty()
            && c.is_uppercase()
        {
            mods.insert(KeyModifiers::SHIFT);
        }
        if self.code == KeyCode::BackTab {
            mods.insert(KeyModifiers::SHIFT);
        }
        for (flag, name) in [
            (KeyModifiers::CONTROL, "Ctrl+"),
            (KeyModifiers::ALT, "Alt+"),
            (KeyModifiers::SHIFT, "Shift+"),
            (KeyModifiers::SUPER, "Cmd+"),
        ] {
            if mods.contains(flag) {
                label.push_str(name);
            }
        }
        match self.code {
            KeyCode::Char(' ') => label.push_str("Space"),
            KeyCode::Char(c) if !self.mods.is_empty() => label.extend(c.to_uppercase()),
            KeyCode::Char(c) => label.push(c),
            KeyCode::F(n) => _ = write!(label, "F{n}"),
            KeyCode::Tab | KeyCode::BackTab => label.push_str("Tab"),
            KeyCode::Enter => label.push_str("Enter"),
            KeyCode::Esc => label.push_str("Esc"),
            KeyCode::Backspace => label.push_str("Backspace"),
            KeyCode::Delete => label.push_str("Delete"),
            KeyCode::Insert => label.push_str("Insert"),
            KeyCode::Home => label.push_str("Home"),
            KeyCode::End => label.push_str("End"),
            KeyCode::PageUp => label.push_str("PageUp"),
            KeyCode::PageDown => label.push_str("PageDown"),
            KeyCode::Up => label.push('↑'),
            KeyCode::Down => label.push('↓'),
            KeyCode::Left => label.push('←'),
            KeyCode::Right => label.push('→'),
            code => _ = write!(label, "{code:?}"),
        }
        label
    }
}

#[derive(Clone)]
pub struct Keymap {
    /// Bindings indexed by `Action as usize`.
    bindings: Vec<Vec<Key>>,
    /// `labels[a][i]` is the label of `bindings[a][i]`; kept in sync by `relabel`.
    labels: Vec<Vec<String>>,
}

impl Default for Keymap {
    fn default() -> Self {
        let bindings = Action::ALL
            .iter()
            .map(|action| {
                action
                    .defaults()
                    .iter()
                    .map(|spec| Key::parse(spec).expect("valid default key"))
                    .collect()
            })
            .collect();
        let mut keymap = Self {
            bindings,
            labels: Vec::new(),
        };
        keymap.relabel();
        keymap
    }
}

impl Keymap {
    pub fn action(&self, context: Context, event: &KeyEvent) -> Option<Action> {
        let key = Key::from_event(event);
        Action::ALL.iter().copied().find(|&action| {
            action.context() == context && self.bindings[action as usize].contains(&key)
        })
    }

    /// Labels of all bindings, e.g. `["s", "Ctrl+R", "Cmd+R"]`; empty if unbound.
    pub fn labels(&self, action: Action) -> &[String] {
        &self.labels[action as usize]
    }

    /// First label or "—" if unbound; for compact footers.
    pub fn label(&self, action: Action) -> &str {
        self.labels(action).first().map_or("—", String::as_str)
    }

    fn relabel(&mut self) {
        self.labels = self
            .bindings
            .iter()
            .map(|keys| keys.iter().map(|key| key.label()).collect())
            .collect();
    }

    fn configure(&mut self, table: &toml::Table) -> anyhow::Result<()> {
        let mut configured: Vec<(Action, Vec<Key>)> = Vec::new();
        for (name, value) in table {
            let action = Action::ALL
                .iter()
                .copied()
                .find(|action| action.name() == name)
                .ok_or_else(|| anyhow!("unknown action `{name}`"))?;
            let specs: Vec<&str> = match value {
                toml::Value::String(spec) => vec![spec],
                toml::Value::Array(items) => items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .ok_or_else(|| anyhow!("`{name}`: keys must be strings"))
                    })
                    .collect::<anyhow::Result<_>>()?,
                _ => bail!("`{name}`: expected a key string or an array of key strings"),
            };
            let mut keys = Vec::with_capacity(specs.len());
            for spec in specs {
                let key = Key::parse(spec).with_context(|| format!("`{name}`"))?;
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            for (other, other_keys) in &configured {
                if other.context() != action.context() {
                    continue;
                }
                if let Some(key) = keys.iter().find(|key| other_keys.contains(key)) {
                    bail!(
                        "`{}` and `{}` are both bound to {}",
                        other.name(),
                        action.name(),
                        key.label()
                    );
                }
            }
            configured.push((action, keys));
        }
        for &action in Action::ALL {
            if configured.iter().any(|(a, _)| *a == action) {
                continue;
            }
            // User bindings win over another action's defaults.
            self.bindings[action as usize].retain(|key| {
                !configured
                    .iter()
                    .any(|(a, keys)| a.context() == action.context() && keys.contains(key))
            });
        }
        for (action, keys) in configured {
            self.bindings[action as usize] = keys;
        }
        self.relabel();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyEventKind, KeyEventState};

    fn event(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    fn normal(keys: &Keymap, code: KeyCode, modifiers: KeyModifiers) -> Option<Action> {
        keys.action(Context::Normal, &event(code, modifiers))
    }

    fn error(text: &str) -> String {
        format!("{:#}", Config::parse(text).err().expect("parse error"))
    }

    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;
    const ALT: KeyModifiers = KeyModifiers::ALT;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const NONE: KeyModifiers = KeyModifiers::NONE;

    #[test]
    fn pane_and_bracket_defaults_match_terminal_events() {
        let keys = Keymap::default();
        let cmd = KeyModifiers::SUPER;
        let ctrl_cmd = CTRL | cmd;
        // Kitty reports Ctrl+Cmd+Shift+= as `=` with Shift; legacy input sends `+`.
        for (code, mods, action) in [
            (KeyCode::Char('='), ctrl_cmd, Action::GrowPane),
            (KeyCode::Char('='), ctrl_cmd | SHIFT, Action::GrowPane),
            (KeyCode::Char('+'), ctrl_cmd, Action::GrowPane),
            (KeyCode::Char('-'), ctrl_cmd, Action::ShrinkPane),
            (KeyCode::Char('0'), ctrl_cmd, Action::ResetPanes),
            (KeyCode::Char('b'), cmd, Action::ToggleFiles),
            (KeyCode::Char('m'), CTRL, Action::MatchBracket),
            (KeyCode::Char('%'), SHIFT, Action::MatchBracket),
        ] {
            assert_eq!(normal(&keys, code, mods), Some(action), "{code:?} {mods:?}");
        }
        // Plain `b` and `0` keep their movement meanings.
        assert_eq!(
            normal(&keys, KeyCode::Char('b'), NONE),
            Some(Action::PrevWord)
        );
        assert_eq!(
            normal(&keys, KeyCode::Char('0'), NONE),
            Some(Action::LineStart)
        );
    }

    #[test]
    fn rejects_invalid_current_line_settings() {
        for (key, value) in [
            ("style", "'bold'"),
            ("color", "'#12ZZ00'"),
            ("color", "42"),
            ("colour", "'blue'"),
        ] {
            let message = error(&format!("[current_line]\n{key} = {value}"));
            assert!(
                message.contains(&format!("current_line.{key}")),
                "{message}"
            );
        }
    }

    #[test]
    fn symbol_highlight_settings_parse_and_reject_mistakes() {
        let config = Config::parse(
            "[symbol_highlight]\nbackground = '#102030'\ncurrent_background = 'cyan'\nborder = '#FFFFFF'\nbox = false\n",
        )
        .unwrap()
        .symbol_highlight;
        assert_eq!(config.background, Some(Color::Rgb(0x10, 0x20, 0x30)));
        assert_eq!(config.current_background, Some(Color::Cyan));
        assert_eq!(config.border, Some(Color::Rgb(255, 255, 255)));
        assert!(!config.boxed);
        assert!(Config::parse("").unwrap().symbol_highlight.boxed);
        for (key, value) in [
            ("background", "'#12ZZ00'"),
            ("border", "1"),
            ("box", "'yes'"),
            ("fill", "'blue'"),
        ] {
            let message = error(&format!("[symbol_highlight]\n{key} = {value}"));
            assert!(
                message.contains(&format!("symbol_highlight.{key}")),
                "{message}"
            );
        }
    }

    #[test]
    fn parses_defaults() {
        let keys = Config::parse("").unwrap().keys;
        assert_eq!(normal(&keys, KeyCode::Char('j'), NONE), Some(Action::Down));
        assert_eq!(normal(&keys, KeyCode::Down, NONE), Some(Action::Down));
        assert_eq!(
            normal(&keys, KeyCode::F(11), NONE),
            Some(Action::PeekDefinition)
        );
        assert_eq!(normal(&keys, KeyCode::Char(' '), NONE), Some(Action::Stage));
        assert_eq!(normal(&keys, KeyCode::Char('e'), NONE), None);
        let comment = |code| keys.action(Context::Comments, &event(code, NONE));
        assert_eq!(comment(KeyCode::Delete), Some(Action::CommentDelete));
        assert_eq!(comment(KeyCode::Char('j')), None);
        let keys = Config::parse("[keys]\n").unwrap().keys;
        assert_eq!(normal(&keys, KeyCode::Char('q'), NONE), Some(Action::Quit));
    }

    #[test]
    fn override_replaces_defaults() {
        let keys =
            Config::parse("[keys]\nsymbols = \"ctrl+t\"\nreferences = [\"F12\", \"shift+F12\"]\n")
                .unwrap()
                .keys;
        assert_eq!(keys.labels(Action::Symbols), ["Ctrl+T"]);
        assert_eq!(normal(&keys, KeyCode::Char('s'), NONE), None);
        assert_eq!(
            normal(&keys, KeyCode::Char('t'), CTRL),
            Some(Action::Symbols)
        );
        assert_eq!(
            normal(&keys, KeyCode::F(12), SHIFT),
            Some(Action::References)
        );
        assert_eq!(keys.labels(Action::References), ["F12", "Shift+F12"]);
    }

    #[test]
    fn configured_key_steals_default() {
        let keys = Config::parse("[keys]\npeek_definition = [\"d\", \"F11\"]\n")
            .unwrap()
            .keys;
        assert_eq!(
            normal(&keys, KeyCode::Char('d'), NONE),
            Some(Action::PeekDefinition)
        );
        assert!(keys.labels(Action::HalfPageDown).is_empty());
        assert_eq!(keys.label(Action::HalfPageDown), "—");
        // Other contexts keep their defaults.
        let keys = Config::parse("[keys]\nfirst_line = \"e\"\n").unwrap().keys;
        assert_eq!(keys.labels(Action::CommentEdit), ["e"]);
        assert_eq!(keys.labels(Action::FirstLine), ["e"]);
    }

    #[test]
    fn empty_array_unbinds() {
        let keys = Config::parse("[keys]\nhalf_page_down = []\n").unwrap().keys;
        assert_eq!(normal(&keys, KeyCode::Char('d'), NONE), None);
        assert!(keys.labels(Action::HalfPageDown).is_empty());
    }

    #[test]
    fn popup_size_round_trip_preserves_comments_and_keys() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("diffLsp/config.toml");
        let size = PopupSize {
            width: 80,
            height: 40,
        };
        size.save(&path)?;
        assert_eq!(Config::parse(&std::fs::read_to_string(&path)?)?.popup, size);
        let keys = "# custom keys\n[keys]\nquit = 'z'\n";
        std::fs::write(&path, format!("{keys}\n[popup]\nwidth = 60 # preferred\n"))?;
        size.save(&path)?;
        let text = std::fs::read_to_string(&path)?;
        assert!(text.contains(keys) && text.contains("width = 80 # preferred"));
        assert_eq!(Config::parse(&text)?.popup, size);
        assert!(Config::parse("[popup]\nheight = 81").is_err());
        assert!(Config::parse("[popup]\nwidth = 39").is_err());
        Ok(())
    }

    #[test]
    fn rejects_bad_configs() {
        let conflict = error("[keys]\nsymbols = \"x\"\nreferences = [\"F12\", \"x\"]\n");
        assert!(
            conflict.contains("symbols") && conflict.contains("references"),
            "{conflict}"
        );
        assert!(conflict.contains('x'), "{conflict}");
        // Separate contexts may share a key.
        Config::parse("[keys]\nsymbols = \"x\"\ncomment_delete = \"x\"\n").unwrap();
        assert!(error("[keys]\nfly = \"f\"\n").contains("fly"));
        assert!(error("[colors]\n").contains("colors"));
        assert!(error("keys = 1\n").contains("keys"));
        assert!(error("[keys]\nquit = \"hyper+q\"\n").contains("hyper+q"));
        assert!(error("[keys]\nquit = 1\n").contains("quit"));
        assert!(error("[keys\n").contains("TOML"));
        for reserved in ["esc", "Enter", "ctrl+c", "Control+c"] {
            let message = error(&format!("[keys]\nquit = \"{reserved}\"\n"));
            assert!(
                message.contains("reserved") && message.contains(reserved),
                "{message}"
            );
        }
        // Ctrl+Shift+C is not Ctrl+C.
        Config::parse("[keys]\nquit = \"ctrl+shift+c\"\n").unwrap();
    }

    #[test]
    fn rejects_shift_with_non_letters() {
        for spec in [
            "shift+1",
            "shift+=",
            "shift+space",
            "ctrl+shift+-",
            "Shift+!",
        ] {
            let message = error(&format!("[keys]\nquit = \"{spec}\"\n"));
            assert!(
                message.contains(spec) && message.contains("shifted character"),
                "{message}"
            );
        }
        // Letters and named keys still take shift.
        let keys = Config::parse("[keys]\nquit = [\"shift+tab\", \"alt+shift+q\", \"shift+F3\"]\n")
            .unwrap()
            .keys;
        assert_eq!(
            keys.labels(Action::Quit),
            ["Shift+Tab", "Alt+Shift+Q", "Shift+F3"]
        );
        assert_eq!(normal(&keys, KeyCode::BackTab, NONE), Some(Action::Quit));
        assert_eq!(normal(&keys, KeyCode::Tab, SHIFT), Some(Action::Quit));
    }

    #[test]
    fn normalizes_shifted_characters() {
        let keys = Config::parse("[keys]\nfirst_line = \"shift+g\"\nlast_line = \"z\"\n")
            .unwrap()
            .keys;
        assert_eq!(
            normal(&keys, KeyCode::Char('G'), NONE),
            Some(Action::FirstLine)
        );
        assert_eq!(
            normal(&keys, KeyCode::Char('G'), SHIFT),
            Some(Action::FirstLine)
        );
        assert_eq!(
            normal(&keys, KeyCode::Char('g'), SHIFT),
            Some(Action::FirstLine)
        );
        assert_eq!(normal(&keys, KeyCode::Char('g'), NONE), None);
        assert_eq!(keys.labels(Action::FirstLine), ["G"]);

        let keys = Keymap::default();
        assert_eq!(
            normal(&keys, KeyCode::Char('G'), ALT),
            Some(Action::PrevOccurrence)
        );
        assert_eq!(
            normal(&keys, KeyCode::Char('g'), ALT | SHIFT),
            Some(Action::PrevOccurrence)
        );
        assert_eq!(
            normal(&keys, KeyCode::Char('g'), ALT),
            Some(Action::NextOccurrence)
        );
        assert_eq!(
            normal(&keys, KeyCode::BackTab, SHIFT),
            Some(Action::PrevPane)
        );
        assert_eq!(
            normal(&keys, KeyCode::BackTab, NONE),
            Some(Action::PrevPane)
        );
        assert_eq!(normal(&keys, KeyCode::Tab, NONE), Some(Action::NextPane));
        assert_eq!(
            normal(&keys, KeyCode::Char('f'), KeyModifiers::META),
            Some(Action::Search)
        );
        assert_eq!(
            normal(&keys, KeyCode::Char('$'), SHIFT),
            Some(Action::LineEnd)
        );

        let keys = Config::parse("[keys]\nsearch = \"Ctrl+F\"\ngoto_line = \"ctrl+f\"\n")
            .unwrap()
            .keys;
        assert_eq!(
            normal(&keys, KeyCode::Char('F'), CTRL | SHIFT),
            Some(Action::Search)
        );
        assert_eq!(
            normal(&keys, KeyCode::Char('f'), CTRL | SHIFT),
            Some(Action::Search)
        );
        assert_eq!(
            normal(&keys, KeyCode::Char('f'), CTRL),
            Some(Action::GotoLine)
        );
    }

    #[test]
    fn labels_are_readable() {
        let keys = Keymap::default();
        assert_eq!(keys.labels(Action::Symbols), ["s", "Ctrl+R", "Cmd+R"]);
        assert_eq!(keys.labels(Action::NextOccurrence), ["Alt+G"]);
        assert_eq!(keys.labels(Action::PrevOccurrence), ["Alt+Shift+G"]);
        assert_eq!(keys.labels(Action::LastLine), ["G"]);
        assert_eq!(keys.labels(Action::LineEnd), ["$", "End"]);
        assert_eq!(keys.labels(Action::Down), ["j", "↓"]);
        assert_eq!(keys.labels(Action::Stage), ["Space"]);
        assert_eq!(keys.labels(Action::PrevPane), ["Shift+Tab"]);
        assert_eq!(keys.labels(Action::PageDown), ["PageDown"]);
        assert_eq!(keys.labels(Action::CommentDelete), ["x", "Delete"]);
        assert_eq!(keys.label(Action::PeekDefinition), "F11");
        let keys = Config::parse("[keys]\nsearch = \"Ctrl+F\"\nstage = \"ctrl++\"\n")
            .unwrap()
            .keys;
        assert_eq!(keys.labels(Action::Search), ["Ctrl+Shift+F"]);
        assert_eq!(keys.labels(Action::Stage), ["Ctrl++"]);
        assert_eq!(keys.label(Action::Stage), "Ctrl++");
    }
}
