//! PATH discovery precedes snapshot creation. Marker lookup must then run in
//! the snapshot, not in the checkout (the two can even use different servers).
use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};

pub(super) struct Language {
    pub id: &'static str,
    commands: &'static [&'static str],
}

const JS: &[&str] = &[
    "deno lsp",
    "tsgo --lsp --stdio",
    "typescript-language-server --stdio",
];
const DENO: &[&str] = &["deno.json", "deno.jsonc"];
const CONFIG: &[&str] = &["tsconfig.json", "jsconfig.json"];
const LOCKS: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lockb",
    "bun.lock",
];

pub(super) fn language(path: &Path) -> Result<Language> {
    let ext = path
        .extension()
        .and_then(OsStr::to_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    let (id, commands): (_, &'static [&'static str]) = match ext.as_str() {
        "ts" | "mts" | "cts" => ("typescript", JS),
        "js" | "mjs" | "cjs" => ("javascript", JS),
        "tsx" => ("typescriptreact", JS),
        "jsx" => ("javascriptreact", JS),
        "rs" => ("rust", &["rust-analyzer"]),
        "go" => ("go", &["gopls"]),
        "py" | "pyi" => ("python", &["ty server", "pyright-langserver --stdio"]),
        "c" | "h" => ("c", &["clangd"]),
        "cpp" | "hpp" | "cc" | "hh" | "cxx" => ("cpp", &["clangd"]),
        "m" | "mm" => ("objective-c", &["clangd"]),
        "zig" | "zon" => ("zig", &["zls"]),
        "lua" => ("lua", &["lua-language-server"]),
        "sh" | "bash" => ("shellscript", &["bash-language-server start"]),
        "rb" | "rake" | "gemspec" => ("ruby", &["ruby-lsp"]),
        "swift" => ("swift", &["sourcekit-lsp"]),
        "php" => ("php", &["intelephense --stdio"]),
        "svelte" => ("svelte", &["svelteserver --stdio"]),
        "dart" => ("dart", &["dart language-server --protocol=lsp"]),
        "tf" | "tfvars" => ("terraform", &["terraform-ls serve"]),
        "gleam" => ("gleam", &["gleam lsp"]),
        _ => bail!("No language server for {}", path.display()),
    };
    Ok(Language { id, commands })
}

fn markers(program: &str) -> &'static [&'static str] {
    match program {
        "rust-analyzer" => &["Cargo.toml"],
        "gopls" => &["go.mod", "go.work"],
        "ty" => &[
            "ty.toml",
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
        ],
        "pyright-langserver" => &[
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
        ],
        "clangd" => &["compile_commands.json", "compile_flags.txt", ".clangd"],
        "zls" => &["build.zig"],
        "lua-language-server" => &[".luarc.json", ".luarc.jsonc"],
        "ruby-lsp" => &["Gemfile", ".ruby-version"],
        "sourcekit-lsp" => &["Package.swift"],
        "intelephense" => &["composer.json"],
        "svelteserver" => &["svelte.config.js", "svelte.config.ts", "package.json"],
        "dart" => &["pubspec.yaml"],
        "terraform-ls" => &[".terraform", "terraform.tfvars"],
        "gleam" => &["gleam.toml"],
        _ => &[],
    }
}

fn executable(name: &OsStr) -> Option<PathBuf> {
    let check = |file: PathBuf| {
        let meta = file.metadata().ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
        // Do not canonicalize: rustup shims depend on argv[0].
        if !meta.is_file() {
            return None;
        }
        std::path::absolute(file).ok()
    };
    if Path::new(name).components().count() > 1 {
        return check(name.into());
    }
    env::split_paths(&env::var_os("PATH")?).find_map(|dir| {
        let file = dir.join(name);
        #[cfg(windows)]
        for suffix in ["exe", "cmd", "bat"] {
            if let Some(found) = check(file.with_extension(suffix)) {
                return Some(found);
            }
        }
        check(file)
    })
}

pub(super) struct Candidates {
    installed: Vec<(&'static str, Command)>,
    custom: Option<Command>,
}

impl Language {
    pub fn discover(&self) -> Result<Candidates> {
        if let Some(name) = env::var_os("DIFFLSP_SERVER") {
            let path = executable(&name).context("DIFFLSP_SERVER is not executable")?;
            return Ok(Candidates {
                installed: vec![],
                custom: Some(Command::new(path)),
            });
        }
        let mut installed = Vec::new();
        let mut names = Vec::new();
        for argv in self.commands {
            let mut words = argv.split_ascii_whitespace();
            let name = words.next().unwrap();
            names.push(name);
            if let Some(path) = executable(name.as_ref()) {
                let mut command = Command::new(path);
                command.args(words);
                installed.push((name, command));
            }
        }
        ensure!(
            !installed.is_empty(),
            "No language server on PATH ({})",
            names.join(", ")
        );
        Ok(Candidates {
            installed,
            custom: None,
        })
    }

    pub fn select(
        &self,
        candidates: Candidates,
        repo: &Path,
        relative: &Path,
    ) -> Result<(Command, PathBuf, bool)> {
        let dirs = || relative.ancestors().skip(1).map(|dir| repo.join(dir));
        let nearest =
            |names: &[&str]| dirs().find(|dir| names.iter().any(|m| dir.join(m).exists()));
        // Server choice uses flat markers, not root tiers. A Deno marker
        // beats package.json in the same directory, never in a parent.
        let js = self.commands == JS;
        let deno = js
            && dirs()
                .find_map(|dir| {
                    let has = |names: &[&str]| names.iter().any(|m| dir.join(m).exists());
                    if has(DENO) {
                        Some(true)
                    } else if has(CONFIG) || has(&["package.json"]) {
                        Some(false)
                    } else {
                        None
                    }
                })
                .unwrap_or(false);
        let (program, mut command) = if let Some(custom) = candidates.custom {
            (
                self.commands[0].split_ascii_whitespace().next().unwrap(),
                custom,
            )
        } else {
            candidates
                .installed
                .into_iter()
                .find(|(name, _)| (*name == "deno") == deno)
                .context(if deno {
                    "Deno project requires deno on PATH"
                } else {
                    "No tsgo or typescript-language-server on PATH"
                })?
        };
        let root = if deno {
            nearest(DENO)
        } else if js {
            nearest(CONFIG)
                .or_else(|| nearest(LOCKS))
                .or_else(|| nearest(&["package.json"]))
        } else {
            nearest(markers(program))
        }
        .unwrap_or_else(|| repo.to_owned());
        command.current_dir(&root);
        Ok((command, root, deno))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deno_exclusivity_is_local_but_tsconfig_beats_nearer_package() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let pkg = repo.join("packages/p");
        std::fs::create_dir_all(&pkg).unwrap();
        for file in [
            "deno.json",
            "packages/tsconfig.json",
            "packages/p/package.json",
        ] {
            std::fs::write(repo.join(file), "{}").unwrap();
        }
        let file = Path::new("packages/p/app.TSX");
        let lang = language(file).unwrap();
        let select = || {
            lang.select(
                Candidates {
                    installed: vec![("tsgo", Command::new("tsgo"))],
                    custom: None,
                },
                repo,
                file,
            )
        };
        assert_eq!(select().unwrap().1, repo.join("packages"));
        std::fs::write(pkg.join("deno.jsonc"), "{}").unwrap();
        assert!(select().is_err());
    }
}
