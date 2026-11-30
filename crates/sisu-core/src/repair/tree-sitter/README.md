# Tree-sitter repair

`sisu_core::repair::tree_sitter` selects and replaces source ranges. The live test uses the existing streaming agent for the model call.

| Function | Behavior |
| --- | --- |
| `parser_for_path` | Loads Rust, Python, TypeScript, TSX, JavaScript (including JSX), HTML, CSS, or JSON from the file extension. |
| `extract_imports` | Returns top-level Rust `use`, Python imports, JS/TS static imports, and CSS `@import` as written. |
| `slice_at_line` | Finds the nearest function, method, struct, or class around the first non-whitespace byte on the diagnostic line, including through recoverable syntax errors. |
| `slice_at_position` | Accepts a 1-based UTF-8 byte column to select a declaration when several share the diagnostic line. |
| `apply_patch` | Verifies the original file snapshot, then atomically replaces the slice's exact byte range on disk. All bytes outside that range are preserved. |

Slices contain borrowed source text, 1-based inclusive line numbers, and a half-open UTF-8 byte range. When a declaration cannot be identified, the line window covers the diagnostic and up to 15 lines on each side. The window can include neighboring declarations. The caller supplies the entire replacement for the selected range, including line breaks for a line window.

Grammar routing and AST byte ranges were inspired by [LSP-AI's Tree-sitter utilities](https://github.com/SilasMarvin/lsp-ai/blob/1e910a8cf0048406eb227bf2064743010a9ff3a9/crates/utils-tree-sitter/src/lib.rs) and [code splitter](https://github.com/SilasMarvin/lsp-ai/blob/1e910a8cf0048406eb227bf2064743010a9ff3a9/crates/splitter-tree-sitter/src/lib.rs).

## Tests

```sh
cargo test -p sisu-core --test tree_sitter_repair
cargo test -p sisu-core --test tree_sitter_live -- --ignored --nocapture
```

The live test requires `rustc` and a local Ollama server with `qwen2.5-coder:7b`. It prints the original compiler failure by line, the selected scope, the streamed patch, and the result of recompiling.
