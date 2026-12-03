//! Workspace & context state management (`AGENTS.md`, `.sisu/milestones.md`,
//! `.sisu/logs.jsonl`, `.sisu/config.toml`, workspace initialization, and plan validation).

pub mod agents;
pub mod config;
pub mod init;
pub mod logs;
pub mod milestones;
pub mod plan;

use std::path::{Path, PathBuf};

use thiserror::Error;

pub use agents::{AgentsRules, glob_matches};
pub use config::{SisuConfig, detect_default_check_command};
pub use init::{InitReport, init_workspace};
pub use logs::{
    AttemptLog, AttemptLogStore, AttemptOutcome, LoopStatus, compute_error_hash, now_ms,
};
pub use milestones::{
    ActiveMilestone, load_active_milestone, mark_active_milestone_completed, parse_active_milestone,
};
pub use plan::{PlanError, load_plan, parse_project_plan, persist_plan, validate_project_plan};

/// Unified error enum for workspace state loading, initialization, and rule enforcement.
#[derive(Debug, Error)]
pub enum StateError {
    #[error("Workspace path is not a directory: {0}")]
    InvalidWorkspace(PathBuf),
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("Path '{path}' is restricted by AGENTS.md rule '{rule}'")]
    RestrictedPath { path: PathBuf, rule: String },
    #[error(
        "Expected at most one active [>] milestone in .sisu/milestones.md, found {count} (lines {lines:?})"
    )]
    MultipleActiveMilestones { count: usize, lines: Vec<usize> },
    #[error("Invalid .sisu/config.toml at line {line}: {message}")]
    InvalidConfig { line: usize, message: String },
    #[error("Invalid JSONL entry in {path} at line {line}: {message}")]
    InvalidLogLine {
        path: PathBuf,
        line: usize,
        message: String,
    },
    #[error("Failed to serialize {context}: {message}")]
    Serialization { context: String, message: String },
}

/// Snapshot of workspace configuration, rules, active milestone, and attempt log store.
#[derive(Debug, Clone)]
pub struct WorkspaceState {
    pub workspace: PathBuf,
    pub config: SisuConfig,
    pub agents: AgentsRules,
    pub active_milestone: Option<ActiveMilestone>,
    pub logs: AttemptLogStore,
}

impl WorkspaceState {
    /// Loads `AGENTS.md`, `.sisu/milestones.md` (single `[>]` milestone only),
    /// `.sisu/config.toml`, and attaches the `.sisu/logs.jsonl` store.
    pub fn load(workspace: impl AsRef<Path>) -> Result<Self, StateError> {
        Self::load_with_milestone(workspace.as_ref(), true)
    }

    pub(crate) fn load_with_milestone(
        workspace: &Path,
        include_milestone: bool,
    ) -> Result<Self, StateError> {
        if !workspace.is_dir() {
            return Err(StateError::InvalidWorkspace(workspace.to_path_buf()));
        }
        let config = SisuConfig::load(workspace)?;
        let agents = AgentsRules::load(workspace)?;
        let active_milestone = if include_milestone {
            load_active_milestone(workspace)?
        } else {
            None
        };
        let logs = AttemptLogStore::for_workspace(workspace);

        Ok(Self {
            workspace: workspace.to_path_buf(),
            config,
            agents,
            active_milestone,
            logs,
        })
    }

    /// Reloads the active milestone and `AGENTS.md` from disk in case the user edited them.
    pub fn refresh(&mut self) -> Result<(), StateError> {
        self.config = SisuConfig::load(&self.workspace)?;
        self.agents = AgentsRules::load(&self.workspace)?;
        self.active_milestone = load_active_milestone(&self.workspace)?;
        Ok(())
    }
}
