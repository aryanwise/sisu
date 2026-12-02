//! Safe code patcher: strips conversational prose & markdown fences, rejects lazy
//! truncations, enforces `AGENTS.md` restricted path rules, verifies syntax via Tree-sitter
//! in memory, and writes atomically via `crate::repair::tree_sitter::apply_patch`.

pub mod sanitizer;
pub mod validator;

use std::path::PathBuf;

use thiserror::Error;

use crate::repair::tree_sitter::PatchError;

pub use sanitizer::{
    TruncationViolation, detect_lazy_truncation, extract_json_block, strip_prose_and_fences,
};
pub use validator::{AppliedPatch, SafePatcher, validate_syntax};

/// Errors raised when a model-generated patch fails any pre-write safety gate.
#[derive(Debug, Error)]
pub enum SafePatchError {
    #[error("Repair payload contained no patches to apply")]
    EmptyPatchSet,
    #[error("Path '{path}' escapes workspace root or is a symlink")]
    PathEscape { path: PathBuf },
    #[error("Path '{path}' is restricted by AGENTS.md rule '{rule}'")]
    RestrictedPath { path: PathBuf, rule: String },
    #[error("Rejected lazy truncation in '{file}' line {line} (`{line_text}`): {reason}")]
    LazyTruncation {
        file: PathBuf,
        line: usize,
        line_text: String,
        reason: String,
    },
    #[error("Original snippet was not found in '{file}'")]
    SnippetNotFound { file: PathBuf },
    #[error("Original snippet matched {matches} locations in '{file}'; refusing ambiguous patch")]
    AmbiguousSnippet { file: PathBuf, matches: usize },
    #[error("Rejected syntax error in '{file}' at {line}:{column} near `{snippet}`")]
    SyntaxError {
        file: PathBuf,
        line: usize,
        column: usize,
        snippet: String,
    },
    #[error("Could not initialize Tree-sitter parser: {0}")]
    ParserInit(String),
    #[error("I/O error on '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Atomic patch write failed: {0}")]
    AtomicWrite(#[from] PatchError),
}
