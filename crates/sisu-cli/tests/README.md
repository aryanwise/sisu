# `sisu-cli` Integration Tests (`crates/sisu-cli/tests/`)

End-to-end subprocess tests exercising the compiled `sisu` CLI binary against temporary workspaces and local mock HTTP provider fixtures.

## Test Files

- `flow.rs` — Tests `sisu init`, `sisu check`, piped streaming chat, session resume/locking, plan validation/recovery, `SIGINT` cancellation, JSON error exit codes, and symlink safety. Run with `cargo test -p sisu-cli --test flow`.
