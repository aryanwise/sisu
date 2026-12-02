# `sisu-core` (`crates/sisu-core/`)

`sisu-core` implements Sisu's v1 deterministic code repair pipeline wired into `SisuEngine` (`src/lib.rs`).

## Folder Map

- [`src/README.md`](src/README.md) — Core library entry point (`SisuEngine`), pipeline diagram, and links to all module READMEs (`state/`, `runner/`, `knowledge/`, `packer/`, `patcher/`, `agent/`, `repair/`, `languages/`, `workspace/`).
- [`tests/README.md`](tests/README.md) — Integration test suites including the 5-case multi-language `repair_pipeline.rs` test suite, `tree_sitter_repair.rs`, `tree_sitter_live.rs`, and `agent_work.rs`.
