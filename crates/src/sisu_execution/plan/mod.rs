use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::sisu_execution::{
    ExecutionLlm, extract_json_block, is_path_locked, normalize_rel_path,
};
use crate::sisu_search::{PlanHit, SearchFilter, SisuSearchEngine};
use crate::sisu_specs::workspace_state::{WorkspaceSpec, WorkspaceState, save_workspace_state};

/// Configuration controlling bounded milestone planning and Plan-mode retrieval.
#[derive(Debug, Clone)]
pub struct PlanConfig {
    /// Maximum number of milestones permitted in a single execution plan.
    pub max_milestones: usize,
    /// Number of lightweight metadata hits requested from `sisu_search::plan_lookup`.
    pub plan_top_k: usize,
}

impl Default for PlanConfig {
    fn default() -> Self {
        Self {
            max_milestones: 8,
            plan_top_k: 6,
        }
    }
}

/// A single bounded milestone generated in Plan phase and verified deterministically
/// before execution starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedMilestone {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    /// Permitted project-relative file paths this milestone is allowed to edit/create.
    pub target_files: Vec<String>,
    /// Symbols that MUST exist with non-stub bodies in `target_files` before advancing.
    pub expected_symbols: Vec<String>,
    /// Optional `index_id`s selected from `plan_lookup` to fetch in `build/` via `build_fetch`.
    #[serde(default)]
    pub shard_index_ids: Vec<String>,
}

/// Complete validated milestone plan ready for `build/` -> `checker/`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MilestonePlan {
    pub goal: String,
    pub milestones: Vec<PlannedMilestone>,
    pub retrieved_plan_hits: Vec<PlanHit>,
    pub plan_log_ids: Vec<i64>,
}

/// Deterministic failure reason emitted by [`validate_plan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanGateViolation {
    EmptyPlan,
    TooManyMilestones { count: usize, max: usize },
    EmptyMilestoneId { index: usize },
    DuplicateMilestoneId { id: String },
    EmptyTargetFiles { milestone_id: String },
    EmptyExpectedSymbols { milestone_id: String },
    InvalidOrLockedTargetPath {
        milestone_id: String,
        path: String,
        reason: String,
    },
    UnknownShardIndexId {
        milestone_id: String,
        index_id: String,
    },
}

impl std::fmt::Display for PlanGateViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyPlan => write!(f, "plan contains zero milestones"),
            Self::TooManyMilestones { count, max } => {
                write!(f, "plan contains {count} milestones (max allowed: {max})")
            }
            Self::EmptyMilestoneId { index } => {
                write!(f, "milestone at index {index} has empty id")
            }
            Self::DuplicateMilestoneId { id } => write!(f, "duplicate milestone id '{id}'"),
            Self::EmptyTargetFiles { milestone_id } => {
                write!(f, "milestone '{milestone_id}' must declare at least one target_file")
            }
            Self::EmptyExpectedSymbols { milestone_id } => {
                write!(
                    f,
                    "milestone '{milestone_id}' must declare at least one expected_symbol"
                )
            }
            Self::InvalidOrLockedTargetPath {
                milestone_id,
                path,
                reason,
            } => write!(
                f,
                "milestone '{milestone_id}' target path '{path}' rejected: {reason}"
            ),
            Self::UnknownShardIndexId {
                milestone_id,
                index_id,
            } => write!(
                f,
                "milestone '{milestone_id}' references unknown shard index_id '{index_id}'"
            ),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawPlanPayload {
    milestones: Vec<PlannedMilestone>,
}

/// Generates and deterministically validates bounded milestone plans using
/// Plan-mode metadata retrieval (`sisu_search::plan_lookup`) and a `rig` agent.
pub struct PlanGenerator {
    config: PlanConfig,
}

impl PlanGenerator {
    pub fn new(config: PlanConfig) -> Self {
        Self { config }
    }

    /// Generate a milestone plan for `workspace_spec.goal`, validate it through
    /// the deterministic plan gate, and register the milestones in `state.toml`.
    pub async fn generate_and_validate(
        &self,
        project_dir: &Path,
        workspace_spec: &WorkspaceSpec,
        search_filter: &SearchFilter,
        search: &SisuSearchEngine,
        llm: &dyn ExecutionLlm,
        state: &mut WorkspaceState,
    ) -> Result<MilestonePlan> {
        // 1. Plan-mode retrieval: metadata only (`index_id`, `symbol`, `desc`, `helper`, NO `code`).
        let lookup = search.plan_lookup(
            &workspace_spec.goal,
            search_filter,
            self.config.plan_top_k,
        )?;
        let plan_log_ids = vec![lookup.log_id];

        // 2. Prompt the LLM with compact Plan metadata + locked paths constraints.
        let prompt = build_plan_prompt(
            workspace_spec,
            &lookup.hits,
            self.config.max_milestones,
        );
        let raw_response = llm
            .complete(&prompt)
            .await
            .context("LLM failed while generating milestone plan")?;

        let milestones = parse_plan_response(&raw_response)?;

        // 3. Deterministic plan gate BEFORE any file edits or execution begin.
        let violations = validate_plan(
            &milestones,
            &workspace_spec.locked_paths,
            search,
            self.config.max_milestones,
        )?;
        if !violations.is_empty() {
            let joined = violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ");
            bail!("plan gate rejected milestone plan: {joined}");
        }

        // 4. Register validated milestones in `.sisu/state.toml`.
        for m in &milestones {
            state.upsert_milestone(m.id.clone(), m.title.clone());
        }
        save_workspace_state(project_dir, state)?;

        Ok(MilestonePlan {
            goal: workspace_spec.goal.clone(),
            milestones,
            retrieved_plan_hits: lookup.hits,
            plan_log_ids,
        })
    }
}

/// Deterministic plan gate: validates every milestone before execution starts.
///
/// Checks:
/// 1. Non-empty, bounded milestone list with unique non-empty IDs.
/// 2. Explicit non-empty `target_files` and `expected_symbols` per milestone.
/// 3. No `target_file` escapes the workspace (`..`, absolute path) or touches
///    `locked_paths` (`tests/`, `.sisu/`, `.git/`).
/// 4. Every referenced `shard_index_id` actually exists in SQLite (`SearchDb`).
pub fn validate_plan(
    milestones: &[PlannedMilestone],
    locked_paths: &[String],
    search: &SisuSearchEngine,
    max_milestones: usize,
) -> Result<Vec<PlanGateViolation>> {
    let mut violations = Vec::new();

    if milestones.is_empty() {
        violations.push(PlanGateViolation::EmptyPlan);
        return Ok(violations);
    }
    if milestones.len() > max_milestones {
        violations.push(PlanGateViolation::TooManyMilestones {
            count: milestones.len(),
            max: max_milestones,
        });
    }

    let mut seen_ids = HashSet::new();
    for (idx, m) in milestones.iter().enumerate() {
        let id = m.id.trim();
        if id.is_empty() {
            violations.push(PlanGateViolation::EmptyMilestoneId { index: idx });
            continue;
        }
        if !seen_ids.insert(id.to_owned()) {
            violations.push(PlanGateViolation::DuplicateMilestoneId { id: id.to_owned() });
        }

        if m.target_files.is_empty() {
            violations.push(PlanGateViolation::EmptyTargetFiles {
                milestone_id: id.to_owned(),
            });
        }
        if m.expected_symbols
            .iter()
            .all(|s| s.trim().is_empty())
        {
            violations.push(PlanGateViolation::EmptyExpectedSymbols {
                milestone_id: id.to_owned(),
            });
        }

        for raw_path in &m.target_files {
            match normalize_rel_path(raw_path) {
                Err(err) => {
                    violations.push(PlanGateViolation::InvalidOrLockedTargetPath {
                        milestone_id: id.to_owned(),
                        path: raw_path.clone(),
                        reason: err.to_string(),
                    });
                }
                Ok(rel) => {
                    if is_path_locked(&rel, locked_paths) {
                        violations.push(PlanGateViolation::InvalidOrLockedTargetPath {
                            milestone_id: id.to_owned(),
                            path: raw_path.clone(),
                            reason: "path is locked and cannot be modified".to_owned(),
                        });
                    }
                }
            }
        }

        for index_id in &m.shard_index_ids {
            let trimmed = index_id.trim();
            if trimmed.is_empty() {
                continue;
            }
            if search.db().get_snippet(trimmed)?.is_none() {
                violations.push(PlanGateViolation::UnknownShardIndexId {
                    milestone_id: id.to_owned(),
                    index_id: trimmed.to_owned(),
                });
            }
        }
    }

    Ok(violations)
}

/// Build the compact Plan-mode prompt containing ONLY metadata hits (no code).
pub fn build_plan_prompt(
    workspace_spec: &WorkspaceSpec,
    plan_hits: &[PlanHit],
    max_milestones: usize,
) -> String {
    let mut catalog = String::new();
    if plan_hits.is_empty() {
        catalog.push_str("  (no shard metadata hits available)\n");
    } else {
        for hit in plan_hits {
            catalog.push_str(&format!(
                "  - index_id: \"{}\" | symbol: `{}` | kind: {} | desc: {} | helper: {}\n",
                hit.index_id, hit.symbol, hit.kind, hit.desc, hit.helper
            ));
        }
    }

    let framework_line = match (&workspace_spec.framework, &workspace_spec.framework_version) {
        (Some(fw), Some(ver)) => format!("{fw} {ver}"),
        _ => "none".to_owned(),
    };

    format!(
        "\
Create an ordered, bounded execution plan (at most {max_milestones} milestones) as strict JSON.
Goal: {goal}
Language: {lang}
Framework: {framework_line}
Verification commands: {verify}
Locked paths (FORBIDDEN in target_files): {locked}

Available shard metadata (Plan mode — reference ONLY listed index_ids, never invent IDs):
{catalog}
Return ONLY valid JSON matching:
{{
  \"milestones\": [
    {{
      \"id\": \"m1\",
      \"title\": \"Short milestone title\",
      \"description\": \"Concrete implementation scope\",
      \"target_files\": [\"src/module.ext\"],
      \"expected_symbols\": [\"symbol_name\"],
      \"shard_index_ids\": [\"optional_existing_index_id\"]
    }}
  ]
}}",
        goal = workspace_spec.goal,
        lang = workspace_spec.language,
        verify = workspace_spec.effective_verify_cmds().join(" && "),
        locked = workspace_spec.locked_paths.join(", "),
    )
}

fn parse_plan_response(raw: &str) -> Result<Vec<PlannedMilestone>> {
    let json_str = extract_json_block(raw)?;
    let mut payload: RawPlanPayload = serde_json::from_str(json_str)
        .context("failed to deserialize milestone plan JSON from LLM response")?;

    for m in &mut payload.milestones {
        m.id = m.id.trim().to_owned();
        m.title = m.title.trim().to_owned();
        m.description = m.description.trim().to_owned();
        m.target_files = m
            .target_files
            .iter()
            .map(|p| p.trim().to_owned())
            .filter(|p| !p.is_empty())
            .collect();
        m.expected_symbols = m
            .expected_symbols
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        m.shard_index_ids = m
            .shard_index_ids
            .iter()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
            .collect();
    }

    Ok(payload.milestones)
}
