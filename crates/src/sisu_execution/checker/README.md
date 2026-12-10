# `sisu_execution::checker`

The **Checker** stage is Sisu's deterministic anti-hallucination and anti-cheating milestone lock. No model self-claim is trusted: milestone `n` cannot advance to `n + 1` unless disk diffs, Tree-sitter AST checks, and isolated-environment verification commands all pass.

---

## Anti-Hallucination & Anti-Cheating Milestone Lock

`MilestoneChecker::verify_milestone` enforces three mandatory gates in order:

1. **Non-Empty Shadow Git Diff (`ShadowGit::diff_summary_from`)**
   - Verifies tracked modifications/deletions plus newly created non-excluded files relative to milestone `n - 1`'s checkpoint commit.
   - Blocks milestones that made no real code changes (`MilestoneGateFailure::EmptyDiff`).
2. **Tree-sitter AST Symbol & Non-Stub Check (`ast::inspect_file_symbols`)**
   - Parses every file in `milestone.target_files` and rejects syntax errors (`root_node().has_error()`).
   - Verifies every symbol in `milestone.expected_symbols` is declared with a **non-stub body**, explicitly rejecting:
     - **Python**: empty bodies, docstring-only bodies, `pass`, `...` (`ellipsis`), `raise NotImplementedError(...)`.
     - **Rust**: empty `{}`, `todo!(...)`, `unimplemented!(...)`, `panic!("not implemented")` / `panic!("todo")`.
     - **TypeScript / TSX**: empty `{}`, `throw new Error("not implemented" / "todo")`.
3. **Deterministic Isolated-Environment Verification (`WorkspaceSpec::effective_verify_cmds()`)**
   - Executes every configured verification command (e.g. `pyright`, `pytest -q`, `cargo check --message-format=short`, `cargo test`, `npx tsc --noEmit`) inside the project's isolated environment via `LanguageConfig::build_command`.
   - Requires `exit_code == 0` across all commands so regressions against earlier milestones are caught immediately.

---

## State, Telemetry & Shadow Git Transitions

- **Telemetry (`rerank_logs`)**: Updates `checker_passed` (`true` / `false`) in SQLite for all `plan`/`build`/`repair` retrieval `log_id`s associated with the attempt.
- **On Pass**: Creates a checkpoint commit via `ShadowGit::snapshot("sisu: milestone <id> - <title>")`, calls `WorkspaceState::complete_milestone(...)`, and persists `.sisu/state.toml`.
- **On Fail**: Does **not** create a passing snapshot; updates `WorkspaceState::fail_milestone(...)` and returns `CheckReport` with structured failures and combined `stderr`/`stdout` to trigger `repair/`.

---

## Key Types & Functions

| Symbol | Purpose |
| :--- | :--- |
| `MilestoneChecker::verify_milestone` | Runs all 3 milestone gates, updates `rerank_logs` and `WorkspaceState`, and snapshots on pass. |
| `CheckReport` | Structured pass/fail report with `changed_files`, `verified_symbols`, `command_results`, `failures`, `combined_stderr`, and optional `snapshot_commit`. |
| `MilestoneGateFailure` | Typed gate rejection variants (`EmptyDiff`, `MissingTargetFile`, `SyntaxError`, `MissingOrStubSymbol`, `CommandFailed`). |
| `run_verify_command` / `split_command_line` | Runs a single verification command scoped to `LanguageConfig::build_command`. |
