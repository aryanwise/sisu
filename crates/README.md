# Sisu Workspace Crates (`crates/`)

This workspace is split into two crates separating core execution/repair logic from terminal interaction:

| Crate | README | Role |
| --- | --- | --- |
| `sisu-core` | [`sisu-core/README.md`](sisu-core/README.md) | Model-agnostic deterministic repair engine (`SisuEngine`), workspace state, execution/dependency runner, Tree-sitter + local package knowledge extractor, MCP-ready XML packet packer, safe patcher, and `rig`/Ollama agent runtime. |
| `sisu-cli` | [`sisu-cli/README.md`](sisu-cli/README.md) | Terminal CLI and interactive REPL (`sisu init`, `sisu check`, `sisu check --repair`, `sisu chat`, `sisu plan`) built on top of `sisu-core`. |
