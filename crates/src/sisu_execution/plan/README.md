# `sisu_execution::plan`

The **Plan** stage decomposes a workspace goal into ordered, bounded milestones and enforces a **deterministic plan gate** before any code is modified on disk.

---

## Workflow

1. **Multi-Clause Compact Plan-Mode Retrieval (`multi_clause_plan_lookup` / `sisu_search::plan_lookup`)**
   - Splits multi-requirement goals (e.g. `(1) ... (2) ... (3) ...`, bullet lists, or multi-sentence goals while stripping `"Do not modify ..."` negative lock sentences) and queries `plan_lookup` for both the full goal and individual clauses.
   - Merges results coverage-first into `plan_top_k` so secondary requirements are never crowded out by earlier clauses, while still returning **metadata only** (`index_id`, `symbol`, `desc`, `helper`, `kind`, `score`) — **never full `code` snippets**.
2. **Model-Aware Bounded Milestone Generation (`ExecutionLlm` / `rig::Agent`)**
   - Composes phase guidance from shared `crate::sisu_specs::prompts` (`ModelPromptProfile`, `plan_phase_guidance`), applying a bounded default `max_tokens` budget (`768` when unset) and structured JSON schema output when supported by the provider.
   - Instructs the planner to group cohesive single-file changes into a single milestone, exclude locked paths (`tests/`, `.sisu/`), and place ONLY locally declared/modified symbols in `expected_symbols`.
3. **Deterministic Plan Gate (`validate_plan_with_context`) + 1-Shot Bounded Re-Plan**
   - Rejects plans before execution begins if ANY rule fails:
     - Plan is empty or exceeds `PlanConfig::max_milestones`.
     - Any milestone has an empty or duplicate `id`.
     - Any milestone omits `target_files` or `expected_symbols`.
     - Any `target_file` escapes `<project_root>` (`..`, absolute path) or touches `locked_paths` (`tests/`, `.sisu/`, `.git/`).
     - Any `expected_symbol` is detected as an imported external symbol in an existing `target_file` (via Tree-sitter `inspect_imported_symbols`), rather than a local declaration.
     - Any referenced `shard_index_id` does not exist in SQLite (`SearchDb::get_snippet`).
   - When JSON parsing or `validate_plan_with_context` rejects a plan, feeds the exact rejection diagnostics back via `prompts::replan_correction_guidance` for **1 bounded re-plan retry** (`PlanConfig::max_replan_retries = 1`) before persisting a terminal `last_failed_phase = "plan"` failure in `.sisu/state.toml`.
4. **State Persistence**
   - Registers all validated milestones in `<project_root>/.sisu/state.toml` via `WorkspaceState::upsert_milestone` (`status = pending`).

---

## Key Types & Functions

| Symbol | Purpose |
| :--- | :--- |
| `PlanConfig` | Bounds `max_milestones` (default `8`) and `plan_top_k` (default `6`). |
| `PlannedMilestone` | Typed milestone contract (`id`, `title`, `description`, `target_files`, `expected_symbols`, `shard_index_ids`). |
| `MilestonePlan` | Validated milestones plus `retrieved_plan_hits` and `plan_log_ids`. |
| `PlanGateViolation` | Typed deterministic rejection reasons (locked paths, unknown `index_id`, missing symbols/files, bounds). |
| `PlanGenerator::generate_and_validate` | Runs Plan lookup → LLM planning → deterministic gate → `state.toml` registration. |
| `validate_plan` | Standalone deterministic plan gate callable before execution or in tests. |
