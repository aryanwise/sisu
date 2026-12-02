# Workspace & Context State (`crates/sisu-core/src/state/`)

The `state` module is Sisu's persistent workspace memory and safety policy loader. It reads workspace rules (`AGENTS.md`), extracts strictly the single active milestone (`[>]` from `.sisu/milestones.md`), manages `.sisu/config.toml`, tracks repair history and loop-detection hashes in `.sisu/logs.jsonl`, initializes new Sisu workspaces (`sisu init`), and validates `ProjectPlan` contracts used by `sisu-cli`.

## Architecture & Data Flow

```text
Workspace Disk Files                       state/                               Downstream Consumers
────────────────────                       ──────                               ────────────────────
AGENTS.md               ──► agents.rs     (AgentsRules)                     ──► patcher::SafePatcher (blocks restricted edits)
.sisu/milestones.md     ──► milestones.rs (ActiveMilestone `[>]` only)      ──► packer::PacketBuilder (`<milestone>`)
.sisu/logs.jsonl        ──► logs.rs       (AttemptLogStore + LoopStatus)    ──► SisuEngine (loop guard) & packer (`<previous_attempts>`)
.sisu/config.toml       ──► config.rs     (SisuConfig)                      ──► SisuEngine & runner::CommandRunner
sisu init               ──► init.rs       (init_workspace)                  ──► creates starter workspace files
ProjectPlan JSON        ──► plan.rs       (parse/validate/persist_plan)     ──► sisu-cli session & /plan validate
```

All four workspace files are aggregated into a single `WorkspaceState::load(workspace)` snapshot at the beginning of a repair run.

## File Breakdown & Public API

| File | Public Structs / Enums | Public Functions | Responsibility |
| --- | --- | --- | --- |
| `mod.rs` | `WorkspaceState`, `StateError` | `WorkspaceState::load`, `WorkspaceState::refresh` | Aggregates workspace state and defines unified state errors. |
| `agents.rs` | `AgentsRules` | `AgentsRules::load`, `parse`, `is_restricted`, `matching_rule`, `check_writable`, `glob_matches` | Parses `AGENTS.md` restricted/do-not-touch sections and inline directives (`DO NOT TOUCH:`, `RESTRICTED:`, `DENY:`), matching relative paths via globs (`*`, `**`, `dir/`). |
| `milestones.rs` | `ActiveMilestone` | `load_active_milestone`, `parse_active_milestone`, `mark_active_milestone_completed` | Extracts only the single `[>]` active milestone and its indented details; errors if multiple `[>]` entries exist so small models never receive multi-milestone noise. |
| `logs.rs` | `AttemptLogStore`, `AttemptLog`, `AttemptOutcome`, `LoopStatus` | `compute_error_hash`, `now_ms`, `AttemptLogStore::append`, `recent_failures`, `detect_loop` | Appends JSONL repair records to `.sisu/logs.jsonl`, computes normalized SHA-256 error hashes, and halts repeated identical failures (`LoopStatus::LoopDetected`). |
| `config.rs` | `SisuConfig` | `SisuConfig::load`, `from_toml_str`, `to_toml_string`, `resolve_check_command`, `detect_default_check_command` | Loads/writes `.sisu/config.toml` and auto-detects `cargo check`, `pytest`, or `tsc --noEmit` from workspace manifests. |
| `init.rs` | `InitReport` | `init_workspace` | Powers `sisu init`: idempotently creates `AGENTS.md`, `.sisu/milestones.md`, `.sisu/logs.jsonl`, and `.sisu/config.toml`. |
| `plan.rs` | `PlanError` | `parse_project_plan`, `validate_project_plan`, `persist_plan`, `load_plan`, `ProjectPlan::validate` | Validates and atomically persists structured `ProjectPlan` DAGs for `sisu-cli`. |
