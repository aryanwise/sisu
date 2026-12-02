# Language Adapters (`crates/sisu-core/src/languages/`)

Reserved module boundary for future pluggable language adapters (toolchain discovery, formatter hooks, project-type adapters).

## Current Status

In `sisu-core` v1, multi-language diagnostics, Tree-sitter grammar routing, and local package sniffing live in:
- `runner/diagnostics.rs` (Rust, Python, TypeScript stderr/stdout parsing)
- `repair/tree-sitter/languages.rs` (Tree-sitter grammars for `.rs`, `.py`, `.ts`, `.tsx`, `.js`, `.html`, `.css`, `.json`)
- `knowledge/sniffer.rs` (Cargo registry, Python `.venv`, and Node `node_modules` signature sniffing)

## Files

- `mod.rs` — declares reserved `python` and `rust` submodules.
- `rust.rs` / `python.rs` — placeholder stubs reserved for future language adapter traits.
