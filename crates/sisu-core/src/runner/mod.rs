//! Execution, diagnostic parsing, Git checkpointing, and allowlisted dependency runner.

pub(crate) mod build_setup;
pub mod deps;
pub mod diagnostics;
pub mod executor;
pub mod git;
mod lock;

use std::path::PathBuf;

use thiserror::Error;

pub use deps::{DependencyInstallResult, DependencyInstaller};
pub use diagnostics::{
    Diagnostic, DiagnosticLanguage, MissingPackage, PackageEcosystem, extract_backtick_symbols,
    extract_quoted_symbols, parse_diagnostics, parse_python_diagnostics, parse_rust_diagnostics,
    parse_typescript_diagnostics,
};
pub use executor::{CheckResult, CommandRunner, tokenize_command};
pub use git::{
    CheckpointOutcome, GitCheckpoint, create_checkpoint, is_git_repository, restore_checkpoint,
};
pub use lock::WorkspaceLock;

/// Unified errors from command execution, Git checkpoints, and dependency installation.
#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("Invalid command: {0}")]
    InvalidCommand(String),
    #[error("Failed to spawn `{command}`: {source}")]
    SpawnFailed {
        command: String,
        #[source]
        source: std::io::Error,
    },
    #[error("Command `{command}` timed out after {timeout_secs}s")]
    Timeout { command: String, timeout_secs: u64 },
    #[error("Git checkpoint error: {0}")]
    Git(String),
    #[error("Disallowed dependency `{package}`: {reason}")]
    DisallowedDependency { package: String, reason: String },
    #[error("Sisu is already changing {workspace} in another operation")]
    WorkspaceBusy { workspace: PathBuf },
    #[error("Cannot lock workspace at {path}: {source}")]
    WorkspaceLock {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}
