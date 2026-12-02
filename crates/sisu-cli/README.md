# `sisu-cli` (`crates/sisu-cli/`)

`sisu-cli` provides the `sisu` binary: one-shot commands (`sisu init`, `sisu check`, `sisu check --repair`, `sisu chat`, `sisu plan`) and a Reedline interactive REPL backed by `sisu-core`.

## Folder Map

- [`src/README.md`](src/README.md) — Command catalog, app dispatcher, session persistence, configuration, input editor, and display rendering.
- [`tests/README.md`](tests/README.md) — End-to-end CLI process tests (`flow.rs`).
