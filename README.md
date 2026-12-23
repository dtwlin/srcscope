# srcscope

A read-only, keyboard-driven terminal explorer for large codebases. It indexes a
workspace in the background, highlights code with Tree-sitter, and lets you move
through definitions, references, includes, and history with Vim-style keys. When you
want to change something, it hands the file to your own editor at the exact line.

srcscope never modifies your source files and never executes anything from an untrusted
repository.

> Status: v0.1 feature-complete (milestone 5 of 5). Local navigation works immediately with
> zero setup and labels name-based results `Heuristic`; optional Workspace-Trust-gated
> language servers (`:trust` / `--trust-lsp`) upgrade navigation, references, hover, and
> call graphs to `Exact (LSP: <server>)`. Optional Gemini AI explanations (`ge`,
> `Space a`, `Space A`, `Space q`), model picker (`Space m`), and unified settings modal
> (`:settings`) are opt-in and gated by per-repository informed consent.

## Features in this build

- **Fast startup on big trees**: the file view opens immediately while a parallel
  walker indexes definitions into a local SQLite cache; later launches re-parse only
  changed files.
- **Languages**: Rust, C, C++, Assembly (GNU as / AT&T, NASM, ARM32, AArch64, RISC-V,
  including preprocessed `.S` files), Java, Go, Python, TypeScript/TSX, JavaScript,
  and Bash. All 10 languages are highlighted and indexed for navigation, call graphs,
  and UML diagrams (including extensionless `#!` scripts).
- **Navigation**: go to definition (`gd`), declaration (`gD`), type definition (`gt`),
  implementations (`gI`), alternates when a name has several definitions (`gL`),
  references (`gr`, with `[R]`/`[W]`/`[C]` badges and `w` read/write filtering), the
  include/import/`source` under the cursor (`gf`), header/source toggle (`ga`), jump
  history (`Ctrl-o` / `Ctrl-i`), and bookmarks (`m` / `'`). C calls resolve into assembly
  and back — even when `clangd` returns only a header prototype.
- **Optional trusted LSP**: workspaces open untrusted by default (zero language servers
  spawned). Run `:trust` (or `--trust-lsp` for one session, or configure
  `[lsp].trusted_prefixes`) to enable `clangd`, `rust-analyzer`, `gopls`, `jdtls`,
  `basedpyright`/`pyright`, `typescript-language-server`, or `bash-language-server`.
  While a server is starting or indexing (`$/progress`), srcscope keeps serving local
  results at 0 ms. Use `:lsp` to inspect/control servers and `srcscope eval` to measure
  local-vs-LSP accuracy.
- **Structure views & Git Blame**: interactive call graphs (`gc`), pinned Startup Flow
  (`Ctrl-g` in Entry Points or `:entry-flow`), reverse **Entry Path** (`gp` /
  `:entry-path`) tracing up to 5 possible static routes from discovered entry points to
  the enclosing function, and UML class/type diagrams (`gu` / `Space g`). Views render
  as compact Unicode trees or as a pannable **2D box-and-arrow canvas** (`Space G`
  full-screen, or `v` in a drawer at least 18 rows tall, with Sugiyama layered layout,
  `Tab`/`Shift-Tab` node focus, mouse drag pan, and `[x/W, y/H]` indicator; Entry Path
  renders one complete route at a time in the canvas). Includes session-only drawer
  pinning (`p` / `:graph-pin`), utility-noise filtering (`n`), per-node drill-down (`o`
  in Startup Flow), call-site selection (`o` or clicking the site count in Entry Path),
  route switching (`,` / `.` or clicking `‹` / `›`), `s` peek without leaving the
  drawer, `]q`/`[q` stepping from code (wrapping within the active route in Entry Path),
  live `◀ here` cursor tracking, stale-graph detection with explicit `R` /
  `:graph-refresh` and jump revalidation, cycle markers, clipboard yank (`y`), and
  injection-safe `:export-graph[!] <fmt> [path]` (active route for Entry Path) and
  `:export-routes[!] <fmt> [path]` (all routes with route-local node IDs) in Mermaid,
  PlantUML, DOT, and Unicode; plus read-only inline `git blame` gutter (`gb`) and commit
  diff viewer (`gB`).
- **Optional AI explanations (Gemini API)**: explain a symbol or visual selection (`ge` /
  `Space a`), explain the current file (`Space A`), or ask anchored follow-up questions
  (`Space q`) inside a Markdown-rendered streaming side panel (which auto-docks at the
  bottom on terminals narrower than 86 columns). Context is assembled off the UI thread
  from the index (and ready trusted LSP, when enabled), redacted locally, and previewed in
  a confirmation modal before the first send per repository. Pick a model via `Space m` or
  `:model [id]` (paginated from `/v1beta/models` with manual model ID fallback;
  precedence `--ai-model` > `SRCSCOPE_AI_MODEL` > `[ai].model`). Open the unified
  Settings modal with `:settings`, `:options`, or `:ai-config` (or `S` in the AI panel).
- **Reading aids**: default rendered Markdown preview for `.md`/`.markdown`/`.mdown`/`.mkd`
  files (GFM tables, task lists, YAML frontmatter summary, heading hierarchy, framed syntax-highlighted
  code blocks, headings outline in `Space t`/`Space o`/`[[`/`]]`, rendered-row search, clickable
  local links and `gf` links picker, toggle with `Space M`, `:markdown`, or clicking `[MD Preview]`),
  sticky scope headers, a definition preview that follows the cursor (`Space p`), hover with doc
  comments (`K`), an outline, a file tree, and highlighting of other uses of the word under the cursor.
- **Search & Entry Points**: fuzzy file and symbol pickers, static Entry Points
  discovery (`Space r` / `:entries[!]`) reading linker scripts, `compile_commands.json`,
  Makefiles, CMake, Cargo, Bazel, npm, `pyproject.toml`, and Java manifests strictly as
  text (never executing any build tool) plus per-workspace manual pins (`:entry-pin`,
  `:entry-unpin`, `Ctrl-x` in picker) and `[index] entry_symbols`, and workspace grep
  built on ripgrep's search engine with live filtering.
- **Terminal friendly**: works over SSH and inside tmux, copy via OSC 52, `NO_COLOR`
  support, 8 built-in themes (`ansi`, `tokyonight`, `catppuccin-latte`,
  `catppuccin-mocha`, `gruvbox-dark`, `nord`, `solarized-light`, `high-contrast`), custom
  TOML themes (`themes/<name>.toml`), `[ui.theme_overrides]`, contrast-guarded xterm-256
  quantization, and a compact 34-column top-right live theme switcher (`Space T` / `:theme`).
- **Mouse or keyboard**: everything works from the keyboard; the mouse adds wheel
  scrolling, click to place the cursor or open an item, right-click context menus across
  every pane (code, active selection, sidebar, drawer, graphs, AI panel), Ctrl+click (or
  Alt+click) to go to a definition, drag to select code or commit diffs (`y` copies), and
  drag to pan the 2D graph canvas.

## Install

Requirements: Rust 1.90 or newer and a C compiler (the Tree-sitter grammars and the
bundled SQLite are compiled from source). Linux is the primary platform; CI also builds
and runs the test suite on macOS. WSL is expected to behave like Linux but is not tested.

```sh
cargo install --path .
```

## Usage

```sh
srcscope                 # current workspace (untrusted / local-only by default)
srcscope path/to/repo    # a directory
srcscope src/main.c:120  # a file at a line (and optional :column)
srcscope --trust-lsp     # trust this workspace for LSP for this session
srcscope --no-lsp        # force local-only mode even in trusted workspaces
srcscope --ai-model gemini-2.5-flash  # override the configured Gemini model for this session
srcscope eval --trust-lsp --lang c   # measure local index accuracy vs. trusted LSP
```

The workspace root is the nearest directory containing `.git` (or another VCS
marker), otherwise the nearest build file such as `Cargo.toml` or `go.mod`.

Press `F1` inside the viewer for the full key list. The essentials:

| Keys | Action |
| :--- | :--- |
| `h j k l`, `w b e`, `gg G`, `Ctrl-d Ctrl-u`, counts | Vim motions |
| `gd` / `Enter`, `gD`, `gt`, `gI`, `gL` | definition, declaration, type definition, implementations, alternates |
| `:trust`, `:untrust`, `:lsp` | manage workspace LSP trust and inspect/start/stop/restart servers |
| `gr` | references (`[R]`/`[W]`/`[C]` badges; `w` filters writes/reads, `/` filters, `!text` excludes) |
| `gc`, `gu`, `Space g`, `Space G` | call graph, UML for type, UML for file, full-screen 2D graph canvas (`v` toggles tree/canvas, `Tab` cycles nodes) |
| `gb`, `gB` | toggle read-only `git blame` gutter, show commit diff for cursor line (drag selects, `y` copies, `m` toggles `+/-` markers) |
| `gf`, `ga` | open include/import (or Markdown links picker in preview), header ↔ source |
| `Space M`, `:markdown [preview\|raw]` | toggle rendered Markdown preview vs. raw source |
| `Ctrl-o`, `Ctrl-i` (`Tab`) | back, forward |
| `K` | hover; press again to scroll it |
| `Space f` / `Ctrl-p`, `Space s`, `Space o` | find file, symbol, symbol in file |
| `Space r`, `:entries[!]`, `:entry-pin` / `:entry-unpin` | entry points picker (static build/linker discovery; `Enter` opens, `Ctrl-g` opens pinned Startup Flow, `Ctrl-x` unpins), force refresh, persistent workspace pins |
| `:entry-flow`, `p`/`:graph-pin`, `n`, `o`, `s`, `R`/`:graph-refresh` | pinned Startup Flow (session-only drawer pin; distinct from saved workspace entry pins), toggle utility-noise filter, drill/collapse callee, peek in code keeping focus, refresh stale graph |
| `gp`, `:entry-path`, `,` / `.`, `o`, `:export-routes[!]` | trace up to 5 static Entry Paths to the enclosing function, switch routes, choose a call site on multi-site hops, export all routes separately (default `y`/`x`/`:export-graph` exports only the active route) |
| `Space /` | grep the workspace (regex, smart case) |
| `Space e`, `Space t`, `Space p` | file tree, outline, definition preview |
| `ge` / `Space a`, `Space A`, `Space q` | AI explain symbol/selection, explain file, ask follow-up |
| `Space m`, `Space i` / `Alt-a`, `Space 4` | choose AI model, toggle AI panel, focus AI panel |
| `:settings` / `:options` / `:ai-config` | open unified Settings modal (`Ctrl-s` saves, `Esc` cancels) |
| `]q` / `[q` | next / previous result without leaving the code |
| `Space E` | open the current position in your editor |
| `F10`, `:menubar [on\|off]` | open the top menu bar, or show/hide it |
| `:scrollbars [on\|off]` | show or hide auto-hiding vertical scrollbars |
| `v`, `V`, `yy` | select and copy |
| `:q` or `ZQ` | quit |

### Mouse

Mouse support is on by default. Every mouse action has a keyboard equivalent.

| Mouse | Action |
| :--- | :--- |
| Top menu bar | click `File`, `Go`, `Search`, `View`, `Tools`, or `Help` for dropdown menus (`F10` opens from keyboard; `:menubar` toggles) |
| Scrollbars | drag thumb to scrub, click track above/below thumb to page, `Shift`+click track to jump directly (auto-hidden when content fits; `:scrollbars` toggles) |
| Wheel | scroll the code (`Shift`+wheel scrolls sideways); move the selection in lists |
| Click | focus a pane, place the cursor, switch tabs, open an item, or focus a 2D canvas node |
| Right-click | open a context menu for code, selection, sidebar, drawer, graph, preview, or AI panel (includes `Show menu bar` when the top bar is hidden) |
| Ctrl+click or Alt+click | go to definition (`gd`), or jump straight to a clicked 2D canvas node; `Ctrl-o` comes back |
| Drag | select text in code or commit diffs (`y` copies, `Esc` clears; `m` toggles `+/-` markers in commit diffs), pan the 2D graph canvas, or drag pane borders to resize sidebar, drawer, or side-docked AI panel |
| Click badges | click `[←N` / `→M]` to jump back/forward, `[MD Preview]`/`[MD Raw]` to toggle Markdown, the LSP status badge for Language servers, or `F1 help` |
| Click a sticky header | jump to that scope |
| Click a Markdown link | follow local relative / `#heading` links in Markdown preview |

While srcscope uses the mouse, your terminal's own click-and-drag selection needs a
modifier, usually `Shift` (`Option` in iTerm2). Turn mouse support off with `:mouse`, or
permanently with `mouse = false` under `[ui]`. Some terminals reserve Ctrl+click (xterm
opens a menu; on macOS it often acts as a right click); use Alt+click or `gd` there.

### How navigation decides

Without a language server, srcscope matches names. Candidates are ranked by
location (same file, the implementation of an included header, same directory),
syntax (a call prefers functions, a type position prefers types), qualifiers
(`Foo::new`), and visibility (`static` C functions in other files rank last). For
`gd`, a prototype or `extern` declaration never outranks a definition; `gD` prefers
declarations. It jumps directly only when one candidate clearly leads; otherwise it
shows a picker. The status bar labels every such result `Heuristic`.

Assembly labels are found in plain and macro-wrapped forms, including Linux
`SYM_FUNC_START(name)`/`ENTRY(name)`, EDK2 `ASM_PFX(name):`, and Arm Trusted
Firmware `func name`.

### Entry Points, Startup Flow, and Entry Path

All three views are **static analysis** over indexed source text and manifests — nothing
from the workspace is executed, source order does not imply runtime execution order, and
a build target tag does not prove that a specific binary calls a function.

- **Workspace entry pins vs. transient drawer pins:** `:entry-pin` / `:entry-unpin`
  (and `Ctrl-x` in `Space r`) persist up to 64 workspace starting points in your session
  file. Pinning a test harness puts it in the same top tier as any other pin (in the
  picker, `gp`, and `:entry-flow` defaults); unpinned tests stay at the end of the
  picker and out of automatic entry matching. By contrast, `p` / `:graph-pin` pins the
  currently displayed Call Graph tab in the bottom drawer for the current session only
  so accidental navigation does not replace it.
- **Definition jumps vs. call-site jumps:** Startup Flow (`Ctrl-g` / `:entry-flow`) and
  Entry Path head rows jump to the symbol's **definition** (or top-level call site).
  Entry Path hop rows jump to the caller's **incoming call site**, aggregating multiple
  calls between the same caller and callee into one hop; press `o` or click `[N sites]`
  to preview and choose a specific call site.
- **Confidence, route ordering, and limits:** `gp` / `:entry-path` runs one bounded
  reverse search (up to 1,000 visited definitions, 12 hops, 24 distinct eligible callers
  per callee, 512 raw sites per callee, 20,000 path states, 512 candidates, and 32,768
  retained sites) and publishes up to 5 routes together. Unambiguous routes always rank
  ahead of routes with ambiguous hops (even if the ambiguous route starts at a manual
  pin), then by entry tier (pin > linker/flag/config > build target > language name),
  then fewer hops within the same confidence group and tier. Two-pass selection takes
  the best route per distinct entry before filling spare slots with alternatives
  (suppressing strict suffixes of higher-ranked routes). Uncertain hops are marked
  visibly in tree, canvas, and exports; truncated searches are labeled `Partial — search
  limit reached`.
- **Route-local stepping, stale refresh, and export:** While an Entry Path is pinned in
  the drawer, `]q` / `[q` from code wraps strictly within the active route. External
  edits mark a pinned graph `Stale · Refresh (R)` and revalidate definition and
  call-site jumps on disk before moving the cursor; `R` / `:graph-refresh` rebuilds the
  saved root or target rather than the current cursor. In Entry Path, `y`+format, `x`,
  and `:export-graph[!] <fmt> [path]` export only the active route; use **Export all
  routes** or `:export-routes[!] <fmt> [path]` to export every route as separate
  numbered sequences with route-local node IDs.

## Configuration

`$XDG_CONFIG_HOME/srcscope/config.toml` (usually `~/.config/srcscope/config.toml`; on
macOS without `XDG_CONFIG_HOME`, `~/Library/Application Support/srcscope/config.toml`):

```toml
[editor]
command = "nvim"            # default: $VISUAL, then $EDITOR, then vi

[ui]
theme = "tokyonight"        # ansi, tokyonight, catppuccin-latte, catppuccin-mocha, gruvbox-dark, nord, solarized-light, high-contrast
color_mode = "auto"         # auto, truecolor, 256, ansi16
tab_width = 4
sticky_headers = true
relative_line_numbers = false
markdown_preview = true     # render .md/.markdown/.mdown/.mkd files in preview by default
menu_bar = true             # show the 1-row top menu bar (toggle at runtime with :menubar)
scrollbars = true           # auto-hiding vertical scrollbars on overflowing panels/modals (:scrollbars)
mouse = true                # wheel, click, right-click, drag; false keeps the terminal's own selection
# [ui.theme_overrides]      # optional per-slot overrides (e.g. "#RRGGBB [bold|italic|dim|underline] [bg:#RRGGBB]")
# keyword = "#ff79c6 bold"

[index]
max_file_size_bytes = 2097152
exclude = ["third_party/", "*.generated.c"]
# Macros that define symbols, e.g. SYSCALL_DEFINE3(open, ...) defines sys_open.
# definition_macros = [{ pattern = "SYSCALL_DEFINE*", arg = 0, template = "sys_{}", kind = "Function" }]
# Extra entry-point symbol names surfaced in `Space r` / `:entries`.
# entry_symbols = ["Reset_Handler", "boot_main"]

[performance]
index_threads = 0           # 0 = derive from CPU count
interactive_threads = 0

[lsp]
enabled = true              # set false to disable LSP everywhere
trusted_prefixes = []       # e.g. ["~/work"] — auto-trusted workspace prefixes
request_timeout_ms = 5000
# [lsp.servers.clangd]
# command = "/usr/bin/clangd --background-index"
# disabled = false

[ai]
# API key precedence: GEMINI_API_KEY env > api_key_cmd > api_key (saved at 0600).
# api_key_cmd = "pass show gemini/api-key"  # tokenized directly (no shell), 5 s timeout, 4 KiB cap
# model = "gemini-2.5-flash"                # or choose via `Space m` / `:model` / `--ai-model`
# base_url = "https://generativelanguage.googleapis.com"
allow_insecure_http = false                 # non-loopback http:// requires true
context_budget_chars = 28000                # clamped to 4000..=120000
temperature = 0.2                           # clamped to 0.0..=2.0
# max_output_tokens = 2048
```

Files listed in `.gitignore` and `.srcscopeignore` are skipped.

A problem in `config.toml` never discards the whole file: an unknown section or key, or
an invalid value, is skipped with a warning in the status bar, and every other setting
still applies. Only a TOML syntax error falls back to the defaults.

## Diagnostics

srcscope writes no log by default. To record one, pass `--log-file PATH`, or set
`SRCSCOPE_LOG` to `error`, `warn`, `info`, `debug`, or `trace` (with `SRCSCOPE_LOG` alone,
the log goes to `srcscope.log` in the state directory listed below). The log holds
srcscope's own messages only, with control characters made visible. It is created
readable by you only, and past 8 MiB it is renamed to `srcscope.log.old` (or `PATH.old`)
and started afresh. Please attach it when reporting a bug.

## Data stored on your machine

Directories follow the XDG variables when they are set; the defaults are shown for
Linux and macOS.

- Index cache: `$XDG_CACHE_HOME/srcscope/` (`~/.cache/srcscope/`;
  macOS: `~/Library/Caches/srcscope/`), one subdirectory per workspace. Safe to delete;
  it is rebuilt on demand, or run with `--reindex`.
- Session (last position, bookmarks, jump history, pinned entry points), trusted workspace roots
  (`trusted_workspaces.json`), and per-repository AI consent (`ai_consent.json`): in the
  state directory, `$XDG_STATE_HOME/srcscope/` (`~/.local/state/srcscope/`;
  macOS: `~/Library/Application Support/srcscope/`).
- Diagnostic log, only when requested: `srcscope.log` in the state directory (see
  [Diagnostics](#diagnostics)).

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
```

CI (`.github/workflows/ci.yml`) runs rustfmt, clippy, the tests on Linux and macOS, a
build with the minimum supported Rust version, and `cargo deny` license and source checks,
plus a security advisory report that does not fail the build. See
[CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## License

Apache License 2.0. See [LICENSE](LICENSE).
