# `sisu_specs`

`sisu_specs` is the configuration, global home/credentials, framework shard bootstrap, workspace setup, and project-loading layer of **sisu**.  
It takes user inputs (project folder, language, optional framework/version, local or API model, and goal), safely resolves API keys from environment variables or global `~/.sisu/credentials.toml`, wires up a `rig` LLM client/agent, prepares an isolated language environment, creates `.sisu/` (`spec.toml`, `state.toml`, `shards/`, `shadow.git`), unpacks **only** the needed framework `.tar.zst` shard into `.sisu/shards/`, and takes a clean baseline snapshot in `.sisu/shadow.git` before any execution work begins.

---

## Module Overview

| File | Responsibility | Key Types / Functions |
| :--- | :--- | :--- |
| `mod.rs` | Aggregates all configs into `SisuSpec`, orchestrates global home bootstrap, isolated env init, `.sisu/` files, selective shard unpacking, clean `shadow.git` baseline, and workspace loading/resuming. | `SisuSpec`, `WorkspaceInitReport`, `LoadedWorkspace`, `LoadOverrides`, `WorkspaceOrigin` |
| `location.rs` | Resolves and validates project paths on disk (including `~` expansion) and manages the minimal `.gitignore`. | `ProjectLocation`, `ensure_minimal_gitignore` |
| `sisu_home.rs` | Manages global Sisu home (`~/.sisu/` or `$SISU_HOME`): API credentials (`credentials.toml` with `0600` perms), non-secret global config/install metadata (`config.toml` shared with `sisu-ui`), global compressed shards store (`shards/`), and strict key resolution (`inline` → env var → `credentials.toml`). | `SisuHome`, `GlobalConfig`, `CredentialsStore`, `CredentialSource`, `ProviderAuthStatus`, `ResolvedCredential` |
| `shards.rs` | Validates & normalizes framework/version selections (`major.minor` → `<lang>_<framework>_<ver>`), dynamically discovers `.tar.zst` shard archives and matches manifest dependencies (`Matched(shard_id)` vs `Unmatched` warning), and safely packs/unpacks **only** the needed shard(s) into `<project_root>/.sisu/shards/`. | `FrameworkSpec`, `ShardUnpackStatus`, `ShardMatchOutcome`, `DependencyShardStatus`, `AvailableShard`, `discover_available_shards`, `match_dependencies_to_shards`, `ensure_detected_project_shards`, `ensure_project_shard`, `ensure_project_shard_strict`, `pack_shard_archive`, `unpack_shard_archive`, `list_unpacked_shards` |
| `models_config.rs` | Configures Local or API LLM providers using `rig` (`0.47.0`), loads API keys safely through `SisuHome` (env vars or `~/.sisu/credentials.toml`), redacts secrets, and builds type-erased `DynModel<Completion>` and `Agent` handles. | `ModelConfig`, `ModelSource`, `LocalProvider`, `ApiProvider` |
| `prompts.rs` | Dynamic, model-aware prompt builder (`PromptTier`, `ModelPromptProfile`, `PromptProfileRegistry`) serving as the single source of truth for base, language, framework, Plan, Build, Repair, and Judge prompts across `sisu_specs` and `sisu_execution`. | `PromptTier`, `ModelPromptProfile`, `PromptProfileRegistry`, `BASE_SYSTEM_PROMPT`, `BASE_JUDGE_SYSTEM_PROMPT`, `build_system_prompt_for_profile`, `plan_phase_guidance`, `replan_correction_guidance`, `build_phase_guidance`, `repair_phase_guidance`, `build_judge_system_prompt`, `judge_review_guidance`, `judge_revision_guidance` |
| `language_config.rs` | Supports `Python`, `TypeScript`, and `Rust` with optional `FrameworkSpec`: auto-detects existing projects and declared manifest dependencies (`requirements.txt`, `pyproject.toml`, `Cargo.toml`, `package.json`), configures isolated env vars & `verify_cmds`, and runs idempotent scaffolding. | `Language`, `LanguageConfig`, `DetectedDependency`, `EnvInspection`, `detect_language`, `detect_dependencies` |
| `mode_config.rs` | Tracks execution mode (`Build` default, `Plan` reserved for later) and validates the user's task prompt (goal). | `ExecutionMode`, `ModeConfig` |
| `workspace_state.rs` | Reads and writes typed TOML files under `.sisu/` (`spec.toml` with optional framework fields + `verify_cmds: Vec<String>`, and `state.toml` with rolling `completed_steps`, `failed_hashes`, milestone tracking, terminal `last_failed_phase`/`last_error`, and per-attempt `repair_diagnostics`) and creates `.sisu/shards/`. | `WorkspaceSpec`, `WorkspaceState`, `MilestoneRecord`, `MilestoneStatus`, `RepairAttemptLog`, `SisuDirReport`, `init_sisu_dir`, `load_workspace_spec`, `load_workspace_state`, `save_workspace_state` |
| `shadow_git.rs` | Manages an isolated bare Git repository at `.sisu/shadow.git` for clean baseline snapshots, milestone checkpoints, and safe rollbacks without touching `<project_root>/.git`. | `ShadowGit` (`init_baseline`, `ensure_initialized`, `head_commit`, `is_clean`, `snapshot`, `rollback`) |

---

## How Everything Connects

```text
crates/src/main.rs (CLI flags or interactive stdin)
        │
        ├── Global Sisu Home ──► SisuHome::resolve() (~/.sisu or $SISU_HOME)  [sisu_home.rs]
        │                          ├── credentials.toml (API keys, 0600 — never in project)
        │                          ├── config.toml      (global metadata/settings for CLI & sisu-ui)
        │                          └── shards/          (compressed .tar.zst framework shards)
        │
        ├── New project ───────► SisuSpec::new(location, model, language(+framework), mode)
        │                          ├── build_system_prompt_with_framework()    [prompts.rs]
        │                          ├── spec.build_agent_with_home(&home)       [models_config.rs]
        │                          └── spec.initialize_workspace_with_home()   [mod.rs]
        │                                1. home.ensure_initialized()          [sisu_home.rs]
        │                                2. location.ensure_exists()           [location.rs]
        │                                3. language.initialize_project()      [language_config.rs]
        │                                4. ensure_minimal_gitignore()         [location.rs]
        │                                5. init_sisu_dir()                    [workspace_state.rs]
        │                                6. ensure_project_shard()             [shards.rs]
        │                                7. ShadowGit::ensure_initialized()    [shadow_git.rs]
        │                                   + shadow_git.is_clean()
        │
        └── Load project ──────► SisuSpec::load_workspace_with_home(path, overrides, &home)
                                   ├── Existing `.sisu/spec.toml`:
                                   │     resumes spec (incl. framework/version) + state.toml +
                                   │     existing deps + reuses/unpacks needed shard + shadow.git
                                   └── Pre-existing non-Sisu project:
                                         auto-detects language & deps, preserves manifests/env/.git,
                                         appends `.venv/` & `.sisu/` to `.gitignore`,
                                         creates `.sisu/`, unpacks needed shard, takes clean baseline
                                   │
                                   ▼
                      SisuSpec / LoadedWorkspace
                       └── handed off to `sisu_execution` (and readable by `sisu-ui`)
```

---

## Global Sisu Home (`~/.sisu/` or `$SISU_HOME`) & Safe API Key Loading

When a user installs or runs Sisu, global Sisu state lives in a single central home directory (`~/.sisu/` by default, or overridden via `SISU_HOME` / `--sisu-home` when the core Sisu package/app is stored at a custom path). Both the CLI and future `sisu-ui` read and manage credentials, global settings, and compressed shard archives from this exact location—**never inside project folders**.

```text
~/.sisu/                       # (or $SISU_HOME; mode 0700 on Unix)
├── credentials.toml           # Global API keys & optional provider base_urls (mode 0600 on Unix)
├── config.toml                # Non-secret global config & install metadata for CLI & sisu-ui
└── shards/                    # Global store of compressed .tar.zst framework shards
```

### API Key Resolution Precedence
When building an API-backed `rig` model/agent, `SisuHome::resolve_api_key` checks sources in strict order:
1. **Inline override**: `--api-key <KEY>` (kept in memory only; never saved to project files).
2. **Environment variable**: `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `GROQ_API_KEY`, or `OPENAI_COMPAT_API_KEY` (with optional `GROQ_API_BASE_URL` / `OPENAI_COMPAT_BASE_URL`).
3. **Global `~/.sisu/credentials.toml`**: `[providers.<provider>].api_key` (also accepts hand-edited `[api_keys]` or top-level `<ENV_VAR>` entries).

Example `~/.sisu/credentials.toml`:
```toml
[providers.openai]
api_key = "sk-..."

[providers.anthropic]
api_key = "sk-ant-..."
# base_url = "https://custom-proxy.example/v1"

[providers.gemini]
api_key = "AIza..."

[providers.openrouter]
api_key = "sk-or-..."
```

Example `~/.sisu/config.toml` (non-secret metadata shared with `sisu-ui`):
```toml
schema_version = 1
install_dir = "/path/to/sisu"
shard_search_paths = []
```

### Secret Safety Guarantees
- `credentials.toml` is written with owner-only `0600` permissions (and `~/.sisu/` with `0700`) on Unix.
- Inline and loaded API keys are redacted as `<redacted>` in `Debug` output and marked `#[serde(skip_serializing)]`.
- Project files (`.sisu/spec.toml`, `.sisu/state.toml`, `.gitignore`, `.sisu/shadow.git`) **never** contain API keys.
- `SisuHome::provider_statuses()` exposes safe `ProviderAuthStatus` summaries (configured flag, source, and masked key hint like `sk-a...4321`) for `sisu-ui` and `--auth-status` without exposing raw secrets.

---

## Framework Selection & Selective Shard Unpacking (`.sisu/shards/`)

Users can optionally select a framework and version (e.g. `pydantic` `2.14.4`, `threejs@0.168`, `axum==0.8.1`).

### Version Normalization & Shard ID
- Framework names are validated (alphanumeric, `-`, `_`; no path separators or `..`) and lowercased.
- Semantic versions strip an optional leading `v` and normalize `major.minor[.patch...]` to `major.minor` (e.g. `v2.14.4` → `2.14`) so patch bumps still match the right shard.
- The canonical shard ID is `<language>_<framework>_<version_underscored>`, matching the project shard layout:
  - Python + `pydantic` `2.14.4` → `python_pydantic_2_14`
  - TypeScript + `threejs` `0.168.1` → `typescript_threejs_0_168`
  - Rust + `axum` `0.8.1` → `rust_axum_0_8`

### Automatic Manifest Dependency Detection & Dynamic Shard Matching
When `--framework` is **not** explicitly specified, Sisu inspects the project's manifests generically without hardcoding any framework list:
- **Python**: `requirements.txt` (PEP 508 constraints, extras, env markers) and `pyproject.toml` (PEP 621 `[project].dependencies` / `optional-dependencies` and Poetry `[tool.poetry.dependencies]`).
- **Rust**: `Cargo.toml` (`[dependencies]` and `[workspace.dependencies]`, including table specs and renamed `package = "..."` crates).
- **TypeScript**: `package.json` (`dependencies` and `devDependencies`, stripping npm semver operators and normalizing scoped package names).

`shards::match_dependencies_to_shards` scans available `.tar.zst` archives across the shard search dirs (plus already-unpacked directories in `<project_root>/.sisu/shards/`) and returns a per-dependency `DependencyShardStatus`:
- `ShardMatchOutcome::Matched(shard_id)`: exact `major.minor` match (or highest available version for unpinned dependencies) → unpacked into `<project_root>/.sisu/shards/<shard_id>/`.
- `ShardMatchOutcome::Unmatched(warning)`: non-fatal warning recorded in `WorkspaceInitReport.dependency_matches` / `LoadedWorkspace.dependency_matches` so missing shards **never** fail workspace setup.

### Lazy On-Demand Unpacking
During workspace init or load, `shards::ensure_project_shard` searches directories in priority order:
1. Explicit `--shards-dir <PATH>` override (if provided)
2. `<sisu_home>/shards` (`~/.sisu/shards/`)
3. `shard_search_paths` from `<sisu_home>/config.toml`
4. `<install_dir>/shards` (if `install_dir` is set in `config.toml`)

Inside each search directory, Sisu looks for `.tar.zst` archives using either flat or hierarchical naming:
- `<shard_id>.tar.zst` (e.g. `python_pydantic_2_14.tar.zst`)
- `<lang>/<framework>/<version>.tar.zst` (e.g. `python/pydantic/2.14.tar.zst`)
- `<lang>/<framework>/<framework>_<ver_underscored>.tar.zst`
- `<lang>/<shard_id>.tar.zst`

Behavior:
- **Selective**: Only the single selected framework shard is decompressed and unpacked into `<project_root>/.sisu/shards/<shard_id>/`. Other `.tar.zst` archives in `~/.sisu/shards/` are never extracted.
- **Idempotent**: If `.sisu/shards/<shard_id>/` already exists and is non-empty, Sisu reuses it without re-extracting.
- **Safe, Atomic & macOS `bsdtar` PAX-Compatible**: Unpacks via a temporary staging directory, automatically unwraps a redundant top-level `<shard_id>/` folder if present, validates tar checksums and POSIX PAX record lengths/fields (`path`, `size`) on raw bytes while safely ignoring binary/non-UTF-8 extended attributes (such as macOS `bsdtar`'s `SCHILY.xattr.com.apple.provenance`), and rejects path traversal (`..`), absolute paths, backslashes, symlinks/hardlinks, and device files.
- **Canonical Shard IDs & Active Scoping**: `normalize_shard_id` canonicalizes colon/slash/hyphen variants (e.g. `python:pydantic:2.14` → `python_pydantic_2_14`), and resolved active shard IDs (explicit `--framework` or sorted auto-detected manifest matches) are persisted in `.sisu/spec.toml` as `active_shard_ids` for deterministic multi-dependency search scoping.
- **Graceful vs. Strict**: Workspace initialization records `ShardUnpackStatus::MissingArchive` (with expected archive path) if the `.tar.zst` file has not been placed locally yet, while always returning an error on corrupt/unsafe archives. `ensure_project_shard_strict` is also available when a caller requires the archive to exist.

---

## Project Workspace Layout on Disk

After initializing or loading a project at `<project_root>`, Sisu maintains:

```text
<project_root>/
├── .gitignore                          # Contains `.venv/` and `.sisu/` (preserves any existing user lines)
├── .sisu/
│   ├── spec.toml                       # Read-only execution anchor (no API keys ever written)
│   ├── state.toml                      # Rolling execution state (`completed_steps`, `failed_hashes`)
│   ├── shards/                         # Only the selected framework shard is unpacked here
│   │   └── python_pydantic_2_14/       # (Present when framework/version is selected & archive found)
│   └── shadow.git/                     # Isolated bare Git repo (`GIT_DIR` + `GIT_WORK_TREE`)
│       └── info/exclude                # Ignores `.sisu/`, `.venv/`, `target/`, `node_modules/`
└── <language files & isolated env>
```

### `.sisu/spec.toml`
Written from typed `WorkspaceSpec` (`framework`, `framework_version`, and `shard_id` are included when a framework is selected and omitted otherwise; `verify_cmds` holds the ordered verification commands while `verify_cmd` keeps the primary command for backwards compatibility):
```toml
goal = "build a request validator"
language = "python"
framework = "pydantic"
framework_version = "2.14"
shard_id = "python_pydantic_2_14"
mode = "build"
model_source = "api:anthropic"
model_name = "claude-sonnet-4-6"
verify_cmd = "pytest -q"
verify_cmds = ["pytest -q"]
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
# current_milestone = "m1"
# [[milestones]]
# id = "m1"
# title = "Define request models"
# status = "completed" # pending | in_progress | completed | failed | rolled_back
# attempts = 1
# checkpoint_commit = "a1b2c3d"
```
Helpers on `WorkspaceState` (`record_completed_step`, `record_failed_hash`, `upsert_milestone`, `start_milestone`, `complete_milestone`, `fail_milestone`) plus `save_workspace_state` cap `completed_steps` at the last 5 one-line summaries and track milestone attempts, checkpoints, and failed error hashes.

### `.gitignore` Rules
- If `<project_root>/.gitignore` does not exist, Sisu creates it with **only** `.venv/` and `.sisu/`.
- If `.gitignore` already exists, Sisu preserves all existing lines and appends only whichever of `.venv/` or `.sisu/` is missing. User-managed entries like `target/` or `node_modules/` are never forced into `.gitignore`.

### Shadow Git (`.sisu/shadow.git`)
- Runs strictly with `GIT_DIR=<project_root>/.sisu/shadow.git` and `GIT_WORK_TREE=<project_root>`.
- Never creates, modifies, or pushes `<project_root>/.git`.
- Configures local `user.name = "Sisu"`, `user.email = "sisu@local"`, and `commit.gpgsign = false` inside `shadow.git` only.
- Excludes `.sisu/` (including `.sisu/shards/`), `.venv/`, `target/`, and `node_modules/` via `.sisu/shadow.git/info/exclude`.
- Takes a clean `"sisu: baseline"` snapshot commit after project setup and shard unpacking complete (verified via `ShadowGit::is_clean()`), and reuses existing history on subsequent loads.
- Supports execution checkpoints and recovery via:
  - `ShadowGit::snapshot(message)` — stages non-excluded changes and commits a checkpoint snapshot, returning its short SHA.
  - `ShadowGit::rollback(target_ref)` — validates the target commit exists, runs `git reset --hard <target_ref>` + `git clean -fd` (without `-x`, preserving `.sisu/`, `.venv/`, `target/`, `node_modules/`, and any user `.git/`).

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
| OpenAI-compatible (Ollama `/v1`, vLLM, LM Studio) | `openai-compat` | `http://localhost:11434/v1` | `qwen2.5-coder:7b` |

### API Providers
| Provider | Flag Value | Env Var | `credentials.toml` Table | Default Model |
| :--- | :--- | :--- | :--- | :--- |
| OpenAI | `openai` | `OPENAI_API_KEY` | `[providers.openai]` | `gpt-4o-mini` |
| Anthropic | `anthropic` | `ANTHROPIC_API_KEY` | `[providers.anthropic]` | `claude-sonnet-4-6` |
| Gemini | `gemini` | `GEMINI_API_KEY` | `[providers.gemini]` | `gemini-2.5-flash` |
| OpenRouter | `openrouter` | `OPENROUTER_API_KEY` | `[providers.openrouter]` | `qwen/qwen-2.5-coder-32b-instruct` |
| Groq | `groq` | `GROQ_API_KEY` | `[providers.groq]` | `llama-3.3-70b-versatile` |
| OpenAI-compatible remote API | `openai-compat` | `OPENAI_COMPAT_API_KEY` (+ `OPENAI_COMPAT_BASE_URL` / `--base-url`) | `[providers.openai-compat]` | `gpt-4o-mini` |

---

## How to Use (CLI)

### 1. Inspect Global Sisu Home & Save an API Key Safely
Initialize `~/.sisu/` (or a custom `--sisu-home`) and check provider auth status without printing raw secrets:
```bash
cargo run -- --auth-status
```
Store a provider API key in global `~/.sisu/credentials.toml` (`0600` permissions) so CLI and future `sisu-ui` share it:
```bash
cargo run -- --provider anthropic --api-key "sk-ant-..." --save-api-key --auth-status
```

### 2. Interactive Mode (New or Load)
```bash
cargo run
```
Prompts for `Action (new/load)`, project folder, model (local or API), language, optional framework/version (e.g. `pydantic@2.14`), mode, and goal.

### 3. Dry-Run Spec Check (No Project Disk Writes)
```bash
cargo run -- \
  --location /tmp/projects \
  --name my-app \
  --source local \
  --provider ollama \
  --model qwen2.5-coder:7b \
  --language python \
  --framework pydantic \
  --framework-version 2.14.4 \
  --mode build \
  --prompt "build a schema validator"
```
Shorthand `--framework pydantic@2.14.4` (or `pydantic==2.14.4` / `pydantic:2.14.4`) is also supported.

### 4. Create & Initialize a New Workspace (`--init`)
Creates the folder, isolated language env, `.gitignore`, `.sisu/spec.toml`, `.sisu/state.toml`, unpacks only the needed shard into `.sisu/shards/`, and takes a clean baseline snapshot in `.sisu/shadow.git`:
```bash
cargo run -- \
  --location /tmp/projects \
  --name my-axum-api \
  --source api \
  --provider anthropic \
  --language rust \
  --framework axum@0.8.1 \
  --prompt "build a healthcheck route" \
  --init
```
Optionally pass `--shards-dir /path/to/shard-archives` or `--sisu-home /path/to/sisu-home` to override lookup paths.

### 5. Resume an Existing Sisu Project (`--load` / `--open`)
Restores `.sisu/spec.toml` (including framework/version), preserves `.sisu/state.toml`, reuses existing dependencies and unpacked `.sisu/shards/`, resolves API credentials from env or `~/.sisu/credentials.toml`, and keeps `shadow.git` history:
```bash
cargo run -- --load /tmp/projects/my-axum-api
```
Override the prompt, model, or framework for a new task while keeping existing state and dependencies:
```bash
cargo run -- --load /tmp/projects/my-axum-api --prompt "add /metrics endpoint"
```

### 6. Attach an Existing Non-Sisu Project
Auto-detects the language (`Cargo.toml`, `package.json`, `pyproject.toml`/`requirements.txt`/`.venv`), preserves existing deps, `.gitignore` entries, and any existing user `.git` repo, and bootstraps `.sisu/` + framework shard + clean `shadow.git` baseline:
```bash
cargo run -- \
  --load /path/to/existing-repo \
  --framework threejs@0.168 \
  --prompt "add orbit camera controls"
```

---

## Consuming `sisu_specs` from `sisu_execution` and `sisu-ui`

```rust
use crate::sisu_specs::{LoadOverrides, SisuHome, SisuSpec};

// 1. Access global ~/.sisu/ (or $SISU_HOME) for credentials, settings, and UI auth status
let home = SisuHome::resolve()?;
let _statuses = home.provider_statuses()?; // safe non-secret summary for sisu-ui

// 2. Load an existing project (or initialize a new SisuSpec)
let loaded = SisuSpec::load_workspace_with_home("/path/to/project", LoadOverrides::default(), &home)?;

// 3. Get a configured rig::Agent (API keys resolved from inline -> env -> ~/.sisu/credentials.toml)
let agent = loaded.spec.build_agent_with_home(&home)?;

// 4. Run verification or package commands inside the isolated environment
let project_dir = loaded.spec.location.project_path();
let mut cmd = loaded.spec.language.build_command(&project_dir, "cargo", &["check"]);

// 5. Access unpacked framework shard, resumed state, and shadow git baseline
let _unpacked_shard_dir = loaded.shard_status.unpacked_dir();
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

The `sisu_specs` test suite (`40` tests) covers:
- **Project locations & `.gitignore`**: path validation, traversal rejection, minimal `.gitignore` creation and idempotent appending.
- **Global Sisu Home & Credentials (`sisu_home.rs`)**: default `~/.sisu` and `SISU_HOME` resolution, private permissions (`0700`/`0600` on Unix), idempotent initialization, strict API key precedence (`inline` → env var → `credentials.toml`), empty env fallback, hand-edited TOML formats, key redaction in `Debug`, safe `ProviderAuthStatus` summaries for `sisu-ui`, key removal preserving other providers, and shard search directory ordering.
- **Manifest Detection & Dynamic Framework Shards (`language_config.rs`, `shards.rs`)**: generic dependency extraction from `requirements.txt`, `pyproject.toml` (PEP 621 & Poetry), `Cargo.toml`, and `package.json`; dynamic discovery and matching against available shards (`Matched(shard_id)` vs. non-fatal `Unmatched` warning, including unpinned dependencies picking highest available version); framework/version validation and `major.minor` normalization; `.tar.zst` packing/unpacking; nested `<lang>/<framework>/<version>.tar.zst` lookup; idempotent reuse; top-level wrapper unwrapping; long paths & system `tar` interop; and security rejection of `../` path traversal and symlinks.
- **Models & Prompts (`models_config.rs`, `prompts.rs`)**: local/API `rig` model & agent creation (including loading keys from global `credentials.toml`), spec label round-tripping without secrets, and framework-aware system prompt assembly.
- **Workspace State, Milestones & Shadow Git (`mod.rs`, `workspace_state.rs`, `shadow_git.rs`)**: `spec.toml` (`framework`, `framework_version`, `shard_id`, `verify_cmds: Vec<String>`, legacy fallback), `state.toml` milestone lifecycle (`start`, `fail`/`rollback`, `complete`, 5-step rolling cap, duplicate failed-hash filtering) with zero secret leakage, isolated `.sisu/shadow.git` clean baseline snapshots (`is_clean()`), milestone `snapshot(&str)` and safe `rollback(&str)` preserving excluded dirs and user `.git/`, and full end-to-end bootstrap + auto-detection + reload flows.
