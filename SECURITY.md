# Security

## Model

srcscope is designed for reading code you may not trust.

- **Read-only.** It never writes to files in the workspace. It writes only to its own
  cache and state directories, created with owner-only permissions.
- **Nothing from the repository is executed.** Indexing uses Tree-sitter parsers and a
  built-in assembly scanner. No build scripts, language servers, or repository-provided
  tools run in this build.
- **Untrusted text is sanitized before it reaches the terminal.** Control characters
  (including escape sequences), Unicode bidirectional overrides, and zero-width
  characters in source files, file names, and search results are shown as visible
  placeholders such as `^[` or `<U+202E>`, never sent raw.
- **Editor launch never uses a shell.** The editor command is split into words, and the
  file path is passed after `--`, so file names such as `-c!cmd` are not interpreted as
  options.
- **Clipboard.** Copying uses a local clipboard tool or the OSC 52 terminal sequence;
  payloads larger than 64 KiB are truncated.

Planned features that change this model (language servers, AI explanations, diagram
export) will be opt-in and documented here before they ship.

## Reporting a vulnerability

Please report suspected vulnerabilities privately through the repository host's
security advisory feature rather than in a public issue. Include steps to reproduce and
the affected version. We aim to acknowledge reports within a week.
