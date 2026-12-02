# Repair Primitives (`crates/sisu-core/src/repair/`)

The `repair` module hosts Sisu's low-level syntax-aware source manipulation primitives, currently implemented in [`tree-sitter/`](tree-sitter/README.md).

## Role & Connections

Higher-level v1 pipeline modules build directly on top of `repair::tree_sitter` without duplicating Tree-sitter grammar or atomic-write logic:

```text
knowledge/slicer.rs  ──► repair::tree_sitter::{extract_imports, slice_at_position, slice_at_line}
patcher/validator.rs ──► repair::tree_sitter::{parser_for_path, apply_patch}
```

## Public Submodules

- `pub mod tree_sitter` (`#[path = "tree-sitter/mod.rs"]`) — See [`tree-sitter/README.md`](tree-sitter/README.md) for full details on `Language`, `parser_for_path`, `CodeSlice`, `slice_at_line`, `slice_at_position`, `extract_imports`, and `apply_patch`.
