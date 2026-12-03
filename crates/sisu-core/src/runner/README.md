# Execution & Dependency Runner (`crates/sisu-core/src/runner/`)

The `runner` module prepares Build dependencies, executes verification commands, parses diagnostics, and captures Git checkpoints. The repair pipeline also uses the runner for allowlisted dependency installation.

## Architecture & Data Flow

```text
SisuEngine / sisu check
        │
        ├──► git.rs (create_checkpoint)        ──► Isolated GIT_INDEX_FILE snapshot at refs/sisu/checkpoints/*
        │
        ├──► executor.rs (CommandRunner)       ──► Shell-free subprocess with timeout & local .venv/node_modules/.bin resolution
        │         │
        │         ▼
        │    diagnostics.rs (parse_diagnostics)
        │         ├── Rust:       cargo/rustc text & JSON (`E0xxx`, `--> file:line:col`, backtick symbols, missing crates)
        │         ├── Python:     pytest/traceback frames (prefers workspace source frames, Pydantic v1->v2 & ModuleNotFoundError)
        │         └── TypeScript: tsc paren/colon errors (`TSxxxx`, quoted symbols, `TS2307` missing npm packages)
        │         │
        │         ▼
        │    CheckResult { diagnostics, missing_packages, stdout, stderr, success }
        │
        └──► deps.rs (DependencyInstaller)     ──► Validates bare registry names, runs ONLY `cargo add` / `uv add` / `npm install`
```

## File Breakdown & Public API

| File | Public Structs / Enums | Public Functions | Responsibility |
| --- | --- | --- | --- |
| `mod.rs` | `RunnerError` | Re-exports all runner primitives | Unified runner facade and error type. |
| `executor.rs` | `CommandRunner`, `CheckResult` | `CommandRunner::run_check`, `checkpoint`, `restore`, `install_dependency`, `tokenize_command` | Runs verification commands directly, prefers project-local `.venv/bin` and `node_modules/.bin` binaries, and surfaces parsed diagnostics. Cancellation and timeouts terminate the child process group on Unix. |
| `diagnostics.rs` | `Diagnostic`, `DiagnosticLanguage`, `MissingPackage`, `PackageEcosystem` | `parse_diagnostics`, `parse_rust_diagnostics`, `parse_python_diagnostics`, `parse_typescript_diagnostics`, `extract_backtick_symbols`, `extract_quoted_symbols` | Parses Rust, Python, and TypeScript compiler/test failures into failing file, 1-based line/column, error code, failing symbols, and missing external packages. |
| `git.rs` | `GitCheckpoint`, `CheckpointOutcome`, `CheckpointDiff`, `CheckpointFile`, `RestoreReport` | `create_checkpoint`, `list_checkpoints`, `checkpoint_diff`, `checkpoint_diff_paths`, `checkpoint_file_digest`, `restore_checkpoint_changes` | Captures Git worktree snapshots in an isolated index. Selective restore verifies recorded file digests, updates only selected paths, and preserves the user's staging area. |
| `lock.rs` | `WorkspaceLock` | `WorkspaceLock::acquire` | Uses OS advisory locking to serialize Sisu workspace edits across sessions. |
| `build_setup.rs` | Internal `BuildEnvironment` | Internal | Prepares project-local Python, Rust, and TypeScript dependencies. Setup is refreshed when dependency declarations change. |
| `deps.rs` | `DependencyInstaller`, `DependencyInstallResult` | `DependencyInstaller::validate_package_name`, `allowlisted_command`, `install` | Enforces strict bare registry name validation (blocking flags, URLs, path traversal, and shell metacharacters) and executes only `cargo add`, `uv add`, or `npm install`. |
