# `sisu_execution::build`

The **Build** stage executes a single validated milestone using full hydrated shard code snippets, grounded on-disk workspace state, and strict permitted-path edit enforcement.

---

## Workflow

1. **Full Snippet & 1-Hop Prerequisite Hydration (`sisu_search::build_fetch`)**
   - For each `index_id` declared in `milestone.shard_index_ids`, calls `SisuSearchEngine::build_fetch(index_id)`.
   - Retrieves full `code`, `error_tags`, and up to **two 1-hop `related_ids`** prerequisite snippets directly from SQLite in $O(1)$.
   - Logs each fetch into SQLite `rerank_logs` (`phase = "build"`) and forwards the `build_log_ids` to `checker/` so `checker_passed` is recorded after verification.
2. **Grounded On-Disk Workspace Forwarding (`VerifiedWorkspaceContext`)**
   - Uses Tree-sitter (`ast::summarize_workspace_symbols`) to inspect real files produced by prior milestones on disk instead of trusting unverified model self-claims.
   - Reads current contents of `milestone.target_files` directly from disk.
3. **Model-Aware Prompting, Delimited File Blocks & Permitted-Path Edit Enforcement**
   - Composes prompt framing from shared `crate::sisu_specs::prompts` (`ModelPromptProfile`, `build_phase_guidance`), applies bounded default `max_tokens` (`2048` when unset) without forcing JSON grammar on code edits, and requests raw code inside `<<<FILE: relative/path>>> ... <<<END_FILE>>>` blocks.
   - Runs a 3-pass parser on the returned string (zero extra LLM calls):
     1. Primary: `<<<FILE: ...>>> ... <<<END_FILE>>>` blocks (including EOF tolerance and safe outer-fence unwrapping).
     2. Secondary: standard markdown code fences (```` ```<lang> ````) preceded on a nearby line (or fence info header) by a clear target file path (e.g. `File: path/to/file` or `` `path/to/file` ``).
     3. Fallback: JSON edits supporting both `{"edits": [{"path": ..., "content": ...}]}` and direct file-map objects `{"src/foo.py": "..."}`.
   - Rejects any edit that traverses outside `<project_root>`, touches `locked_paths` (`tests/`, `.sisu/`, `.git/`), or edits outside `milestone.target_files` (when `enforce_target_files` is enabled).
   - Writes permitted edits atomically to `<project_root>` and hands off `BuildOutcome` to `checker/`. Any parse/generation/path failure attaches a bounded raw response preview (byte length + head/tail ~300 chars) and persists a terminal `failed` milestone status + `last_failed_phase = "build"` in `.sisu/state.toml`.

---

## Key Types & Functions

| Symbol | Purpose |
| :--- | :--- |
| `VerifiedWorkspaceContext` | On-disk verified file list, Tree-sitter symbol summary, and rolling `completed_steps` passed between milestones. |
| `BuildExecutor` | Executes an active milestone with `build_fetch` hydration and safe edit application. |
| `BuildOutcome` | Records applied edits, hydrated `BuildSnippet`s, and `build_log_ids` for `checker/` telemetry updates. |
| `build_milestone_prompt` | Composes the compact Build prompt with verified symbols + primary/prerequisite snippets. |
