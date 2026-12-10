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
3. **Permitted-Path Edit Enforcement**
   - Parses structured JSON file edits (`{"edits": [{"path": "...", "content": "..."}]}`) from the `rig` agent.
   - Rejects any edit that traverses outside `<project_root>`, touches `locked_paths` (`tests/`, `.sisu/`, `.git/`), or edits outside `milestone.target_files` (when `enforce_target_files` is enabled).
   - Writes permitted edits atomically to `<project_root>` and hands off `BuildOutcome` to `checker/`.

---

## Key Types & Functions

| Symbol | Purpose |
| :--- | :--- |
| `VerifiedWorkspaceContext` | On-disk verified file list, Tree-sitter symbol summary, and rolling `completed_steps` passed between milestones. |
| `BuildExecutor` | Executes an active milestone with `build_fetch` hydration and safe edit application. |
| `BuildOutcome` | Records applied edits, hydrated `BuildSnippet`s, and `build_log_ids` for `checker/` telemetry updates. |
| `build_milestone_prompt` | Composes the compact Build prompt with verified symbols + primary/prerequisite snippets. |
