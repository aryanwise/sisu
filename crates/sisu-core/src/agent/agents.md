## Agent Module (`crates/sisu-core/src/agent/`)

The `agent` module is Sisu's strictly typed, streaming LLM boundary. It isolates the core orchestrator from `rig-core` and provider-specific quirks, guaranteeing that every LLM call returns a verified Rust struct (`ProjectPlan`, `GeneratedPayload`, or `RepairPayload`) alongside real-time UI/CLI events.

### Architecture & Data Flow

```text
orchestrator.rs ──► LlmRuntime trait (mod.rs)
                        │
                        ▼
                 RigRuntime (provider.rs)
                 ├── Uses system contracts from prompts.rs
                 ├── Streams tokens live via mpsc channel (AgentEvent)
                 └── Strips fences, validates JSON, auto-retries on parse failure


File Breakdown

1. mod.rs — Public Contract & Configuration

Defines the firewall between Sisu's state machine and the underlying LLM provider:

⚬ LlmRuntime trait: Async interface (plan, generate_milestone, repair) implemented by RigRuntime. The orchestrator only interacts with this trait.
⚬ ModelConfig & AgentConfig: Role-based routing separating planner (temperature: 0.3) and coder (temperature: 0.05) settings, including model_ref, context_window, max_output_tokens, max_retries, and timeout_secs.
⚬ MilestonePrompt & RepairPrompt: Split into static_prefix and dynamic_task/dynamic_packet so unchanging repo context stays at the front of the prompt for KV-cache reuse.
⚬ AgentEvent & LlmResponse<T>: Real-time stream events (Status, Token, Retry, Usage) and the typed response wrapper carrying accumulated TokenUsage and attempt count.
⚬ LlmError: Unified error enum (Config, RequestFailed, ExtractionFailed).

2. prompts.rs — System Contracts

Holds the three static system prompts that enforce deterministic JSON output and prevent models from proposing shell or package-manager commands:

⚬ PROJECT_SYSTEM_PROMPT: Converts a user goal into 3–8 ordered milestones (M1..Mn), target language, check_command, and bare registry dependencies.
⚬ EXECUTOR_SYSTEM_PROMPT: Implements a single milestone, returning full file contents (files) and any newly required registry packages (add_dependencies).
⚬ REPAIR_SYSTEM_PROMPT: Performs surgical fixes from compiler/test diagnostics, returning verbatim search-and-replace patches (file, original_snippet, replacement_snippet) and add_dependencies.

3. provider.rs — RigRuntime Implementation

Implements LlmRuntime using rig-core (0.47.0) and DynModel<Completion>:

⚬ Model Routing (connect_model): Routes ollama/<model> references to Ollama::new().native_completion(...) (enabling typed OllamaOptions like num_ctx and keep_alive("10m")), and falls back to Catalog::default().connect(...) for cloud providers.
⚬ Streaming & Self-Repair (stream_and_parse<T>):
  1. Wraps model.stream(request) in tokio::time::timeout.
  2. Emits AgentEvent::Token live as Item::Event(StreamEvent::Text) chunks arrive.
  3. Finalizes the stream with stream.finish().await to surface trailing errors and accumulate TokenUsage.
  4. Strips markdown code fences and deserializes into T via serde_json.
  5. On JSON parse failure, feeds the exact serde_json error back to the model and retries up to cfg.max_retries times before returning LlmError::ExtractionFailed.
```
