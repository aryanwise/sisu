# Workspace Snapshots (`crates/sisu-core/src/workspace/`)

Reserved module boundary for future isolated sandbox copies, workspace indexing, and multi-file transaction abstractions.

## Current Status

In `sisu-core` v1, active workspace state, Git checkpoints, and safe atomic file edits are implemented in:
- `state/` (`WorkspaceState`, `AgentsRules`, `ActiveMilestone`, `AttemptLogStore`, `SisuConfig`)
- `runner/git.rs` (`create_checkpoint`, `restore_checkpoint` using isolated `GIT_INDEX_FILE` snapshots)
- `patcher/` (`SafePatcher` + `repair::tree_sitter::apply_patch`)

## Files

- `mod.rs` — declares reserved `context`, `files`, and `snapshot` submodules.
- `context.rs` / `files.rs` / `snapshot.rs` — placeholder stubs reserved for future workspace isolation backends.
