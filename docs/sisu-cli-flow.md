# Sisu CLI flow

The CLI supports persistent conversations, explicit file context, and validated project plans through Ollama. Build mode implements the goal directly, prepares the project environment, and uses the workspace check and AST repair to verify and fix its changes. `/build --use-plan` explicitly selects milestone execution.

## Build and start

Use Rust 1.97.1 or newer to build the workspace.

```sh
cargo install --path crates/sisu-cli --locked
sisu
```

Run `cargo run -p sisu-cli --` to launch a development build. Ollama must be reachable and the selected model installed for chat, planning, building, model discovery, and provider diagnostics. Read-only local commands work offline.

```sh
sisu --help
sisu -C ./my-project --model qwen2.5-coder:7b
sisu doctor
```

`-C`/`--workspace` selects an existing directory. With terminal stdin and stdout, launching without a subcommand opens the TUI. With piped stdin, launching without a subcommand sends a one-shot chat request. Stdin prompts are limited to 1 MiB and must be UTF-8.

## Direct repair

Use `/repair [goal]` in the TUI or `sisu repair [goal]` in the shell to repair an existing project against its verifier. Sisu runs the check first. On failure it sends the current diagnostic, AST source slice, relevant dependency information, recent repair history, and any supplied goal to the model. It validates proposed patches and checks the result within the workspace repair limits. A passing initial check finishes without contacting the model.

```sh
sisu repair 'Collapse runs of spaces and underscores into one hyphen'
sisu repair --command 'python3 -m unittest discover -s tests' --max-attempts 2
sisu repair - < task.txt
```

Use `--command` to select the verifier explicitly. Otherwise, Sisu uses `.sisu/config.toml` or the check it detects for the project. `/logs` and `/changes` show the active failure, repair attempts, and patch. The existing `[repair]` settings control the attempt limit and repeated-error detection.

When a Python assertion points to a test, Sisu can follow a named import used by that assertion to a single local function. In that case it restricts the patch to the implementation file. If it cannot identify a unique target, it returns the check output for inspection.

## Create and run a project

Use Git and the appropriate language tools for a starter project. Install the TypeScript compiler so `tsc` is available on the command path or under the project's `node_modules/.bin`.

| Template | Configured check | Starter files |
| --- | --- | --- |
| `rust` | `cargo test --offline` | `Cargo.toml` and `src/lib.rs` |
| `python` | `python3 -m unittest discover -s tests` | `pyproject.toml`, `app.py`, and `tests/test_app.py` |
| `typescript` | `tsc --noEmit` | `package.json`, `tsconfig.json`, and `src/index.ts` |

```sh
sisu create my-rust-app --template rust
sisu create my-python-app --template python
sisu create my-ts-app --template typescript
sisu -C my-rust-app
```

Create accepts a new or empty directory. It writes the starter, Sisu settings, and ignore rules, initializes Git, and prints the workspace path. In the TUI, `/create my-rust-app --template rust` also switches to the new workspace. `sisu init` adds Sisu settings to an existing project.

To switch to an existing project, paste its directory path into an empty prompt and press Enter, or use `/open "../another project"` (`/cd` is an alias). Relative paths resolve from the active workspace. Sisu saves the previous session and loads the destination’s settings and input history. The header shows the selected workspace. Use `/sessions` and `/resume <id>` to reopen a saved conversation there.

In the TUI, enter `/build Add an integer clamp function with tests` to build directly. If you want a milestone plan, use `/plan <goal>` to generate one or `/plan load <path>` to import a local JSON plan. Review the saved milestones and configured verifier with `/run --preview`, then use `/build --use-plan` or `/run` to execute that saved plan. `/run M1` runs only the named milestone when its dependencies are complete. To choose a trusted verifier explicitly, use `--command "<check>"`.

A failed check triggers a bounded repair attempt. If the run still stops, open `/logs` and `/changes` to inspect the failure and applied files. Use `/retry` to recheck the attempted files and continue with the remaining milestones. `/retry M1` targets a specific failed or interrupted milestone. Sisu reuses the saved verifier. To switch verifiers after a milestone passed, generate a new plan. Reopen the session with `sisu -C my-rust-app --session SESSION_ID` if you have exited. Use `sisu -C my-rust-app sessions list` to find the ID.

Generating or importing a plan replaces the previous plan and its saved milestone run details in that session. Direct Build records its own checkpoint and checks so its changes can be reviewed and restored without changing the saved plan.

A plan file contains the JSON fields `goal`, `language`, `check_command`, and `milestones`, plus optional `dependencies`. Each milestone has `id`, `title`, `description`, `depends_on`, and `done_when`. The plan's suggested check is displayed for review. The workspace settings or `--command` select execution.

## Review changes and restore

`/diff` shows edits recorded for the saved plan. `/checkpoint [label]` saves a Git snapshot and prints its ID. `/diff CHECKPOINT_ID` compares the current workspace with that snapshot. Checkpoint diffs include new non-ignored files and leave out `.sisu` state.

`/restore` previews the saved build checkpoint and `/restore --apply` restores the source, manifest, and lockfile edits recorded for that build. Sisu compares the files against their recorded contents before applying the restore. If a file changed independently, the restore stops. Generated files absent from the checkpoint can be removed, and the Git branch and staging area are preserved. Installed packages remain in `.venv`, `node_modules`, or the package manager cache.

To restore selected files from a manual snapshot, preview it with `/restore CHECKPOINT_ID`, then use `/restore CHECKPOINT_ID --apply --path src/lib.rs`. Repeat `--path` to select more files. Checkpoint operations require a Git workspace.

## Interactive views

The conversation is the main view. The header shows the workspace, mode, and model. The status line shows the operation state, elapsed time, and token usage. A `~` marks an estimate until the provider reports counts.

Help (`/help` or F1), logs (`/logs` or Ctrl+L), and changes (`/changes` or Ctrl+T) each open a full-width view. In Help, use ↑ and ↓ to highlight a command and Enter to put it into the conversation prompt for editing or submission. Enter also works when viewing a command’s details. Logs include dependency setup, repair progress, check output, and errors. Changes include recorded build edits or the active file, AST slice, and proposed replacements during repair. Saved build checks and changes return when you reopen the session. Use Esc to return to the conversation.

Use the mouse wheel or scroll on a trackpad to navigate the active view the same way as ↑ and ↓. The header, status line, and conversation prompt stay in place as you scroll.

Enter submits a prompt or slash command. Shift+Enter or Alt+Enter inserts a newline. Use Tab to complete commands, known models, sessions, and context paths. Ctrl+↑ and Ctrl+↓ browse the last 1,000 inputs in `.sisu/history.txt`.

Type or paste commands such as `/chat <prompt>`, `/plan <goal>`, and `/build <goal>` to select an operation explicitly. Press Enter to submit. Multiline drafts stay literal. Use `//exit` to submit the literal text `/exit`. Command arguments accept quotes and backslash escapes. Invalid commands retain the draft.

In the conversation, Esc or Ctrl+C cancels an active request or clears an idle draft. Ctrl+D quits. The user message remains saved on cancellation. Partial chat output can appear in the session journal. The assistant message is committed after a complete response. Cancelling stops the active verification or installer process group on Unix. Applied workspace changes are retained. The one-shot exit codes are 130 for cancellation, 1 for command errors, 2 for argument errors, and 0 for success.

## Commands

Shell subcommands and interactive slash commands share a typed command catalog and handlers. For example, `sisu context add src/main.rs` and `/context add src/main.rs` perform the same operation. The shell invocation has its own session unless `--session` is supplied. The TUI also has shortcuts for opening its logs and changes views.

| Interactive command | Behavior |
| --- | --- |
| `/help [command]` | Open full-width help for all commands or the selected command. Shell forms are `sisu help [command]` and `sisu --help`. |
| `/logs` | Open activity, saved build check output, retries, and errors. |
| `/changes` | Open recorded build edits and current repair previews. |
| `/chat <prompt>` | Send a conversational request, including saved conversation history. |
| `/mode [chat\|plan\|build]` | Inspect or persist the session mode. Plain text follows the selected mode. New sessions start in Chat. |
| `/model [name]` | Inspect or change the model for the current invocation. |
| `/models` | Query installed models at the configured Ollama endpoint and update completions. |
| `/config [show]` | Show effective settings and their origins. |
| `/status` | Show session ID, workspace, mode, model, message count, last status/error, plan presence, and execution availability. |
| `/open <path>` | Switch to an existing project directory. |
| `/create <path> --template <name>` | Create a Rust, Python, or TypeScript project and switch to it. |
| `/plan <goal>` | Generate and validate a project plan. |
| `/plan` | Display the active session's saved plan. |
| `/plan validate` | Validate the saved plan without calling the model. The literal goal `validate` is reserved for this operation. |
| `/plan load <path>` | Import and validate a local JSON plan, resetting any execution statuses in the file. |
| `/build [--language <name>] [--command <check>] <goal>` | Build the goal directly, prepare dependencies, and verify it with bounded AST repair. |
| `/build --use-plan [--command <check>]` | Execute the session's saved plan. |
| `/context [show]` | Show explicitly selected files, byte counts, and approximate input size. |
| `/context add <path>` | Add a readable UTF-8 file within the workspace. |
| `/context remove <path>` | Remove a selected file; its saved relative path also works after deletion. |
| `/sessions [list]` | List saved sessions in the selected workspace. |
| `/resume <id>` | Save the current session and switch to a saved session. |
| `/new` | Save the current session and start a fresh conversation in chat mode. |
| `/clear` | Clear the display while retaining saved conversation history. |
| `/cancel` | Show cancellation help. Use Esc or Ctrl+C during a request. |
| `/exit` | Save and exit. |
| `/doctor` | Inspect configuration and provider connectivity/model availability. Storage write errors are checked on actual saves, not by a write probe. |
| `/sandbox [status]` | Show whether Sisu isolates execution from the workspace. |
| `/check [--repair]` | Run workspace checks. With `--repair`, delegate fixes and verification to `sisu-core`. |
| `/repair [goal]` | Repair a failing workspace check directly, with an optional goal. |
| `/run [id] [--preview] [--command <check>]` | Execute or preview the saved plan or one eligible milestone. |
| `/retry [id] [--command <check>]` | Recheck and resume a failed or interrupted run, or retry one eligible milestone. |
| `/diff [checkpoint]` | Show saved build changes or compare the workspace to a Git checkpoint. |
| `/checkpoint [label]` | Save a Git snapshot and return its ID. |
| `/restore [id] [--apply] [--path <path>]` | Preview a checkpoint restore or apply selected changes. |

Model and endpoint settings are resolved for the active workspace. `/model` changes the model until you switch workspaces or exit. Set workspace defaults in `.sisu/config.json`. Sessions persist mode, messages, plan, and selected context paths.

## One-shot use and resuming

```sh
sisu chat "Explain dependency injection"
printf 'Explain this error\n' | sisu chat -
printf 'Build a small HTTP API\n' | sisu plan -
sisu plan "Build a small HTTP API"
sisu plan load ./plan.json
sisu build "Add a health endpoint and tests"
sisu --session SESSION_ID build --use-plan
sisu sessions list
sisu --session SESSION_ID plan validate
sisu --session SESSION_ID run --preview
sisu --session SESSION_ID run
sisu --session SESSION_ID retry
sisu --session SESSION_ID chat "Use the previous answer to suggest next steps"
sisu --session SESSION_ID
```

Use `sisu --session <id>` from a terminal to reopen the saved conversation. The `/resume <id>` command switches sessions in the TUI. The one-shot command `sisu resume <id>` prints the session status and exits. `sisu --session <id> plan` prints the saved plan.

Explicit `chat`, `plan`, and `build` commands choose the operation regardless of the persisted interactive mode. An invocation creates a session lazily when it first needs one. Commands such as help and status can run without creating a conversation.

Global flags work before or after the subcommand:

| Flag | Purpose |
| --- | --- |
| `-C`, `--workspace <path>` | Workspace and local state/configuration root. |
| `--session <id>` | Restore a saved workspace session first. |
| `--model <name>` | Override the active model. |
| `--endpoint <url>` | Override the Ollama HTTP(S) endpoint. |
| `--timeout <seconds>` | Total provider-request deadline, including response streaming. |
| `--context-limit <tokens>` | Model context window and approximate input-size guard. |
| `--json` | Emit newline-delimited JSON events for one-shot or piped use. Interactive `--json` is rejected. |
| `-q`, `--quiet` | Suppress started/delta/finished events while retaining final output, errors, and cancellations. |
| `--no-color` | Disable TUI colors. Sisu also respects `NO_COLOR`. |

Ordinary output goes to stdout; human-readable progress and errors go to stderr. `--json` emits tagged events to stdout, including errors. With `--json`, argument-parsing errors also emit an NDJSON failure record and exit with code 2. `--help` and `--version` retain their normal CLI formatting. For one final response without stream deltas, combine `--json --quiet`:

```sh
sisu --json --quiet chat "Explain ownership"
```

Example event shapes:

```json
{"event":"started","operation":"chat"}
{"event":"delta","text":"Ownership"}
{"event":"output","kind":"response","data":"Ownership ..."}
{"event":"finished","operation":"chat","elapsed_ms":420}
```

Full JSON output includes both deltas and the final complete response. Structured plans are emitted only after a complete response has passed validation; partial plan JSON is not presented as an accepted plan.

## Configuration

Settings resolve in this order, with later sources overriding earlier ones:

```text
defaults → user config → workspace config → SISU_* environment → CLI flags
```

User configuration is `$XDG_CONFIG_HOME/sisu/config.json`, falling back to `$HOME/.config/sisu/config.json`. Workspace configuration is `<workspace>/.sisu/config.json`. Missing files are allowed; invalid JSON, unknown keys, unreadable files, and invalid values produce actionable errors.

```json
{
  "model": "qwen2.5-coder:7b",
  "endpoint": "http://localhost:11434",
  "timeout_secs": 120,
  "context_limit": 8192
}
```

All fields are optional in configuration files. These example values are the defaults. Environment variables are `SISU_MODEL`, `SISU_ENDPOINT`, `SISU_TIMEOUT_SECS`, and `SISU_CONTEXT_LIMIT`. The model must be nonempty; timeout and context limit must be positive integers. Endpoints must use HTTP(S), without embedded credentials, query parameters, or fragments. `/config show` includes the origin of each effective setting. No authentication-secret setting is implemented.

## Context and plan boundaries

Chat and Plan include workspace files selected with `/context add`. Selected paths are canonicalized and must resolve to regular files inside the workspace. `.sisu` state and configuration files are excluded. Files must be UTF-8, at most 256 KiB each, and at most 1 MiB combined. Contents are read again on each request.

Build gathers a bounded selection of source files and prioritizes paths added with `/context add`. It can replace an existing file when its full contents were included in the generation request and still match the workspace copy. Goal-only Build includes the original request and detected language. Use `--language` if the language cannot be inferred.

Conversation history, selected file contents, and planning instructions are assembled into the model request. A rough `ceil(UTF-8 bytes / 4)` estimate rejects requests exceeding the configured context limit rather than silently truncating history. This is not exact token counting and does not reserve output tokens or account precisely for protocol overhead. `/context` shows file/history estimates; the actual request guard also includes injected system text.

Plan validation checks required text, nonempty unique milestone IDs, completion criteria, and references to earlier milestones. Newly generated and imported plans start with all milestones `Pending`, zero attempts, and empty execution history. Resuming a Sisu session retains its saved milestones and progress. Sisu saves the original planning request alongside the plan and uses it in milestone execution and repair prompts.

## Build setup and repair

`/build` prepares the project environment before verifying the direct changes. The model declares needed registry packages, and Sisu runs the appropriate package manager from the workspace. `/build --use-plan` and `/run` follow the saved milestones. `/run --preview` shows the plan and selected check without performing setup.

- **Python** uses a project-local `.venv` and pip. Sisu reads supported requirements from `pyproject.toml`, `requirements.txt`, and `requirements-dev.txt`, and records packages it adds in `requirements-sisu.txt`. Python requirements can include numeric version constraints, such as `pydantic>=2,<3`. Use `--command "python3 -m pytest -q"` or set the workspace check to select pytest for direct Build. A saved plan that requests pytest can select it when the workspace uses the default Python starter check.
- **Rust** uses Cargo for declared crates and dependency resolution.
- **TypeScript** uses npm for project-local dependencies and resolves the local TypeScript compiler when installed.

Starters include Git ignore rules for their local dependency directories. In an existing Git workspace, add `.venv/` or `node_modules/` to `.gitignore` so dependency files stay out of checkpoint diffs.

Specify a workspace check with `--command` or `check_command` in `.sisu/config.toml` when it cannot be detected. The model's suggested check stays visible in the plan. Sisu executes the selected workspace verifier. Sisu validates registry package names and supported version constraints before dependency setup.

Package managers maintain lockfiles. Build honors workspace `AGENTS.md` restrictions on setup writes. Some older starters list lockfiles under `Do Not Touch`. Remove the applicable restriction if you want Sisu to update it through the package manager.

Build settings live in `.sisu/config.toml`.

```toml
[runner]
allow_dependency_install = true

[build]
max_repair_attempts = 2
```

Set `allow_dependency_install = false` to disable automatic setup. A build that requests package additions will stop during setup with that setting. Direct Build hands a failed check to the AST repair engine with the original goal, diagnostic, source slice, relevant local API information, and recent failed edits with their outcomes. Set `[build] max_repair_attempts = 0` to stop at the first failed check. When repair is exhausted, Sisu keeps the applied files and verification output for inspection. Use `/repair [goal]` to address an existing failure directly or `/retry` to resume milestone execution.

When a new plan is invalid, the previous saved plan is retained. The complete invalid model response is written to the session's `last-invalid-plan.txt` for inspection. Network, API, timeout, malformed response, and state-write failures are reported without treating the request as successful. Build repair applies to verifier failures.

## Session state and recovery

```text
<workspace>/.sisu/
├── config.toml                 # workspace checks and repair settings
├── config.json                 # optional workspace configuration
├── history.txt                 # interactive editor history
├── workspace.lock              # OS advisory lock for workspace edits
└── sessions/<id>/
    ├── session.json            # schema version 1; authoritative saved state
    ├── session.lock            # OS advisory lock held while session is open
    ├── events.jsonl            # append-only emitted events, with timestamp_ms
    └── last-invalid-plan.txt   # present after an invalid plan response
```

Session state includes workspace identity, mode, messages, plan, selected context paths, timestamps in Unix milliseconds, last operation status, and last error. IDs are validated before loading; workspace ownership, schema version, and saved plans are checked on resume. Session-state and lock leaves must be regular files; existing or dangling symlinks and special files are rejected. State is saved through a same-directory temporary file, file synchronization, and atomic rename; directory synchronization is also used on Unix. A second Sisu process cannot open the same session for writing. The operating system releases the lock when its handle closes or the process dies; the lock file's presence alone does not mean a session is busy.

Session operation statuses include `idle`, `chat`, `plan`, `planned`, `build`, `built`, `cancelled`, `failed`, `interrupted`, and `restored`. A session found in `chat`, `plan`, or `build` on resume is marked `interrupted`. Milestone transitions, proposed and applied files, and recent build checks are written as the build proceeds. On reopen, Sisu checks pending edits against the files on disk and retains completed milestones. Saved `project` mode sessions open in Plan.

Build, repair, and checkpoint restore take an advisory workspace lock to serialize Sisu edits across sessions. A lock file may remain after exit. The operating system releases the lock as the process exits.

The event journal uses the same typed events as terminal/JSON rendering. It is an append-only diagnostic record, not a transactional replay mechanism; the saved session snapshot remains authoritative. Journal write failures are surfaced. It may contain streamed text and full responses. State is stored as plaintext. This repository ignores `.sisu/sessions/` and `.sisu/history.txt`, while `.sisu/config.json` may be committed as shared project configuration. When using Sisu in another workspace, add equivalent ignore rules there for local sessions and history.

The standalone core `persist_plan` API still writes `milestones.json` atomically for library callers; the CLI stores its plan within `session.json`. That library helper also uses an OS-backed lock. Its persistent lock file is not a stale-lock indicator and should not be deleted to unlock it.

## Internal flow and checks

```text
shell arguments / TUI request channel
    → shared Command enum (Clap)
    → App dispatch + current SessionHandle
    → context construction + approximate input guard
    → Ollama ModelClient (deadline; caller-controlled cancellation)
    → streamed chat / complete structured plan + validation
    → atomic session save
    → typed events → Ratatui, text, or NDJSON + session journal
```

`commands.rs` owns the command catalog and argument tokenizer. `input.rs` owns editing and draft parsing. `tui.rs` draws the interface and sends requests to a Tokio worker. `app.rs` coordinates state and operations. `config.rs` resolves settings, `session.rs` owns snapshots and locks, and `display.rs` routes events to the TUI or one-shot output. Workspace repair events come from `SisuEngine` and `RigRuntime` in core.

```sh
cargo fmt --all -- --check
cargo test --workspace --locked
cargo test -p sisu-cli --test flow --locked
cargo clippy --workspace --all-targets -- -D warnings
```

Real-binary tests use temporary workspaces and local mock HTTP servers. Run `flow` to exercise the CLI lifecycle without pulling a model. For a live smoke test, create each template, run `sisu check` once with its language tools installed, then plan and run a small change with Ollama. In the TUI, reopen a session that stopped at a failed check, inspect its logs and changes, and use `/retry`. Preview the resulting edits with `/restore` before applying an undo. The live Ollama tests are opt-in.

This focused end-to-end test uses an offline Python wheel and exercises `.venv` setup, a real failed test, and automatic repair.

```sh
cargo test -p sisu-cli --test flow --locked build_prepares_python_dependencies_and_repairs_a_failed_check
```
