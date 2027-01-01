//! Copies text to the clipboard of the machine the user sits at, which may not
//! be the one diffLsp runs on.

use anyhow::{Result, bail};
use std::{
    env,
    io::Write as _,
    process::{Command, Stdio},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Clipboard {
    /// OSC 52 inside Rex or an SSH session, else the native tools.
    #[default]
    Auto,
    Native,
    Osc52,
    /// A program, then its arguments; it reads the text from stdin.
    Command(Vec<String>),
}

impl Clipboard {
    pub fn parse(value: &toml::Value) -> Result<Self> {
        const USAGE: &str = "`clipboard` must be \"auto\", \"native\", \"osc52\" or a command such as [\"tmux\", \"load-buffer\", \"-\"]";
        Ok(match value {
            toml::Value::String(name) => match name.as_str() {
                "auto" => Self::Auto,
                "native" => Self::Native,
                "osc52" => Self::Osc52,
                _ => bail!(USAGE),
            },
            toml::Value::Array(items) => {
                let argv: Option<Vec<String>> = items
                    .iter()
                    .map(|v| v.as_str().map(str::to_owned))
                    .collect();
                match argv {
                    Some(argv) if argv.first().is_some_and(|p| !p.is_empty()) => {
                        Self::Command(argv)
                    }
                    _ => bail!(USAGE),
                }
            }
            _ => bail!(USAGE),
        })
    }

    /// Copies `text` and names the route it took. OSC 52 cannot report
    /// whether the terminal accepted it.
    pub fn copy(&self, text: &str) -> Result<String> {
        match self {
            Self::Command(argv) => {
                if pipe(&argv[0], &argv[1..], text) {
                    Ok(argv[0].clone())
                } else {
                    bail!("Clipboard command `{}` failed. Comments retained.", argv.join(" "))
                }
            }
            Self::Native => native(text).map(str::to_owned).ok_or_else(|| {
                anyhow::anyhow!(
                    "Clipboard unavailable. Check pbcopy, wl-copy or xclip, or set clipboard = \"osc52\". Comments retained."
                )
            }),
            Self::Osc52 => terminal(text),
            Self::Auto if remote() => terminal(text),
            Self::Auto => match native(text) {
                Some(program) => Ok(program.to_owned()),
                None => terminal(text),
            },
        }
    }
}

/// Rex terminals and SSH sessions show this process on another machine's screen.
fn remote() -> bool {
    ["REX_BLOCK", "SSH_TTY", "SSH_CONNECTION"]
        .iter()
        .any(|name| env::var_os(name).is_some_and(|v| !v.is_empty()))
}

fn native(text: &str) -> Option<&'static str> {
    let programs: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("/usr/bin/pbcopy", &[])]
    } else if cfg!(windows) {
        &[("clip.exe", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    programs
        .iter()
        .find(|(program, args)| pipe(program, args, text))
        .map(|(program, _)| program.rsplit('/').next().unwrap())
}

fn pipe(program: &str, args: &[impl AsRef<std::ffi::OsStr>], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let sent = child.stdin.take().unwrap().write_all(text.as_bytes());
    child.wait().is_ok_and(|s| s.success()) && sent.is_ok()
}

/// Asks the terminal emulator to set its clipboard. tmux drops OSC 52 from
/// programs unless `set-clipboard on`, so it gets the text as a buffer and
/// forwards it itself.
fn terminal(text: &str) -> Result<String> {
    let tmux = env::var_os("TMUX").is_some_and(|v| !v.is_empty());
    if tmux && pipe("tmux", &["load-buffer", "-w", "-"], text) {
        return Ok("tmux".into());
    }
    let mut out = std::io::stdout().lock();
    out.write_all(osc52(text, tmux).as_bytes())?;
    out.flush()?;
    Ok("OSC 52".into())
}

/// Inside tmux, DCS passthrough (`allow-passthrough on`) reaches the outer terminal.
fn osc52(text: &str, tmux: bool) -> String {
    let sequence = format!("\x1b]52;c;{}\x07", base64(text.as_bytes()));
    if tmux {
        format!("\x1bPtmux;{}\x1b\\", sequence.replace('\x1b', "\x1b\x1b"))
    } else {
        sequence
    }
}

pub(crate) fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() {
                ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads_every_remainder() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foobar", "Zm9vYmFy"),
            ("é\n", "w6kK"),
        ] {
            assert_eq!(base64(input.as_bytes()), expected, "{input:?}");
        }
    }

    #[test]
    fn osc52_wraps_for_tmux_passthrough() {
        assert_eq!(osc52("hi", false), "\x1b]52;c;aGk=\x07");
        assert_eq!(osc52("hi", true), "\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\");
    }

    #[test]
    fn parses_settings() {
        let parse = |text: &str| {
            let table: toml::Table = format!("clipboard = {text}").parse().unwrap();
            Clipboard::parse(&table["clipboard"])
        };
        assert_eq!(parse("'osc52'").unwrap(), Clipboard::Osc52);
        assert_eq!(
            parse("['tmux', 'load-buffer', '-']").unwrap(),
            Clipboard::Command(vec!["tmux".into(), "load-buffer".into(), "-".into()])
        );
        for bad in ["'OSC52'", "[]", "['']", "['tmux', 1]", "true"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
