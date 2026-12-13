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
(`tests/app_flow.rs`) that index small temporary workspaces.

## Guidelines

- Keep the viewer read-only: no feature may write to files inside the workspace
  unless the user explicitly asks for it with a destination path.
- Never execute code from the repository being viewed.
- Treat all text from the repository as untrusted; route it through `text::special`
  or `text::sanitize_inline` before it reaches the terminal.
- Navigation results that come from name matching must be labeled as heuristic.
- New dependencies must use permissive licenses (MIT, Apache-2.0, BSD, ISC, Zlib,
  Unicode, or Unlicense). `deny.toml` lists the allowed set.
- Add tests with every behavior change.

## Licensing

By contributing you agree that your contributions are licensed under the
Apache License 2.0.
