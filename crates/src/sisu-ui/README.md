# sisu

`sisu-ui` is a single-window desktop app built in Rust with Zed GPUI `0.3.0`. It runs the existing Sisu backend directly and shows planning, verification, repair attempts, and diffs in one timeline. The interface uses a dark palette and bundled Geist and Geist Mono fonts.

## Run locally

Use Rust `1.100` or newer and Git. On macOS, the native build also needs the Xcode Command Line Tools. The first build fetches Cargo dependencies. Use offline builds after the dependencies are cached. Workspace setup uses the tools for the selected language. Python and TypeScript setup can download packages.

From the repository root, start the app and use the workspace picker, or pass the project directory as the first argument.

```sh
cargo run --manifest-path crates/src/sisu-ui/Cargo.toml
cargo run --manifest-path crates/src/sisu-ui/Cargo.toml -- /path/to/project
```

## Use the app

1. Select an existing folder with **Open workspace**, or use **New workspace** to choose a parent folder, a project name, and Rust, Python, or TypeScript. Opening only inspects the folder. Creating runs the backend’s language setup, writes `.sisu` workspace state, prepares matching shards when available, and takes the baseline shadow Git snapshot. Expand **Setup details** to see which steps ran. You can create a workspace before entering a prompt or configuring a model.
2. In **Settings → Model**, choose a provider and enter a model name. Choose an endpoint if needed. Save API keys under the appropriate provider. Existing Sisu workspaces load their saved model selection. Workspaces without a model can use a default you explicitly saved in Sisu home.
3. Enter a prompt and choose **Plan** or **Build** next to the composer. **Plan** retrieves relevant context and validates milestones. It records planning state and retrieval telemetry without running language setup, applying code edits, or invoking verification commands. **Build** creates a fresh plan, applies edits, runs the configured verifiers and repair loop, and optionally runs Judge. Review the verifier command preview before building. Use **⌘+Enter** on macOS or **Ctrl+Enter** elsewhere with the drawers closed.
4. Expand timeline entries to see milestones, verifier output, repair attempts, retrieved snippets, and changes. **History** shows shadow Git snapshots, commit diffs, and recent retrieval logs. Press **Esc** to close a drawer.

**Stop** cancels a pending model request or waits for a running verifier before cleanup. The runner restores the active milestone’s checkpoint when rollback is needed. Building again requires a working tree that matches its last shadow Git snapshot. Planning also works on a dirty worktree.

## Sisu home and settings

**Settings → Sisu home** shows the active directory and the locations of its configuration, credentials, and shards. The default comes from `$SISU_HOME` or `~/.sisu`. Choosing another directory saves a desktop-only selection that survives relaunch. **Use default home** clears that selection. The CLI continues to use its normal `$SISU_HOME` or `--sisu-home` resolution.

Use **Save current defaults** to store the selected model and language in `config.toml`. Use **Save home paths** to set the installation directory and persistent shard search directories. API keys are stored in the separate `credentials.toml`. The settings view reports credential status, and the worker redacts configured keys from displayed diagnostics.

The framework override accepts `name@version`. For a one-run shard lookup override, set the extra shard directory in Settings. **Pack JSONL** creates `shards/<pack_id>.tar.zst` in Sisu home unless you enter a different output path. Packing refuses to overwrite an existing archive.

Use **Verification** to edit verifier commands. Under **Run options**, configure milestone and repair limits and Judge. Judge can reuse the build model or use a separate source such as `api:groq` or `local:ollama` with its own model and endpoint. Both use the credential store in Sisu home.

## Try a run without a live provider

Use **Settings → Testing** to enter a path to a JSON file containing reply strings in order. Scripted replies use the same format as the CLI’s `--scripted-llm` and `--scripted-judge-llm`. Choose a provider and model name for workspace metadata. A scripted run gets its replies from the file rather than sending requests to that provider.

For a new Rust scratch workspace, save this array to a JSON file under `/tmp` and use it as the scripted model replies.

```json
[
  "{\"milestones\":[{\"id\":\"hello\",\"title\":\"Print a greeting\",\"description\":\"Change the greeting in main\",\"target_files\":[\"src/main.rs\"],\"expected_symbols\":[\"main\"],\"shard_index_ids\":[]}]}",
  "<<<FILE: src/main.rs>>>\nfn main() {\n    println!(\"Hello from sisu!\");\n}\n<<<END_FILE>>>"
]
```

Select **Plan** to see one planned milestone and leave the generated source alone. Select **Build** with Judge disabled to apply the greeting and run verification. Each run reads the reply file from the beginning.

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
| `<sisu-home>/config.toml`, `credentials.toml`, and `shards/` | Saved defaults and paths, provider credentials, and packed shard archives |

## Verify changes

From the repository root, check the desktop and backend workspaces separately. Keep scratch projects in `/tmp`.

```sh
cargo check --manifest-path crates/src/sisu-ui/Cargo.toml --workspace --all-targets --locked --offline
cargo check --manifest-path crates/Cargo.toml --offline
TMPDIR=/tmp cargo test --manifest-path crates/Cargo.toml --offline --lib --test cli_runner_integration
```

Desktop validation covered a native macOS launch, workspace creation, saved home settings, and end-to-end scripted Plan and Build runs in scratch projects.
