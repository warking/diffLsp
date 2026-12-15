//! One immutable theme for the terminal and all syntax workers, selected at startup.
use anyhow::{Context, Result, bail, ensure};
use ratatui::style::Color;
use std::{path::Path, sync::OnceLock};
use syntect::highlighting::{Color as SyntaxColor, FontStyle, StyleModifier, ThemeItem};
use toml::{Table, Value};

const BUILTIN: &str = include_str!("../themes/cursor-dark-modern.toml");
static ACTIVE: OnceLock<Theme> = OnceLock::new();

pub fn active() -> &'static Theme {
    ACTIVE.get_or_init(|| Theme::parse("").expect("valid bundled theme"))
}

pub fn palette() -> &'static Palette {
    &active().colors
}

pub struct Theme {
    pub colors: Palette,
    pub current_line: CurrentLine,
    pub symbol_highlight: SymbolHighlight,
    pub syntax: syntect::highlighting::Theme,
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

#[derive(Clone, Copy)]
pub struct SymbolHighlight {
    pub background: Color,
    pub current_background: Color,
    pub border: Color,
    pub mark: Color,
    pub boxed: bool,
}

fn color(value: &Value, name: &str) -> Result<Color> {
    value
        .as_str()
        .filter(|s| s.is_ascii())
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("`{name}` must be a color like \"#72D3EB\" or \"cyan\""))
}

fn reject_unknown(table: &Table, prefix: &str) -> Result<()> {
    if let Some(key) = table.keys().next() {
        bail!("unknown theme setting `{prefix}{key}`");
    }
    Ok(())
}

macro_rules! palette {
    ($($name:ident),+ $(,)?) => {
        pub struct Palette { $(pub $name: Color),+ }

        impl Palette {
            fn parse(mut colors: Table) -> Result<Self> {
                let palette = Self {
                    $($name: color(&colors.remove(stringify!($name)).expect("bundled color"),
                                   concat!("colors.", stringify!($name)))?),+
                };
                reject_unknown(&colors, "colors.")?;
                Ok(palette)
            }
        }
    };
}

palette! {
    background, text, dim, accent, border, removed, added, bar, active, bright, contrast,
    warning, line_number, line_number_active, selection, search_match, guide, guide_active,
    partner, scroll_thumb, inserted_line, removed_line, inserted_text, removed_text,
    status_deleted, status_added, status_new, status_modified,
}

impl Theme {
    pub fn install(self) {
        assert!(ACTIVE.set(self).is_ok(), "theme already initialized");
    }

    pub fn load(dir: &Path, name: &str) -> Result<Self> {
        ensure!(
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
            "`theme` must be a name using letters, digits, - or _ (without .toml)"
        );
        let path = dir.join("themes").join(format!("{name}.toml"));
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && name == "cursor-dark-modern" => {
                String::new()
            }
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        Self::parse(&text).with_context(|| path.display().to_string())
    }

    pub fn parse(text: &str) -> Result<Self> {
        let mut defaults: Table = BUILTIN.parse().expect("valid bundled TOML");
        let mut input: Table = text.parse().context("invalid theme TOML")?;
        let mut section = |name: &str| -> Result<Table> {
            let Some(Value::Table(mut table)) = defaults.remove(name) else {
                unreachable!()
            };
            if let Some(value) = input.remove(name) {
                let Value::Table(overrides) = value else {
                    bail!("`{name}` must be a table")
                };
                table.extend(overrides);
            }
            Ok(table)
        };
        let colors = Palette::parse(section("colors")?)?;
        let mut line = section("current_line")?;
        let current_line = CurrentLine {
            style: match line.remove("style").as_ref().and_then(Value::as_str) {
                Some("underline") => LineStyle::Underline,
                Some("whole_line") => LineStyle::WholeLine,
                _ => bail!("`current_line.style` must be `underline` or `whole_line`"),
            },
            color: line
                .remove("color")
                .map(|v| color(&v, "current_line.color"))
                .transpose()?,
        };
        reject_unknown(&line, "current_line.")?;
        let mut hits = section("symbol_highlight")?;
        let mut hit_color = |key: &str| {
            color(
                &hits.remove(key).unwrap(),
                &format!("symbol_highlight.{key}"),
            )
        };
        let symbol_highlight = SymbolHighlight {
            background: hit_color("background")?,
            current_background: hit_color("current_background")?,
            border: hit_color("border")?,
            mark: hit_color("mark")?,
            boxed: hits
                .remove("box")
                .and_then(|v| v.as_bool())
                .context("`symbol_highlight.box` must be true or false")?,
        };
        reject_unknown(&hits, "symbol_highlight.")?;
        let syntax = syntax(&defaults["syntax"], input.remove("syntax"))?;
        reject_unknown(&input, "")?;
        Ok(Self {
            colors,
            current_line,
            symbol_highlight,
            syntax,
        })
    }
}

fn syntax(defaults: &Value, input: Option<Value>) -> Result<syntect::highlighting::Theme> {
    let mut theme = syntect::highlighting::Theme::default();
    // Alpha zero marks unscoped text, which can use a terminal-native palette color.
    theme.settings.foreground = Some(SyntaxColor {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    });
    let mut settings = match input {
        None => Table::new(),
        Some(Value::Table(t)) => t,
        _ => bail!("`syntax` must be a table"),
    };
    let inherit = match settings.remove("inherit") {
        None => true,
        Some(v) => v
            .as_bool()
            .context("`syntax.inherit` must be true or false")?,
    };
    let rules = settings.remove("rules");
    reject_unknown(&settings, "syntax.")?;
    // Syntect keeps the first match when selectors are equally specific.
    for set in [rules.as_ref(), inherit.then(|| &defaults["rules"])]
        .into_iter()
        .flatten()
    {
        for (index, rule) in set
            .as_array()
            .context("`syntax.rules` must be an array")?
            .iter()
            .enumerate()
        {
            theme
                .scopes
                .push(syntax_rule(rule).with_context(|| format!("syntax.rules[{index}]"))?);
        }
    }
    Ok(theme)
}

fn syntax_rule(value: &Value) -> Result<ThemeItem> {
    let rule = value.as_table().context("expected a table")?;
    for key in rule.keys() {
        ensure!(
            matches!(key.as_str(), "scope" | "foreground" | "style"),
            "unknown setting `{key}`"
        );
    }
    let scope = rule
        .get("scope")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .context("expected a nonempty scope")?;
    let mut style = StyleModifier::default();
    if let Some(v) = rule.get("foreground") {
        let Color::Rgb(r, g, b) = color(v, "foreground")? else {
            bail!("foreground must be #RRGGBB")
        };
        style.foreground = Some(SyntaxColor { r, g, b, a: 255 });
    }
    if let Some(v) = rule.get("style") {
        let mut font = FontStyle::empty();
        for word in v
            .as_str()
            .context("style must be a string")?
            .split_whitespace()
        {
            font |= match word {
                "bold" => FontStyle::BOLD,
                "italic" => FontStyle::ITALIC,
                "underline" => FontStyle::UNDERLINE,
                _ => bail!("unknown font style `{word}`"),
            };
        }
        style.font_style = Some(font);
    }
    ensure!(
        style.foreground.is_some() || style.font_style.is_some(),
        "expected foreground or style"
    );
    Ok(ThemeItem {
        scope: scope.parse().context("invalid scope")?,
        style,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_theme_preserves_unspecified_colors() -> Result<()> {
        let theme = Theme::parse(
            "[colors]\nbackground = '#012345'\n[symbol_highlight]\nbackground = '#102030'\ncurrent_background = 'cyan'\nborder = '#FFFFFF'\nbox = false",
        )?;
        assert_eq!(theme.colors.background, Color::Rgb(1, 35, 69));
        assert_eq!(theme.colors.inserted_line, palette().inserted_line);
        let hits = theme.symbol_highlight;
        assert_eq!(hits.background, Color::Rgb(16, 32, 48));
        assert_eq!(hits.current_background, Color::Cyan);
        assert_eq!(hits.border, Color::Rgb(255, 255, 255));
        assert!(!hits.boxed);
        assert!(active().symbol_highlight.boxed);
        Ok(())
    }

    #[test]
    fn malformed_theme_reports_the_setting() {
        for (text, key) in [
            ("[current_line]\nstyle='bold'", "current_line.style"),
            ("[current_line]\ncolor='#12ZZ00'", "current_line.color"),
            ("[current_line]\ncolour='red'", "current_line.colour"),
            ("[symbol_highlight]\nbox='yes'", "symbol_highlight.box"),
            ("[symbol_highlight]\nborder=42", "symbol_highlight.border"),
            ("[symbol_highlight]\nfill='blue'", "symbol_highlight.fill"),
            ("[colors]\nunknown='red'", "colors.unknown"),
            (
                "[syntax]\nrules=[{scope='comment', foreground='red'}]",
                "foreground",
            ),
            (
                "[syntax]\nrules=[{scope='comment', style='blink'}]",
                "blink",
            ),
            ("[syntax]\nrules=[{foreground='#123456'}]", "scope"),
            ("[keys]", "keys"),
        ] {
            let message = format!("{:#}", Theme::parse(text).err().unwrap());
            assert!(message.contains(key), "{message}");
        }
    }
}
