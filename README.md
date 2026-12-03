sisu

It is is a model-agnostic, tool-augmented execution engine designed to help AI models complete complex tasks reliably from start to finish.

The model is interchangeable. The execution infrastructure is the product.

That means sisu could work with:

- A local 7B model running on a normal consumer hardware.
- A 32B or 70B model running on an RTX GPU or Mac Studio.
- An inexpensive cloud model from OpenAI, Anthropic, or another provider.
- Our own specialized model trained specifically to work with sisu's orchestration and tools.
  And the tools wouldn't have to be limited to coding. Design, CAD, documents, research, security, spreadsheets, and other domains could eventually become part of the same ecosystem.

This ain't another AI coding assistant.

It started with a fundamental question:
Can a relatively small language model perform complex software engineering tasks reliably if we give it access to the right tools, knowledge, and execution environment instead of relying entirely on what it learned during training?

That's the central hypothesis behind sisu.

1. The Problem You're Trying to Solve
   Small coding models, such as Qwen2.5-Coder 7B, have several limitations:

- Limited knowledge: They may not know newer libraries or unfamiliar APIs.
- Hallucinations: They sometimes invent nonexistent functions or incorrect syntax.
- Limited context: They struggle when processing large codebases.
- Long-task failures: They may lose track of requirements while building complex projects.
- Weak self-correction: They may repeatedly generate incorrect code without understanding why it fails.

Our approach is to compensate for these weaknesses through engineering rather than simply increasing model size.

## Terminal UI

With Rust 1.97.1 or newer, install from the repository root, then run `sisu` from your workspace.

```sh
cargo install --path crates/sisu-cli --locked --force
sisu
```

To run it while developing Sisu, use `cargo run -p sisu-cli --`. Select a different workspace or installed Ollama model at launch with `sisu --workspace ./my-project --model qwen2.5-coder:7b`. The launch flags also include `--endpoint` and `--context-limit`.

### Repair an existing project

Run `/repair` in the TUI to fix a failing workspace check. Add a goal to describe the behavior the patch should preserve. Sisu runs the check, gives the model the current diagnostic and source slice, applies a validated patch, and checks again. Repair can run independently of a project plan.

```sh
sisu -C my-app repair --command 'python3 -m unittest discover -s tests' 'Collapse spaces and underscores into one hyphen'
```

See [direct repair](docs/sisu-cli-flow.md#direct-repair) for verifier selection, multiline goals, and retry settings.

### Create, plan, and run a project

With Git installed, create a starter project from inside Sisu.

```text
/create my-app --template rust
```

| Template | Project tools | Configured workspace check |
| --- | --- | --- |
| `rust` | Rust and Cargo | `cargo test --offline` |
| `python` | Python 3 | `python3 -m unittest discover -s tests` |
| `typescript` | Node.js and npm for dependency setup | `tsc --noEmit` |

Sisu creates the starter files, configures the check, initializes Git, and switches the terminal to the new project. To open another project, paste its directory path into an empty prompt and press **Enter**, or run `/open "../another project"`. Relative paths start from the active workspace, shown in the header. Use an installed Ollama model for planning and execution.

Use `/build <goal>` to work directly from the request. Use `/logs` and `/changes` to inspect setup, check output, and applied edits. `/restore` previews changes since the build checkpoint, and `/restore --apply` undoes recorded build edits when the files still match what Sisu wrote.

For milestone-driven work, use `/plan <goal>` to generate a plan or `/plan load <path>` to import one from JSON. Review it with `/plan` or `/run --preview`. Use `/build --use-plan` or `/run` to execute it, or `/run M1` to run a single eligible milestone. `/retry` resumes a failed or interrupted plan run.

### Terminal modes

The main screen follows your conversation. Type a prompt and press **Enter**. Switch modes with `/mode chat`, `/mode plan`, or `/mode build`.

| Mode | What happens when you submit a prompt |
| --- | --- |
| Chat (default) | Discuss the workspace and your selected context. |
| Plan | Generate, import, or review milestones. |
| Build | Implement the submitted goal, prepare dependencies, and use the workspace check and AST repair to verify and fix the changes. |

For a multiline task, enter `/mode build`, paste the request, and press Enter. Direct Build uses the exact request, detected language, and relevant workspace sources. The check comes from `.sisu/config.toml`, project detection, or an explicit override such as `/build --command "cargo test --lib" <goal>`.

In a Python starter, try `/build --command "python3 -m pytest -q" Add a Pydantic v2 LogEvent model with pytest coverage`. Sisu creates or reuses `.venv` and records requested packages in `requirements-sisu.txt`. If the check fails, Build can send the diagnostic, source slice, relevant local APIs, and recent attempts to the model for up to two repairs by default. See the [Build setup and repair settings](docs/sisu-cli-flow.md#build-setup-and-repair).

Use `/model <name>` to switch models for the current run and `/config` to see effective settings. Set workspace model defaults in `.sisu/config.json`.

`/help`, `/logs`, and `/changes` each open a full-width view. Run `/check --repair` to check and repair the workspace. `/logs` shows check output, retries, and errors. `/changes` shows the target file, line range, AST slice, proposed replacements, and which files were edited. The status line tracks elapsed time and prompt and completion tokens against the configured context window.

| Key | Action |
| --- | --- |
| Enter | Submit the prompt or slash command. In Help, put the selected command into the prompt for editing. |
| Shift+Enter or Alt+Enter | Insert a newline |
| ↑ / ↓ or wheel / trackpad scroll | Select a command in Help or scroll the active view |
| F1 | Open help |
| Ctrl+L | Open logs |
| Ctrl+T | Open changes |
| Esc | Return to the conversation, cancel an active request, or clear the draft |
| Ctrl+D | Quit |

Build runs checks directly in the workspace. A workspace lock prevents simultaneous Sisu edits. Repair can apply patches and install dependencies according to workspace configuration. Cancelling retains applied changes and stops the running check process group on Unix.

Shell subcommands and piped prompts support one-shot use. Run `sisu --json check` for newline-delimited JSON, or `sisu --session <id>` to reopen a saved conversation. [CLI flow and configuration](docs/sisu-cli-flow.md)
