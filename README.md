# diffLsp

A terminal Git review tool that shows the previous and current versions of a file side by side, with language-server navigation on **both** revisions, line and hunk staging, and review comments you can paste straight into an AI coding agent.

Git and language servers run as external processes; diffLsp is a single native Rust binary.

## Features

- **Side-by-side review** — the repository-relative path wraps above both source panes. The previous, current and unified diff panes show the cursor position on their right borders. Resize the file list, either source pane or the unified diff, or hide the file list as needed. Intra-line highlighting uses stronger red and green backgrounds for changed text, even inside identifiers. Syntax highlighting and bracket pair guides help you follow changes.
- **Change overview** — a five-column gutter connects changed regions across the two sources, following wrapped lines without adding blank rows. Red and green marks on each source's right border show where lines were removed or added throughout the file. The cursor arrow keeps the color of an overlapping change or symbol behind it. When both overlap, the arrow takes the symbol color over the change color.
- **Any comparison** — worktree vs. index, index vs. `HEAD`, two arbitrary revisions, a branch, a commit, or a stash.
- **Staging** — stage or unstage whole files, hunks, or a marked range of diff lines, then commit.
- **Code intelligence on both sides** — symbol highlighting, symbol picker, go to definition, peek definition with a hover summary (signature and docs), and all references. Each revision gets its own language server workspace, so historical code resolves against historical code.
- **Navigation** — in-file search, go to line, next/previous occurrence of the highlighted symbol, and a minimap on the pane border showing the cursor and every occurrence.
- **Review comments** — comment on a line or range, edit or delete comments, browse them with their quoted code in one list, and copy them all as Markdown for an AI agent.
- **Configurable keys** — rebind any action in `~/.config/diffLsp/config.toml`.
- **External themes** — customize editor, diff, popup and syntax colors in one theme file. The built-in theme is [Cursor Default Dark Modern](themes/cursor-dark-modern.toml).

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
| `-V`, `--version` | Print the Git tag of the build, or its commit hash if untagged |

Press `B` to compare the worktree to an older commit instead of the index, for example the commit a merge request branched from, so the diff shows the whole request plus your uncommitted edits. The list starts at `HEAD`, the worktree's parent commit. This comparison is read-only and watches the worktree like `1`; press `1` to return to index → disk.

Inside the app, `3`, `4` and `5` pick a branch, commit or stash to review. The branch picker shows both local and remote-tracking branches by default. `Tab` and `Shift+Tab` cycle between Local, Remote and Both without clearing your search. Remote branches come from your last fetch.

Selecting a branch compares its tip to `HEAD` without changing your checkout. The header shows the review branch and the checked-out branch separately. Press `4` to browse history from the selected tip. Each commit shows only its changes against its first parent, so its file list can differ from the branch comparison. Return to Worktree (`1`) or Staged (`2`) to browse `HEAD` again.

In `4` and `B`, use `↑↓` or `PgUp`/`PgDn` to browse the entire history. The list loads more commits at either edge and keeps only two pages in memory. The range at the bottom shows which commits are loaded, counting from the tip. Typing filters that range by hash, age, message, author or file path. Even with no matches, press `↓` to search the next older page or `↑` to search a newer one.

The list shows each commit's hash and age, with the selected commit's full message, author, date and changed files beside it. `Tab` (or `→` at the end of the search text) moves into the details, where `↑↓`, `PgUp`/`PgDn` and `Home`/`End` scroll; `Tab` or `←` goes back to the list. Press `?` for the full shortcut sheet, which always shows your configured keys.

## Keys

These are the defaults; see [Configuration](#configuration) to change them. `Esc`, `Enter` and `Ctrl+C` are fixed.

`Cmd` keys and `Ctrl+M` need a terminal that reports them through the kitty keyboard protocol (such as kitty, Ghostty or WezTerm) and doesn't keep the shortcut for itself. Elsewhere `Ctrl+M` arrives as `Enter` and `Cmd` isn't sent, so use `%` or rebind them.

### Views and panes

| Key | Action |
|---|---|
| `1` / `2` | Worktree / staged changes |
| `B` | Compare the worktree to a commit (default: `HEAD`) |
| `3` / `4` / `5` | Compare a branch to `HEAD` / review a commit / review a stash |
| `/` | Find a changed file |
| `r` | Refresh |
| `Enter` | Open the highlighted file in a tab, or return to the tab left with `Esc` while the list still highlights the same file |
| `Ctrl+P` | Open a repository file from either side, including unchanged files |
| `Ctrl+E` | Browse open tabs across comparisons |
| `{` / `}` | Previous / next tab in this comparison |
| `Ctrl+W` | Close the active tab |
| `Ctrl+O` or `Alt+←` / `Alt+→` | Jump back / forward outside popups (`Alt+B` / `Alt+F` also work) |
| `Tab` / `Shift+Tab` | Next / previous pane |
| `D` | Toggle the unified diff |
| `z` | Toggle unchanged-line folding across the session |
| `Z` | In a source pane, open or close the nearest unchanged region on both sides |
| `Cmd+B` | Show / hide the file list |
| `Ctrl+Cmd+=` / `Ctrl+Cmd+-` | Grow / shrink the focused pane: the file list or a source pane wider, the unified diff taller |
| `Ctrl+Cmd+0` | Reset the focused pane to its configured size (equal sources by default) |
| `Esc` | Clear selection, or return to the file list |

Worktree (`1`, or `B` with a commit) watches for changes automatically, including new files, deletions and edits to the selected file. The list and diff update about once a second, keeping the current file selected when possible. Updates pause while a dialog is open. Other views don't watch; use `r` to refresh manually.

### Open files

Moving through the changed-file list previews files without opening tabs; a file that already has a tab shows that tab where you left it. Each comparison keeps its own tabs, cursor positions, focused panes and searches for the session. Returning to a comparison restores its tabs. Closing a tab returns to the most recently used tab or the list preview. Comments survive closing a tab.

In `Ctrl+E`, type to filter, then use the arrows and `Enter` to switch to a tab and its comparison. The current comparison is listed first, then the others, most recently left first. `Ctrl+T` opens the selected path in the current comparison. `Ctrl+W` closes the selected tab, `Ctrl+K` the others in its comparison and `Ctrl+X` that entire group.

Back and forward cover lookups, comment, symbol and line jumps, opened files, tab switches and comparison changes. A location whose line no longer exists moves to the nearest line; one whose file can no longer open is skipped.

Commit pairs stay pinned to their object IDs. Worktree and staged tabs follow live files when refreshed; edits to other files leave the open tab, its cursor and selection alone. Staging the last hunk leaves the file open without a diff. If a file disappears entirely, its tab remains available to retry with `r` or close. Recently shown files keep their syntax colours while their content is unchanged.

### Movement and search

Long lines wrap automatically in both source panes, the unified diff, and lookup previews and readers. Up, down and page movements follow screen rows. Line numbers, `0` / `$`, selections, staging and comments still refer to whole file or diff lines.

| Key | Action |
|---|---|
| `h` `j` `k` `l`, arrows | Move |
| `d` / `u` | Half page down / up |
| `PageDown` / `PageUp` | Page down / up |
| `w` / `b` | Next / previous word |
| `g` / `G` | First / last line |
| `0` / `$` | Start / end of line |
| `Ctrl+M`, `%` | Jump to the matching bracket; off a bracket, to the end of the enclosing one |
| `[` / `]` | Previous / next hunk; the footer shows the current hunk and total for the file |
| `Ctrl+F` | Search in the current file; `Enter` for the next match |
| `n` / `N` | Next / previous match after closing search |
| `Ctrl+G` | Go to line |

Vertical movement keeps your screen column across short or empty lines. Moving sideways or jumping to a new position sets a new column.

Press `z` to collapse long stretches of unchanged code. Each source keeps three lines of context beside each edit by default. A folded row shows the count and the original line range on that side. Gaps shorter than three lines after keeping context stay visible, as do files without edits. The unified diff stays intact.

Movement skips folded rows. Search, line jumps, `g` / `G` and code lookups reveal their destinations in both panes. Turning folding on keeps the cursor's region open. Use `Z` to close it or expand a nearby region. A selection across a fold includes the hidden lines. Comments inside a fold mark its border.

Within a replacement, diffLsp matches similar lines in order, ignoring spacing when choosing pairs. An extra line before or between edits gets its own insertion or deletion marker. Moving over it holds the other pane at that gap. The paired lines share intra-line highlighting, including in the unified diff. Ambiguous or very large edits use positional pairing. Staging always follows the original Git patch.

A changed line whose line ending differs from the line it replaces shows `␍` (CRLF) or `␊` (LF) after its text. Direction controls, which can make code read differently from what the compiler sees, show as `�`. Other zero-width characters highlight the character they are attached to. Joiners in emoji and non-Latin scripts are left alone.

The center gutter tapers to the insertion or deletion point for a one-sided change. Replacements connect red on Previous to green on Current. Set `show_connectors = false` under `[view]` to reclaim the gutter space. The border marks stay visible, with the cursor and highlighted symbol occurrences taking priority.

With `connector_renderer = "auto"`, direct Kitty, Ghostty and Rex sessions use antialiased pixel curves. Other terminals, including tmux, screen and Zellij, use shaded text cells. Set `connector_renderer = "cells"` to force text or `"kitty"` to request graphics in another terminal that supports the [Kitty graphics protocol](https://sw.kovidgoyal.net/kitty/graphics-protocol/). Pixel rendering requires RGB theme colors for `background`, `removed_text` and `inserted_text`. Popups temporarily switch to text so they can cover the gutter.

### Code intelligence

| Key | Action |
|---|---|
| `s`, `Ctrl+R`, `Cmd+R` | Pick a symbol in the current file |
| `Tab` / `Shift+Tab` in Symbols | Cycle Name, File and Type order without clearing the search |
| `Alt+G` / `Alt+Shift+G` | Next / previous occurrence of the highlighted symbol; stops at the first / last |
| `F11` | Peek definition, with the symbol's signature and docs above the source |
| `F12` | Go to definition in a full tab. If there are multiple matches, select one and press `Enter` |
| `Shift+F12` | Peek references in the All references popup |
| `o` in a lookup | Open the selected location or expanded reader cursor in a full tab |

Lookup jumps stay on the originating revision. Previous and Current results for a renamed file open the same tab on different sides. In the diff, removed lines use Previous; added and context lines use Current. Unchanged files still have both language-server contexts. External files, such as dependency sources, open read-only and can't be staged; lookups there use that side's language server for the same language. So do ignored files inside the repository, such as `node_modules` or `.venv` sources.

Language servers stay running while you move between files of the same language, project and tools, so following references doesn't restart them. TypeScript and JavaScript share one, as do C, C++ and Objective-C. Reading another file in a lookup popup reuses them too. The servers of the two comparisons you left most recently stay warm for a return, up to six server processes in all, lookup readers included; worktree and staged ones restart if the index (or, for staged, HEAD) changed since they started. Staging restarts only the side read from the index; `r` restarts them all.

Symbols start in File order (line, then column). Name sorts alphabetically. Type groups classes, structs, interfaces and enums first, then functions, constructors, methods, operators and local functions. Each group follows file order. The symbol order and branch filter are remembered independently until you quit.

Definition and reference lists group locations by file: each file heading shows its path and number of locations once, followed by every location's `line:col` and source line with the symbol emphasized. The selected location's heading stays at the top while its group scrolls, and the preview divider shows its relative path. Long lines are clipped around the symbol. The header shows the selected location, total locations and distinct file count, and a scrollbar on the right tracks longer lists. The preview below is syntax coloured.

In Peek definition and All references, press `Enter` on a result to read that file in the same popup. Use the usual cursor, word, line, page and half-page keys, `%` for matching brackets and `Alt+G` / `Alt+Shift+G` for highlighted occurrences. `Enter` returns to the selected result; `Esc` closes the lookup. Commands that would open another popup are disabled in the reader.

`Cmd+R` needs a terminal that forwards the Super key (kitty keyboard protocol); `Ctrl+R` always works.

### Staging

| Key | Action |
|---|---|
| `Space` | Stage/unstage the file (file list) or hunk (source or diff) |
| `v` in the diff | Mark lines; move to extend, `Space` to apply |
| `c` | Commit staged changes. Git runs in the background, so hooks and signing don't freeze the screen. Esc keeps the message for the next commit |

Revision comparisons are read-only. Resolve unmerged files and stage them outside diffLsp; `Space` won't mark a conflict as resolved.

If a lookup fails or you cancel a search or line jump, your marked diff lines stay selected. Cancelling a quit prompt while a commit runs keeps the commit running and shows its result when you return.

Staging a hunk of a previewed file opens it in a tab. If a Git clean filter changes which lines a file has, the Current pane shows the filtered text, as it would be staged. File names that aren't UTF-8 are listed with `�`, but can't be opened or staged.

### Review comments

| Key | Action |
|---|---|
| `v` in a source pane | Start a line selection; move to extend |
| `a` | Comment on the selection or current line |
| `Ctrl+N` | Newline in a comment; `Enter` saves |
| `Enter` in a source pane | Read comments covering this line |
| `C` | Open all comments, focused on this line or file when possible |
| `Alt+j` / `Alt+k` | Jump to the next / previous comment across files and comparisons |

The file list shows comment counts for the current comparison. Commented lines get a green `●` in the gutter. A short preview appears after the last line of a range when space permits. The footer shows the comment at the cursor even in narrow panes. The editor quotes the selection, or the original saved code when editing a comment.

When the file changes, comments move with their lines. If those lines were edited or now appear in several places, the comment stays where it was, with a dimmed `●`, and is marked as outdated.

In the source popup, use `j` / `k` to browse overlapping comments, `PageDown` / `PageUp` to scroll longer notes, `y` to copy just this comment and `Esc` to return to the code. In the full list, `Enter` jumps to the code and `y` copies all comments. Both views support `e` to edit and `x` to delete.

Comment jumps wrap in comparison, path and line order and reveal folded lines. `Alt+]` / `Alt+[` also work in terminals that report those keys separately. Some terminals interpret `Alt+[` as the start of an escape sequence and consume the next key.

The copied Markdown lists each comment with its file, line range, revision and quoted code, ready to paste into a coding agent. Comments live only for the session and are never written to the repository. Quitting with uncopied comments or an unsaved comment or commit message asks for confirmation. Press `Esc` at that prompt to return to your draft or lookup. While editing a draft, finish or cancel the edit before opening the comments list.

The `clipboard` setting chooses where the copy goes:

| Value | Behavior |
| --- | --- |
| `"auto"` (default) | In a Rex pane (`REX_BLOCK`) or an SSH session (`SSH_TTY`, `SSH_CONNECTION`), the terminal clipboard (OSC 52) on the machine you are typing at. Otherwise the native tools, falling back to OSC 52. |
| `"native"` | `pbcopy` on macOS, `clip.exe` on Windows, `wl-copy`, `xclip` or `xsel` on Linux: the clipboard of the machine running diffLsp. |
| `"osc52"` | Always the terminal clipboard. |
| `["cmd", "arg", …]` | Any program that reads the text on stdin, such as a clipboard bridge. |

OSC 52 needs a terminal that accepts it, such as Rex, kitty, WezTerm, Ghostty, Alacritty, foot or Windows Terminal; iTerm2 requires *Applications in terminal may access clipboard*. Inside tmux, diffLsp hands the text to `tmux load-buffer -w -`, which forwards it with the default `set-clipboard external`; older tmux needs `allow-passthrough on`. The terminal never confirms OSC 52, so the notice names the route instead.

## Configuration

diffLsp reads `$XDG_CONFIG_HOME/diffLsp/config.toml`, or `~/.config/diffLsp/config.toml` when `XDG_CONFIG_HOME` is unset. The file is optional; a mistake in it (unknown action, bad key, conflicting bindings) stops diffLsp at startup with the file path and the problem.

Start with [config.toml](config.toml) or just the settings you need. Restart to load changes. For example:

```text
~/.config/diffLsp/
  config.toml
  themes/
    review.toml
```

```toml
# config.toml
theme = "review"                    # before any [section]
clipboard = "auto"                  # auto, native, osc52 or ["cmd", "arg"]; see Review comments

[view]
show_files = true
show_diff = true                     # --no-diff always hides it at startup
show_connectors = true               # hide automatically below 24 columns per source pane
connector_renderer = "auto"          # auto, kitty or cells
fold_unchanged = false               # start with unchanged regions folded when true
fold_context = 3                     # lines beside each edit, minimum 1
split = 50                           # previous pane %, 15–85
# files_width = 28                   # columns, minimum 16
# diff_height = 10                   # rows, minimum 4
branch_filter = "both"               # both, local, remote
symbol_order = "file"                # file, name, type
watch_interval_ms = 750              # 0–60000; 0 disables polling
preview_delay_ms = 30                # 0–5000; file list selection delay

[lsp]
enabled = true                       # false disables even with --trust
timeout_ms = 30000                   # 1–300000
# server = "rust-analyzer"           # one executable for all files, no arguments

[popup]
width = 70
height = 70

[keys]
goto_definition = "ctrl+d"           # a string or list replaces the defaults
peek_definition = "ctrl+k"
references = ["shift+F12", "shift+F11"]
half_page_down = []                  # unbind
symbols = ["s", "ctrl+p"]
```

Omit `files_width` and `diff_height` to size panes automatically. Sizes are capped to fit the terminal. `show_files = false` starts in the source when available; focusing the file list still reveals it. Branch and symbol settings choose the initial picker tabs. Language-server [environment variables](#environment) override the file; `--no-lsp` always disables servers. A config file cannot grant trust.

### Popups

Definition results (`F12` for multiple matches or `F11` to peek), All references (`Shift+F12`) and the comments list (`C`) share the size saved under `[popup]`. Use `Alt+←` / `Alt+→` for width and `Alt+↓` / `Alt+↑` for maximum height. For terminals that intercept horizontal shortcuts, `Shift+←` / `Shift+→` and `Alt+B` / `Alt+F` also work.

Dimensions are saved automatically as percentages of the terminal (40–80, in steps of 5). Short previews shrink to fit. Other popups keep their own sizes, so filtering a list leaves its search field in place.

### Themes

`theme = "review"` selects `themes/review.toml` relative to `config.toml`, not the repository. Use letters, digits, hyphens and underscores, without an extension. Omit `theme` for the built-in colors. The name `cursor-dark-modern` loads a user file if present, otherwise the built-in version. Other missing files are errors.

**Migrating:** move `[current_line]` and `[symbol_highlight]` from `config.toml` to your theme file. All appearance settings belong there. Omitted settings inherit the [bundled theme](themes/cursor-dark-modern.toml), which lists every palette key and syntax rule.

```toml
# themes/review.toml
[colors]
background = "#181A20"
accent = "cyan"
inserted_line = "#143824"
removed_line = "#462330"

[current_line]
style = "underline"
color = "#72D3EB"

[symbol_highlight]
background = "#2E5345"
current_background = "#408F72"
border = "#FFFFFF"
mark = "#60FEC4"
box = true

[syntax]
rules = [
  { scope = "comment", foreground = "#90AE80", style = "italic" },
  { scope = "keyword, storage", foreground = "#CF8CF0" },
]
```

UI colors accept `#RRGGBB` or terminal names like `cyan`. Syntax rules use TextMate selectors, `#RRGGBB` foregrounds and/or a space-separated `style` (`bold`, `italic`, `underline`, or `""` to clear). Rules extend the defaults; set `inherit = false` under `[syntax]` to start with no rules. Unstyled text follows `colors.text`.

The source and unified diff panes underline the current line by default, keeping addition, deletion and selection backgrounds visible. Set `style = "whole_line"` to use a background instead. The optional `color` sets the underline or background in all panes. Omit it for distinct focused and unfocused colors. Terminals without underline color support may use the text color.

Occurrences of the symbol under the cursor are filled and boxed by a line above and below (a terminal cell has no room for sides), like Cursor's word highlight border. The occurrence at the cursor gets a stronger fill, and writes (as the language server reports them) a double line below. They also show in the unified diff and on unchanged lines of the other source pane. `border` colors the box and the text inside it, since terminals draw the top line in the text color; kitty doesn't draw top lines at all. `box = false` keeps only the fills, and the line below writes.

### Key bindings

A key is a character (`"G"` and `"g"` differ) or a named key (`tab`, `space`, `backspace`, `delete`, `insert`, `home`, `end`, `pageup`, `pagedown`, `up`, `down`, `left`, `right`, `f1`–`f24`), optionally prefixed with `ctrl+`, `alt+`, `shift+` and `cmd+` (also `super+`). `esc`, `enter`, `ctrl+c` and confirmation prompts stay fixed. Within a context, a custom binding takes precedence over a default, and two explicitly configured actions cannot share a key. Popup resize shortcuts take priority while a resizable popup is open. Use modified keys or function keys in text-entry dialogs to avoid interfering with typing.

| Group | Actions |
|---|---|
| Views | `worktree` `worktree_base` `staged` `branches` `commits` `stashes` `find_file` `refresh` `commit` `help` `quit` |
| Panes | `next_pane` `prev_pane` `toggle_diff` `toggle_folds` `toggle_fold` `toggle_files` `grow_pane` `shrink_pane` `reset_panes` |
| Movement | `down` `up` `left` `right` `half_page_down` `half_page_up` `page_down` `page_up` `next_word` `prev_word` `first_line` `last_line` `line_start` `line_end` `match_bracket` `next_hunk` `prev_hunk` |
| Search | `search` `search_next` `search_prev` `goto_line` |
| Open files | `open_file` `open_tabs` `close_tab` `next_tab` `prev_tab` `history_back` `history_forward` |
| Open files picker | `tab_here` `tab_close` `tab_close_others` `tab_close_group` |
| Code intelligence | `symbols` `next_occurrence` `prev_occurrence` `goto_definition` `peek_definition` `references` `open_location` |
| Staging and comments | `stage` `select` `comment` `comments` `next_comment` `prev_comment` |
| Comments list | `comment_edit` `comment_delete` `comment_copy` |
| Comment editor | `comment_newline` |
| Popup size | `popup_wider` `popup_narrower` `popup_taller` `popup_shorter` |
| Pickers | `picker_up` `picker_down` `picker_next_tab` `picker_prev_tab` `picker_details` `picker_list` `picker_page_up` `picker_page_down` `picker_first` `picker_last` |

## Language servers

Language servers can execute project code, so diffLsp asks once per session before starting any (or pass `--trust` / `--no-lsp`). A server starts the first time you focus a source pane, separately for each revision. Historical revisions are materialized into temporary directories using a private Git index; your index and working tree are never touched.

Snapshots are removed when no longer needed. If diffLsp crashes or is force-quit, the next launch cleans up abandoned snapshots in the same temporary directory. Active sessions and unmarked directories from older versions are left alone.

Rust builds for historical revisions go to `$XDG_CACHE_HOME/diffLsp/cargo` (or `~/.cache/diffLsp/cargo`), readable only by you, and are removed after 30 days without use. Set `CARGO_TARGET_DIR` to use another directory.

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

Servers are looked up on `PATH`, then in the repository's `node_modules/.bin`, `.venv/bin`, `vendor/bin` and `bin` directories from the file's folder up to the root. JavaScript and TypeScript projects that depend on TypeScript 7 always use its native `tsc --lsp`. Those on TypeScript 5–6 without a language server installed use the project's `tsserver.js` (which needs Node.js on `PATH` or in the repository). Deno projects are detected from `deno.json`/`deno.jsonc`.

If you manage tools with mise, launch with `mise exec -- difflsp` so project-pinned servers are on `PATH`. diffLsp resolves mise shims in the checkout and skips tools unavailable in the active version.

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
