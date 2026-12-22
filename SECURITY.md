# Security

## Model

srcscope is designed for reading code you may not trust.

- **Read-only by default; opt-in diagram export.** srcscope writes only to its own
  cache and state directories (created with owner-only permissions) unless you explicitly
  pass a destination path to `:export-graph[!] <fmt> <path>` or
  `:export-routes[!] <fmt> <path>`. File export unconditionally refuses `.git/` paths,
  refuses symlinks (`O_NOFOLLOW`), refuses to overwrite existing files without `!`
  (`O_EXCL`), and asks for confirmation before writing inside the active workspace
  (capturing the rendered payload before confirmation). Diagram serializers use opaque
  node IDs (route-local IDs for Entry Path routes) and escape format-specific directives
  (PlantUML `!include`/`%getenv`/`@enduml`, Mermaid `%%{init}%%`/`click`/`javascript:`,
  Graphviz DOT quotes/HTML).
- **Nothing from an untrusted repository is executed.** Indexing uses Tree-sitter
  parsers and a built-in assembly scanner. Entry-point discovery (`Space r` / `:entries`)
  reads linker scripts and build files strictly as text inside the canonical workspace
  root (capped at 256 manifests of 256 KiB each; `compile_commands.json` probed at five
  fixed paths up to 16 MiB and 200,000 records; regular files only, refusing FIFOs and
  symlinks escaping the root; Make variable expansion bounded in depth and bytes, never
  evaluating shell or function expressions). Optional read-only `git blame` (`gb`) and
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
- **Custom themes.** Optional `<name>.toml` files under `$XDG_CONFIG_HOME/srcscope/themes/`
  (or sibling `themes/` of `--config PATH`) validate names strictly (`^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`,
  rejecting `..` and path separators), skip symlinks during discovery, and are read via
  regular-file open capped at 64 KiB. Invalid keys or colors are ignored with a sanitized
  warning.

- **Opt-in AI explanations (Gemini API) & informed consent.** Zero network requests are
  made unless you explicitly invoke an AI command (`ge`, `Space a`, `Space A`, `Space q`,
  or `Space m`). Before the first transmission for a repository, srcscope checks the
  canonical-path denylist (`.env*`, private keys/keystores, config/data files matching
  secret/credential patterns, plus optional `.srcscopeaiignore`), builds and redacts the
  context locally (unconditional PEM keys, common API token prefixes, JWTs, and
  credentialed URLs; name-gated high-entropy tokens; git history excluded), and shows the
  exact context manifest (files, counts, redactions, host, and model) for approval
  (`Always`, `This session`, or `Cancel`). Persistent approvals are stored fail-closed
  with `0600` permissions in `$XDG_STATE_HOME/srcscope/ai_consent.json`.
- **AI transport, credentials & prompt-injection fencing.** API keys resolve in order
  `GEMINI_API_KEY` > `[ai].api_key_cmd` (tokenized directly via `shlex`, never a shell,
  5 s timeout, 4 KiB stdout cap, stderr discarded) > `[ai].api_key` (written atomically at
  `0600` via targeted key patching; env-sourced keys are never written to disk unless you
  explicitly enter a key in the masked Settings field, whose draft buffer is zeroized on
  drop). Keys are sent strictly in the `x-goog-api-key` header (never in URL queries),
  HTTP redirects are disabled (`max_redirects(0)`), non-loopback `base_url` values require
  `https://` unless `allow_insecure_http = true`, embedded credentials/queries/fragments
  in `base_url` are rejected, model IDs are strictly validated, and SSE lines / model
  lists are capped at 4 MiB (error bodies at 64 KiB). Source snippets are fenced inside
  per-request 128-bit CSPRNG-nonced `<untrusted_code_{nonce}>` tags, `thought: true` parts
  are not rendered into the transcript, and all rendered Markdown passes through the same
  ANSI/control/BiDi sanitizer before reaching the terminal.

## Reporting a vulnerability

Please report suspected vulnerabilities privately through the repository host's
security advisory feature rather than in a public issue. Include steps to reproduce and
the affected version. We aim to acknowledge reports within a week.
