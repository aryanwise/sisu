# `sisu_execution::repair`

The **Repair** stage runs a bounded, progressive AST-guided self-healing loop whenever `checker/` rejects a milestone attempt, and rolls back cleanly via `.sisu/shadow.git` if retries are exhausted.

---

## Workflow

1. **Workspace-Aware Diagnostic Parsing (`parse_diagnostics_in_workspace` / `parse_stderr_errors_in_workspace`)**
   - Parses raw `stderr`/`stdout` and `MilestoneGateFailure`s into typed `StructuredError { error_type, code, file, line, symbol, message, detail_tokens }` across Python tracebacks/pyright/pytest, Rust `rustc`/`cargo`, TypeScript `tsc`/Node stack traces, and generic fallback tools.
   - **Editable Workspace Frame Selection**: Inspects every frame in a stack trace (handling canonical symlinks such as `/private/tmp` vs `/tmp`), preferring the **deepest editable workspace frame** (inside `project_dir`, outside `locked_paths` and external dependency/venv directories such as `.venv/`, `site-packages/`, `node_modules/`, `target/`) over dependency frames while preserving the external exception class and diagnostic metadata.
   - **Specific Diagnostic Token Preservation**: Extracts multi-line diagnostic codes (`[type=missing]`, `[type=greater_than]`, `[type=extra_forbidden]`, `[type=multiple_of]`), error phrases (`Field required`, `Extra inputs are not permitted`), URL error-code slugs (`validate-by-alias-and-name-false`), Pyright rule names (`report*`), and target field/symbol names into `detail_tokens`, passing all of them into `build_repair_query` for `sisu_search::repair_lookup`.
2. **Progressive 3-Level AST Scope Escalation (`ast::extract_repair_context`)**
   - **Attempt 1 — `LocalSlice`**: Tight local AST statement/expression slice around the failing line + `sisu_search::repair_lookup` (`error_tags`, `symbol`, `gotcha` boost) + `stderr`.
   - **Attempt 2 — `EnclosingScope`**: Walks up the AST to the enclosing function/method/block, extracting signature, parameter types/defaults, local declarations, and imports in scope, widening `repair_lookup` with those symbols.
   - **Attempt 3+ — `ParentContainer`**: Walks up to the enclosing class/struct/`impl`/trait/interface/module container (fields, decorators/validators, sibling method signatures) and expands shard lookups via extracted container types plus `build_fetch` on `related_ids` from top `repair_lookup` hits.
   - Falls back gracefully to bounded line-window slicing if a file cannot be parsed or uses an unsupported extension.
3. **Deduplication & Tree-sitter Syntax Pre-Check**
   - Computes a canonical SHA-256 `patch_hash` over candidate edits and skips duplicates already present in `WorkspaceState::failed_hashes`.
   - Runs `ast::check_syntax` (`root_node().has_error()`) on every candidate edit **before** writing to disk or running full verification commands — syntactically broken patches are rejected immediately, recorded in `failed_hashes`, and fed into the next attempt.
4. **Re-Verification, Telemetry & Rollback**
   - Valid edits are applied within permitted paths and re-verified by `MilestoneChecker::verify_milestone` (updating `rerank_logs.checker_passed`).
   - If a retry passes all milestone gates, `checker/` creates a `ShadowGit::snapshot` and advances state.
   - If `max_retries` are exhausted, `RepairLoop` calls `ShadowGit::rollback(checkpoint_commit)` to restore the last clean milestone snapshot (preserving `.sisu/`, `.venv/`, `target/`, `node_modules/`, and any user `.git/`), marks the milestone `rolled_back` in `.sisu/state.toml`, and halts progression cleanly.

---

## Key Types & Functions

| Symbol | Purpose |
| :--- | :--- |
| `RepairConfig` | Configures `max_retries` (default `3`), `repair_top_k`, `max_slice_chars`, and target-path enforcement. |
| `StructuredError` | Normalized diagnostic schema (`error_type`, `code`, `file`, `line`, `symbol`, `message`). |
| `RepairLoop::run` | Executes the progressive AST escalation + syntax pre-check + dedup + rollback loop. |
| `RepairAttemptRecord` / `RepairOutcome` | Full trace of escalation levels, queries, log IDs, dedup/syntax flags, and rollback commit. |
| `parse_stderr_errors` | Generic multi-language diagnostic extractor. |
