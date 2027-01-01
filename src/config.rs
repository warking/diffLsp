//! Startup preferences. Appearance belongs to the selected theme.

pub mod lsp;
use crate::{
    app::{BranchFilter, SymbolOrder},
    clipboard::Clipboard,
    theme::Theme,
};

use anyhow::{Context as _, anyhow, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Default)]
pub struct Config {
    pub keys: Keymap,
    pub theme: Option<Theme>,
    pub view: View,
    pub lsp: lsp::Lsp,
    pub popup: PopupSize,
    pub clipboard: Clipboard,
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

    /// Adjusts width or height by one step; returns whether the size changed.
    pub fn step(&mut self, action: Action) -> bool {
        let (axis, delta) = match action {
            Action::PopupWider => (&mut self.width, 5),
            Action::PopupNarrower => (&mut self.width, -5),
            Action::PopupTaller => (&mut self.height, 5),
            Action::PopupShorter => (&mut self.height, -5),
            _ => unreachable!(),
        };
        let next = axis
            .saturating_add_signed(delta)
            .clamp(Self::MIN, Self::MAX);
        if next == *axis {
            return false;
        }
        *axis = next;
        true
    }

    pub fn save_config(self, path: Option<&Path>) -> anyhow::Result<PathBuf> {
        let path = match path {
            Some(path) => path.to_owned(),
            None => Config::path().context("Cannot save popup size: no config directory")?,
        };
        self.save(&path)
            .with_context(|| format!("Saving popup size to {}", path.display()))?;
        Ok(path)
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
        // The temporary file is private (0600): keep the config's own mode.
        if let Ok(meta) = fs::metadata(&target) {
            file.as_file().set_permissions(meta.permissions())?;
        }
        file.persist(target)?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum ConnectorRenderer {
    Auto,
    Cells,
    Kitty,
}

#[derive(Clone, Copy)]
pub struct View {
    pub show_files: bool,
    pub show_diff: bool,
    pub show_connectors: bool,
    pub connector_renderer: ConnectorRenderer,
    pub fold_unchanged: bool,
    pub fold_context: usize,
    pub files_width: Option<u16>,
    pub diff_height: Option<u16>,
    pub split: u16,
    pub branch_filter: BranchFilter,
    pub symbol_order: SymbolOrder,
    pub watch_interval: Duration,
    pub preview_delay: Duration,
}

impl Default for View {
    fn default() -> Self {
        Self {
            show_files: true,
            show_diff: true,
            show_connectors: true,
            connector_renderer: ConnectorRenderer::Auto,
            fold_unchanged: false,
            fold_context: 3,
            files_width: None,
            diff_height: None,
            split: 50,
            branch_filter: BranchFilter::Both,
            symbol_order: SymbolOrder::File,
            watch_interval: Duration::from_millis(750),
            preview_delay: Duration::from_millis(30),
        }
    }
}

impl View {
    fn configure(&mut self, table: &toml::Table) -> anyhow::Result<()> {
        for (key, value) in table {
            let boolean = || {
                value
                    .as_bool()
                    .with_context(|| format!("view.{key} must be true or false"))
            };
            let number = |min: u16, max: u16| {
                value
                    .as_integer()
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|n| (min..=max).contains(n))
                    .with_context(|| format!("view.{key} must be an integer from {min} to {max}"))
            };
            match key.as_str() {
                "show_files" => self.show_files = boolean()?,
                "show_diff" => self.show_diff = boolean()?,
                "show_connectors" => self.show_connectors = boolean()?,
                "fold_unchanged" => self.fold_unchanged = boolean()?,
                "fold_context" => self.fold_context = number(1, u16::MAX)?.into(),
                "connector_renderer" => {
                    self.connector_renderer = match value.as_str() {
                        Some("auto") => ConnectorRenderer::Auto,
                        Some("cells") => ConnectorRenderer::Cells,
                        Some("kitty") => ConnectorRenderer::Kitty,
                        _ => bail!("view.connector_renderer must be auto, cells or kitty"),
                    }
                }
                "files_width" => self.files_width = Some(number(crate::ui::FILES_MIN, u16::MAX)?),
                "diff_height" => self.diff_height = Some(number(crate::ui::DIFF_MIN, u16::MAX)?),
                "split" => self.split = number(15, 85)?,
                "branch_filter" => {
                    self.branch_filter = match value.as_str() {
                        Some("both") => BranchFilter::Both,
                        Some("local") => BranchFilter::Local,
                        Some("remote") => BranchFilter::Remote,
                        _ => bail!("view.branch_filter must be both, local or remote"),
                    }
                }
                "symbol_order" => {
                    self.symbol_order = match value.as_str() {
                        Some("file") => SymbolOrder::File,
                        Some("name") => SymbolOrder::Name,
                        Some("type") => SymbolOrder::Type,
                        _ => bail!("view.symbol_order must be file, name or type"),
                    }
                }
                "watch_interval_ms" => {
                    self.watch_interval = Duration::from_millis(number(0, 60_000)?.into())
                }
                "preview_delay_ms" => {
                    self.preview_delay = Duration::from_millis(number(0, 5000)?.into())
                }
                _ => bail!("unknown setting `view.{key}`"),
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
        Self::load_from(&path)
    }

    fn load_from(path: &Path) -> anyhow::Result<Config> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Config::default());
            }
            Err(e) => return Err(anyhow!("{}: {e}", path.display())),
        };
        // One flat message so `{}` and `{:#}` both show the path and the cause.
        Self::parse_in(&text, path.parent().unwrap())
            .map_err(|e| anyhow!("{}: {e:#}", path.display()))
    }

    #[cfg(test)]
    pub fn parse(text: &str) -> anyhow::Result<Config> {
        Self::parse_in(text, Path::new("."))
    }

    fn parse_in(text: &str, dir: &Path) -> anyhow::Result<Config> {
        let table: toml::Table = text.parse().context("invalid TOML")?;
        let mut config = Config::default();
        for (section, value) in &table {
            if section == "theme" {
                let name = value.as_str().context("`theme` must be a string")?;
                config.theme = Some(Theme::load(dir, name)?);
                continue;
            }
            if section == "clipboard" {
                config.clipboard = Clipboard::parse(value)?;
                continue;
            }
            let toml::Value::Table(settings) = value else {
                bail!("`{section}` must be a table");
            };
            match section.as_str() {
                "keys" => config.keys.configure(settings)?,
                "current_line" | "symbol_highlight" | "colors" | "syntax" => bail!(
                    "move [{section}] to themes/<name>.toml and set theme = \"<name>\" in config.toml"
                ),
                "view" => config.view.configure(settings)?,
                "lsp" => config.lsp.configure(settings)?,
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
    CommentEditor,
    Popup,
    Picker,
    /// The open-files picker: its commands sit on top of picker keys.
    Tabs,
    /// Definition and reference popups, on top of popup keys.
    Peek,
}

impl Context {
    fn overlaps(self, other: Self) -> bool {
        let pair = |a, b| (self, other) == (a, b) || (self, other) == (b, a);
        self == other
            || pair(Self::Comments, Self::Popup)
            || pair(Self::Tabs, Self::Picker)
            || pair(Self::Peek, Self::Popup)
    }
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
    OpenFile "open_file" Normal ["ctrl+p"];
    OpenTabs "open_tabs" Normal ["ctrl+e"];
    CloseTab "close_tab" Normal ["ctrl+w"];
    NextTab "next_tab" Normal ["}"];
    PrevTab "prev_tab" Normal ["{"];
    // Terminals may send Option+arrows as Alt+b/f.
    HistoryBack "history_back" Normal ["ctrl+o", "alt+left", "alt+b"];
    HistoryForward "history_forward" Normal ["alt+right", "alt+f"];
    Refresh "refresh" Normal ["r", "R"];
    Commit "commit" Normal ["c"];
    Help "help" Normal ["?"];
    Quit "quit" Normal ["q"];
    NextPane "next_pane" Normal ["tab"];
    PrevPane "prev_pane" Normal ["shift+tab"];
    ToggleDiff "toggle_diff" Normal ["D"];
    ToggleFolds "toggle_folds" Normal ["z"];
    ToggleFold "toggle_fold" Normal ["Z"];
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
    GotoDefinition "goto_definition" Normal ["F12"];
    PeekDefinition "peek_definition" Normal ["F11"];
    References "references" Normal ["shift+F12"];
    OpenLocation "open_location" Peek ["o"];
    Stage "stage" Normal ["space"];
    Select "select" Normal ["v"];
    Comment "comment" Normal ["a"];
    Comments "comments" Normal ["C"];
    NextComment "next_comment" Normal ["alt+j", "alt+]"];
    PrevComment "prev_comment" Normal ["alt+k", "alt+["];
    CommentEdit "comment_edit" Comments ["e"];
    CommentDelete "comment_delete" Comments ["x", "delete"];
    CommentCopy "comment_copy" Comments ["y"];
    CommentNewline "comment_newline" CommentEditor ["ctrl+n"];
    PopupWider "popup_wider" Popup ["alt+right", "shift+right", "alt+f"];
    PopupNarrower "popup_narrower" Popup ["alt+left", "shift+left", "alt+b"];
    PopupTaller "popup_taller" Popup ["alt+up"];
    PopupShorter "popup_shorter" Popup ["alt+down"];
    PickerUp "picker_up" Picker ["up"];
    PickerDown "picker_down" Picker ["down"];
    PickerNextTab "picker_next_tab" Picker ["tab"];
    PickerPrevTab "picker_prev_tab" Picker ["shift+tab"];
    PickerDetails "picker_details" Picker ["right"];
    PickerList "picker_list" Picker ["left"];
    PickerPageUp "picker_page_up" Picker ["pageup"];
    PickerPageDown "picker_page_down" Picker ["pagedown"];
    PickerFirst "picker_first" Picker ["home"];
    PickerLast "picker_last" Picker ["end"];
    TabHere "tab_here" Tabs ["ctrl+t"];
    TabClose "tab_close" Tabs ["ctrl+w"];
    TabCloseOthers "tab_close_others" Tabs ["ctrl+k"];
    TabCloseGroup "tab_close_group" Tabs ["ctrl+x"];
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
            KeyCode::Esc | KeyCode::Enter => true,
            KeyCode::Char('c') => key.mods == KeyModifiers::CONTROL,
            _ => false,
        };
        if reserved {
            bail!("key `{spec}` is reserved");
        }
        Ok(key)
    }

    fn conflicts_with_input(self, action: Action) -> bool {
        if !matches!(
            action.context(),
            Context::Picker | Context::CommentEditor | Context::Tabs
        ) || !self.mods.is_empty()
        {
            return false;
        }
        match self.code {
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete => true,
            // Open-files commands never take over caret movement in the filter.
            KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End
                if action.context() == Context::Tabs =>
            {
                true
            }
            // These picker shortcuts yield to caret movement while editing the query.
            KeyCode::Left => action != Action::PickerList,
            KeyCode::Right => action != Action::PickerDetails,
            KeyCode::Home | KeyCode::End => !matches!(
                action,
                Action::PickerFirst
                    | Action::PickerLast
                    | Action::PickerPageUp
                    | Action::PickerPageDown
            ),
            _ => false,
        }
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
        self.lookup(context, Key::from_event(event))
    }

    fn lookup(&self, context: Context, key: Key) -> Option<Action> {
        Action::ALL.iter().copied().find(|&action| {
            action.context() == context && self.bindings[action as usize].contains(&key)
        })
    }

    /// List navigation falls back to normal keys after popup and list commands.
    pub fn list_labels(&self, action: Action, comments: bool) -> impl Iterator<Item = &str> {
        self.bindings[action as usize]
            .iter()
            .zip(self.labels(action))
            .filter_map(move |(&key, label)| {
                (self.lookup(Context::Popup, key).is_none()
                    && if comments {
                        self.lookup(Context::Comments, key).is_none()
                    } else {
                        // Result lists are only in Peek popups.
                        self.lookup(Context::Peek, key).is_none()
                    })
                .then_some(label.as_str())
            })
    }

    pub fn list_hint(&self, comments: bool) -> String {
        let mut hint = String::new();
        for action in [Action::Up, Action::Down] {
            if let Some(label) = self.list_labels(action, comments).next() {
                if !hint.is_empty() {
                    hint.push('/');
                }
                hint.push_str(label);
            }
        }
        if !hint.is_empty() {
            hint.push_str(" select  ");
        }
        hint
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
                if key.conflicts_with_input(action) {
                    bail!("`{name}`: key `{spec}` is reserved for text editing");
                }
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
            for (other, other_keys) in &configured {
                if !other.context().overlaps(action.context()) {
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
                    .any(|(a, keys)| a.context().overlaps(action.context()) && keys.contains(key))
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
    fn theme_paths_and_errors_are_relative_to_config() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let theme = dir.path().join("themes/review.toml");
        assert!(Config::load_from(&path)?.theme.is_none());
        std::fs::write(&path, "theme = 'review'\n[keys]\nquit = 'z'")?;
        let error = || Config::load_from(&path).err().unwrap().to_string();
        assert!(error().contains(&theme.display().to_string()));
        std::fs::create_dir(theme.parent().unwrap())?;
        std::fs::write(&theme, "[colors]\naccent='not a color'")?;
        let message = error();
        for part in ["config.toml", "review.toml", "colors.accent"] {
            assert!(message.contains(part), "{message}");
        }
        std::fs::write(&theme, "[colors]\naccent='cyan'")?;
        PopupSize::default().save(&path)?;
        let config = Config::load_from(&path)?;
        assert_eq!(
            config.theme.unwrap().colors.accent,
            ratatui::style::Color::Cyan
        );
        assert_eq!(config.keys.label(Action::Quit), "z");
        Ok(())
    }

    #[test]
    fn rejects_invalid_preferences() {
        for value in ["1", "''", "'../escape'", "'/absolute'", "'a/b'"] {
            assert!(error(&format!("theme = {value}")).contains("theme"));
        }
        for section in ["colors", "symbol_highlight", "current_line", "syntax"] {
            assert!(error(&format!("[{section}]")).contains("themes/"));
        }
        for setting in [
            "show_diff = 1",
            "show_files = 'yes'",
            "split = 86",
            "split = 14",
            "files_width = 15",
            "diff_height = 3",
            "branch_filter = 'all'",
            "symbol_order = 1",
            "preview_delay_ms = -1",
            "watch_interval_ms = 60001",
            "bogus = 1",
        ] {
            assert!(error(&format!("[view]\n{setting}")).contains("view."));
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
        assert_eq!(
            normal(&keys, KeyCode::F(12), NONE),
            Some(Action::GotoDefinition)
        );
        assert_eq!(
            normal(&keys, KeyCode::F(12), SHIFT),
            Some(Action::References)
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
            normal(&keys, KeyCode::F(12), NONE),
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
    fn popup_aliases_and_list_overrides_do_not_leak_into_normal_movement() {
        let keys = Config::parse("[keys]\npopup_wider = 'j'\ncomment_edit = 'down'\n")
            .unwrap()
            .keys;
        for (code, mods) in [
            (KeyCode::Right, ALT),
            (KeyCode::Right, SHIFT),
            (KeyCode::Char('f'), ALT),
        ] {
            assert_eq!(keys.action(Context::Popup, &event(code, mods)), None);
        }
        assert_eq!(
            keys.action(Context::Popup, &event(KeyCode::Char('j'), NONE)),
            Some(Action::PopupWider)
        );
        assert_eq!(normal(&keys, KeyCode::Char('j'), NONE), Some(Action::Down));
        assert!(keys.list_labels(Action::Down, false).eq(["↓"]));
        assert!(keys.list_labels(Action::Down, true).next().is_none());
        assert!(error("[keys]\npopup_wider = 'x'\ncomment_edit = 'x'").contains("both bound"));
    }

    #[test]
    fn tab_commands_and_lookup_shortcuts_remain_scoped() {
        let keys = Config::parse("[keys]\nopen_location = 'z'\ntab_here = 'alt+z'\nquit = 'o'")
            .unwrap()
            .keys;
        assert_eq!(
            keys.action(Context::Tabs, &event(KeyCode::Char('z'), ALT)),
            Some(Action::TabHere)
        );
        assert_eq!(
            keys.action(Context::Peek, &event(KeyCode::Char('z'), NONE)),
            Some(Action::OpenLocation)
        );
        // Peek commands no longer reserve a normal key.
        assert_eq!(normal(&keys, KeyCode::Char('o'), NONE), Some(Action::Quit));
        assert_eq!(
            normal(&keys, KeyCode::Char('o'), KeyModifiers::CONTROL),
            Some(Action::HistoryBack)
        );
        // The picker filter keeps typing and caret keys; its commands share the picker's keys.
        for binding in [
            "tab_close = 'x'",
            "tab_here = 'left'",
            "tab_close_group = 'home'",
        ] {
            assert!(error(&format!("[keys]\n{binding}")).contains("reserved"));
        }
        assert!(
            error("[keys]\ntab_close = 'ctrl+y'\npicker_down = 'ctrl+y'").contains("both bound")
        );
        assert!(
            error("[keys]\nopen_location = 'alt+z'\npopup_taller = 'alt+z'").contains("both bound")
        );
        // A Peek command on a movement key is no longer advertised for moving.
        let keys = Config::parse("[keys]\nopen_location = 'j'").unwrap().keys;
        assert!(keys.list_labels(Action::Down, false).eq(["↓"]));
        assert!(keys.list_labels(Action::Down, true).eq(["j", "↓"]));
    }

    #[test]
    fn input_shortcuts_preserve_typing_and_confirmation() {
        for binding in [
            "comment_newline = 'a'",
            "picker_down = 'space'",
            "picker_up = 'left'",
            "comment_newline = 'shift+enter'",
            "picker_next_tab = 'ctrl+c'",
        ] {
            assert!(error(&format!("[keys]\n{binding}")).contains("reserved"));
        }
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
        assert!(error("[view]\nshow_connectors = 1").contains("view.show_connectors"));
        assert!(error("[view]\nfold_context = 0").contains("view.fold_context"));
        assert!(error("[view]\nfold_unchanged = 'yes'").contains("view.fold_unchanged"));
        assert!(error("[view]\nconnector_renderer = 'other'").contains("view.connector_renderer"));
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
        assert_eq!(keys.label(Action::References), "Shift+F12");
        let keys = Config::parse("[keys]\nsearch = \"Ctrl+F\"\nstage = \"ctrl++\"\n")
            .unwrap()
            .keys;
        assert_eq!(keys.labels(Action::Search), ["Ctrl+Shift+F"]);
        assert_eq!(keys.labels(Action::Stage), ["Ctrl++"]);
        assert_eq!(keys.label(Action::Stage), "Ctrl++");
    }
}
