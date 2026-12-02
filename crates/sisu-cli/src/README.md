# CLI Frontend (`crates/sisu-cli/src/`)

`sisu-cli` is the terminal interface for Sisu, providing both one-shot shell subcommands (`sisu init`, `sisu check`, `sisu check --repair`, `sisu chat`, `sisu plan`) and an interactive Reedline REPL with persistent sessions and JSON-lines output.

## Architecture & Data Flow

```text
main.rs (clap Args + stdin/TTY dispatch)
   │
   ▼
commands.rs (shared shell & /slash Command enum)
   │
   ▼
app.rs (App::dispatch)
   ├── `sisu init`            ──► sisu_core::init_workspace
   ├── `sisu check`           ──► sisu_core::{WorkspaceState, CommandRunner}
   ├── `sisu check --repair`  ──► sisu_core::SisuEngine::with_ollama(...) (full deterministic repair loop)
   ├── `sisu plan` / `chat`   ──► llm.rs (Ollama chat transport) + sisu_core::parse_project_plan
   └── session/config/context ──► session.rs, config.rs, display.rs
```

## File Breakdown

| File | Responsibility |
| --- | --- |
| `main.rs` | Parses global CLI flags (`-C`, `--model`, `--json`, `--quiet`, `--session`), routes interactive vs. one-shot execution, and maps exit codes (`0`, `1`, `2`, `130`). |
| `commands.rs` | Unified `Args` and `Command` catalog shared by shell subcommands (`init`, `check`, `chat`, `plan`, ...) and `/slash` interactive commands. |
| `app.rs` | Dispatches commands, invokes `sisu-core` (`init_workspace`, `CommandRunner`, `SisuEngine`), manages session state and context files, and journals events. |
| `config.rs` | Resolves CLI settings from defaults, user/project `.sisu/config.json`, environment variables, and CLI flags with origin tracking. |
| `session.rs` | Versioned `.sisu/sessions/<id>/session.json` persistence with atomic writes and OS-level advisory locks. |
| `input.rs` | Reedline interactive editor with history (`.sisu/history.txt`), multiline drafts, `/send`, and tab completion. |
| `llm.rs` | Direct Ollama HTTP client used by conversational `/chat` and `/plan` flows. |
| `display.rs` | Renders `Event` records as human terminal output or NDJSON (`--json`). |
