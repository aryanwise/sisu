# Safe Patcher (`crates/sisu-core/src/patcher/`)

The `patcher` module acts as Sisu's pre-write firewall between untrusted LLM output (`RepairPayload`) and the user's filesystem. Every patch batch is sanitized, checked for lazy truncations, checked against `AGENTS.md` restricted rules, and syntax-verified in memory with Tree-sitter **before** any byte touches disk. Approved edits are committed atomically through the existing `crate::repair::tree_sitter::apply_patch` primitive.

## Architecture & Data Flow

```text
agent::LlmRuntime ──► RepairPayload { patches: Vec<FilePatch> }
                             │
                             ▼
                     SafePatcher::apply_patches(...)
                       1. Path hygiene       ──► rejects `..`, absolute escapes, and symlinks
                       2. AGENTS.md gate     ──► rejects any path matching `AgentsRules`
                       3. sanitizer.rs       ──► strips prose & ``` fences; rejects `// ...`, `# ...`, placeholders
                       4. In-memory staging  ──► matches exact `CodeContext` slice or unique file substring
                       5. Tree-sitter gate   ──► parses complete candidate file in memory (`has_error() == false`)
                       6. Atomic commit      ──► delegates to `crate::repair::tree_sitter::apply_patch`
                             │
                             ▼
                     Vec<AppliedPatch> ──► runner::CommandRunner::run_check (re-verify)
```

## File Breakdown & Public API

| File | Public Structs / Enums | Public Functions | Responsibility |
| --- | --- | --- | --- |
| `mod.rs` | `SafePatchError` | Re-exports sanitizer and validator primitives | Unified patcher facade and detailed rejection error variants. |
| `sanitizer.rs` | `TruncationViolation` | `strip_prose_and_fences`, `extract_json_block`, `detect_lazy_truncation` | Cleans conversational LLM wrappers and markdown fences while preserving indentation, extracts balanced JSON objects, and blocks lazy `// ...` / `# ...` / placeholder omissions without false positives on valid syntax (such as JS/TS spread `...args`). |
| `validator.rs` | `SafePatcher`, `AppliedPatch` | `SafePatcher::apply_patches`, `validate_syntax` | Transactionally stages multi-patch edits in memory, enforces workspace boundaries and `AGENTS.md` restricted path rules, checks syntax via `crate::repair::tree_sitter::parser_for_path`, and writes atomically via `crate::repair::tree_sitter::apply_patch`. |
