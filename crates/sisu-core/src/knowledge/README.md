# Surgical Knowledge Extractor (`crates/sisu-core/src/knowledge/`)

The `knowledge` module prevents small coding models from hallucinating outdated APIs or drowning in whole-file context. Given a parsed `Diagnostic`, it connects directly to the existing `crate::repair::tree_sitter` primitives to extract only the enclosing function/struct/class and file imports, then sniffs ground-truth API signatures, type definitions, and concise doc snippets from local installed packages and workspace files.

## Architecture & Data Flow

```text
runner::Diagnostic (file, line, column, symbols)
        │
        ▼
KnowledgeExtractor::extract(workspace, diagnostic)
        │
        ├──► slicer.rs ──► crate::repair::tree_sitter::{extract_imports, slice_at_position, slice_at_line}
        │                       │
        │                       ▼
        │                  CodeContext { file, imports, slice_text, start_line..end_line, byte_range }
        │
        └──► sniffer.rs (sniff_symbols)
                  ├── Workspace project files (`src/`, `app/`, sibling `.rs`/`.py`/`.ts`)
                  ├── Rust crates (`~/.cargo/registry/src/` + Cargo.toml local path deps)
                  ├── Python venv (`.venv/lib/python*/site-packages/`)
                  └── Node packages (`node_modules/<pkg>/` & `node_modules/@types/<pkg>/`)
                        │
                        ▼
                   Vec<SymbolKnowledge> { symbol, source_origin, signature, doc_snippet }
        │
        ▼
ExtractedKnowledge ──► packer::PacketBuilder (`<broken_code>` & `<knowledge>`)
```

## File Breakdown & Public API

| File | Public Structs / Enums | Public Functions | Responsibility |
| --- | --- | --- | --- |
| `mod.rs` | `KnowledgeExtractor`, `ExtractedKnowledge`, `KnowledgeError` | `KnowledgeExtractor::new`, `with_paths`, `extract` | Coordinates AST slicing and local symbol sniffing into one `ExtractedKnowledge` bundle. |
| `slicer.rs` | `CodeContext` | `extract_code_context` | Bridges `runner::Diagnostic` directly onto `crate::repair::tree_sitter` (`slice_at_position`, `slice_at_line`, `extract_imports`) without duplicating Tree-sitter grammar or AST logic. |
| `sniffer.rs` | `SymbolKnowledge`, `SnifferPaths` | `sniff_symbols` | Bounded, fast scanner for exact Rust (`pub struct/enum/trait/fn`, `impl` methods, `///` docs), Python (`class`/`def` signatures, docstrings), and TypeScript (`interface`/`type`/`function`/`class`, JSDoc) definitions across local project files and installed packages. |
