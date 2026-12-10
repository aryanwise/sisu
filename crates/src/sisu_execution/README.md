# `sisu_execution`

`sisu_execution` is the deterministic, model-agnostic execution engine of **sisu**, wired directly to `sisu_specs` (workspace config, isolated language environments, `.sisu/state.toml`, `.sisu/shadow.git`) and `sisu_search` (SQLite + Tantivy `0.27.0` + `LexicalSymbolReranker`).  
All planning, building, AST inspection, checking, repair, and judging logic is **language- and framework-agnostic** across Python, TypeScript/TSX, and Rust.

---

## Architecture & Pipeline

```text
ExecutionRunner::run(project_dir, language, search, llm, optional_judge_llm)
        │
        ├── 1. plan/     ──► sisu_search::plan_lookup (metadata only: index_id, symbol, desc, helper)
        │                     ├── rig::Agent generates bounded milestones JSON
        │                     └── Deterministic Plan Gate (blocks locked_paths & unknown index_ids)
        │
        └── For each validated milestone:
              ├── ShadowGit checkpoint + WorkspaceState::start_milestone()
              ├── 2. build/    ──► sisu_search::build_fetch (full code + <=2 1-hop related_ids)
              │                     ├── Verified on-disk AST symbol forwarding from prior milestones
              │                     └── Safe permitted-path edit application + rerank_logs tracking
              ├── 3. checker/  ──► Anti-hallucination & anti-cheating milestone lock:
              │                     ├── (a) Non-empty diff in .sisu/shadow.git vs checkpoint
              │                     ├── (b) Tree-sitter AST confirms non-stub expected_symbols
              │                     ├── (c) All effective_verify_cmds() exit 0 in isolated env
              │                     └── Updates rerank_logs.checker_passed + ShadowGit::snapshot on pass
              ├── 4. repair/   ──► Triggered ONLY on checker failure:
              │                     ├── Structured stderr parser (Python / Rust / TypeScript / generic)
              │                     ├── Progressive 3-level AST scope escalation (Local -> Enclosing -> Container)
              │                     ├── sisu_search::repair_lookup (error_tags + symbol + gotcha boost)
              │                     ├── SHA-256 failed_hashes dedup + Tree-sitter syntax pre-check
              │                     └── ShadowGit::rollback(checkpoint) if max_retries exhausted
              └── 5. judge/    ──► Optional; runs ONLY after checker passes:
                                    ├── Reuses primary agent OR separate configured ModelConfig/Agent
                                    └── Inspects intent/shortcuts; max 1 bounded revision (auto-rollback if broken)
```

---

## Submodules & Per-Folder Documentation

| Folder / File | Responsibility | Docs |
| :--- | :--- | :--- |
| `mod.rs` | `ExecutionRunner` orchestrator, `ExecutionLlm` trait + `RigLlmClient` adapter, safe edit applier, locked-path checks, and SHA-256 patch hashing. | This README |
| `ast.rs` | Feature-gated Tree-sitter engine (`ts-python`, `ts-typescript`, `ts-rust`) using `TreeCursor` traversal for syntax pre-checks, stub detection, on-disk symbol summarization, and 3-level progressive repair slicing with graceful fallback. | Covered in `checker/README.md` & `repair/README.md` |
| `plan/` | Plan-mode metadata lookup (`plan_lookup`), bounded milestone generation, and deterministic plan gate (`validate_plan`). | [plan/README.md](./plan/README.md) |
| `build/` | Build-mode snippet/prerequisite hydration (`build_fetch`), verified on-disk workspace forwarding, and permitted-path editing. | [build/README.md](./build/README.md) |
| `checker/` | Three-gate milestone lock (shadow.git diff, Tree-sitter non-stub symbol check, isolated `verify_cmds`), `WorkspaceState` + `rerank_logs` updates, and pass-only `ShadowGit::snapshot`. | [checker/README.md](./checker/README.md) |
| `repair/` | Structured error parsing, syntax pre-checks, 3-level AST scope escalation, `repair_lookup` + `related_ids` widening, `failed_hashes` dedup, and `ShadowGit::rollback`. | [repair/README.md](./repair/README.md) |
| `judge/` | Optional post-checker semantic judge supporting primary or separate model + custom user prompt with at most 1 bounded revision pass. | [judge/README.md](./judge/README.md) |

---

## Usage Example

```rust
use std::path::Path;
use sisu::sisu_execution::{ExecutionConfig, ExecutionRunner, RigLlmClient};
use sisu::sisu_search::SisuSearchEngine;
use sisu::sisu_specs::{LoadOverrides, SisuHome, SisuSpec};

# async fn run() -> anyhow::Result<()> {
let home = SisuHome::resolve()?;
let loaded = SisuSpec::load_workspace_with_home(
    Path::new("/path/to/project"),
    LoadOverrides::default(),
    &home,
)?;
let project_dir = loaded.spec.location.project_path();
let search = SisuSearchEngine::open(
    &project_dir.join(".sisu/sisu.db"),
    &project_dir.join(".sisu/shards/active_index"),
)?;

let primary_llm = RigLlmClient::from_spec(&loaded.spec, &home)?;
let config = ExecutionConfig::default(); // enable `config.judge` optionally
let judge_client = config.judge.build_separate_client(&home)?;

let runner = ExecutionRunner::new(config);
let report = runner
    .run(
        &project_dir,
        &loaded.spec.language,
        &search,
        &primary_llm,
        judge_client.as_ref().map(|c| c as &dyn sisu::sisu_execution::ExecutionLlm),
    )
    .await?;
println!("All milestones passed: {}", report.all_passed);
# Ok(())
# }
```

---

## Deterministic Multi-Shard Scoping (`search_filter_for_workspace_dir`)

`ExecutionRunner::search_filter_for_workspace_dir(workspace_spec, project_dir)` scopes retrieval deterministically across workspaces with single or multiple matched dependencies:
1. Explicit single `workspace_spec.shard_id` → `SearchFilter::for_pack(shard_id)`.
2. Persisted `workspace_spec.active_shard_ids` (sorted, deduplicated auto-detected dependency matches) → `SearchFilter::for_packs(...)`.
3. Unpacked shards for `workspace_spec.language` in `<project_dir>/.sisu/shards/` → `SearchFilter::for_packs(...)`.
4. Explicit `workspace_spec.framework` (+ `framework_version`) → `SearchFilter::for_framework(...)`.
5. Language-only fallback.

---

## CLI Execution Runner (`sisu run` & `sisu pack-shard`)

Execute the full `plan -> build -> checker -> repair/rollback -> optional judge` pipeline directly from the CLI against real local/API `rig` models (`ollama`, `openai-compat`, `llamacpp`, `openai`, `anthropic`, `gemini`, `openrouter`) or the deterministic `--scripted-llm` offline test harness:

```bash
# 1. Pack a generic JSONL pack into a .tar.zst shard
cargo run --manifest-path crates/Cargo.toml -- pack-shard \
  --input data/packs/<language>/<framework>_<ver>.jsonl \
  --output ~/.sisu/shards/<language>_<framework>_<ver>.tar.zst

# 2. Run against a local Ollama or OpenAI-compatible model
cargo run --manifest-path crates/Cargo.toml -- run \
  --project /path/to/project \
  --sisu-home ~/.sisu \
  --shards-dir ~/.sisu/shards \
  --source local \
  --provider ollama \
  --model qwen2.5-coder:7b \
  --verify-cmd "pytest -q" \
  --max-retries 3
```
Pass `--provider openai-compat --base-url http://localhost:11434/v1` for any OpenAI-compatible local endpoint, `--judge` (with optional `--judge-model` / `--judge-prompt`) for post-checker judging, or `--scripted-llm responses.json` for deterministic offline test execution.

---

## Running Tests

From the repository root:
```bash
cargo test --manifest-path crates/Cargo.toml --offline
# Optional live Ollama/Qwen smoke test (skips gracefully if Ollama is not running):
cargo test --manifest-path crates/Cargo.toml --offline --test live_ollama_smoke -- --nocapture
```
Tests cover:
1. Deterministic plan gate validation (rejecting `locked_paths`, unknown/hallucinated `index_id`s, and missing `target_files`/`expected_symbols`).
2. Plan / Build / Repair shard retrieval (`plan_lookup` metadata-only prompt compactness, `build_fetch` 1-hop `related_ids`, `gotcha`-boosted `repair_lookup`, and SQLite `rerank_logs.checker_passed` updates).
3. Tree-sitter AST symbol & stub detection across Python, Rust, and TypeScript (`pass`, `...`, `NotImplementedError`, `todo!()`, `unimplemented!()`, empty `{}`).
4. `checker/` anti-stub & non-empty-diff milestone locking and `ShadowGit::snapshot` on pass only.
5. `repair/` structured multi-language error parsing, progressive 3-level AST scope escalation, Tree-sitter syntax pre-checks, SHA-256 `failed_hashes` deduplication, and `ShadowGit::rollback` on retry exhaustion.
6. Optional `judge/` semantic verification with separate judge client + custom user prompt, bounded 1-revision recovery, and automatic rollback if a judge revision breaks `checker/`.
