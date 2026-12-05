# `sisu_specs`

`sisu_specs` is the configuration, workspace bootstrap, and project-loading layer of **sisu**.  
It takes user inputs (from CLI flags, interactive prompts, or an existing project on disk), validates them, wires up a `rig` LLM client/agent, prepares an isolated language environment, and manages the `.sisu/` state directory and isolated `shadow.git` snapshot repository—everything `sisu_execution` needs to run tasks reliably.

---

## Module Overview

| File | Responsibility | Key Types / Functions |
| :--- | :--- | :--- |
| `mod.rs` | Aggregates all configs into `SisuSpec`, orchestrates workspace initialization (`initialize_workspace`) and project loading (`load_workspace`). | `SisuSpec`, `WorkspaceInitReport`, `LoadedWorkspace`, `LoadOverrides`, `WorkspaceOrigin` |
| `location.rs` | Resolves and validates project paths on disk (including `~` expansion) and manages the minimal `.gitignore`. | `ProjectLocation`, `ensure_minimal_gitignore` |
| `models_config.rs` | Configures Local or API LLM providers using `rig` (`0.47.0`), redacts API keys, and builds type-erased `DynModel<Completion>` and `Agent` handles. | `ModelConfig`, `ModelSource`, `LocalProvider`, `ApiProvider` |
| `prompts.rs` | Stores base, mode (`Build` / `Plan`), and language-specific prompts and composes the final agent system prompt. | `BASE_SYSTEM_PROMPT`, `BUILD_MODE_PROMPT`, `PLAN_MODE_PROMPT`, `build_system_prompt` |
| `language_config.rs` | Supports `Python`, `TypeScript`, and `Rust`: auto-detects existing projects, inspects dependencies, configures isolated env vars, and runs idempotent scaffolding. | `Language`, `LanguageConfig`, `EnvInspection`, `detect_language` |
| `mode_config.rs` | Tracks execution mode (`Build` default, `Plan` reserved for later) and validates the user's task prompt. | `ExecutionMode`, `ModeConfig` |
| `workspace_state.rs` | Reads and writes typed TOML files under `.sisu/` (`spec.toml` and `state.toml`) via `serde` + `toml`. | `WorkspaceSpec`, `WorkspaceState`, `init_sisu_dir`, `load_workspace_spec`, `load_workspace_state` |
| `shadow_git.rs` | Manages an isolated bare Git repository at `.sisu/shadow.git` for local snapshots without touching `<project_root>/.git`. | `ShadowGit` (`init_baseline`, `ensure_initialized`, `head_commit`) |

---

## How Everything Connects

```text
crates/src/main.rs (CLI flags or interactive stdin)
        │
        ├── New project ──► SisuSpec::new(location, model, language, mode)
        │                        │
        │                        ├── build_system_prompt(mode, language)      [prompts.rs]
        │                        ├── spec.build_agent() ──► rig::Agent        [models_config.rs]
        │                        └── spec.initialize_workspace()              [mod.rs]
        │                                1. location.ensure_exists()          [location.rs]
        │                                2. language.initialize_project()     [language_config.rs]
        │                                3. ensure_minimal_gitignore()        [location.rs]
        │                                4. init_sisu_dir()                   [workspace_state.rs]
        │                                5. ShadowGit::ensure_initialized()   [shadow_git.rs]
        │
        └── Load project ─► SisuSpec::load_workspace(path, overrides)         [mod.rs]
                                 ├── Existing `.sisu/spec.toml`:
                                 │     resumes spec + state.toml + existing deps + shadow.git
                                 └── Pre-existing non-Sisu project:
                                       auto-detects language & deps, preserves manifests/env,
                                       appends `.venv/` & `.sisu/` to `.gitignore`,
                                       creates `.sisu/` + `shadow.git` baseline
                                 │
                                 ▼
                    SisuSpec / LoadedWorkspace
                     └── handed off to `sisu_execution`
```

---

## Workspace Layout on Disk

After initializing or loading a project at `<project_root>`, Sisu maintains:

```text
<project_root>/
├── .gitignore                  # Contains `.venv/` and `.sisu/` (preserves any existing user lines)
├── .sisu/
│   ├── spec.toml               # Read-only execution anchor (no API keys ever written)
│   ├── state.toml              # Rolling execution state (`completed_steps`, `failed_hashes`)
│   └── shadow.git/             # Isolated bare Git repo (`GIT_DIR` + `GIT_WORK_TREE`)
│       └── info/exclude        # Ignores `.sisu/`, `.venv/`, `target/`, `node_modules/`
└── <language files & isolated env>
```

### `.sisu/spec.toml`
Written from typed `WorkspaceSpec`. Example:
```toml
goal = "build a cli calculator"
language = "rust"
mode = "build"
model_source = "local:ollama (http://localhost:11434)"
model_name = "qwen2.5-coder:7b"
verify_cmd = "cargo check --message-format=short"
locked_paths = [
    "tests/",
    ".sisu/",
]
```

### `.sisu/state.toml`
Written from typed `WorkspaceState` (preserved when loading or re-running init):
```toml
completed_steps = []
failed_hashes = []
```
During execution, `completed_steps` is intended to cap at the last 5 one-line summaries and `failed_hashes` tracks failed attempt hashes.

### `.gitignore` Rules
- If `<project_root>/.gitignore` does not exist, Sisu creates it with **only** `.venv/` and `.sisu/`.
- If `.gitignore` already exists, Sisu preserves all existing lines and appends only whichever of `.venv/` or `.sisu/` is missing. User-managed entries like `target/` or `node_modules/` are never forced into `.gitignore`.

### Shadow Git (`.sisu/shadow.git`)
- Runs strictly with `GIT_DIR=<project_root>/.sisu/shadow.git` and `GIT_WORK_TREE=<project_root>`.
- Never creates, modifies, or pushes `<project_root>/.git`.
- Configures local `user.name = "Sisu"`, `user.email = "sisu@local"`, and `commit.gpgsign = false` inside `shadow.git` only.
- Excludes `.sisu/`, `.venv/`, `target/`, and `node_modules/` via `.sisu/shadow.git/info/exclude`.
- Creates an initial `"sisu: baseline"` commit after language setup finishes, and reuses existing history on subsequent loads.

---

## Supported Languages & Isolated Environments

Currently 3 languages are supported (`Language`: `Python`, `TypeScript`, `Rust`):

| Language | Auto-Detect Manifests | Isolated Env Dir | Env Vars Pinned by `build_command()` | Fresh Init Steps | Default `verify_cmd` |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Python** | `pyproject.toml`, `requirements.txt`, `setup.py`, `Pipfile`, `.venv/` | `.venv` | `VIRTUAL_ENV`, `PIP_REQUIRE_VIRTUALENV=1`, `PATH` prepended with `.venv/bin` (or `Scripts`) | `python3 -m venv .venv`, `.venv/bin/pip install pytest`, creates `tests/` | `pytest -q` |
| **TypeScript** | `tsconfig.json`, `package.json` | `node_modules` | `PATH` prepended with `./node_modules/.bin` | `npm init -y`, `npm install --save-dev typescript @types/node`, `npx tsc --init` | `npx tsc --noEmit` |
| **Rust** | `Cargo.toml` | `target` | `CARGO_TARGET_DIR=<project_root>/target` | `cargo init --vcs none` | `cargo check --message-format=short` |

### Loading Existing Projects Safely
`LanguageConfig::initialize_project()` is idempotent when attaching or resuming an existing project:
- **Rust**: Skips `cargo init` if `Cargo.toml` already exists; keeps all existing dependencies.
- **TypeScript**: Reuses existing `package.json`, `node_modules/`, and `tsconfig.json`; if `package.json` exists without `node_modules/`, runs `npm install` to restore declared dependencies.
- **Python**: Reuses existing `.venv/` and `pytest`; if `.venv/` is missing and `requirements.txt` exists, installs `requirements.txt` into the new `.venv/` alongside `pytest`.

---

## Model Configuration (`rig` 0.47.0)

`models_config.rs` wraps `rig` so every provider compiles down to the same concrete `rig::DynModel<Completion>` and `rig::Agent`.

### Local Providers
| Provider | Flag Value | Default Base URL | Default Model |
| :--- | :--- | :--- | :--- |
| Ollama | `ollama` | `http://localhost:11434` | `qwen2.5-coder:7b` |
| llama.cpp | `llamacpp` | `http://localhost:8080/v1` | `local-model` |

### API Providers
| Provider | Flag Value | Env Var | Default Model |
| :--- | :--- | :--- | :--- |
| OpenAI | `openai` | `OPENAI_API_KEY` | `gpt-4o-mini` |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` | `claude-sonnet-4-6` |
| Gemini | `gemini` | `GEMINI_API_KEY` | `gemini-2.5-flash` |
| OpenRouter | `openrouter` | `OPENROUTER_API_KEY` | `qwen/qwen-2.5-coder-32b-instruct` |

**Secret safety**: Inline `--api-key` values are redacted in `Debug` output, skipped by `serde`, and never written to `.sisu/spec.toml`. When loading an API-backed project from `.sisu/spec.toml`, credentials are read from the provider's env var or an explicit `--api-key` override.

---

## How to Use (CLI)

### 1. Interactive Mode (New or Load)
```bash
cargo run
```
Prompts for `Action (new/load)` and walks through each config field with defaults.

### 2. Dry-Run Spec Check (No Disk Writes)
```bash
cargo run -- \
  --location /tmp/projects \
  --name my-app \
  --source local \
  --provider ollama \
  --model qwen2.5-coder:7b \
  --language python \
  --mode build \
  --prompt "build a cli calculator"
```

### 3. Create & Initialize a New Workspace (`--init`)
Creates the folder, isolated language env, `.gitignore`, `.sisu/spec.toml`, `.sisu/state.toml`, and `.sisu/shadow.git` baseline commit:
```bash
cargo run -- \
  --location /tmp/projects \
  --name my-rust-app \
  --source local \
  --provider ollama \
  --language rust \
  --prompt "build a json formatter cli" \
  --init
```

### 4. Resume an Existing Sisu Project (`--load` / `--open`)
Restores `.sisu/spec.toml`, preserves `.sisu/state.toml` (`completed_steps` & `failed_hashes`), reuses existing dependencies, and keeps existing `shadow.git` history:
```bash
cargo run -- --load /tmp/projects/my-rust-app
```
Override the prompt or model for a new task while keeping existing state and dependencies:
```bash
cargo run -- --load /tmp/projects/my-rust-app --prompt "add --compact flag"
```

### 5. Attach an Existing Non-Sisu Project
Auto-detects the language (`Cargo.toml`, `package.json`, `pyproject.toml`/`requirements.txt`/`.venv`), preserves existing deps and `.gitignore` entries, and bootstraps `.sisu/` + `shadow.git`:
```bash
cargo run -- --load /path/to/existing-repo --prompt "add unit tests for auth"
```

---

## Consuming `sisu_specs` from `sisu_execution`

```rust
use crate::sisu_specs::{LoadOverrides, SisuSpec};

// Load an existing project (or use a newly initialized SisuSpec):
let loaded = SisuSpec::load_workspace("/path/to/project", LoadOverrides::default())?;

// 1. Get a configured rig::Agent with the assembled system prompt
let agent = loaded.spec.build_agent()?;

// 2. Run verification or package commands inside the isolated environment
let project_dir = loaded.spec.location.project_path();
let mut cmd = loaded.spec.language.build_command(&project_dir, "cargo", &["check"]);

// 3. Access resumed state and shadow git
let _completed = &loaded.state.completed_steps;
let _shadow_git_dir = &loaded.shadow_git_dir;
```

---

## Running Tests

From the repository root:
```bash
cargo check
cargo test
```
Tests cover path validation, minimal `.gitignore` creation/appending, language detection and isolated env vars, `rig` local/API model & agent building, API key redaction, `spec.toml`/`state.toml` round-trips, isolated `shadow.git` snapshots, and both existing-Sisu and non-Sisu workspace loading.
