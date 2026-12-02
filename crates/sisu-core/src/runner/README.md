# Execution & Dependency Runner (`crates/sisu-core/src/runner/`)

The `runner` module executes verification commands (`cargo check`, `pytest`, `tsc --noEmit`), parses multi-language stderr/stdout into structured diagnostics, creates non-destructive Git checkpoints prior to file edits, and executes strictly allowlisted dependency installations (`cargo add`, `uv add`, `npm install`) when missing-package errors are detected.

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
| `executor.rs` | `CommandRunner`, `CheckResult` | `CommandRunner::run_check`, `checkpoint`, `restore`, `install_dependency`, `tokenize_command` | Runs verification commands directly without a shell, preferring project-local `.venv/bin` and `node_modules/.bin` binaries, and surfaces parsed diagnostics. |
| `diagnostics.rs` | `Diagnostic`, `DiagnosticLanguage`, `MissingPackage`, `PackageEcosystem` | `parse_diagnostics`, `parse_rust_diagnostics`, `parse_python_diagnostics`, `parse_typescript_diagnostics`, `extract_backtick_symbols`, `extract_quoted_symbols` | Parses Rust, Python, and TypeScript compiler/test failures into failing file, 1-based line/column, error code, failing symbols, and missing external packages. |
| `git.rs` | `GitCheckpoint`, `CheckpointOutcome` | `is_git_repository`, `create_checkpoint`, `restore_checkpoint` | Creates non-destructive Git snapshot commits using an isolated `GIT_INDEX_FILE` without disturbing `HEAD`, branch state, or the user's staging area. |
| `deps.rs` | `DependencyInstaller`, `DependencyInstallResult` | `DependencyInstaller::validate_package_name`, `allowlisted_command`, `install` | Enforces strict bare registry name validation (blocking flags, URLs, path traversal, and shell metacharacters) and executes only `cargo add`, `uv add`, or `npm install`. |
