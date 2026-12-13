# Contributing

Thanks for your interest in srcscope.

## Building and testing

```sh
cargo build
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

`cargo test` includes headless end-to-end tests of the user interface
(`tests/app_flow.rs`, `tests/mouse_flow.rs`) that index small temporary workspaces, and
Linux-only tests that run the real binary in a pseudo-terminal (`tests/signal_flow.rs`).

To see which code the tests exercise, install
[cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov) and run
`cargo llvm-cov --no-fail-fast` (add `--html` for a browsable report). New code should
come with tests that fail when it breaks.

CI checks formatting and runs clippy on Linux with a pinned toolchain (bumped
deliberately, so a new clippy release cannot fail CI without a code change), runs the test
suite on Linux and macOS, builds with the minimum supported Rust version (`rust-version`
in `Cargo.toml`), and runs `cargo deny` for licenses and sources. Security advisories are
reported by a separate job that does not fail the build. Raising the minimum Rust version
is a deliberate change: update `rust-version` and the CI job together.

## Architecture

| Area | Modules | Responsibility |
| :--- | :--- | :--- |
| Entry | `main.rs`, `config.rs`, `logging.rs`, `workspace.rs` | CLI, tolerant config loading, optional log file, workspace root discovery |
| Terminal UI | `tui/mod.rs`, `tui/terminal.rs` | Run loop, raw mode and alternate screen, signals, the input thread, editor handoff |
| Application state | `tui/app.rs` and `tui/app/*.rs` | `App` and its event handling, split by feature: index lifecycle, syntax cache, navigation, pickers, drawer, in-file search, key actions, commands, file tree, mouse |
| Rendering | `tui/render.rs`, `tui/theme.rs`, `tui/view.rs` | Drawing from already-loaded state (no file system access while drawing), themes, cursor motions |
| Index | `index/walker.rs`, `index/store.rs`, `index/arena.rs`, `index/search.rs` | Background walk and extraction, the single SQLite writer, read-only queries (`IndexReader`), the in-memory symbol arena, workspace grep |
| Language support | `syntax/languages.rs`, `syntax/highlight.rs`, `syntax/extract/*.rs`, `syntax/asm.rs` | Tree-sitter parsing with deadlines, highlighting, per-language extractors, the assembly scanner |
| Navigation logic | `intel.rs`, `nav/*.rs` | Definition ranking, hover text, buffers, include resolution, jump history |

Threads: the main thread owns `App` and draws; an input thread reads the terminal; one
index service thread is the only SQLite writer and drives parallel walker threads; a rayon
pool serves interactive work (parsing, fuzzy matching, picker previews) and a small
low-priority pool serves housekeeping (sorting, arena compaction, memory release).
Workspace grep and `:reindex` each run on one dedicated thread at a time. Background work
reports back through `AppEvent` messages. Slow or unbounded work stays off the main
thread; the waits left on it are bounded: opening the index at startup (SQLite busy
timeout, 5 s), reading a file you open (up to 128 MiB), a clipboard tool (about 1.5 s),
and pausing the input thread before the editor starts (up to 2 s).

## Guidelines

- Keep the viewer read-only: no feature may write to files inside the workspace
  unless the user explicitly asks for it with a destination path.
- Never execute code from the repository being viewed.
- Treat all text from the repository as untrusted; route it through `text::special`
  or `text::sanitize_inline` before it reaches the terminal.
- Bound work on untrusted input (file size, nesting, symbol counts, time) and make long
  operations cancellable; the existing `MAX_*` limits and deadlines show the patterns.
- Rendering must not touch the file system or recompute expensive state every frame;
  load and cache off the main thread and draw from the result.
- Navigation results that come from name matching must be labeled as heuristic.
- Log unexpected conditions with `log::warn!` or `log::error!` (user-visible toasts are
  logged automatically). Do not log file contents; panic messages are logged sanitized
  and truncated, as they are shown on screen.
- New dependencies must use permissive licenses (MIT, Apache-2.0, BSD, ISC, Zlib,
  Unicode, or Unlicense). `deny.toml` lists the allowed set.
- Add tests with every behavior change.

## Licensing

By contributing you agree that your contributions are licensed under the
Apache License 2.0.
