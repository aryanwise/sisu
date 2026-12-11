# sisu

`sisu-ui` is a single-window desktop app built in Rust with Zed GPUI `0.3.0`. It runs the existing Sisu backend directly and shows planning, verification, repair attempts, and diffs in one timeline. The interface uses a dark palette and bundled Geist and Geist Mono fonts.

## Run locally

Use Rust `1.100` or newer and Git. On macOS, the native build also needs the Xcode Command Line Tools. The first build fetches Cargo dependencies. Use offline builds after the dependencies are cached.

From the repository root, start the app and use the workspace picker, or pass the project directory as the first argument.

```sh
cargo run --manifest-path crates/src/sisu-ui/Cargo.toml
cargo run --manifest-path crates/src/sisu-ui/Cargo.toml -- /path/to/project
```

## Use the app

1. Select a folder with **Open workspace**. Inspection is read-only. Starting a run can initialize Sisu state and write project files.
2. In **Settings**, choose a provider and enter a model name. New workspaces start with both unset. Existing Sisu workspaces load their saved provider and model. The same panel holds endpoint and API key settings, verifier commands, and run limits.
3. Enter a prompt, review the verification command preview, and select **Run**. With the drawers closed, use **⌘+Enter** on macOS or **Ctrl+Enter** on other desktops. Expand milestones to see verifier output, repair attempts, selected snippets, and diffs.
4. Select **History** to inspect shadow Git snapshots, commit diffs, and recent retrieval logs. Press **Esc** to close either drawer. In **Settings → Shards**, use **Pack JSONL** to create `shards/<pack_id>.tar.zst` in the Sisu home. Packing refuses to overwrite an existing archive.

**Stop** cancels a pending model request or waits for a running verifier before cleanup. The runner restores the active milestone’s checkpoint when rollback is needed. A rerun requires a working tree that matches its last shadow Git snapshot so rollback has a clean starting point.

## How it works

| Responsibility | File |
| --- | --- |
| GPUI window, application state, workspace picker, and run controls | [main.rs](main.rs) |
| Top bar, composer, theme, and History and Settings drawers | [view.rs](view.rs) |
| Milestone, verifier, repair, retrieval, and diff rendering | [timeline.rs](timeline.rs) |
| Multiline prompt editing and masked API key entry | [input.rs](input.rs) |
| Backend execution, workspace inspection, history, credentials, and shards | [worker.rs](worker.rs) |

This crate has its own Cargo workspace and lockfile. It links the Sisu backend by path. The background worker owns its Tokio runtime and SQLite handles, serializes desktop runs with `.sisu/workspace.lock`, and reports typed progress events to the window. Sisu publishes state and credential updates with atomic file replacement. [Backend manifest](../../Cargo.toml)

| Location | Contents |
| --- | --- |
| `<project>/.sisu/spec.toml` and `state.toml` | Saved workspace configuration and milestone state |
| `<project>/.sisu/shadow.git` | Baseline and verified snapshots used for diffs and rollback |
| `<project>/.sisu/sisu.db` | Retrieval telemetry shown in History and milestone details |
| `$SISU_HOME/credentials.toml` and `$SISU_HOME/shards/` | Saved provider credentials and packed shard archives. The home defaults to `~/.sisu`. |

API keys are masked when entered. The settings view reports credential status, and the worker redacts configured keys from displayed diagnostics.

## Verify changes

From the repository root, check the desktop and backend workspaces separately. Keep scratch projects in `/tmp`.

```sh
cargo check --manifest-path crates/src/sisu-ui/Cargo.toml --workspace --all-targets --locked --offline
cargo check --manifest-path crates/Cargo.toml --offline
TMPDIR=/tmp cargo test --manifest-path crates/Cargo.toml --offline --lib --test cli_runner_integration
```

Desktop validation covered a native macOS launch and an end-to-end worker run against a scripted loopback Ollama endpoint.
