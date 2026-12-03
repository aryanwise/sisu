//! Safe code patcher: strips conversational prose & markdown fences, rejects lazy
//! truncations, enforces `AGENTS.md` restricted path rules, verifies syntax via Tree-sitter
//! in memory, and writes atomically via `crate::repair::tree_sitter::apply_patch`.
//! Milestone generation uses the same checks for full-file edits and can create new files.

mod generated;
pub mod sanitizer;
pub mod validator;

use std::path::PathBuf;

use thiserror::Error;

use crate::repair::tree_sitter::PatchError;

pub use sanitizer::{
    TruncationViolation, detect_lazy_truncation, extract_json_block, strip_prose_and_fences,
};
pub use validator::{AppliedPatch, SafePatcher, validate_syntax};

/// Errors raised while validating or applying a model-generated file edit.
#[derive(Debug, Error)]
pub enum SafePatchError {
    #[error("Could not record proposed file changes: {0}")]
    Observer(String),
    #[error("Repair payload contained no patches to apply")]
    EmptyPatchSet,
    #[error("Repair patches did not change any files")]
    NoChanges,
    #[error("Milestone payload contained no files to write")]
    EmptyWriteSet,
    #[error("Milestone payload writes '{path}' more than once")]
    DuplicateWrite { path: PathBuf },
    #[error("Milestone payload treats '{path}' as both a file and a directory")]
    ConflictingWrite { path: PathBuf },
    #[error("Path '{path}' is reserved for workspace or package-manager metadata")]
    ReservedPath { path: PathBuf },
    #[error(
        "The generator did not receive the complete source of '{path}'. Add the file via `/context add` or increase `--context-limit`."
    )]
    MissingSourceSnapshot { path: PathBuf },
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
    #[error("File write failed: {cause}; could not roll back: {rollback}")]
    RollbackFailed {
        #[source]
        cause: Box<SafePatchError>,
        rollback: String,
    },
}
