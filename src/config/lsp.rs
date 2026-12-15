use anyhow::{Context, Result, bail};
use std::{
    ffi::{OsStr, OsString},
    sync::Arc,
    time::Duration,
};

const MAX_MS: u64 = 300_000;

pub struct Lsp {
    pub enabled: bool,
    pub server: Option<(Arc<OsStr>, &'static str)>,
    pub timeout: Duration,
}

impl Default for Lsp {
    fn default() -> Self {
        Self {
            enabled: true,
            server: None,
            timeout: Duration::from_secs(30),
        }
    }
}

impl Lsp {
    pub fn configure(&mut self, table: &toml::Table) -> Result<()> {
        for (key, value) in table {
            match key.as_str() {
                "enabled" => {
                    self.enabled = value.as_bool().context("lsp.enabled must be a boolean")?;
                }
                "server" => {
                    let name = value
                        .as_str()
                        .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
                        .context("lsp.server must be a nonempty executable name or path")?;
                    self.server = Some((OsStr::new(name).into(), "lsp.server"));
                }
                "timeout_ms" => {
                    let ms = value
                        .as_integer()
                        .and_then(|ms| u64::try_from(ms).ok())
                        .filter(|ms| (1..=MAX_MS).contains(ms))
                        .with_context(|| {
                            format!("lsp.timeout_ms must be an integer from 1 to {MAX_MS}")
                        })?;
                    self.timeout = Duration::from_millis(ms);
                }
                _ => bail!("unknown setting `lsp.{key}`"),
            }
        }
        Ok(())
    }

    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<OsString>) {
        if get("DIFFLSP_NO_LSP").as_deref() == Some(OsStr::new("1")) {
            self.enabled = false;
        }
        if let Some(name) = get("DIFFLSP_SERVER") {
            self.server = Some((name.into(), "DIFFLSP_SERVER"));
        }
        if let Some(ms) = get("DIFFLSP_TIMEOUT_MS").and_then(|v| v.to_str()?.parse::<u64>().ok()) {
            self.timeout = Duration::from_millis(ms.clamp(1, MAX_MS));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_values_and_persistent_trust() {
        for setting in [
            "enabled = 1",
            "server = false",
            "server = '  '",
            "timeout_ms = 0",
            "timeout_ms = 300001",
            "timeout_ms = 1.5",
            "trust = true",
        ] {
            let err = Lsp::default()
                .configure(&setting.parse().unwrap())
                .unwrap_err();
            assert!(
                err.to_string()
                    .contains(&format!("lsp.{}", setting.split_once(' ').unwrap().0))
            );
        }
    }

    #[test]
    fn environment_overrides_config_without_enabling_servers() -> Result<()> {
        let mut config = Lsp::default();
        config.configure(&"server = '/a b/tool'\ntimeout_ms = 1".parse()?)?;
        config.apply_env(|key| (key == "DIFFLSP_TIMEOUT_MS").then(|| "invalid".into()));
        assert_eq!(config.timeout, Duration::from_millis(1));
        assert_eq!(&*config.server.as_ref().unwrap().0, OsStr::new("/a b/tool"));
        config.apply_env(|key| {
            Some(
                match key {
                    "DIFFLSP_NO_LSP" => "1",
                    "DIFFLSP_SERVER" => "override",
                    "DIFFLSP_TIMEOUT_MS" => "300001",
                    _ => return None,
                }
                .into(),
            )
        });
        assert!(!config.enabled);
        assert_eq!(config.timeout, Duration::from_secs(300));
        assert_eq!(&*config.server.unwrap().0, OsStr::new("override"));
        Ok(())
    }
}
