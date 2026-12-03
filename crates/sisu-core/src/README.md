# `sisu-core/src/` Architecture Overview

`crates/sisu-core/src/` contains Sisu's model-agnostic deterministic code repair engine (`SisuEngine`) and all six pipeline stages. Every folder has its own `README.md` detailing its structs, functions, and data flow.

## End-to-End Deterministic Repair Data Flow

```text
                        ┌─────────────────────────────────────────────┐
                        │           SisuEngine (lib.rs)               │
                        └────────────────────┬────────────────────────┘
                                             │
    1. state/           ──► Load AGENTS.md, single `[>]` milestone, config.toml, logs.jsonl
          │
    2. runner/          ──► Create Git checkpoint; run check/test command; parse stderr/stdout
          │                 (Auto-install allowlisted missing packages via cargo/uv/npm when needed)
          │
    3. state/logs.rs    ──► Compute SHA-256 error_hash; abort early if identical error loops
          │
    4. knowledge/       ──► Tree-sitter slice (via repair/tree-sitter/) + local API sniffing
          │                 (~/.cargo/registry/src, .venv, node_modules, project files)
          │
    5. packer/          ──► Assemble token-budgeted XML RepairPacket (decoupled for sisu-mcp)
          │                 (<milestone>, <error>, <broken_code>, <knowledge>, <previous_attempts>)
          │
    6. agent/           ──► LlmRuntime::repair (RigRuntime + local Ollama qwen2.5-coder:7b)
          │
    7. patcher/         ──► Strip prose/fences, reject lazy truncations, enforce AGENTS.md,
          │                 verify Tree-sitter syntax in memory, commit atomically via repair/tree-sitter/
          │
    8. runner/          ──► Re-run check/test command; log Resolved or iterate until fixed / loop guard
```

## Module Map

| Path | Public Entry Points | Role |
| --- | --- | --- |
| `lib.rs` | `SisuEngine`, `RepairReport`, `RepairStatus`, `EngineError` | Wires all pipeline modules into `SisuEngine::check_workspace` and `SisuEngine::repair_workspace` and re-exports the crate API. |
| `build.rs` | `SisuEngine::build_goal_observed`, `SisuEngine::run_saved_plan`, `BuildOptions`, `BuildEvent`, `BuildReport` | Builds a goal directly and verifies it with AST repair. Also executes a saved milestone plan when selected. |
| `models.rs` | `ProjectPlan`, `Milestone`, `TaskStatus`, `GeneratedPayload`, `FileWrite`, `RepairPayload`, `FilePatch` | Shared serializable JSON/schema contracts exchanged between planner, executor, repair agent, and CLI. |
| `state/` | `WorkspaceState`, `AgentsRules`, `ActiveMilestone`, `AttemptLogStore`, `SisuConfig`, `init_workspace` | Workspace initialization, `AGENTS.md` rule enforcement, `[>]` milestone extraction, loop-detecting JSONL logs, and plan validation. |
| `runner/` | `CommandRunner`, `CheckResult`, `Diagnostic`, `MissingPackage`, `GitCheckpoint`, `DependencyInstaller` | Verification command runner, multi-language stderr parser, non-destructive Git checkpoints, and allowlisted dependency installer. |
| `knowledge/` | `KnowledgeExtractor`, `ExtractedKnowledge`, `CodeContext`, `SymbolKnowledge`, `SnifferPaths` | Connects existing `repair/tree-sitter/` slicing with local crate/venv/node_modules/project signature sniffing. |
| `packer/` | `PacketBuilder`, `PacketBudget`, `PackerInput`, `RepairPacket` | Standalone, MCP-ready XML packet assembler with strict priority token-budget trimming. |
| `patcher/` | `SafePatcher`, `AppliedPatch`, `SafePatchError`, `strip_prose_and_fences`, `detect_lazy_truncation` | Pre-write safety firewall enforcing sanitization, no lazy truncations, `AGENTS.md` protection, and Tree-sitter syntax validation. |
| `agent/` | `LlmRuntime`, `RigRuntime`, `AgentConfig`, `ModelConfig`, `RepairPrompt`, `AgentEvent` | Streaming `rig` + Ollama LLM boundary returning validated JSON payloads. |
| `repair/` | `repair::tree_sitter::*` | Low-level Tree-sitter grammar loader, AST scope slicer, import extractor, and atomic byte-range patcher. |
| `languages/` | Reserved placeholder | Future language-adapter registry beyond the v1 diagnostic parsers. |
| `workspace/` | Reserved placeholder | Future isolated sandbox/snapshot working-copy abstractions. |
