use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use thiserror::Error;

use crate::models::ProjectPlan;

/// Errors raised when parsing, validating, or persisting a `ProjectPlan`.
#[derive(Debug, Error)]
pub enum PlanError {
    #[error("Invalid plan JSON: {0}")]
    InvalidJson(String),
    #[error("Invalid project plan: {0}")]
    Validation(String),
    #[error("Plan persistence I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl ProjectPlan {
    /// Validates this plan's metadata, dependencies, and milestone DAG.
    pub fn validate(&self) -> Result<(), PlanError> {
        validate_project_plan(self)
    }
}

/// Parses and validates a JSON `ProjectPlan` string (stripping optional markdown fences).
pub fn parse_project_plan(raw: &str) -> Result<ProjectPlan, PlanError> {
    let trimmed = strip_fences(raw);
    let plan: ProjectPlan =
        serde_json::from_str(trimmed).map_err(|err| PlanError::InvalidJson(err.to_string()))?;
    validate_project_plan(&plan)?;
    Ok(plan)
}

/// Validates plan fields, unique milestone IDs, and acyclic earlier-only `depends_on` references.
pub fn validate_project_plan(plan: &ProjectPlan) -> Result<(), PlanError> {
    if plan.goal.trim().is_empty() {
        return Err(PlanError::Validation("goal must not be empty".into()));
    }
    if plan.language.trim().is_empty() {
        return Err(PlanError::Validation("language must not be empty".into()));
    }
    if plan.check_command.trim().is_empty() {
        return Err(PlanError::Validation(
            "check_command must not be empty".into(),
        ));
    }
    if plan.milestones.is_empty() {
        return Err(PlanError::Validation(
            "plan must contain at least one milestone".into(),
        ));
    }

    let mut seen_ids = HashSet::new();
    for milestone in &plan.milestones {
        let id = milestone.id.trim();
        if id.is_empty() {
            return Err(PlanError::Validation(
                "milestone id must not be empty".into(),
            ));
        }
        if milestone.title.trim().is_empty() {
            return Err(PlanError::Validation(format!(
                "milestone '{id}' title must not be empty"
            )));
        }
        if milestone.description.trim().is_empty() {
            return Err(PlanError::Validation(format!(
                "milestone '{id}' description must not be empty"
            )));
        }
        if milestone.done_when.is_empty() {
            return Err(PlanError::Validation(format!(
                "milestone '{id}' must define at least one done_when criterion"
            )));
        }
        for dep in &milestone.depends_on {
            if dep == id {
                return Err(PlanError::Validation(format!(
                    "milestone '{id}' cannot depend on itself"
                )));
            }
            if !seen_ids.contains(dep.as_str()) {
                return Err(PlanError::Validation(format!(
                    "milestone '{id}' depends on unknown or later milestone '{dep}'"
                )));
            }
        }
        if !seen_ids.insert(id) {
            return Err(PlanError::Validation(format!(
                "duplicate milestone id '{id}'"
            )));
        }
    }

    Ok(())
}

/// Atomically persists a validated `ProjectPlan` as pretty-printed JSON.
pub fn persist_plan(path: &Path, plan: &ProjectPlan) -> Result<(), PlanError> {
    validate_project_plan(plan)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let bytes =
        serde_json::to_vec_pretty(plan).map_err(|err| PlanError::InvalidJson(err.to_string()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Loads and validates a `ProjectPlan` from disk.
pub fn load_plan(path: &Path) -> Result<ProjectPlan, PlanError> {
    let raw = fs::read_to_string(path)?;
    parse_project_plan(&raw)
}

fn strip_fences(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed;
    };
    let body = rest
        .split_once('\n')
        .map(|(_, after)| after)
        .unwrap_or(rest);
    body.strip_suffix("```").unwrap_or(body).trim()
}
