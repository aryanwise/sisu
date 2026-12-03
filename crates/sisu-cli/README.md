# `sisu-cli` (`crates/sisu-cli/`)

`sisu-cli` provides the `sisu` binary. Running `sisu` in a terminal opens the Ratatui interface with Chat, Plan, and Build modes. Create a Rust, Python, or TypeScript workspace with `sisu create`, then use `plan`, `run`, and `retry` to execute a saved plan. Shell subcommands support NDJSON output. See the [terminal UI guide](../../README.md#terminal-ui) for the workflow and keys.

## Folder Map

- [`src/README.md`](src/README.md) — Command catalog, app dispatcher, session persistence, configuration, input editor, and display rendering.
- [`tests/README.md`](tests/README.md) — End-to-end CLI process tests (`flow.rs`).
