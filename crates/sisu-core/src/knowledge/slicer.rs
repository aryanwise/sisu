use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::KnowledgeError;
use crate::repair::tree_sitter::{SliceKind, extract_imports, slice_at_line, slice_at_position};
use crate::runner::Diagnostic;

/// Surgical AST slice and top-level imports extracted around a failing diagnostic line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeContext {
    /// Workspace-relative path of the failing file.
    pub file: PathBuf,
    /// Complete original file contents read from disk (used for snapshot-verified patching).
    #[serde(skip)]
    pub original_source: String,
    /// Direct top-level import statements from the failing file.
    pub imports: Vec<String>,
    /// Exact text of the enclosing function/struct/class (or fallback line window).
    pub slice_text: String,
    /// 1-based inclusive start line of `slice_text`.
    pub start_line: usize,
    /// 1-based inclusive end line of `slice_text`.
    pub end_line: usize,
    /// Half-open UTF-8 byte offsets of `slice_text` in `original_source`.
    pub byte_range: Range<usize>,
    /// `"enclosing_scope"` when Tree-sitter isolated a declaration, or `"line_window"`.
    pub slice_kind: String,
    /// 1-based failing diagnostic line number.
    pub error_line: usize,
}

/// Extracts ONLY the enclosing function/struct/class and top-level file imports around
/// `diagnostic.line` by delegating directly to `crate::repair::tree_sitter`.
pub fn extract_code_context(
    workspace: &Path,
    diagnostic: &Diagnostic,
) -> Result<CodeContext, KnowledgeError> {
    let full_path = if diagnostic.file.is_absolute() {
        diagnostic.file.clone()
    } else {
        workspace.join(&diagnostic.file)
    };
    let original_source = fs::read_to_string(&full_path).map_err(|source| KnowledgeError::Io {
        path: full_path.clone(),
        source,
    })?;

    let imports: Vec<String> = extract_imports(&full_path, &original_source)
        .unwrap_or_default()
        .into_iter()
        .map(str::to_string)
        .collect();

    let slice = match diagnostic.column {
        Some(col) => slice_at_position(&full_path, &original_source, diagnostic.line, col)
            .or_else(|_| slice_at_line(&full_path, &original_source, diagnostic.line)),
        None => slice_at_line(&full_path, &original_source, diagnostic.line),
    }?;

    let slice_kind = match slice.kind {
        SliceKind::EnclosingScope => "enclosing_scope",
        SliceKind::LineWindow => "line_window",
    }
    .to_string();

    Ok(CodeContext {
        file: diagnostic.file.clone(),
        slice_text: slice.text.to_string(),
        start_line: slice.start_line,
        end_line: slice.end_line,
        byte_range: slice.byte_range,
        slice_kind,
        error_line: diagnostic.line,
        imports,
        original_source,
    })
}
