# `sisu-core` (`crates/sisu-core/`)

`sisu-core` implements workspace repair and milestone execution through `SisuEngine`. Build applies validated file changes in milestone order and checks each milestone with the workspace verifier.

## Folder Map

- [`src/README.md`](src/README.md) — Core library entry point (`SisuEngine`), pipeline diagram, and links to all module READMEs (`state/`, `runner/`, `knowledge/`, `packer/`, `patcher/`, `agent/`, `repair/`, `languages/`, `workspace/`).
- [`tests/README.md`](tests/README.md) — Integration test suites including the 5-case multi-language `repair_pipeline.rs` test suite, `tree_sitter_repair.rs`, `tree_sitter_live.rs`, and `agent_work.rs`.
