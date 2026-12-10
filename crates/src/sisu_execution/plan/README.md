# `sisu_execution::plan`

The **Plan** stage decomposes a workspace goal into ordered, bounded milestones and enforces a **deterministic plan gate** before any code is modified on disk.

---

## Workflow

1. **Compact Plan-Mode Retrieval (`sisu_search::plan_lookup`)**
   - Queries the active language/framework shard using `plan_lookup`, which boosts `symbol`, `description`, and `helper` (low `code` weight) and returns **metadata only** (`index_id`, `symbol`, `desc`, `helper`, `kind`, `score`) — **never full `code` snippets**.
   - Keeps small-model (3B–7B) context compact during planning while recording candidate/selection telemetry in SQLite `rerank_logs`.
2. **Bounded Milestone Generation (`ExecutionLlm` / `rig::Agent`)**
   - Prompts the configured model with the goal, language/framework, locked paths, verification commands, and retrieved Plan metadata to produce structured JSON milestones (`id`, `title`, `description`, `target_files`, `expected_symbols`, `shard_index_ids`).
3. **Deterministic Plan Gate (`validate_plan`)**
   - Rejects plans before execution begins if ANY rule fails:
     - Plan is empty or exceeds `PlanConfig::max_milestones`.
     - Any milestone has an empty or duplicate `id`.
     - Any milestone omits `target_files` or `expected_symbols`.
     - Any `target_file` escapes `<project_root>` (`..`, absolute path) or touches `locked_paths` (`tests/`, `.sisu/`, `.git/`).
     - Any referenced `shard_index_id` does not exist in SQLite (`SearchDb::get_snippet`).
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
