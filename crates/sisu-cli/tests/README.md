# `sisu-cli` Integration Tests (`crates/sisu-cli/tests/`)

End-to-end subprocess tests exercising the compiled `sisu` CLI binary against temporary workspaces and local mock HTTP provider fixtures.

## Test Files

- `flow.rs` — Exercises direct Build with AST repair, JSON plan import, opt-in milestone execution, retry, and restore alongside verification, streaming chat, session locking, cancellation, and JSON errors. A Python fixture installs a local wheel and repairs a failed test in the milestone workflow. Run with `cargo test -p sisu-cli --test flow --locked`.
