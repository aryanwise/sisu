# Workspace Setup and Snapshots (`crates/sisu-core/src/workspace/`)

`create_project` prepares a new or empty directory from a Rust, Python, or TypeScript template. It writes the starter files, configures the matching verifier, and initializes a local Git repository for checkpoints.

## Current Status

In `sisu-core` v1, active workspace state, Git checkpoints, and safe atomic file edits are implemented in:
- `state/` (`WorkspaceState`, `AgentsRules`, `ActiveMilestone`, `AttemptLogStore`, `SisuConfig`)
- `runner/git.rs` (`create_checkpoint`, `checkpoint_diff`, and `restore_checkpoint_changes` using isolated `GIT_INDEX_FILE` snapshots)
- `patcher/` (`SafePatcher` + `repair::tree_sitter::apply_patch`)

## Files

- `create.rs` — starter files, workspace initialization, verifier selection, and target directory checks.
- `context.rs` / `files.rs` / `snapshot.rs` — placeholder stubs reserved for future workspace isolation backends.
