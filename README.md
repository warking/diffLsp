# diffLsp

A terminal Git review tool that shows the previous and current versions of a file side by side, with language-server navigation on **both** revisions, line and hunk staging, and review comments you can paste straight into an AI coding agent.

Git and language servers run as external processes; diffLsp is a single native Rust binary.

## Features

- **Side-by-side review** — previous, current and unified diff panes with syntax highlighting and inline word diffs.
- **Any comparison** — worktree vs. index, index vs. `HEAD`, two arbitrary revisions, a branch, a commit, or a stash.
- **Staging** — stage or unstage whole files, hunks, or a marked range of diff lines, then commit.
- **Code intelligence on both sides** — symbol highlighting, symbol picker, peek definition and all references. Each revision gets its own language server workspace, so historical code resolves against historical code.
- **Navigation** — in-file search, go to line, next/previous occurrence of the highlighted symbol, and a minimap on the pane border showing the cursor and every occurrence.
- **Review comments** — comment on a line or range, edit or delete comments, browse them in one list, and copy them all as Markdown for an AI agent.

## Install

Requires a Rust toolchain (1.88+) and Git.

```sh
cargo install --locked --path .
```

With [mise](https://mise.jdx.dev), which also installs the pinned toolchain and `rust-analyzer`:

```sh
mise install
mise run install   # builds a release binary into ~/.local/bin
```

## Usage

```sh
difflsp                    # worktree changes (index → disk)
difflsp --staged           # staged changes (HEAD → index)
difflsp HEAD~2 HEAD        # any two revisions
difflsp -C path/to/repo    # another repository
```

| Option | Effect |
|---|---|
| `-C DIR` | Run in `DIR` |
| `--staged`, `--cached` | Review staged changes |
| `BASE TIP` | Compare two revisions (read-only) |
| `--no-diff` | Start with the unified diff pane hidden |
| `--trust` | Allow language servers for this session without asking |
| `--no-lsp` | Disable language servers |

Inside the app, `3`, `4` and `5` pick a branch, commit or stash to review. Press `?` for the full shortcut sheet.

## Keys

### Views and panes

| Key | Action |
|---|---|
| `1` / `2` | Worktree / staged changes |
| `3` / `4` / `5` | Compare a branch to `HEAD` / review a commit / review a stash |
| `/` | Find a changed file |
| `r` | Refresh |
| `Enter` | Focus the source of the selected file |
| `Tab` / `Shift+Tab` | Next / previous pane |
| `D` | Toggle the unified diff |
| `Esc` | Clear selection, or return to the file list |

### Movement and search

| Key | Action |
|---|---|
| `h` `j` `k` `l`, arrows | Move |
| `d` / `u` | Half page down / up |
| `PageDown` / `PageUp` | Page down / up |
| `w` / `b` | Next / previous word |
| `g` / `G` | First / last line |
| `0` / `$` | Start / end of line |
| `[` / `]` | Previous / next hunk |
| `Ctrl+F` | Search in the current file; `Enter` for the next match |
| `n` / `N` | Next / previous match after closing search |
| `Ctrl+G` | Go to line |

### Code intelligence

| Key | Action |
|---|---|
| `s`, `Ctrl+R`, `Cmd+R` | Pick a class or function |
| `Alt+G` / `Alt+Shift+G` | Next / previous occurrence of the highlighted symbol |
| `F11` | Peek definition |
| `F12` | All references |

`Cmd+R` needs a terminal that forwards the Super key (kitty keyboard protocol); `Ctrl+R` always works.

### Staging

| Key | Action |
|---|---|
| `Space` | Stage/unstage the file (file list) or hunk (source or diff) |
| `v` in the diff | Mark lines; move to extend, `Space` to apply |
| `c` | Commit staged changes |

Revision comparisons are read-only.

### Review comments

| Key | Action |
|---|---|
| `v` in a source pane | Start a line selection; move to extend |
| `a` | Comment on the selection or current line |
| `Ctrl+N` | Newline in a comment; `Enter` saves |
| `C` | Open the comments list |

In the comments list: `Enter` jumps to the code, `e` edits, `x` deletes, `y` copies everything to the clipboard.

The copied Markdown lists each comment with its file, line range, revision and quoted code, ready to paste into a coding agent. Comments live only for the session and are never written to the repository; quitting with uncopied comments asks for confirmation. The clipboard uses `pbcopy` on macOS, `clip.exe` on Windows, and `wl-copy`, `xclip` or `xsel` on Linux.

## Language servers

Language servers can execute project code, so diffLsp asks once per session before starting any (or pass `--trust` / `--no-lsp`). A server starts the first time you focus a source pane, separately for each revision. Historical revisions are materialized into temporary directories using a private Git index; your index and working tree are never touched.

| Files | Server |
|---|---|
| TypeScript, JavaScript, TSX, JSX | `deno lsp`, `tsgo`, `typescript-language-server`, or the project's TypeScript SDK |
| Rust | `rust-analyzer` |
| Go | `gopls` |
| Python | `ty server`, `pyright-langserver` |
| C, C++, Objective-C | `clangd` |
| Zig | `zls` |
| Lua | `lua-language-server` |
| Shell | `bash-language-server` |
| Ruby | `ruby-lsp` |
| Swift | `sourcekit-lsp` |
| PHP | `intelephense` |
| Svelte | `svelteserver` |
| Dart | `dart language-server` |
| Terraform | `terraform-ls` |
| Gleam | `gleam lsp` |

Servers are looked up on `PATH`, then in the repository's `node_modules/.bin`, `.venv/bin`, `vendor/bin` and `bin` directories from the file's folder up to the root. For JavaScript and TypeScript projects without a language server installed, diffLsp uses the project's own TypeScript: the native `tsc --lsp` of TypeScript 7, or `tsserver.js` of TypeScript 5–6 (which needs Node.js on `PATH` or in the repository). Deno projects are detected from `deno.json`/`deno.jsonc`.

If you manage tools with mise, launch with `mise exec -- difflsp` so project-pinned servers are on `PATH`.

### Environment

| Variable | Effect |
|---|---|
| `DIFFLSP_SERVER` | Use this server executable for every file |
| `DIFFLSP_TIMEOUT_MS` | Request timeout in milliseconds (default 30000) |
| `DIFFLSP_NO_LSP=1` | Disable language servers |

## Development

```sh
mise run check   # cargo check
mise run test    # cargo test
mise run lint    # cargo clippy
mise run fmt     # cargo fmt
mise run run -- HEAD~1 HEAD
```

## License

MIT — see [LICENSE](LICENSE).
