//! Tool discovery precedes snapshot creation. Marker lookup must then run in
//! the snapshot, not in the checkout (the two can even use different servers).
use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};

pub(super) struct Language {
    pub id: &'static str,
    /// The servers for it, best first. Languages with the same ones (TypeScript
    /// and JSX, C and C++) can be read by one server.
    pub commands: &'static [&'static str],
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

fn has_any(dir: &Path, names: &[&str]) -> bool {
    names.iter().any(|name| dir.join(name).exists())
}

/// The directories of the revision that contain `relative`, nearest first.
fn dirs<'a>(repo: &'a Path, relative: &'a Path) -> impl Iterator<Item = PathBuf> + 'a {
    relative.ancestors().skip(1).map(|dir| repo.join(dir))
}

fn nearest(repo: &Path, relative: &Path, names: &[&str]) -> Option<PathBuf> {
    dirs(repo, relative).find(|dir| has_any(dir, names))
}

const BIN_DIRS: [&str; 4] = ["node_modules/.bin", ".venv/bin", "vendor/bin", "bin"];
/// A TypeScript SDK package, found even without `node_modules/.bin`.
const SDK_DIR: &str = "node_modules/typescript";
const JS_TOOL_DIRS: [&str; 5] = [BIN_DIRS[0], BIN_DIRS[1], BIN_DIRS[2], BIN_DIRS[3], SDK_DIR];

/// The repository bin directories searched for the tools of `relative`,
/// nearest first.
fn bins(checkout: &Path, relative: &Path) -> Vec<PathBuf> {
    existing(checkout, relative, &BIN_DIRS)
}

fn existing(checkout: &Path, relative: &Path, suffixes: &[&str]) -> Vec<PathBuf> {
    dirs(checkout, relative)
        .flat_map(|base| suffixes.iter().map(move |suffix| base.join(suffix)))
        .filter(|dir| dir.is_dir())
        .collect()
}

fn check(file: PathBuf) -> Option<PathBuf> {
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
}
fn executable(name: &OsStr) -> Option<PathBuf> {
    if Path::new(name).components().count() > 1 {
        return check(name.into());
    }
    env::split_paths(&env::var_os("PATH")?).find_map(|dir| in_dir(&dir, name))
}
fn in_dir(dir: &Path, name: &OsStr) -> Option<PathBuf> {
    let file = dir.join(name);
    #[cfg(windows)]
    for suffix in ["exe", "cmd", "bat"] {
        if let Some(found) = check(file.with_extension(suffix)) {
            return Some(found);
        }
    }
    check(file)
}

// mise creates shims for tools from *all* installed versions. Resolve them
// in the checkout: an inactive shim must not shadow a later PATH entry or
// the project SDK, and a snapshot may not have the checkout's mise config.
fn find_tool(dirs: &[PathBuf], name: &str, checkout: &Path) -> Option<PathBuf> {
    dirs.iter().find_map(|dir| {
        let file = in_dir(dir, name.as_ref())?;
        if dir.ends_with("shims")
            && let Ok(target) = file.read_link()
            && target.ends_with("mise")
        {
            let output = Command::new(file.parent()?.join(target))
                .current_dir(checkout)
                .args(["which", name])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            return check(std::str::from_utf8(&output.stdout).ok()?.trim_end().into());
        }
        Some(file)
    })
}

#[derive(Debug)]
pub(super) enum Backend {
    Lsp,
    Deno,
    TypeScript(PathBuf), // typescript-language-server with a project SDK
    TsServer,            // native protocol
}

/// What a server was chosen for. Documents of the same project share a server.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Project {
    pub program: &'static str,
    pub deno: bool,
    pub root: PathBuf,
}

enum Sdk {
    JavaScript(PathBuf),
    Native(PathBuf),
}

// TypeScript 7 ships the LSP in its platform-specific tsc binary. Resolve
// beside the real package (pnpm) or in the hoisted node_modules (npm).
fn platform_compiler() -> PathBuf {
    let os = match env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        other => other,
    };
    format!(
        "@typescript/typescript-{os}-{arch}/lib/tsc{}",
        env::consts::EXE_SUFFIX
    )
    .into()
}

fn typescript_sdk(bin: &Path) -> Option<Sdk> {
    let compiler = bin.join("tsc");
    let modules = bin.parent()?;
    let package = if compiler.is_symlink() {
        compiler.canonicalize().ok()?.parent()?.parent()?.to_owned()
    } else {
        modules.join("typescript").canonicalize().ok()?
    };
    let legacy = package.join("lib/tsserver.js");
    if legacy.is_file() {
        return Some(Sdk::JavaScript(legacy));
    }
    if !package.join("lib/getExePath.js").is_file() {
        return None;
    }
    let native = platform_compiler();
    [package.parent()?, modules]
        .into_iter()
        .find_map(|dir| check(dir.join(&native)))
        .or_else(|| in_dir(bin, "tsc".as_ref()))
        .map(Sdk::Native)
}

pub(super) struct Candidates {
    installed: Vec<(&'static str, Command)>,
    custom: Option<Command>,
    sdk: Option<PathBuf>,
}

impl Language {
    /// The repository directories that provide the tools of `relative`,
    /// nearest first: bin directories and, for JavaScript, TypeScript SDK
    /// packages. Only stats: documents with the same directories get the
    /// same tools.
    pub fn tools(&self, checkout: &Path, relative: &Path) -> Vec<PathBuf> {
        if self.commands == JS {
            existing(checkout, relative, &JS_TOOL_DIRS)
        } else {
            bins(checkout, relative)
        }
    }

    /// The candidates and the repository directories they were found in
    /// (see `tools`); None for a custom command, which ignores them.
    pub fn discover(
        &self,
        checkout: &Path,
        relative: &Path,
        custom: Option<(Arc<OsStr>, &'static str)>,
    ) -> Result<(Candidates, Option<Vec<PathBuf>>)> {
        if let Some((name, source)) = custom {
            let path = executable(&name).with_context(|| format!("{source} is not executable"))?;
            let candidates = Candidates {
                installed: vec![],
                custom: Some(Command::new(path)),
                sdk: None,
            };
            return Ok((candidates, None));
        }
        let sdk = if self.commands == JS {
            dirs(checkout, relative).find_map(|base| typescript_sdk(&base.join(BIN_DIRS[0])))
        } else {
            None
        };
        let bins = bins(checkout, relative);
        let candidates = self.find_tools(checkout, &bins, sdk, env::var_os("PATH").as_deref())?;
        Ok((candidates, Some(self.tools(checkout, relative))))
    }

    fn find_tools(
        &self,
        checkout: &Path,
        bins: &[PathBuf],
        sdk: Option<Sdk>,
        path: Option<&OsStr>,
    ) -> Result<Candidates> {
        let global: Vec<_> = path.into_iter().flat_map(env::split_paths).collect();
        let mut installed = Vec::new();
        // Absolute paths avoid looking up commands in the snapshot's cwd. Only
        // the child sees the additional search paths (e.g. for an env node shim).
        let mut search = global.clone();
        search.extend_from_slice(bins);
        let child_path = env::join_paths(&search)?;
        for dirs in [&global[..], bins] {
            for argv in self.commands {
                let mut words = argv.split_ascii_whitespace();
                let name = words.next().unwrap();
                if installed.iter().any(|(found, _)| *found == name) {
                    continue;
                }
                if let Some(path) = find_tool(dirs, name, checkout) {
                    let mut command = Command::new(path);
                    command.args(words).env("PATH", &child_path);
                    installed.push((name, command));
                }
            }
        }
        let sdk = match sdk {
            Some(Sdk::Native(exe)) => {
                let mut command = Command::new(exe);
                command.args(["--lsp", "--stdio"]).env("PATH", &child_path);
                installed.insert(0, ("tsc", command));
                None
            }
            Some(Sdk::JavaScript(path)) => Some(path),
            None => None,
        };
        if let Some(server) = &sdk
            && !installed.iter().any(|(name, _)| *name != "deno")
        {
            if let Some(node) = find_tool(&search, "node", checkout) {
                let mut command = Command::new(node);
                command
                    .arg(server)
                    .arg("--disableAutomaticTypingAcquisition")
                    .env("PATH", &child_path);
                installed.push(("tsserver", command));
            } else if installed.is_empty() {
                bail!(
                    "Found TypeScript, but Node.js is missing from PATH and repository bin directories"
                );
            }
        }
        ensure!(
            !installed.is_empty(),
            "No language server on PATH or in repository bin directories ({})",
            self.commands.join(", ")
        );
        Ok(Candidates {
            installed,
            custom: None,
            sdk,
        })
    }

    /// The program a custom server command stands in for.
    pub fn default_program(&self) -> &'static str {
        self.commands[0].split_ascii_whitespace().next().unwrap()
    }

    /// Server choice uses flat markers, not root tiers. A Deno marker
    /// beats package.json in the same directory, never in a parent.
    fn deno(&self, repo: &Path, relative: &Path) -> bool {
        self.commands == JS
            && dirs(repo, relative)
                .find_map(|dir| {
                    if has_any(&dir, DENO) {
                        Some(true)
                    } else if has_any(&dir, CONFIG) || has_any(&dir, &["package.json"]) {
                        Some(false)
                    } else {
                        None
                    }
                })
                .unwrap_or(false)
    }

    fn root(&self, program: &str, deno: bool, repo: &Path, relative: &Path) -> PathBuf {
        let nearest = |names: &[&str]| nearest(repo, relative, names);
        if deno {
            nearest(DENO)
        } else if self.commands == JS {
            nearest(CONFIG)
                .or_else(|| nearest(LOCKS))
                .or_else(|| nearest(&["package.json"]))
        } else {
            nearest(markers(program))
        }
        .unwrap_or_else(|| repo.to_owned())
    }

    /// The project `program` would serve `relative` (inside `repo`) in.
    pub fn project(&self, program: &'static str, repo: &Path, relative: &Path) -> Project {
        let deno = self.deno(repo, relative);
        Project {
            program,
            deno,
            root: self.root(program, deno, repo, relative),
        }
    }

    pub fn select(
        &self,
        candidates: Candidates,
        repo: &Path,
        relative: &Path,
    ) -> Result<(Command, Project, Backend)> {
        let deno = self.deno(repo, relative);
        let (program, mut command) = if let Some(custom) = candidates.custom {
            (self.default_program(), custom)
        } else {
            candidates
                .installed
                .into_iter()
                .find(|(name, _)| (*name == "deno") == deno)
                .context(if deno {
                    "Deno project requires deno on PATH or in the repository"
                } else {
                    "No tsgo, typescript-language-server or local TypeScript SDK found"
                })?
        };
        let root = self.root(program, deno, repo, relative);
        command.current_dir(&root);
        let backend = match (program, candidates.sdk) {
            _ if deno => Backend::Deno,
            ("typescript-language-server", Some(path)) => Backend::TypeScript(path),
            ("tsserver", _) => Backend::TsServer,
            _ => Backend::Lsp,
        };
        let project = Project {
            program,
            deno,
            root,
        };
        Ok((command, project, backend))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(unix)]
    fn tools_from_checkout_run_in_snapshot_with_the_selected_sdk() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let checkout = tmp.path().canonicalize().unwrap();
        let bin = checkout.join("node_modules/.bin");
        let package = checkout.join("pkg/typescript");
        let snapshot = checkout.join("snapshot");
        for dir in [&bin, &snapshot, &package.join("lib"), &package.join("bin")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let sdk = package.join("lib/tsserver.js");
        std::fs::write(&sdk, "").unwrap();
        std::fs::write(package.join("bin/tsc"), "").unwrap();
        symlink(package.join("bin/tsc"), bin.join("tsc")).unwrap();
        symlink(std::env::current_exe().unwrap(), bin.join("node")).unwrap();
        let file = Path::new("app.ts");
        let lang = language(file).unwrap();
        let select = |path| {
            lang.select(
                lang.find_tools(
                    &checkout,
                    std::slice::from_ref(&bin),
                    typescript_sdk(&bin),
                    path,
                )
                .unwrap(),
                &snapshot,
                file,
            )
            .unwrap()
        };
        let (native, _, kind) = select(None);
        assert_eq!(native.get_args().next().unwrap(), sdk.as_os_str());
        assert!(matches!(kind, Backend::TsServer));
        let name = "typescript-language-server";
        let shims = checkout.join("shims");
        std::fs::create_dir(&shims).unwrap();
        let mise = checkout.join("mise");
        std::fs::write(
            &mise,
            "#!/bin/sh\n[ \"$1\" = which ] && [ -x \"$PWD/$2\" ] && echo \"$PWD/$2\"\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mise, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink("../mise", shims.join(name)).unwrap();
        let (_, _, kind) = select(Some(shims.as_os_str()));
        assert!(matches!(kind, Backend::TsServer));

        symlink(std::env::current_exe().unwrap(), bin.join(name)).unwrap();
        let (local, _, kind) = select(Some(shims.as_os_str()));
        assert_eq!(local.get_program(), bin.join(name).as_os_str());
        assert_eq!(local.get_current_dir(), Some(snapshot.as_path()));
        assert!(matches!(kind,Backend::TypeScript(p) if p==sdk));
        let global = checkout.join("global");
        std::fs::create_dir(&global).unwrap();
        symlink(std::env::current_exe().unwrap(), global.join(name)).unwrap();
        let path = env::join_paths([&shims, &global]).unwrap();
        assert_eq!(
            select(Some(&path)).0.get_program(),
            global.join(name).as_os_str()
        );
        symlink(std::env::current_exe().unwrap(), checkout.join(name)).unwrap();
        assert_eq!(
            select(Some(&path)).0.get_program(),
            checkout.join(name).as_os_str()
        );
    }
    #[test]
    #[cfg(unix)]
    fn pnpm_native_tsc_works_without_node_or_global_server() {
        let tmp = tempfile::tempdir().unwrap();
        let modules = tmp.path().canonicalize().unwrap().join("node_modules");
        let store = modules.join(".pnpm/typescript@7/node_modules");
        let package = store.join("typescript");
        let exe = store.join(platform_compiler());
        let bin = modules.join(".bin");
        for dir in [&bin, &package.join("lib"), exe.parent().unwrap()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::os::unix::fs::symlink(&package, modules.join("typescript")).unwrap();
        std::fs::write(package.join("lib/getExePath.js"), "").unwrap();
        std::fs::write(bin.join("tsc"), "#!/bin/sh\nexec node ...").unwrap();
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &exe).unwrap();
        let file = Path::new("src/App.tsx");
        let lang = language(file).unwrap();
        let candidates = lang
            .find_tools(
                tmp.path(),
                std::slice::from_ref(&bin),
                typescript_sdk(&bin),
                None,
            )
            .unwrap();
        let (command, _, backend) = lang.select(candidates, tmp.path(), file).unwrap();
        assert_eq!(command.get_program(), exe.as_os_str());
        assert!(command.get_args().eq(["--lsp", "--stdio"]));
        assert!(matches!(backend, Backend::Lsp));
    }
    #[test]
    fn project_matches_the_selected_server() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        std::fs::create_dir_all(repo.join("web/src")).unwrap();
        std::fs::write(repo.join("web/package.json"), "{}").unwrap();
        let file = Path::new("web/src/a.ts");
        let lang = language(file).unwrap();
        let candidates = Candidates {
            installed: vec![("tsgo", Command::new("tsgo"))],
            sdk: None,
            custom: None,
        };
        let (_, project, _) = lang.select(candidates, repo, file).unwrap();
        assert_eq!(lang.project("tsgo", repo, file), project);
        assert_eq!(project.root, repo.join("web"));
        assert_ne!(lang.project("tsgo", repo, Path::new("b.ts")), project);
    }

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
                    sdk: None,
                    custom: None,
                },
                repo,
                file,
            )
        };
        assert_eq!(select().unwrap().1.root, repo.join("packages"));
        std::fs::write(pkg.join("deno.jsonc"), "{}").unwrap();
        assert!(select().is_err());
    }
}
