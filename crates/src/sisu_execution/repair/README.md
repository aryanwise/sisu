# `sisu_execution::repair`

The **Repair** stage runs a bounded, progressive AST-guided self-healing loop whenever `checker/` rejects a milestone attempt, and rolls back cleanly via `.sisu/shadow.git` if retries are exhausted.

---

## Workflow

1. **Workspace-Aware Diagnostic Parsing (`parse_diagnostics_in_workspace` / `parse_stderr_errors_in_workspace`)**
   - Parses raw `stderr`/`stdout` and `MilestoneGateFailure`s into typed `StructuredError { error_type, code, file, line, symbol, message, detail_tokens }` across Python tracebacks/pyright/pytest, Rust `rustc`/`cargo`, TypeScript `tsc`/Node stack traces, and generic fallback tools.
   - **Editable Workspace Frame Selection**: Inspects every frame in a stack trace (handling canonical symlinks such as `/private/tmp` vs `/tmp`), preferring the **deepest editable workspace frame** (inside `project_dir`, outside `locked_paths` and external dependency/venv directories such as `.venv/`, `site-packages/`, `node_modules/`, `target/`) over dependency frames while preserving the external exception class and diagnostic metadata.
   - **Specific Diagnostic Token Preservation**: Extracts multi-line diagnostic codes (`[type=missing]`, `[type=greater_than]`, `[type=extra_forbidden]`, `[type=multiple_of]`), error phrases (`Field required`, `Extra inputs are not permitted`), URL error-code slugs (`validate-by-alias-and-name-false`), Pyright rule names (`report*`), and target field/symbol names into `detail_tokens`, passing all of them into `build_repair_query` for `sisu_search::repair_lookup`.
   - **Targeted Failure Anchors (`extract_error_anchors`)**: Extracts concrete, language-agnostic anchors (error type/code, file/line, message, and referenced symbol/identifier tokens from diagnostics and failing assertion/source lines) and surfaces them prominently near the top of every Repair prompt via `prompts::format_repair_error_anchors`.
   - **Clean Repair Queries**: Strips internal checker enum names (`StubOrMissingSymbol`, `VerificationError`, `EmptyDiff`, `MissingTargetFile`) and checker boilerplate from `build_repair_query` so internal labels never false-match domain keywords (such as `MISSING`), while down-weighting generic stdlib exception tags (`ImportError`, etc.) in `LexicalSymbolReranker`.
2. **Full-File Context + Progressive 3-Level AST Focus Escalation (`ast::extract_repair_context`)**
   - Composes prompt framing from shared `crate::sisu_specs::prompts` (`ModelPromptProfile`, `repair_phase_guidance`) with bounded default `max_tokens` (`2048` when unset) and a slight repair sampling nudge (`0.25`) when the configured base temperature is `0.0` (leaving `Plan`, `Build`, `Judge`, and explicit non-zero temperatures unchanged), requesting raw code in a single clear `<<<FILE: relative/path>>> ... <<<END_FILE>>>` contract while parsing via the 3-pass edit parser (`<<<FILE: ...>>>` -> path-labeled markdown code fences -> JSON `{"edits": [...]}` or direct file-map `{"path": "..."}`, with zero extra LLM calls and bounded raw response previews on parse failure).
   - **Always includes the FULL current target file contents AND the original workspace/milestone goal** whenever requesting whole-file replacements, retaining prior verifier diagnostics across malformed/syntax-rejected retries so small models never collapse a file down to a 1-line import fragment.
   - Uses the 3-tier progressive AST slice to **highlight** the suspect region and expand surrounding scope/prerequisite lookups:
     - **Attempt 1 — `LocalSlice`**: Tight local AST highlight around the failing line + `sisu_search::repair_lookup` (`error_tags`, `symbol`, `gotcha` boost) + `stderr`.
     - **Attempt 2 — `EnclosingScope`**: Walks up the AST to the enclosing function/method/block, extracting signature, parameter types/defaults, local declarations, and imports in scope, widening `repair_lookup` with those symbols.
     - **Attempt 3+ — `ParentContainer`**: Walks up to the enclosing class/struct/`impl`/trait/interface/module container (fields, decorators/validators, sibling method signatures) and expands shard lookups via extracted container types plus `build_fetch` on `related_ids` from top `repair_lookup` hits.
   - Falls back gracefully to bounded line-window slicing if a file cannot be parsed or uses an unsupported extension.
3. **Passing-Code Protection, Anti-Repeat Strategy-Shift, Deduplication & Syntax Pre-Check**
   - When `verify_cmds` all pass (`exit_code == 0`) and only a plan `expected_symbols` mismatch occurs (such as an imported symbol in `expected_symbols`), `ExecutionRunner` reconciles confirmed imported symbols non-destructively or halts without overwriting passing code.
   - Records the failing initial Build patch hash before Attempt 1 and computes a canonical SHA-256 `patch_hash` over each repair candidate, skipping duplicates already present in `WorkspaceState::failed_hashes`.
   - On retries following a failed patch, rejected duplicate hash, or repeated error signature, appends shared `prompts::repair_retry_strategy_guidance` surfacing the exact failed hashes, prior attempt gate errors, and strategy-shift / callable-API preservation rules so models make a concrete, structurally distinct change instead of stagnating.
   - Runs `ast::check_syntax` (`root_node().has_error()`) on every candidate edit **before** writing to disk or running full verification commands — syntactically broken patches are rejected immediately, recorded in `failed_hashes`, and fed into the next attempt.
4. **Re-Verification, Persisted Attempt Diagnostics & Rollback**
   - Persists structured per-attempt `RepairAttemptLog` records (`escalation_level`, `parse_ok`, `parse_error`, `syntax_precheck_failed`, `skipped_duplicate`, `verifier_exit_codes`, `gate_failures`, `patch_hash`, `checker_passed`) into `.sisu/state.toml`.
   - Valid edits are applied within permitted paths and re-verified by `MilestoneChecker::verify_milestone` (updating `rerank_logs.checker_passed`).
   - If a retry passes all milestone gates, `checker/` creates a `ShadowGit::snapshot` and advances state.
   - If `max_retries` are exhausted, `RepairLoop` calls `ShadowGit::rollback(checkpoint_commit)` to restore the last clean milestone snapshot (preserving `.sisu/`, `.venv/`, `target/`, `node_modules/`, and any user `.git/`), marks the milestone `rolled_back` + `last_failed_phase = "repair"` in `.sisu/state.toml`, and halts progression cleanly.

---

## Key Types & Functions

| Symbol | Purpose |
| :--- | :--- |
| `RepairConfig` | Configures `max_retries` (default `3`), `repair_top_k`, `max_slice_chars`, and target-path enforcement. |
| `StructuredError` | Normalized diagnostic schema (`error_type`, `code`, `file`, `line`, `symbol`, `message`). |
| `RepairLoop::run` | Executes the progressive AST escalation + syntax pre-check + dedup + rollback loop. |
| `RepairAttemptRecord` / `RepairOutcome` | Full trace of escalation levels, queries, log IDs, dedup/syntax flags, and rollback commit. |
| `parse_stderr_errors` | Generic multi-language diagnostic extractor. |
