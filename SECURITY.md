# Security

## Model

srcscope is designed for reading code you may not trust.

- **Read-only by default; opt-in diagram export.** srcscope writes only to its own
  cache and state directories (created with owner-only permissions) unless you explicitly
  pass a destination path to `:export-graph[!] <fmt> <path>`. File export unconditionally
  refuses `.git/` paths, refuses symlinks (`O_NOFOLLOW`), refuses to overwrite existing
  files without `!` (`O_EXCL`), and asks for confirmation before writing inside the active
  workspace. Diagram serializers use opaque node IDs and escape format-specific directives
  (PlantUML `!include`/`%getenv`/`@enduml`, Mermaid `%%{init}%%`/`click`/`javascript:`,
  Graphviz DOT quotes/HTML).
- **Nothing from an untrusted repository is executed.** Indexing uses Tree-sitter
  parsers and a built-in assembly scanner. Optional read-only `git blame` (`gb`) and
  `git show` (`gB`) invoke `git` directly (never a shell) with `core.fsmonitor=false`,
  `--no-ext-diff`, `--no-textconv`, `GIT_TERMINAL_PROMPT=0`, `--` path separation, and
  strict hex commit hash validation so repository config cannot execute arbitrary
  commands.
- **Workspace Trust gate for optional language servers.** Zero language servers spawn
  until a workspace is explicitly trusted via `:trust` (persisted with owner-only `0600`
  permissions in `$XDG_STATE_HOME/srcscope/trusted_workspaces.json`), `--trust-lsp`
  (session-only), or a component-wise canonical prefix in user-global
  `[lsp].trusted_prefixes` (which rejects `/`). Relative server executable paths (such as
  `./clangd`) and relative `$PATH` entries are refused; `rust-analyzer` defaults
  `cargo.buildScripts.enable = false` and `procMacro.enable = false`; server-to-client
  `workspace/applyEdit` and `workspace/executeCommand` requests are rejected (`-32601`)
  to preserve read-only viewing; and incoming LSP messages are capped at 32 MiB.
  Pass `--no-lsp` or set `[lsp] enabled = false` to disable LSP globally.
- **Untrusted text is sanitized before it reaches the terminal.** Control characters
  (including escape sequences), Unicode bidirectional overrides, and zero-width
  characters in source files, file names, and search results are shown as visible
  placeholders such as `^[` or `<U+202E>`, never sent raw.
- **Editor launch never uses a shell.** The editor command is split into words, and the
  file path is absolute and, for editors that accept it, passed after `--`, so file names
  such as `-c!cmd` are not interpreted as options.
- **Clipboard.** Copying pipes the text to a local clipboard tool (`pbcopy`, `wl-copy`, or
  `xclip`) or, on remote sessions and when no tool works, sends it to the terminal with the
  OSC 52 sequence, truncated to 64 KiB.
- **Diagnostic log.** Off unless requested (`--log-file` or `SRCSCOPE_LOG`). The file is
  created readable by its owner only, rotated at 8 MiB, and control characters in
  messages are made visible.

Planned features that change this model (AI explanations) will be opt-in and documented
here before they ship.

## Reporting a vulnerability

Please report suspected vulnerabilities privately through the repository host's
security advisory feature rather than in a public issue. Include steps to reproduce and
the affected version. We aim to acknowledge reports within a week.
