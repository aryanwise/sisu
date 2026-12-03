# CLI Frontend (`crates/sisu-cli/src/`)

`sisu-cli` provides a Ratatui interface with persistent sessions and one-shot shell subcommands with optional NDJSON output. The interface sends commands to a Tokio worker and receives events over channels while it handles keyboard input and renders the current view.

## Architecture & Data Flow

```text
main.rs (Clap arguments + stdin/TTY dispatch)
   │
   ▼
commands.rs (shared shell and slash commands)
   │
   ▼
app.rs (App::dispatch)
   ├── `sisu create`          ──► sisu_core::workspace::create_project
   ├── `sisu init`            ──► sisu_core::init_workspace
   ├── `sisu check`           ──► sisu_core::{WorkspaceState, CommandRunner}
   ├── `sisu check --repair`  ──► sisu_core::{RigRuntime, SisuEngine} (repair loop and telemetry)
   ├── `sisu plan` / `chat`   ──► llm.rs (Ollama chat transport) + sisu_core::parse_project_plan
   ├── `sisu build`          ──► sisu_core::SisuEngine (goal, file edits, check, AST repair)
   ├── `sisu build --use-plan` ──► validated plan + sisu_core::SisuEngine (milestone execution)
   ├── `sisu run` / `retry`   ──► saved plan + sisu_core::SisuEngine
   ├── `sisu checkpoint` / `diff` / `restore` ──► sisu_core::runner::git
   └── session/config/context ──► session.rs, config.rs, display.rs
```

## File Breakdown

| File | Responsibility |
| --- | --- |
| `main.rs` | Parses global CLI flags (`-C`, `--model`, `--json`, `--quiet`, `--session`), routes interactive vs. one-shot execution, and maps exit codes (`0`, `1`, `2`, `130`). |
| `commands.rs` | Unified `Args` and `Command` catalog shared by shell subcommands (`init`, `check`, `chat`, `plan`, ...) and `/slash` interactive commands. |
| `app.rs` | Dispatches commands, invokes `sisu-core` (`init_workspace`, `CommandRunner`, `SisuEngine`), manages session state and context files, and journals events. |
| `config.rs` | Resolves CLI settings from defaults, user/project `.sisu/config.json`, environment variables, and CLI flags with origin tracking. |
| `session.rs` | Versioned `.sisu/sessions/<id>/session.json` persistence for plans, milestone progress, file edits, and recent build checks, with atomic writes and an OS advisory lock. |
| `input.rs` | Prompt editing, multiline drafts, tab completion, and file-backed history (`.sisu/history.txt`). |
| `llm.rs` | Direct Ollama HTTP client used by conversational `/chat` and `/plan` flows. |
| `display.rs` | Renders one-shot human output or NDJSON (`--json`) and sends updates to the TUI. |
| `tui.rs` | Handles terminal input and restoration, renders the conversation and diagnostics, and opens full-width help, logs, and changes views. |
| `tui/view.rs` | Draws the conversation, focused views, header, and token footer. |
