# Agent Runtime (`crates/sisu-core/src/agent/`)

The `agent` module is Sisu's strictly typed, streaming LLM boundary built on `rig` (`0.47.0`) and local Ollama (`qwen2.5-coder:7b` by default). It isolates `SisuEngine` from provider-specific APIs and guarantees that every LLM invocation returns a typed Rust payload (`ProjectPlan`, `GeneratedPayload`, or `RepairPayload`) while emitting real-time `AgentEvent` telemetry.

## Architecture & Data Flow

```text
SisuEngine (lib.rs) ──► LlmRuntime trait (mod.rs)
                            │
                            ▼
                     RigRuntime (provider.rs)
                     ├── Connects `ollama/<model>` via `Ollama::new().native_completion(...)`
                     │   or cloud providers via `rig::catalog::Catalog::default()`
                     ├── Uses strict JSON contracts from prompts.rs
                     ├── Streams tokens live via `tokio::sync::mpsc::UnboundedSender<AgentEvent>`
                     └── Extracts JSON via `patcher::extract_json_block`, validates via serde,
                         and auto-retries with parse feedback up to `max_retries`
                            │
                            ▼
                     LlmResponse<RepairPayload> ──► patcher::SafePatcher
```

## File Breakdown & Public API

| File | Public Structs / Traits / Consts | Responsibility |
| --- | --- | --- |
| `mod.rs` | `LlmRuntime`, `RigRuntime`, `AgentConfig`, `ModelConfig`, `MilestonePrompt`, `RepairPrompt`, `LlmResponse<T>`, `TokenUsage`, `AgentEvent`, `LlmError` | Provider-agnostic async trait boundary, role-based planner/coder model config, and streaming event definitions. |
| `provider.rs` | `RigRuntime` (`new`, `LlmRuntime` impl) | Implements streaming completions via `rig`, applies `OllamaOptions` (`num_ctx`, `keep_alive`), extracts JSON payloads, and handles retries & timeouts. |
| `prompts.rs` | `PROJECT_SYSTEM_PROMPT`, `EXECUTOR_SYSTEM_PROMPT`, `REPAIR_SYSTEM_PROMPT` | Static system prompts enforcing deterministic JSON schemas for planning, milestone execution, and surgical repairs. |
