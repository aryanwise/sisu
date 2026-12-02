# `sisu-core` Integration Tests (`crates/sisu-core/tests/`)

Integration test suites covering the Tree-sitter primitives, the `rig` + Ollama agent runtime, and the full v1 deterministic repair pipeline (`state -> runner -> knowledge -> packer -> agent -> patcher -> runner`).

## Test Files

| File | Scope | How to Run |
| --- | --- | --- |
| `repair_pipeline.rs` | 5 realistic end-to-end broken-code repair cases across Rust, Python, and TypeScript (wrong crate/API signature, Pydantic v1→v2 mismatch, missing import/dependency with allowlisted `uv add`, TypeScript interface mismatch with `node_modules` `.d.ts` sniffing, and multi-attempt loop prevention with `AGENTS.md` + lazy-truncation safety gates), plus an `#[ignore]` live Ollama test. | `cargo test -p sisu-core --test repair_pipeline` |
| `tree_sitter_repair.rs` | Unit/integration tests for `sisu_core::repair::tree_sitter` grammar initialization, import extraction, AST scope slicing, line windows, and atomic byte-range patching. | `cargo test -p sisu-core --test tree_sitter_repair` |
| `tree_sitter_live.rs` | Live end-to-end test invoking local Ollama (`qwen2.5-coder:7b`) + `rustc` on a broken Rust scope (`#[ignore]`). | `cargo test -p sisu-core --test tree_sitter_live -- --ignored --nocapture` |
| `agent_work.rs` | Verifies `RigRuntime` initialization with `ollama/qwen2.5-coder:7b` and includes an `#[ignore]` live planning test. | `cargo test -p sisu-core --test agent_work` |
